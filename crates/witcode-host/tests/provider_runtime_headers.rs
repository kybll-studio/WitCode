//! Host-level provider runtime headers: a personal account provider resolves
//! OAuth material from the credential store, emits the UI-contract event with
//! the current turn id, and injects the returned headers + access token.

mod common;

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use common::mock_server::{anthropic_text_sse, sse_response, MockServer};
use serde_json::json;
use witcode_agent::cancel::CancelToken;
use witcode_agent::error::CoreErrorType;
use witcode_agent::provider::{ModelRequest, ModelStreamEvent, ProviderCallContext};
use witcode_agent::types::ModelInputMessage;
use witcode_host::{
    AgentProviderRequest, AgentProviderResolver, HostOptions, HostServices,
    RuntimeProviderResolver, WitcodePaths,
};
use witcode_provider_services::{
    AccountEntitlementSnapshot, AccountEntitlementSource, AccountProviderEntitlement,
    BuiltinCatalog, LocalAccountEntitlementSource, ProviderRuntime,
    ProviderRuntimeHeadersEventSink, ProviderRuntimeHeadersInteraction,
    ProviderRuntimeHeadersInteractionFuture, ProviderRuntimeHeadersInteractionResponse,
    ProviderRuntimeHeadersRequestEvent,
};
use witcode_storage::credentials::{
    CredentialCipher, CredentialEnv, CredentialStore, InMemorySecretStore, KeyCache,
    SystemCredentialCipher, SystemCredentialCipherOptions, SystemKeyring,
};

const PROVIDER_ID: &str = "account:zai-individual-coding-plan";
const MODEL_ID: &str = "GLM-5.4";
const OAUTH_TOKEN: &str = "oauth-zai-access-token";

struct RecordingInteraction {
    event: Mutex<Option<ProviderRuntimeHeadersRequestEvent>>,
}

impl RecordingInteraction {
    fn new() -> Self {
        Self {
            event: Mutex::new(None),
        }
    }

    fn event(&self) -> ProviderRuntimeHeadersRequestEvent {
        self.event
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
            .expect("interaction should have been called")
    }
}

impl ProviderRuntimeHeadersInteraction for RecordingInteraction {
    fn request<'a>(
        &'a self,
        event: &'a ProviderRuntimeHeadersRequestEvent,
    ) -> ProviderRuntimeHeadersInteractionFuture<'a> {
        *self
            .event
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(event.clone());
        Box::pin(async move {
            Ok(ProviderRuntimeHeadersInteractionResponse::Applied {
                runtime_provider_headers: BTreeMap::from([(
                    "x-request-verification".to_string(),
                    "proof".to_string(),
                )]),
            })
        })
    }
}

fn test_paths(dir: &Path) -> WitcodePaths {
    WitcodePaths::with_base_dir(dir)
}

fn test_credential_cipher(paths: &WitcodePaths) -> Arc<dyn CredentialCipher> {
    let credentials_file = paths.credentials_file().expect("credentials file");
    let keyring = Arc::new(SystemKeyring::with_store(Arc::new(
        InMemorySecretStore::new(),
    )));
    let env = CredentialEnv::empty().with_secret("witcode-host-runtime-headers-secret");
    let mut options = SystemCredentialCipherOptions::new(credentials_file.clone(), env);
    options.keyring = Some(keyring);
    options.cache = Some(Arc::new(KeyCache::new()));
    options.private_file_fallback = true;
    Arc::new(SystemCredentialCipher::new(options))
}

fn test_credential_store(paths: &WitcodePaths) -> CredentialStore {
    let credentials_file = paths.credentials_file().expect("credentials file");
    CredentialStore::new(credentials_file, test_credential_cipher(paths))
}

fn seed_oauth_session(store: &CredentialStore) {
    store
        .save("oauth:active_provider", "zai")
        .expect("active provider");
    store
        .save("oauth:zai:access_token", OAUTH_TOKEN)
        .expect("access token");
    store
        .save(
            "oauth:zai:user_info",
            &json!({"id": "user-1", "username": "tester", "displayName": "Tester"}).to_string(),
        )
        .expect("profile");
    store
        .save("witcodejwt", "header.payload.signature")
        .expect("jwt");
}

fn write_settings(paths: &WitcodePaths) {
    let file = paths.bootstrap_setting_file();
    if let Some(parent) = file.parent() {
        std::fs::create_dir_all(parent).expect("settings dir");
    }
    std::fs::write(
        file,
        serde_json::to_vec_pretty(&json!({
            "providerFamilyDomain": "zai",
            "providerFamilyConnectionSelections": {
                "zai": { "kind": "individual-coding-plan" }
            }
        }))
        .expect("settings json"),
    )
    .expect("write settings");
}

/// Builds a catalog identical to the bundled release except that the built-in
/// `account:zai-individual-coding-plan` provider points at the local mock
/// server. Only the built-in catalog declaration defines the account endpoint;
/// personal overlays cannot change it.
fn mock_account_catalog(base_url: &str) -> Arc<BuiltinCatalog> {
    let mut raw: serde_json::Value =
        serde_json::from_str(witcode_provider::BUNDLED_PROVIDER_CONFIG_JSON)
            .expect("bundled provider config json");
    let rules = raw["config"]["providerConfigRules"]["providerRules"]
        .as_array_mut()
        .expect("providerRules");
    let rule = rules
        .iter_mut()
        .find(|rule| rule["providerId"] == PROVIDER_ID)
        .expect("built-in account provider rule");
    rule["config"]["api"]["baseUrl"] = json!(format!("{base_url}/v1"));
    let text = serde_json::to_string(&raw).expect("catalog json");
    BuiltinCatalog::from_builtin_config_json(&text).expect("catalog")
}

fn mock_account_runtime(
    paths: &WitcodePaths,
    store: CredentialStore,
    base_url: &str,
) -> Arc<ProviderRuntime> {
    let catalog = mock_account_catalog(base_url);
    let source = Arc::new(LocalAccountEntitlementSource::new(paths.clone(), store));
    ProviderRuntime::with_catalog_and_entitlement_source(paths.clone(), catalog, source)
}

fn mock_account_resolver(services: &HostServices, base_url: &str) -> RuntimeProviderResolver {
    let store = services.credential_store.clone();
    let catalog = mock_account_catalog(base_url);
    let source = Arc::new(LocalAccountEntitlementSource::new(
        services.paths.clone(),
        store.clone(),
    ));
    let runtime = ProviderRuntime::with_catalog_and_entitlement_source(
        services.paths.clone(),
        catalog,
        source,
    );
    RuntimeProviderResolver::new(runtime)
        .with_credentials(store)
        .with_runtime_headers_interaction(Arc::clone(&services.runtime_headers_broker)
            as Arc<dyn ProviderRuntimeHeadersInteraction>)
        .with_request_verification_required(true)
}

struct StaticEntitlementSource;

impl AccountEntitlementSource for StaticEntitlementSource {
    fn resolve(&self, _catalog: &BuiltinCatalog) -> AccountEntitlementSnapshot {
        let mut providers = BTreeMap::new();
        providers.insert(
            PROVIDER_ID.to_string(),
            AccountProviderEntitlement {
                entitled: true,
                current: Some(true),
                unavailable_reason: None,
                models: None,
            },
        );
        AccountEntitlementSnapshot::new(providers)
    }
}

fn provider_request(workspace: &Path) -> AgentProviderRequest {
    AgentProviderRequest {
        session_id: "session-runtime-headers".to_string(),
        workspace_path: workspace.to_path_buf(),
        provider_id: Some(PROVIDER_ID.to_string()),
        model_id: Some(MODEL_ID.to_string()),
    }
}

#[tokio::test]
async fn account_provider_emits_ui_event_and_sends_oauth_token() {
    let dir = tempfile::tempdir().expect("tempdir");
    let workspace = dir.path().join("workspace");
    std::fs::create_dir_all(&workspace).expect("workspace");

    let server = MockServer::spawn(vec![sse_response(anthropic_text_sse(&["ok"], 5, 2))]).await;
    let paths = test_paths(dir.path());
    write_settings(&paths);
    let store = test_credential_store(&paths);
    seed_oauth_session(&store);
    let runtime = mock_account_runtime(&paths, store.clone(), &server.base_url);

    let interaction = Arc::new(RecordingInteraction::new());
    let resolver = RuntimeProviderResolver::new(Arc::clone(&runtime))
        .with_credentials(store)
        .with_runtime_headers_interaction(interaction.clone())
        .with_request_verification_required(true);
    let resolved = resolver
        .resolve(&provider_request(&workspace))
        .await
        .expect("provider should resolve");
    assert_eq!(resolved.provider_id, PROVIDER_ID);
    assert_eq!(resolved.model_id, MODEL_ID);

    let cancel = CancelToken::new();
    let on_event = |_: ModelStreamEvent| {};
    let ctx = ProviderCallContext {
        session_id: "session-runtime-headers",
        turn_id: "turn-runtime-headers",
        trace_id: "trace-runtime-headers",
        cancel: &cancel,
        on_event: &on_event,
    };
    let result = resolved
        .provider
        .stream_text(
            ModelRequest::new(PROVIDER_ID, MODEL_ID, vec![ModelInputMessage::user("Hi")]),
            ctx,
        )
        .await
        .expect("stream should succeed");
    assert_eq!(result.text, "ok");

    let event = interaction.event();
    assert_eq!(event.turn_id.as_deref(), Some("turn-runtime-headers"));
    assert_eq!(event.session_id, "session-runtime-headers");
    assert_eq!(
        event.workspace.workspace_path,
        workspace.to_string_lossy().to_string()
    );
    assert_eq!(
        event.workspace.workspace_key,
        event.workspace.workspace_path
    );
    assert_eq!(event.provider_id, PROVIDER_ID);
    let access = event.account_access.clone().expect("account access");
    assert_eq!(access.access_type, "zhipu-account");
    assert_eq!(access.account_type, "zai");
    assert_eq!(access.mode, "individual-coding-plan");
    assert!(access.entitled);
    assert_eq!(
        serde_json::to_value(&event).expect("event json")["reason"],
        json!("model-request")
    );

    let requests = tokio::time::timeout(Duration::from_secs(5), server.finish())
        .await
        .expect("mock server timeout");
    assert_eq!(requests.len(), 1);
    let wire = &requests[0];
    assert_eq!(wire.header("x-api-key"), Some(OAUTH_TOKEN));
    assert_eq!(
        wire.header("authorization"),
        Some(format!("Bearer {OAUTH_TOKEN}").as_str())
    );
    assert_eq!(wire.header("x-request-verification"), Some("proof"));
    assert_eq!(wire.body["model"], MODEL_ID);
}

#[tokio::test]
async fn account_provider_without_entitlement_fails_before_any_request() {
    let dir = tempfile::tempdir().expect("tempdir");
    let workspace = dir.path().join("workspace");
    std::fs::create_dir_all(&workspace).expect("workspace");

    let server = MockServer::spawn(Vec::new()).await;
    let paths = test_paths(dir.path());
    write_settings(&paths);
    let store = test_credential_store(&paths);
    let runtime = mock_account_runtime(&paths, store.clone(), &server.base_url);

    let resolver = RuntimeProviderResolver::new(Arc::clone(&runtime))
        .with_credentials(store)
        .with_request_verification_required(false);
    let error = resolver
        .resolve(&provider_request(&workspace))
        .await
        .expect_err("unentitled account provider must fail closed");
    assert!(
        error.message.contains("not executable"),
        "unexpected error: {}",
        error.message
    );

    let requests = tokio::time::timeout(Duration::from_secs(5), server.finish())
        .await
        .expect("mock server timeout");
    assert!(requests.is_empty(), "no request may reach the wire");
}

// ---------------------------------------------------------------------------
// Production assembly: HostServices builds the default RuntimeProviderResolver
// with the shared credential store and the runtime headers broker.
// ---------------------------------------------------------------------------

fn production_host_with_sink(
    paths: &WitcodePaths,
    request_verification_required: bool,
    timeout: Option<Duration>,
) -> (
    HostServices,
    tokio::sync::mpsc::UnboundedReceiver<ProviderRuntimeHeadersRequestEvent>,
) {
    let (event_tx, event_rx) = tokio::sync::mpsc::unbounded_channel();
    let sink: ProviderRuntimeHeadersEventSink = Arc::new(move |event| {
        let _ = event_tx.send(event.clone());
    });
    let mut options = HostOptions::new(paths.clone())
        .with_credential_cipher(test_credential_cipher(paths))
        .with_runtime_headers_event_sink(sink)
        .with_request_verification_required(request_verification_required)
        .with_client_endpoint_origin("http://127.0.0.1:9");
    if let Some(timeout) = timeout {
        options = options.with_runtime_headers_timeout(timeout);
    }
    let services = HostServices::with_options(options).expect("host services");
    (services, event_rx)
}

async fn stream_account_provider_through_host(
    resolver: &dyn AgentProviderResolver,
    workspace: &Path,
) -> Result<String, Box<witcode_agent::error::CoreError>> {
    let resolved = resolver
        .resolve(&provider_request(workspace))
        .await
        .expect("provider should resolve through HostServices");
    let cancel = CancelToken::new();
    let on_event = |_: ModelStreamEvent| {};
    let ctx = ProviderCallContext {
        session_id: "session-runtime-headers",
        turn_id: "turn-runtime-headers",
        trace_id: "trace-runtime-headers",
        cancel: &cancel,
        on_event: &on_event,
    };
    let result = resolved
        .provider
        .stream_text(
            ModelRequest::new(PROVIDER_ID, MODEL_ID, vec![ModelInputMessage::user("Hi")]),
            ctx,
        )
        .await
        .map_err(Box::new)?;
    Ok(result.text)
}

#[tokio::test]
async fn production_host_emits_ui_event_filters_sensitive_headers_and_sends_oauth_token() {
    let dir = tempfile::tempdir().expect("tempdir");
    let workspace = dir.path().join("workspace");
    std::fs::create_dir_all(&workspace).expect("workspace");

    let server = MockServer::spawn(vec![sse_response(anthropic_text_sse(&["ok"], 5, 2))]).await;
    let paths = test_paths(dir.path());
    write_settings(&paths);
    let (services, mut events) = production_host_with_sink(&paths, true, None);
    seed_oauth_session(&services.credential_store);
    let resolver = mock_account_resolver(&services, &server.base_url);

    let broker = Arc::clone(&services.runtime_headers_broker);
    let responder = tokio::spawn(async move {
        let event = tokio::time::timeout(Duration::from_secs(5), events.recv())
            .await
            .expect("event timeout")
            .expect("event");
        broker
            .respond(
                &event.request_id,
                ProviderRuntimeHeadersInteractionResponse::Applied {
                    runtime_provider_headers: BTreeMap::from([
                        ("x-request-verification".to_string(), "proof".to_string()),
                        ("x-custom-verification".to_string(), "kept".to_string()),
                        (
                            "authorization".to_string(),
                            "Bearer ui-supplied-token".to_string(),
                        ),
                        ("x-api-key".to_string(), "ui-supplied-api-key".to_string()),
                        ("cookie".to_string(), "session=ui".to_string()),
                    ]),
                },
            )
            .expect("respond");
        event
    });

    let text = stream_account_provider_through_host(&resolver, &workspace)
        .await
        .expect("stream through production host resolver should succeed");
    assert_eq!(text, "ok");

    let event = responder.await.expect("responder join");
    assert_eq!(event.turn_id.as_deref(), Some("turn-runtime-headers"));
    assert_eq!(event.session_id, "session-runtime-headers");
    assert_eq!(
        event.workspace.workspace_path,
        workspace.to_string_lossy().to_string()
    );
    assert_eq!(
        event.workspace.workspace_key,
        event.workspace.workspace_path
    );
    assert_eq!(event.provider_id, PROVIDER_ID);
    let access = event.account_access.clone().expect("account access");
    assert_eq!(access.access_type, "zhipu-account");
    assert_eq!(access.account_type, "zai");
    assert_eq!(access.mode, "individual-coding-plan");
    assert!(access.entitled);
    assert_eq!(
        serde_json::to_value(&event).expect("event json")["reason"],
        json!("model-request")
    );
    assert!(services.runtime_headers_broker.pending_ids().is_empty());

    let requests = tokio::time::timeout(Duration::from_secs(5), server.finish())
        .await
        .expect("mock server timeout");
    assert_eq!(requests.len(), 1);
    let wire = &requests[0];
    assert_eq!(wire.header("x-request-verification"), Some("proof"));
    assert_eq!(wire.header("x-custom-verification"), Some("kept"));
    assert_eq!(wire.header("x-api-key"), Some(OAUTH_TOKEN));
    assert_eq!(
        wire.header("authorization"),
        Some(format!("Bearer {OAUTH_TOKEN}").as_str())
    );
    assert_eq!(wire.header("cookie"), None);
}

#[tokio::test]
async fn production_host_not_applied_response_fails_closed_before_request() {
    let dir = tempfile::tempdir().expect("tempdir");
    let workspace = dir.path().join("workspace");
    std::fs::create_dir_all(&workspace).expect("workspace");

    let server = MockServer::spawn(Vec::new()).await;
    let paths = test_paths(dir.path());
    write_settings(&paths);
    let (services, mut events) = production_host_with_sink(&paths, true, None);
    seed_oauth_session(&services.credential_store);

    let broker = Arc::clone(&services.runtime_headers_broker);
    let responder = tokio::spawn(async move {
        let event = tokio::time::timeout(Duration::from_secs(5), events.recv())
            .await
            .expect("event timeout")
            .expect("event");
        broker
            .respond(
                &event.request_id,
                ProviderRuntimeHeadersInteractionResponse::NotApplied {
                    error_message: Some("verification rejected by renderer".to_string()),
                },
            )
            .expect("respond");
    });

    let error =
        stream_account_provider_through_host(services.provider_resolver.as_ref(), &workspace)
            .await
            .expect_err("NotApplied must fail closed");
    responder.await.expect("responder join");
    assert_eq!(error.error_type, CoreErrorType::ModelError);
    assert!(
        error.message.contains("verification rejected by renderer"),
        "unexpected error: {}",
        error.message
    );
    assert!(!error.retryable);
    assert!(services.runtime_headers_broker.pending_ids().is_empty());

    let requests = tokio::time::timeout(Duration::from_secs(5), server.finish())
        .await
        .expect("mock server timeout");
    assert!(requests.is_empty(), "no request may reach the wire");
}

#[tokio::test]
async fn production_host_cancelled_headers_request_fails_closed_before_request() {
    let dir = tempfile::tempdir().expect("tempdir");
    let workspace = dir.path().join("workspace");
    std::fs::create_dir_all(&workspace).expect("workspace");

    let server = MockServer::spawn(Vec::new()).await;
    let paths = test_paths(dir.path());
    write_settings(&paths);
    let (services, mut events) = production_host_with_sink(&paths, true, None);
    seed_oauth_session(&services.credential_store);

    let broker = Arc::clone(&services.runtime_headers_broker);
    let responder = tokio::spawn(async move {
        let event = tokio::time::timeout(Duration::from_secs(5), events.recv())
            .await
            .expect("event timeout")
            .expect("event");
        assert!(broker.cancel(&event.request_id));
    });

    let error =
        stream_account_provider_through_host(services.provider_resolver.as_ref(), &workspace)
            .await
            .expect_err("cancelled headers request must fail closed");
    responder.await.expect("responder join");
    assert_eq!(error.error_type, CoreErrorType::ModelError);
    assert!(
        error
            .message
            .contains("Provider runtime headers request was cancelled"),
        "unexpected error: {}",
        error.message
    );
    assert!(!error.retryable);
    assert!(services.runtime_headers_broker.pending_ids().is_empty());

    let requests = tokio::time::timeout(Duration::from_secs(5), server.finish())
        .await
        .expect("mock server timeout");
    assert!(requests.is_empty(), "no request may reach the wire");
}

#[tokio::test]
async fn production_host_unanswered_headers_event_times_out_fail_closed() {
    let dir = tempfile::tempdir().expect("tempdir");
    let workspace = dir.path().join("workspace");
    std::fs::create_dir_all(&workspace).expect("workspace");

    let server = MockServer::spawn(Vec::new()).await;
    let paths = test_paths(dir.path());
    write_settings(&paths);
    let (services, mut events) =
        production_host_with_sink(&paths, true, Some(Duration::from_millis(80)));
    seed_oauth_session(&services.credential_store);

    let error =
        stream_account_provider_through_host(services.provider_resolver.as_ref(), &workspace)
            .await
            .expect_err("unanswered headers request must time out fail-closed");
    assert_eq!(error.error_type, CoreErrorType::ModelError);
    assert!(
        error
            .message
            .contains("Provider runtime headers request timed out"),
        "unexpected error: {}",
        error.message
    );
    assert!(!error.retryable);
    let event = events.try_recv().expect("event should have been emitted");
    assert_eq!(event.provider_id, PROVIDER_ID);
    assert!(services.runtime_headers_broker.pending_ids().is_empty());

    let requests = tokio::time::timeout(Duration::from_secs(5), server.finish())
        .await
        .expect("mock server timeout");
    assert!(requests.is_empty(), "no request may reach the wire");
}

#[tokio::test]
async fn production_host_missing_oauth_session_fails_closed_even_after_headers_applied() {
    let dir = tempfile::tempdir().expect("tempdir");
    let workspace = dir.path().join("workspace");
    std::fs::create_dir_all(&workspace).expect("workspace");

    let server = MockServer::spawn(Vec::new()).await;
    let paths = test_paths(dir.path());
    let (services, mut events) = production_host_with_sink(&paths, true, None);
    // Entitlement says "entitled" for the built-in provider while the OAuth
    // credential store stays empty: the mounted AccountProviderRuntimeHeaders
    // resolver must fail closed after headers are applied.
    let runtime =
        ProviderRuntime::with_entitlement_source(paths.clone(), Arc::new(StaticEntitlementSource))
            .expect("runtime");
    let resolver = RuntimeProviderResolver::new(runtime)
        .with_credentials(services.credential_store.clone())
        .with_runtime_headers_interaction(Arc::clone(&services.runtime_headers_broker)
            as Arc<dyn ProviderRuntimeHeadersInteraction>)
        .with_request_verification_required(true);

    let broker = Arc::clone(&services.runtime_headers_broker);
    let responder = tokio::spawn(async move {
        let event = tokio::time::timeout(Duration::from_secs(5), events.recv())
            .await
            .expect("event timeout")
            .expect("event");
        assert_eq!(event.provider_id, PROVIDER_ID);
        broker
            .respond(
                &event.request_id,
                ProviderRuntimeHeadersInteractionResponse::Applied {
                    runtime_provider_headers: BTreeMap::from([(
                        "x-request-verification".to_string(),
                        "proof".to_string(),
                    )]),
                },
            )
            .expect("respond");
    });

    let error = stream_account_provider_through_host(&resolver, &workspace)
        .await
        .expect_err("missing OAuth credentials must fail closed");
    responder.await.expect("responder join");
    assert_eq!(error.error_type, CoreErrorType::ModelError);
    assert!(
        error
            .message
            .contains("Account request credential is unavailable"),
        "unexpected error: {}",
        error.message
    );
    assert!(!error.retryable);
    assert!(services.runtime_headers_broker.pending_ids().is_empty());

    let requests = tokio::time::timeout(Duration::from_secs(5), server.finish())
        .await
        .expect("mock server timeout");
    assert!(requests.is_empty(), "no request may reach the wire");
}
