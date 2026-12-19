//! Built-in account provider entitlement pipeline: local credential/settings
//! evidence feeds the resolver's third config overlay layer. Built-in
//! `zhipu-account` providers stay fail-closed without evidence; external
//! (api-key) providers are unaffected.

mod support;

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use serde_json::{json, Value};
use support::{test_credential_store, test_paths, TempDir};
use witcode_provider_services::resolver::{ResolvedProvider, ResolvedProviderModel};
use witcode_provider_services::{
    AccountEntitlementSnapshot, AccountEntitlementSource, AccountProviderEntitlement,
    BuiltinCatalog, LocalAccountEntitlementSource, ProviderRuntime, RuntimeSnapshot,
};
use witcode_storage::credentials::CredentialStore;
use witcode_storage::paths::WitcodePaths;

const EXTERNAL_PROVIDER_ID: &str = "external-api-provider";
const EXTERNAL_MODEL_ID: &str = "claude-fable-5-1";

const ACCOUNT_PROVIDER_IDS: [&str; 10] = [
    "account:zai-individual-coding-plan",
    "account:zai-team-coding-plan",
    "account:zai-start-plan",
    "account:bigmodel-individual-coding-plan",
    "account:bigmodel-team-coding-plan",
    "account:bigmodel-start-plan",
    "account:zai-offpeak-idle-plan",
    "account:bigmodel-offpeak-idle-plan",
    "account:zai-highspeed-card",
    "account:bigmodel-highspeed-card",
];

fn encode_base64url(bytes: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";
    let mut output = String::new();
    let mut buffer: u32 = 0;
    let mut bits = 0u32;
    for byte in bytes {
        buffer = (buffer << 8) | u32::from(*byte);
        bits += 8;
        while bits >= 6 {
            bits -= 6;
            output.push(TABLE[((buffer >> bits) & 0x3f) as usize] as char);
        }
    }
    if bits > 0 {
        output.push(TABLE[((buffer << (6 - bits)) & 0x3f) as usize] as char);
    }
    output
}

fn jwt_with_exp(exp: i64) -> String {
    let header = encode_base64url(br#"{"alg":"HS256","typ":"JWT"}"#);
    let payload = encode_base64url(format!(r#"{{"exp":{exp}}}"#).as_bytes());
    format!("{header}.{payload}.signature")
}

fn write_personal_external_provider(paths: &WitcodePaths) {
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
                        "api": { "baseUrl": "https://example.invalid/v1" },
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
    .expect("write personal provider config");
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

fn seed_zai_session(store: &CredentialStore, jwt: &str) {
    store
        .save("oauth:active_provider", "zai")
        .expect("active provider");
    store
        .save("oauth:zai:access_token", "oauth-zai-access-token")
        .expect("access token");
    store
        .save(
            "oauth:zai:user_info",
            &json!({"id": "user-1", "username": "tester", "displayName": "Tester"}).to_string(),
        )
        .expect("profile");
    store.save("witcodejwt", jwt).expect("jwt");
}

async fn runtime_with_local_source(
    paths: &WitcodePaths,
    store: CredentialStore,
) -> Arc<ProviderRuntime> {
    let source = Arc::new(LocalAccountEntitlementSource::new(paths.clone(), store));
    let runtime =
        ProviderRuntime::with_entitlement_source(paths.clone(), source).expect("provider runtime");
    runtime.ensure_started().await.expect("runtime started");
    runtime
}

fn resolved_provider<'a>(snapshot: &'a RuntimeSnapshot, provider_id: &str) -> &'a ResolvedProvider {
    snapshot
        .resolution
        .resolved_providers
        .iter()
        .find(|provider| provider.provider_id == provider_id)
        .unwrap_or_else(|| panic!("provider not found: {provider_id}"))
}

fn resolved_model<'a>(provider: &'a ResolvedProvider, model_id: &str) -> &'a ResolvedProviderModel {
    provider
        .models
        .iter()
        .find(|model| model.model_id == model_id)
        .unwrap_or_else(|| panic!("model not found: {} / {model_id}", provider.provider_id))
}

fn access_entitled(provider: &ResolvedProvider) -> Option<bool> {
    provider
        .config
        .get("access")
        .and_then(Value::as_object)
        .filter(|access| access.get("type").and_then(Value::as_str) == Some("zhipu-account"))
        .and_then(|access| access.get("entitled"))
        .and_then(Value::as_bool)
}

fn in_registry(snapshot: &RuntimeSnapshot, provider_id: &str) -> bool {
    snapshot
        .resolution
        .registry_providers
        .iter()
        .any(|provider| provider.provider_id == provider_id)
}

#[tokio::test]
async fn builtin_account_providers_fail_closed_without_credentials_and_external_is_unaffected() {
    let dir = TempDir::new("entitlement-none");
    let paths = test_paths(dir.path());
    write_personal_external_provider(&paths);
    let store = test_credential_store(&paths);
    let runtime = runtime_with_local_source(&paths, store).await;
    let snapshot = runtime.current_snapshot().expect("snapshot");

    for provider_id in ACCOUNT_PROVIDER_IDS {
        let provider = resolved_provider(&snapshot, provider_id);
        assert_eq!(
            access_entitled(provider),
            Some(false),
            "{provider_id} must stay unentitled without evidence"
        );
        assert!(
            provider.models.iter().all(|model| !model.executable),
            "{provider_id} must not publish executable models"
        );
        assert!(!in_registry(&snapshot, provider_id));
    }

    // External api-key provider is independent of account entitlement state.
    let external = resolved_provider(&snapshot, EXTERNAL_PROVIDER_ID);
    assert_eq!(access_entitled(external), None);
    let external_model = resolved_model(external, EXTERNAL_MODEL_ID);
    assert!(
        external_model.executable,
        "external model must stay executable"
    );
    assert!(external_model.selectable);
    assert!(in_registry(&snapshot, EXTERNAL_PROVIDER_ID));

    // Without a source the same fail-closed account state holds.
    let plain_runtime = ProviderRuntime::new(paths.clone()).expect("runtime");
    let plain = plain_runtime.ensure_started().await.expect("started");
    for provider_id in ACCOUNT_PROVIDER_IDS {
        assert_eq!(
            access_entitled(resolved_provider(&plain, provider_id)),
            Some(false)
        );
    }
}

#[tokio::test]
async fn selected_individual_plan_entitles_current_provider_and_derived_modes_only() {
    let dir = TempDir::new("entitlement-individual");
    let paths = test_paths(dir.path());
    write_personal_external_provider(&paths);
    let store = test_credential_store(&paths);
    seed_zai_session(&store, "header.payload.signature");
    write_settings(
        &paths,
        json!({
            "providerFamilyDomain": "zai",
            "providerFamilyConnectionSelections": {
                "zai": { "kind": "individual-coding-plan" }
            }
        }),
    );
    let runtime = runtime_with_local_source(&paths, store).await;
    let snapshot = runtime.current_snapshot().expect("snapshot");

    let zai_individual = resolved_provider(&snapshot, "account:zai-individual-coding-plan");
    assert_eq!(access_entitled(zai_individual), Some(true));
    let model = resolved_model(zai_individual, "GLM-5.4");
    assert!(
        model.executable,
        "current individual plan must be executable"
    );
    assert!(model.selectable);
    assert!(in_registry(&snapshot, "account:zai-individual-coding-plan"));

    // Same family, not selected.
    let zai_team = resolved_provider(&snapshot, "account:zai-team-coding-plan");
    assert_eq!(access_entitled(zai_team), Some(false));
    assert!(zai_team.models.iter().all(|model| !model.executable));
    assert!(!in_registry(&snapshot, "account:zai-team-coding-plan"));

    // Invalid JWT => Start Plan fail-closed even with paid credentials.
    let zai_start = resolved_provider(&snapshot, "account:zai-start-plan");
    assert_eq!(access_entitled(zai_start), Some(false));
    assert!(zai_start.models.iter().all(|model| !model.executable));

    // Derived modes inherit the selected individual plan in the same family.
    for provider_id in [
        "account:zai-offpeak-idle-plan",
        "account:zai-highspeed-card",
    ] {
        let derived = resolved_provider(&snapshot, provider_id);
        assert_eq!(access_entitled(derived), Some(true), "{provider_id}");
        let model = resolved_model(derived, "GLM-5.3");
        assert!(
            model.executable,
            "{provider_id} derived model must be executable"
        );
        assert!(!model.selectable, "{provider_id} is hidden");
    }

    // Other family stays fail-closed.
    for provider_id in [
        "account:bigmodel-individual-coding-plan",
        "account:bigmodel-team-coding-plan",
        "account:bigmodel-start-plan",
        "account:bigmodel-offpeak-idle-plan",
        "account:bigmodel-highspeed-card",
    ] {
        let provider = resolved_provider(&snapshot, provider_id);
        assert_eq!(access_entitled(provider), Some(false), "{provider_id}");
        assert!(provider.models.iter().all(|model| !model.executable));
    }

    // External provider is unaffected by account settings.
    let external = resolved_provider(&snapshot, EXTERNAL_PROVIDER_ID);
    assert!(resolved_model(external, EXTERNAL_MODEL_ID).executable);
    assert!(in_registry(&snapshot, EXTERNAL_PROVIDER_ID));
}

#[tokio::test]
async fn start_plan_entitlement_requires_valid_jwt_and_follows_login_family() {
    let dir = TempDir::new("entitlement-start-plan");
    let paths = test_paths(dir.path());
    let store = test_credential_store(&paths);
    seed_zai_session(&store, &jwt_with_exp(4_102_444_800));
    // No providerFamilyDomain / selections: Start Plan follows the login
    // provider's mapped family (zai -> zai).
    let runtime = runtime_with_local_source(&paths, store).await;
    let snapshot = runtime.current_snapshot().expect("snapshot");

    let zai_start = resolved_provider(&snapshot, "account:zai-start-plan");
    assert_eq!(access_entitled(zai_start), Some(true));
    let start_model = resolved_model(zai_start, "GLM-5.4");
    assert!(
        start_model.executable,
        "current Start Plan must be executable"
    );
    assert!(start_model.selectable);
    assert!(in_registry(&snapshot, "account:zai-start-plan"));

    let bigmodel_start = resolved_provider(&snapshot, "account:bigmodel-start-plan");
    assert_eq!(access_entitled(bigmodel_start), Some(false));
    assert!(bigmodel_start.models.iter().all(|model| !model.executable));

    // Paid individual is entitled (connected) but not current without a
    // matching providerFamilyDomain + selection, so it is not executable.
    let zai_individual = resolved_provider(&snapshot, "account:zai-individual-coding-plan");
    assert_eq!(access_entitled(zai_individual), Some(true));
    assert!(zai_individual.models.iter().all(|model| !model.executable));
    assert!(!in_registry(
        &snapshot,
        "account:zai-individual-coding-plan"
    ));

    // Derived modes need a domain + selected paid plan.
    let derived = resolved_provider(&snapshot, "account:zai-offpeak-idle-plan");
    assert_eq!(access_entitled(derived), Some(false));
}

#[tokio::test]
async fn start_plan_with_domain_mismatch_is_entitled_but_not_current() {
    let dir = TempDir::new("entitlement-start-domain");
    let paths = test_paths(dir.path());
    let store = test_credential_store(&paths);
    seed_zai_session(&store, &jwt_with_exp(4_102_444_800));
    write_settings(&paths, json!({ "providerFamilyDomain": "bigmodel" }));
    let runtime = runtime_with_local_source(&paths, store).await;
    let snapshot = runtime.current_snapshot().expect("snapshot");

    let zai_start = resolved_provider(&snapshot, "account:zai-start-plan");
    assert_eq!(access_entitled(zai_start), Some(true));
    assert!(
        zai_start.models.iter().all(|model| !model.executable),
        "domain mismatch makes the provider non-current"
    );
    assert!(!in_registry(&snapshot, "account:zai-start-plan"));
}

#[tokio::test]
async fn expired_jwt_fails_closed_for_start_plan() {
    let dir = TempDir::new("entitlement-expired-jwt");
    let paths = test_paths(dir.path());
    let store = test_credential_store(&paths);
    seed_zai_session(&store, &jwt_with_exp(1));
    write_settings(&paths, json!({ "providerFamilyDomain": "zai" }));
    let runtime = runtime_with_local_source(&paths, store).await;
    let snapshot = runtime.current_snapshot().expect("snapshot");

    let zai_start = resolved_provider(&snapshot, "account:zai-start-plan");
    assert_eq!(access_entitled(zai_start), Some(false));
    assert!(zai_start.models.iter().all(|model| !model.executable));
    assert!(!in_registry(&snapshot, "account:zai-start-plan"));
}

#[tokio::test]
async fn team_plan_requires_complete_selection_and_paid_identity() {
    let dir = TempDir::new("entitlement-team");
    let paths = test_paths(dir.path());
    let store = test_credential_store(&paths);
    seed_zai_session(&store, "header.payload.signature");
    write_settings(
        &paths,
        json!({
            "providerFamilyDomain": "zai",
            "providerFamilyConnectionSelections": {
                "zai": {
                    "kind": "team-coding-plan",
                    "productId": "product-1",
                    "organizationId": "org-1",
                    "projectId": "project-1"
                }
            }
        }),
    );
    let runtime = runtime_with_local_source(&paths, store).await;
    let snapshot = runtime.current_snapshot().expect("snapshot");

    let zai_team = resolved_provider(&snapshot, "account:zai-team-coding-plan");
    assert_eq!(access_entitled(zai_team), Some(true));
    let model = resolved_model(zai_team, "GLM-5.4");
    assert!(model.executable, "selected team plan must be executable");
    assert!(model.selectable);
    assert!(in_registry(&snapshot, "account:zai-team-coding-plan"));

    // Derived modes inherit the selected team plan.
    let derived = resolved_provider(&snapshot, "account:zai-offpeak-idle-plan");
    assert_eq!(access_entitled(derived), Some(true));
    assert!(resolved_model(derived, "GLM-5.3").executable);

    // Individual is connected but not current.
    let zai_individual = resolved_provider(&snapshot, "account:zai-individual-coding-plan");
    assert_eq!(access_entitled(zai_individual), Some(true));
    assert!(zai_individual.models.iter().all(|model| !model.executable));

    // Team settings without paid credentials stay fail-closed.
    let dir_no_creds = TempDir::new("entitlement-team-no-creds");
    let paths_no_creds = test_paths(dir_no_creds.path());
    let store_no_creds = test_credential_store(&paths_no_creds);
    write_settings(
        &paths_no_creds,
        json!({
            "providerFamilyDomain": "zai",
            "providerFamilyConnectionSelections": {
                "zai": {
                    "kind": "team-coding-plan",
                    "productId": "product-1",
                    "organizationId": "org-1",
                    "projectId": "project-1"
                }
            }
        }),
    );
    let runtime_no_creds = runtime_with_local_source(&paths_no_creds, store_no_creds).await;
    let snapshot_no_creds = runtime_no_creds.current_snapshot().expect("snapshot");
    let team_no_creds = resolved_provider(&snapshot_no_creds, "account:zai-team-coding-plan");
    assert_eq!(access_entitled(team_no_creds), Some(false));
    assert!(team_no_creds.models.iter().all(|model| !model.executable));
    let derived_no_creds = resolved_provider(&snapshot_no_creds, "account:zai-offpeak-idle-plan");
    assert_eq!(access_entitled(derived_no_creds), Some(false));
}

#[tokio::test]
async fn invalid_settings_fail_closed_for_all_account_providers() {
    let dir = TempDir::new("entitlement-invalid-settings");
    let paths = test_paths(dir.path());
    let store = test_credential_store(&paths);
    seed_zai_session(&store, &jwt_with_exp(4_102_444_800));
    // Team selection missing required productId/organizationId/projectId.
    write_settings(
        &paths,
        json!({
            "providerFamilyDomain": "zai",
            "providerFamilyConnectionSelections": {
                "zai": { "kind": "team-coding-plan" }
            }
        }),
    );
    let runtime = runtime_with_local_source(&paths, store).await;
    let snapshot = runtime.current_snapshot().expect("snapshot");
    for provider_id in ACCOUNT_PROVIDER_IDS {
        let provider = resolved_provider(&snapshot, provider_id);
        assert_eq!(
            access_entitled(provider),
            Some(false),
            "{provider_id} must fail closed when settings are unreadable"
        );
        assert!(provider.models.iter().all(|model| !model.executable));
    }
}

#[tokio::test]
async fn refresh_publishes_new_snapshot_when_credentials_and_settings_change() {
    let dir = TempDir::new("entitlement-refresh");
    let paths = test_paths(dir.path());
    let store = test_credential_store(&paths);
    let runtime = runtime_with_local_source(&paths, store.clone()).await;
    let first = runtime.current_snapshot().expect("snapshot");
    assert_eq!(
        access_entitled(resolved_provider(
            &first,
            "account:zai-individual-coding-plan"
        )),
        Some(false)
    );

    seed_zai_session(&store, "header.payload.signature");
    write_settings(
        &paths,
        json!({
            "providerFamilyDomain": "zai",
            "providerFamilyConnectionSelections": {
                "zai": { "kind": "individual-coding-plan" }
            }
        }),
    );
    let second = runtime
        .refresh("test-entitlement-change")
        .await
        .expect("refresh");
    assert!(second.registry_revision > first.registry_revision);
    assert_ne!(second.source_config_revision, first.source_config_revision);
    assert_eq!(
        access_entitled(resolved_provider(
            &second,
            "account:zai-individual-coding-plan"
        )),
        Some(true)
    );
    assert!(
        resolved_provider(&second, "account:zai-individual-coding-plan")
            .models
            .iter()
            .any(|model| model.executable)
    );
    assert!(in_registry(&second, "account:zai-individual-coding-plan"));
}

#[tokio::test]
async fn ensure_started_recomputes_entitlement_after_external_credential_change() {
    let dir = TempDir::new("entitlement-ensure-started");
    let paths = test_paths(dir.path());
    let store = test_credential_store(&paths);
    seed_zai_session(&store, &jwt_with_exp(4_102_444_800));
    let runtime = runtime_with_local_source(&paths, store.clone()).await;
    let first = runtime.current_snapshot().expect("snapshot");
    let zai_start = resolved_provider(&first, "account:zai-start-plan");
    assert_eq!(access_entitled(zai_start), Some(true));
    assert!(resolved_model(zai_start, "GLM-5.4").executable);
    assert!(in_registry(&first, "account:zai-start-plan"));

    // Expire the shared JWT without calling `refresh`; `ensure_started` must
    // re-evaluate the entitlement snapshot and retire the stale executable
    // provider.
    store
        .save("witcodejwt", &jwt_with_exp(1))
        .expect("save expired jwt");
    let second = runtime.ensure_started().await.expect("ensure_started");
    assert!(second.registry_revision > first.registry_revision);
    assert_ne!(second.source_config_revision, first.source_config_revision);
    let zai_start = resolved_provider(&second, "account:zai-start-plan");
    assert_eq!(access_entitled(zai_start), Some(false));
    assert!(zai_start.models.iter().all(|model| !model.executable));
    assert!(!in_registry(&second, "account:zai-start-plan"));
}

#[tokio::test]
async fn start_plan_family_follows_login_provider_mapping_and_linked_material() {
    // zai_cn is not a plan family; its Start Plan belongs to bigmodel.
    let dir = TempDir::new("entitlement-start-zai-cn");
    let paths = test_paths(dir.path());
    let store = test_credential_store(&paths);
    store
        .save("oauth:active_provider", "zai_cn")
        .expect("active provider");
    store
        .save("oauth:zai_cn:access_token", "cn-access-token")
        .expect("access token");
    store
        .save(
            "oauth:zai_cn:user_info",
            &json!({"id": "user-cn", "username": "tester", "displayName": "Tester"}).to_string(),
        )
        .expect("profile");
    store
        .save("witcodejwt", &jwt_with_exp(4_102_444_800))
        .expect("jwt");
    let runtime = runtime_with_local_source(&paths, store).await;
    let snapshot = runtime.current_snapshot().expect("snapshot");
    let bigmodel_start = resolved_provider(&snapshot, "account:bigmodel-start-plan");
    assert_eq!(access_entitled(bigmodel_start), Some(true));
    assert!(resolved_model(bigmodel_start, "GLM-5.4").executable);
    assert!(in_registry(&snapshot, "account:bigmodel-start-plan"));
    let zai_start = resolved_provider(&snapshot, "account:zai-start-plan");
    assert_eq!(access_entitled(zai_start), Some(false));
    assert!(zai_start.models.iter().all(|model| !model.executable));

    // zai login + linked BigModel material: the bigmodel family has account
    // material, so its Start Plan is entitled (upstream 5.5 step 1); the login
    // provider mapping still drives `current` when no domain is configured.
    let dir = TempDir::new("entitlement-start-linked");
    let paths = test_paths(dir.path());
    let store = test_credential_store(&paths);
    seed_zai_session(&store, &jwt_with_exp(4_102_444_800));
    store
        .save(
            "oauth:linked_bigmodel",
            &json!({
                "userId": "user-1",
                "customerId": "customer-9",
                "accessToken": "linked-bigmodel-token"
            })
            .to_string(),
        )
        .expect("linked bigmodel");
    let runtime = runtime_with_local_source(&paths, store).await;
    let snapshot = runtime.current_snapshot().expect("snapshot");
    let bigmodel_start = resolved_provider(&snapshot, "account:bigmodel-start-plan");
    assert_eq!(access_entitled(bigmodel_start), Some(true));
    assert!(
        bigmodel_start.models.iter().all(|model| !model.executable),
        "without a bigmodel domain the zai login mapping keeps bigmodel Start non-current"
    );
    let zai_start = resolved_provider(&snapshot, "account:zai-start-plan");
    assert_eq!(access_entitled(zai_start), Some(true));
    assert!(resolved_model(zai_start, "GLM-5.4").executable);
}

struct CountingEntitlementSource {
    resolve_calls: AtomicUsize,
    snapshot: Mutex<AccountEntitlementSnapshot>,
}

impl CountingEntitlementSource {
    fn new(snapshot: AccountEntitlementSnapshot) -> Arc<Self> {
        Arc::new(Self {
            resolve_calls: AtomicUsize::new(0),
            snapshot: Mutex::new(snapshot),
        })
    }

    fn set(&self, snapshot: AccountEntitlementSnapshot) {
        *self
            .snapshot
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = snapshot;
    }

    fn calls(&self) -> usize {
        self.resolve_calls.load(Ordering::SeqCst)
    }
}

impl AccountEntitlementSource for CountingEntitlementSource {
    fn resolve(&self, _catalog: &BuiltinCatalog) -> AccountEntitlementSnapshot {
        self.resolve_calls.fetch_add(1, Ordering::SeqCst);
        self.snapshot
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }
}

fn account_entitlements(
    provider_id: &str,
    entitled: bool,
    current: Option<bool>,
) -> AccountEntitlementSnapshot {
    let mut providers = BTreeMap::new();
    providers.insert(
        provider_id.to_string(),
        AccountProviderEntitlement {
            entitled,
            current,
            unavailable_reason: None,
            models: None,
        },
    );
    AccountEntitlementSnapshot::new(providers)
}

#[tokio::test]
async fn ensure_started_reuses_snapshot_when_entitlement_source_is_unchanged() {
    let dir = TempDir::new("entitlement-counting-unchanged");
    let paths = test_paths(dir.path());
    write_personal_external_provider(&paths);
    let provider_id = "account:zai-individual-coding-plan";
    let source =
        CountingEntitlementSource::new(account_entitlements(provider_id, true, Some(true)));
    let runtime = ProviderRuntime::with_catalog_and_entitlement_source(
        paths.clone(),
        BuiltinCatalog::bundled().expect("bundled catalog"),
        source.clone(),
    );

    let first = runtime.ensure_started().await.expect("start");
    assert!(in_registry(&first, provider_id));
    assert_eq!(first.registry_revision, 1);
    assert_eq!(source.calls(), 1);

    for _ in 0..4 {
        let again = runtime.ensure_started().await.expect("start again");
        assert!(
            Arc::ptr_eq(&first, &again),
            "unchanged entitlement/personal/catalog revisions must reuse the snapshot"
        );
        assert_eq!(again.registry_revision, first.registry_revision);
    }
    assert_eq!(
        source.calls(),
        5,
        "entitlement source must still be polled on every ensure_started"
    );
}

#[tokio::test]
async fn ensure_started_recomputes_and_bumps_revision_when_entitlement_source_changes() {
    let dir = TempDir::new("entitlement-counting-change");
    let paths = test_paths(dir.path());
    let provider_id = "account:zai-individual-coding-plan";
    let source =
        CountingEntitlementSource::new(account_entitlements(provider_id, true, Some(true)));
    let runtime = ProviderRuntime::with_catalog_and_entitlement_source(
        paths.clone(),
        BuiltinCatalog::bundled().expect("bundled catalog"),
        source.clone(),
    );

    let first = runtime.ensure_started().await.expect("start");
    assert!(in_registry(&first, provider_id));
    assert_eq!(source.calls(), 1);

    source.set(account_entitlements(provider_id, false, Some(false)));
    let second = runtime.ensure_started().await.expect("recompute");
    assert!(!Arc::ptr_eq(&first, &second));
    assert_eq!(second.registry_revision, first.registry_revision + 1);
    assert_ne!(second.source_config_revision, first.source_config_revision);
    assert_eq!(source.calls(), 2);
    assert_eq!(
        access_entitled(resolved_provider(&second, provider_id)),
        Some(false)
    );
    assert!(!in_registry(&second, provider_id));

    source.set(account_entitlements(provider_id, true, Some(true)));
    let third = runtime.ensure_started().await.expect("recompute again");
    assert_eq!(third.registry_revision, second.registry_revision + 1);
    assert!(in_registry(&third, provider_id));
    assert_eq!(source.calls(), 3);

    // Unchanged after the change reuses the new snapshot.
    let fourth = runtime.ensure_started().await.expect("stable");
    assert!(Arc::ptr_eq(&third, &fourth));
    assert_eq!(fourth.registry_revision, third.registry_revision);
}

#[tokio::test]
async fn local_entitlement_source_cache_invalidates_on_settings_and_credential_changes() {
    let dir = TempDir::new("entitlement-cache-invalidate");
    let paths = test_paths(dir.path());
    let store = test_credential_store(&paths);
    seed_zai_session(&store, &jwt_with_exp(4_102_444_800));
    write_settings(
        &paths,
        json!({
            "providerFamilyDomain": "zai",
            "providerFamilyConnectionSelections": {
                "zai": { "kind": "individual-coding-plan" }
            }
        }),
    );
    let catalog = BuiltinCatalog::bundled().expect("bundled catalog");
    let source = LocalAccountEntitlementSource::new(paths.clone(), store.clone());

    let first = source.resolve(&catalog);
    assert!(first
        .get("account:zai-individual-coding-plan")
        .is_some_and(|state| state.entitled && state.current == Some(true)));
    assert!(first
        .get("account:zai-start-plan")
        .is_some_and(|state| state.entitled));
    assert_eq!(
        source.resolve(&catalog),
        first,
        "unchanged sources reuse the cached entitlement snapshot"
    );

    // Settings change (raw file bytes change) must invalidate the cache.
    write_settings(
        &paths,
        json!({
            "providerFamilyDomain": "zai",
            "providerFamilyConnectionSelections": {
                "zai": {
                    "kind": "team-coding-plan",
                    "productId": "product-1",
                    "organizationId": "org-1",
                    "projectId": "project-1"
                }
            }
        }),
    );
    let after_settings = source.resolve(&catalog);
    assert_ne!(after_settings, first);
    assert!(after_settings
        .get("account:zai-team-coding-plan")
        .is_some_and(|state| state.entitled && state.current == Some(true)));
    assert!(after_settings
        .get("account:zai-individual-coding-plan")
        .is_some_and(|state| state.entitled && state.current == Some(false)));

    // Credential store change must invalidate the cache without `refresh`.
    store
        .save("witcodejwt", &jwt_with_exp(1))
        .expect("expired jwt");
    let after_credentials = source.resolve(&catalog);
    assert_ne!(after_credentials, after_settings);
    assert!(after_credentials
        .get("account:zai-start-plan")
        .is_some_and(|state| !state.entitled));
    assert!(after_credentials
        .get("account:zai-team-coding-plan")
        .is_some_and(|state| state.entitled));
}

#[tokio::test]
async fn local_entitlement_source_cache_expires_start_plan_when_jwt_lapses() {
    let dir = TempDir::new("entitlement-cache-jwt-expiry");
    let paths = test_paths(dir.path());
    let store = test_credential_store(&paths);
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .expect("clock")
        .as_secs() as i64;
    // Valid at `now` (exp > now + 30s skew), expired from `now + 2` onward.
    seed_zai_session(&store, &jwt_with_exp(now + 32));
    let catalog = BuiltinCatalog::bundled().expect("bundled catalog");
    let source = LocalAccountEntitlementSource::new(paths.clone(), store);

    let first = source.resolve(&catalog);
    assert!(
        first
            .get("account:zai-start-plan")
            .is_some_and(|state| state.entitled),
        "fresh JWT must entitle Start Plan"
    );
    assert_eq!(
        source.resolve(&catalog),
        first,
        "unchanged sources reuse the cached snapshot"
    );

    // No files change; only the clock crosses the JWT expiry window.
    tokio::time::sleep(std::time::Duration::from_millis(2_200)).await;
    let after_expiry = source.resolve(&catalog);
    assert_ne!(after_expiry, first);
    assert!(after_expiry
        .get("account:zai-start-plan")
        .is_some_and(|state| !state.entitled && state.current == Some(false)));
}

#[tokio::test]
async fn ensure_started_detects_external_personal_config_change_with_local_source() {
    let dir = TempDir::new("entitlement-personal-change");
    let paths = test_paths(dir.path());
    let store = test_credential_store(&paths);
    write_personal_external_provider(&paths);
    let source = Arc::new(LocalAccountEntitlementSource::new(paths.clone(), store));
    let runtime =
        ProviderRuntime::with_entitlement_source(paths.clone(), source).expect("provider runtime");

    let first = runtime.ensure_started().await.expect("start");
    assert!(in_registry(&first, EXTERNAL_PROVIDER_ID));

    let raw = std::fs::read_to_string(paths.provider_config_file()).expect("read config");
    let renamed = raw.replace("External API Provider", "External API Provider v2");
    assert_ne!(raw, renamed, "fixture provider name must be present");
    std::fs::write(paths.provider_config_file(), renamed).expect("write config");
    let second = runtime.ensure_started().await.expect("ensure_started");
    assert_eq!(second.registry_revision, first.registry_revision + 1);
    assert_ne!(second.personal_revision, first.personal_revision);
    assert_eq!(
        resolved_provider(&second, EXTERNAL_PROVIDER_ID)
            .provider_name
            .as_deref(),
        Some("External API Provider v2")
    );

    let third = runtime
        .ensure_started()
        .await
        .expect("ensure_started again");
    assert!(Arc::ptr_eq(&second, &third));
}
