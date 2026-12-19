//! Provider runtime headers resolution: renderer interaction broker + OAuth
//! account credentials, exercised through the public resolver surface.

mod support;

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use serde_json::json;
use support::{test_credential_store, test_paths, TempDir};
use tokio::sync::mpsc;
use witcode_provider::{
    ModelSelection, ProviderRuntimeHeadersOutcome, ProviderRuntimeHeadersRequest,
    ProviderRuntimeHeadersResolver, RuntimeAccountAccess, RuntimeHeadersRequestReason,
    ZhipuAccountMode, ZhipuAccountType,
};
use witcode_provider_services::{
    AccountProviderRuntimeHeadersResolver, ProviderRuntimeHeadersBroker,
    ProviderRuntimeHeadersEventSink, ProviderRuntimeHeadersInteraction,
    ProviderRuntimeHeadersInteractionResponse, ProviderRuntimeHeadersRequestEvent,
    PROVIDER_REQUEST_AUTH_MISSING_MESSAGE, PROVIDER_REQUEST_AUTH_UNAVAILABLE_MESSAGE,
    PROVIDER_RUNTIME_HEADERS_TIMEOUT_MESSAGE,
};
use witcode_storage::credentials::CredentialStore;

const ACTIVE_PROVIDER: &str = "oauth:active_provider";
const JWT_KEY: &str = "witcodejwt";

fn seeded_store(dir: &TempDir) -> CredentialStore {
    let paths = test_paths(dir.path());
    let store = test_credential_store(&paths);
    store.save(ACTIVE_PROVIDER, "zai").expect("active provider");
    store
        .save("oauth:zai:access_token", "oauth-zai-access-token")
        .expect("access token");
    store
        .save(
            "oauth:zai:user_info",
            &json!({"id": "user-1", "username": "tester", "displayName": "Tester"}).to_string(),
        )
        .expect("profile");
    store
        .save(JWT_KEY, "header.payload.signature")
        .expect("jwt");
    store
}

fn request() -> ProviderRuntimeHeadersRequest {
    ProviderRuntimeHeadersRequest {
        request_id: "provider_headers-1".to_string(),
        session_id: "session-1".to_string(),
        turn_id: Some("turn-1".to_string()),
        workspace_path: "/work/project".to_string(),
        workspace_key: "/work/project".to_string(),
        workspace_identity: None,
        remote_session_id: None,
        model_selection: ModelSelection::new("account:zai-individual-coding-plan", "glm-5")
            .with_reasoning_level("high"),
        provider_id: "account:zai-individual-coding-plan".to_string(),
        account_access: Some(RuntimeAccountAccess::new(
            ZhipuAccountType::Zai,
            ZhipuAccountMode::IndividualCodingPlan,
            true,
        )),
        expected_account_scope: None,
        rejected_project_token_fingerprint: None,
        reason: RuntimeHeadersRequestReason::ModelRequest,
    }
}

fn event_channel() -> (
    mpsc::UnboundedReceiver<ProviderRuntimeHeadersRequestEvent>,
    ProviderRuntimeHeadersEventSink,
) {
    let (sender, receiver) = mpsc::unbounded_channel();
    let sink: ProviderRuntimeHeadersEventSink = Arc::new(move |event| {
        let _ = sender.send(event.clone());
    });
    (receiver, sink)
}

#[tokio::test]
async fn ui_response_headers_are_filtered_and_oauth_token_is_injected() {
    let dir = TempDir::new("runtime-headers-applied");
    let store = seeded_store(&dir);
    let (mut events, sink) = event_channel();
    let broker = Arc::new(ProviderRuntimeHeadersBroker::new(sink));
    let resolver = Arc::new(
        AccountProviderRuntimeHeadersResolver::new(store)
            .with_interaction(Arc::clone(&broker) as Arc<dyn ProviderRuntimeHeadersInteraction>)
            .with_request_verification_required(true),
    );
    let request = request();
    let waiter = {
        let resolver = Arc::clone(&resolver);
        let request = request.clone();
        tokio::spawn(async move { resolver.resolve(&request).await })
    };

    let event = tokio::time::timeout(Duration::from_secs(2), events.recv())
        .await
        .expect("event timeout")
        .expect("event");
    assert_eq!(
        serde_json::to_value(&event).expect("event json"),
        json!({
            "requestId": "provider_headers-1",
            "sessionId": "session-1",
            "turnId": "turn-1",
            "workspace": {
                "workspacePath": "/work/project",
                "workspaceKey": "/work/project"
            },
            "modelSelection": {
                "providerId": "account:zai-individual-coding-plan",
                "modelId": "glm-5",
                "options": { "reasoningLevel": "high" }
            },
            "providerId": "account:zai-individual-coding-plan",
            "accountAccess": {
                "type": "zhipu-account",
                "accountType": "zai",
                "mode": "individual-coding-plan",
                "entitled": true
            },
            "reason": "model-request"
        })
    );

    broker
        .respond(
            &event.request_id,
            ProviderRuntimeHeadersInteractionResponse::Applied {
                runtime_provider_headers: BTreeMap::from([
                    (
                        "authorization".to_string(),
                        "Bearer ui-supplied-leak".to_string(),
                    ),
                    ("x-request-verification".to_string(), "proof".to_string()),
                ]),
            },
        )
        .expect("respond");

    let outcome = waiter.await.expect("join").expect("resolver result");
    match outcome {
        ProviderRuntimeHeadersOutcome::Applied(material) => {
            assert_eq!(material.api_key.as_deref(), Some("oauth-zai-access-token"));
            assert_eq!(
                material
                    .headers
                    .get("x-request-verification")
                    .map(String::as_str),
                Some("proof")
            );
            assert!(
                !material.headers.contains_key("authorization"),
                "UI credential headers must be filtered"
            );
            assert!(material.account_scope.is_some());
        }
        other => panic!("expected applied material, got {other:?}"),
    }
    assert!(broker.pending_ids().is_empty());
}

#[tokio::test]
async fn ui_not_applied_response_is_forwarded() {
    let dir = TempDir::new("runtime-headers-not-applied");
    let store = seeded_store(&dir);
    let (mut events, sink) = event_channel();
    let broker = Arc::new(ProviderRuntimeHeadersBroker::new(sink));
    let resolver = Arc::new(
        AccountProviderRuntimeHeadersResolver::new(store)
            .with_interaction(Arc::clone(&broker) as Arc<dyn ProviderRuntimeHeadersInteraction>)
            .with_request_verification_required(true),
    );
    let request = request();
    let waiter = {
        let resolver = Arc::clone(&resolver);
        let request = request.clone();
        tokio::spawn(async move { resolver.resolve(&request).await })
    };
    let event = events.recv().await.expect("event");
    broker
        .respond(
            &event.request_id,
            ProviderRuntimeHeadersInteractionResponse::NotApplied {
                error_message: Some("request verification denied".to_string()),
            },
        )
        .expect("respond");

    let outcome = waiter.await.expect("join").expect("resolver result");
    assert_eq!(
        outcome,
        ProviderRuntimeHeadersOutcome::NotApplied {
            error_message: Some("request verification denied".to_string())
        }
    );
}

#[tokio::test]
async fn missing_interaction_fails_closed_when_verification_required() {
    let dir = TempDir::new("runtime-headers-no-interaction");
    let store = seeded_store(&dir);
    let resolver =
        AccountProviderRuntimeHeadersResolver::new(store).with_request_verification_required(true);
    let error = resolver
        .resolve(&request())
        .await
        .expect_err("missing interaction must fail closed");
    assert_eq!(error.code.as_str(), "model_request_auth_missing");
    assert_eq!(error.message, PROVIDER_REQUEST_AUTH_UNAVAILABLE_MESSAGE);
    assert!(!error.is_retryable());
}

#[tokio::test]
async fn renderer_timeout_fails_closed() {
    let dir = TempDir::new("runtime-headers-timeout");
    let store = seeded_store(&dir);
    let sink: ProviderRuntimeHeadersEventSink = Arc::new(|_| {});
    let broker =
        Arc::new(ProviderRuntimeHeadersBroker::new(sink).with_timeout(Duration::from_millis(20)));
    let resolver = AccountProviderRuntimeHeadersResolver::new(store)
        .with_interaction(broker as Arc<dyn ProviderRuntimeHeadersInteraction>)
        .with_request_verification_required(true);
    let error = resolver
        .resolve(&request())
        .await
        .expect_err("timeout must fail closed");
    assert_eq!(error.message, PROVIDER_RUNTIME_HEADERS_TIMEOUT_MESSAGE);
}

#[tokio::test]
async fn verified_headers_only_response_is_applied_without_account_access() {
    let dir = TempDir::new("runtime-headers-verified-only");
    let store = seeded_store(&dir);
    let (mut events, sink) = event_channel();
    let broker = Arc::new(ProviderRuntimeHeadersBroker::new(sink));
    let resolver = Arc::new(
        AccountProviderRuntimeHeadersResolver::new(store)
            .with_interaction(Arc::clone(&broker) as Arc<dyn ProviderRuntimeHeadersInteraction>)
            .with_request_verification_required(true),
    );
    let mut request = request();
    request.provider_id = "personal-verified".to_string();
    request.account_access = None;
    let waiter = {
        let resolver = Arc::clone(&resolver);
        let request = request.clone();
        tokio::spawn(async move { resolver.resolve(&request).await })
    };
    let event = events.recv().await.expect("event");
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
    match waiter.await.expect("join").expect("resolver result") {
        ProviderRuntimeHeadersOutcome::Applied(material) => {
            assert!(material.api_key.is_none());
            assert_eq!(
                material
                    .headers
                    .get("x-request-verification")
                    .map(String::as_str),
                Some("proof")
            );
        }
        other => panic!("expected verified headers, got {other:?}"),
    }
}

#[tokio::test]
async fn missing_oauth_credentials_fail_closed_before_request() {
    let dir = TempDir::new("runtime-headers-missing-credentials");
    let paths = test_paths(dir.path());
    let store = test_credential_store(&paths);
    let resolver = AccountProviderRuntimeHeadersResolver::new(store);
    let error = resolver
        .resolve(&request())
        .await
        .expect_err("missing credentials must fail closed");
    assert_eq!(error.code.as_str(), "model_request_auth_missing");
    assert_eq!(
        error.message,
        "Account request credential is unavailable: account:zai-individual-coding-plan"
    );
}

#[tokio::test]
async fn no_material_resolves_to_request_auth_missing() {
    let dir = TempDir::new("runtime-headers-no-material");
    let paths = test_paths(dir.path());
    let store = test_credential_store(&paths);
    let resolver = AccountProviderRuntimeHeadersResolver::new(store);
    let mut request = request();
    request.account_access = None;
    let outcome = resolver.resolve(&request).await.expect("outcome");
    assert_eq!(
        outcome,
        ProviderRuntimeHeadersOutcome::NotApplied {
            error_message: Some(PROVIDER_REQUEST_AUTH_MISSING_MESSAGE.to_string())
        }
    );
}
