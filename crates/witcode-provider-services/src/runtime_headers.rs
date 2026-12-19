//! Host-side provider runtime headers broker and resolver.
//!
//! The wire contract mirrors the UI `providerRuntimeHeaders.request` event
//! (`witcodeProviderRuntimeHeadersRequestParamsSchema`) and the renderer response
//! (`ProviderRuntimeHeadersUiResponse`, `runtimeProviderHeaders`):
//!
//! * the Agent asks the host for request verification headers / account
//!   credentials before a model attempt;
//! * the host emits exactly one request event and waits for the renderer;
//! * the renderer answers with `headersApplied` + non-sensitive headers, or
//!   `headersApplied: false`;
//! * account authentication (API key / account headers) is synthesized by the
//!   host from the encrypted OAuth credential store, never by the UI;
//! * absence of a renderer, a timeout, cancellation, a rejected response or
//!   missing credentials all fail closed before any HTTP request is sent.
//!
//! In this OSS build request verification is disabled by default (the
//! upstream placeholder policy returns `requiresRequestVerification() ==
//! false`), so the event path is opt-in via
//! [`AccountProviderRuntimeHeadersResolver::with_request_verification_required`].
//! Account credential resolution is always active when a provider declares
//! `access.type == "zhipu-account"`.

use std::collections::{BTreeMap, HashMap};
use std::fmt;
use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde::{Deserialize, Serialize};
use tokio::sync::oneshot;
use witcode_provider::{
    filter_runtime_provider_headers, LlmError, ModelSelection, ProviderRuntimeHeadersOutcome,
    ProviderRuntimeHeadersRequest, ProviderRuntimeHeadersResolver, ResolvedProviderRuntimeHeaders,
    RuntimeAccountAccess, RuntimeHeadersFuture,
};
use witcode_storage::credentials::CredentialStore;

use crate::account_auth::{
    account_scope_for_credentials, load_account_credentials, validate_expected_account_scope,
    AccountAuthError,
};

/// Upstream `requestVerificationTimeoutMessage`.
pub const PROVIDER_RUNTIME_HEADERS_TIMEOUT_MESSAGE: &str =
    "Provider runtime headers request timed out. Please send your message again.";
/// Upstream error when no renderer can answer request verification.
pub const PROVIDER_REQUEST_AUTH_UNAVAILABLE_MESSAGE: &str = "Provider request auth is unavailable";
/// Upstream error when the resolved response has no usable auth material.
pub const PROVIDER_REQUEST_AUTH_MISSING_MESSAGE: &str = "Provider request auth is missing";
/// Local cancellation message for an in-flight headers request.
pub const PROVIDER_RUNTIME_HEADERS_CANCELLED_MESSAGE: &str =
    "Provider runtime headers request was cancelled";
/// Upstream `project_token_scope_invalidated` error.
pub const PROJECT_TOKEN_SCOPE_INVALIDATED_MESSAGE: &str = "project_token_scope_invalidated";

/// Default renderer response timeout. The upstream host relies on the Agent
/// RPC timeout; a dedicated bound keeps model attempts fail-closed even when
/// the renderer never answers.
pub const DEFAULT_PROVIDER_RUNTIME_HEADERS_TIMEOUT: Duration = Duration::from_secs(120);

/// `workspace` reference embedded in the request event.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ProviderRuntimeHeadersWorkspaceRef {
    pub workspace_path: String,
    pub workspace_key: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub workspace_identity: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub remote_session_id: Option<String>,
}

/// `accountAccess` object embedded in the request event.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ProviderRuntimeHeadersAccountAccess {
    #[serde(rename = "type")]
    pub access_type: String,
    pub account_type: String,
    pub mode: String,
    pub entitled: bool,
}

impl ProviderRuntimeHeadersAccountAccess {
    pub fn from_runtime_access(access: &RuntimeAccountAccess) -> Self {
        Self {
            access_type: access.access_type.as_str().to_string(),
            account_type: runtime_account_type_id(access.account_type),
            mode: access.mode.as_str().to_string(),
            entitled: access.entitled,
        }
    }
}

fn runtime_account_type_id(account_type: witcode_provider::ZhipuAccountType) -> String {
    match account_type {
        witcode_provider::ZhipuAccountType::Zai => "zai",
        witcode_provider::ZhipuAccountType::Bigmodel => "bigmodel",
    }
    .to_string()
}

/// Renderer-facing `providerRuntimeHeaders.request` event payload.
///
/// Serialization matches `witcodeProviderRuntimeHeadersRequestParamsSchema`
/// exactly: absent optional fields are omitted, no extra fields are emitted.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ProviderRuntimeHeadersRequestEvent {
    pub request_id: String,
    pub session_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub turn_id: Option<String>,
    pub workspace: ProviderRuntimeHeadersWorkspaceRef,
    pub model_selection: ModelSelection,
    pub provider_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub account_access: Option<ProviderRuntimeHeadersAccountAccess>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub expected_account_scope: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rejected_project_token_fingerprint: Option<String>,
    pub reason: String,
}

impl ProviderRuntimeHeadersRequestEvent {
    pub fn from_request(request: &ProviderRuntimeHeadersRequest) -> Self {
        Self {
            request_id: request.request_id.clone(),
            session_id: request.session_id.clone(),
            turn_id: request.turn_id.clone(),
            workspace: ProviderRuntimeHeadersWorkspaceRef {
                workspace_path: request.workspace_path.clone(),
                workspace_key: request.workspace_key.clone(),
                workspace_identity: request.workspace_identity.clone(),
                remote_session_id: request.remote_session_id.clone(),
            },
            model_selection: request.model_selection.clone(),
            provider_id: request.provider_id.clone(),
            account_access: request
                .account_access
                .as_ref()
                .map(ProviderRuntimeHeadersAccountAccess::from_runtime_access),
            expected_account_scope: request.expected_account_scope.clone(),
            rejected_project_token_fingerprint: request.rejected_project_token_fingerprint.clone(),
            reason: request.reason.as_str().to_string(),
        }
    }
}

/// Renderer response (`ProviderRuntimeHeadersUiResponse`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProviderRuntimeHeadersInteractionResponse {
    /// `{ headersApplied: true, runtimeProviderHeaders: {...} }`
    Applied {
        runtime_provider_headers: BTreeMap<String, String>,
    },
    /// `{ headersApplied: false, errorMessage?: string }`
    NotApplied { error_message: Option<String> },
}

/// Future returned by a [`ProviderRuntimeHeadersInteraction`].
pub type ProviderRuntimeHeadersInteractionFuture<'a> = Pin<
    Box<dyn Future<Output = Result<ProviderRuntimeHeadersInteractionResponse, String>> + Send + 'a>,
>;

/// Host port used to obtain renderer request-verification headers.
pub trait ProviderRuntimeHeadersInteraction: Send + Sync {
    fn request<'a>(
        &'a self,
        event: &'a ProviderRuntimeHeadersRequestEvent,
    ) -> ProviderRuntimeHeadersInteractionFuture<'a>;
}

/// Sink receiving `providerRuntimeHeaders.request` events for the renderer.
pub type ProviderRuntimeHeadersEventSink =
    Arc<dyn Fn(&ProviderRuntimeHeadersRequestEvent) + Send + Sync>;

#[derive(Debug, Clone)]
enum BrokerReply {
    Response(ProviderRuntimeHeadersInteractionResponse),
    Cancelled,
}

struct PendingRequest {
    session_id: String,
    workspace_key: String,
    sender: oneshot::Sender<BrokerReply>,
}

/// Removes a pending entry when the waiting future is dropped (turn
/// cancellation or host shutdown), so cancelled turns never leak broker state.
struct PendingRequestGuard<'a> {
    broker: &'a ProviderRuntimeHeadersBroker,
    request_id: String,
}

impl Drop for PendingRequestGuard<'_> {
    fn drop(&mut self) {
        self.broker.lock_state().pending.remove(&self.request_id);
    }
}

struct BrokerState {
    pending: HashMap<String, PendingRequest>,
}

/// In-memory request/response broker between the model attempt and the UI.
///
/// The renderer (or an app bridge) answers via [`respond`](Self::respond) and
/// cancels via [`cancel`](Self::cancel) / [`cancel_session`](Self::cancel_session).
pub struct ProviderRuntimeHeadersBroker {
    sink: ProviderRuntimeHeadersEventSink,
    state: Mutex<BrokerState>,
    timeout: Duration,
}

impl fmt::Debug for ProviderRuntimeHeadersBroker {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("ProviderRuntimeHeadersBroker")
            .field("timeout", &self.timeout)
            .field("pending", &self.pending_ids().len())
            .finish()
    }
}

impl ProviderRuntimeHeadersBroker {
    pub fn new(sink: ProviderRuntimeHeadersEventSink) -> Self {
        Self {
            sink,
            state: Mutex::new(BrokerState {
                pending: HashMap::new(),
            }),
            timeout: DEFAULT_PROVIDER_RUNTIME_HEADERS_TIMEOUT,
        }
    }

    pub fn with_timeout(mut self, timeout: Duration) -> Self {
        self.timeout = timeout;
        self
    }

    fn lock_state(&self) -> std::sync::MutexGuard<'_, BrokerState> {
        self.state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// Completes a pending renderer request.
    pub fn respond(
        &self,
        request_id: &str,
        response: ProviderRuntimeHeadersInteractionResponse,
    ) -> Result<(), String> {
        let pending = {
            let mut state = self.lock_state();
            state.pending.remove(request_id)
        };
        let Some(pending) = pending else {
            return Err(format!(
                "WitCode provider runtime headers request not found: {request_id}"
            ));
        };
        pending
            .sender
            .send(BrokerReply::Response(response))
            .map_err(|_| {
                "WitCode provider runtime headers request is no longer waiting".to_string()
            })
    }

    /// Cancels one request (`interaction/providerRuntimeHeadersCancelled`).
    /// Returns whether a pending request was cancelled.
    pub fn cancel(&self, request_id: &str) -> bool {
        let pending = {
            let mut state = self.lock_state();
            state.pending.remove(request_id)
        };
        match pending {
            Some(pending) => {
                let _ = pending.sender.send(BrokerReply::Cancelled);
                true
            }
            None => false,
        }
    }

    /// Cancels every pending request for one workspace/session (turn end or
    /// workspace teardown). Returns the number of cancelled requests.
    pub fn cancel_session(&self, workspace_key: &str, session_id: &str) -> usize {
        let removed: Vec<(String, PendingRequest)> = {
            let mut state = self.lock_state();
            let ids: Vec<String> = state
                .pending
                .iter()
                .filter(|(_, pending)| {
                    pending.workspace_key == workspace_key && pending.session_id == session_id
                })
                .map(|(id, _)| id.clone())
                .collect();
            ids.into_iter()
                .filter_map(|id| state.pending.remove(&id).map(|pending| (id, pending)))
                .collect()
        };
        let count = removed.len();
        for (_, pending) in removed {
            let _ = pending.sender.send(BrokerReply::Cancelled);
        }
        count
    }

    /// Drops every pending request without notifying waiters (process/host
    /// shutdown).
    pub fn clear(&self) {
        self.lock_state().pending.clear();
    }

    pub fn pending_ids(&self) -> Vec<String> {
        let mut ids: Vec<String> = self.lock_state().pending.keys().cloned().collect();
        ids.sort();
        ids
    }
}

impl ProviderRuntimeHeadersInteraction for ProviderRuntimeHeadersBroker {
    fn request<'a>(
        &'a self,
        event: &'a ProviderRuntimeHeadersRequestEvent,
    ) -> ProviderRuntimeHeadersInteractionFuture<'a> {
        Box::pin(async move {
            let (sender, receiver) = oneshot::channel();
            {
                let mut state = self.lock_state();
                if state.pending.contains_key(&event.request_id) {
                    return Err(format!(
                        "WitCode provider runtime headers request already pending: {}",
                        event.request_id
                    ));
                }
                state.pending.insert(
                    event.request_id.clone(),
                    PendingRequest {
                        session_id: event.session_id.clone(),
                        workspace_key: event.workspace.workspace_key.clone(),
                        sender,
                    },
                );
            }
            let _guard = PendingRequestGuard {
                broker: self,
                request_id: event.request_id.clone(),
            };
            (self.sink)(event);
            match tokio::time::timeout(self.timeout, receiver).await {
                Ok(Ok(BrokerReply::Response(response))) => Ok(response),
                Ok(Ok(BrokerReply::Cancelled)) | Ok(Err(_)) => {
                    Err(PROVIDER_RUNTIME_HEADERS_CANCELLED_MESSAGE.to_string())
                }
                Err(_) => Err(PROVIDER_RUNTIME_HEADERS_TIMEOUT_MESSAGE.to_string()),
            }
        })
    }
}

/// Resolver combining renderer request-verification headers with host-side
/// OAuth account credentials.
pub struct AccountProviderRuntimeHeadersResolver {
    credential_store: CredentialStore,
    interaction: Option<Arc<dyn ProviderRuntimeHeadersInteraction>>,
    request_verification_required: bool,
}

impl fmt::Debug for AccountProviderRuntimeHeadersResolver {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("AccountProviderRuntimeHeadersResolver")
            .field("credential_store", &self.credential_store)
            .field(
                "request_verification_required",
                &self.request_verification_required,
            )
            .finish_non_exhaustive()
    }
}

impl AccountProviderRuntimeHeadersResolver {
    pub fn new(credential_store: CredentialStore) -> Self {
        Self {
            credential_store,
            interaction: None,
            request_verification_required: false,
        }
    }

    pub fn with_interaction(
        mut self,
        interaction: Arc<dyn ProviderRuntimeHeadersInteraction>,
    ) -> Self {
        self.interaction = Some(interaction);
        self
    }

    /// Enables the renderer request-verification event path. Disabled by
    /// default to match the OSS request-verification policy placeholder.
    pub fn with_request_verification_required(mut self, required: bool) -> Self {
        self.request_verification_required = required;
        self
    }

    fn auth_error(&self, provider_id: &str, error: AccountAuthError) -> LlmError {
        LlmError::model_request_auth_missing(error.message(provider_id))
    }
}

impl ProviderRuntimeHeadersResolver for AccountProviderRuntimeHeadersResolver {
    fn resolve<'a>(
        &'a self,
        request: &'a ProviderRuntimeHeadersRequest,
    ) -> RuntimeHeadersFuture<'a, Result<ProviderRuntimeHeadersOutcome, LlmError>> {
        Box::pin(async move {
            let mut headers: BTreeMap<String, String> = BTreeMap::new();

            if self.request_verification_required {
                let Some(interaction) = self.interaction.as_ref() else {
                    return Err(LlmError::model_request_auth_missing(
                        PROVIDER_REQUEST_AUTH_UNAVAILABLE_MESSAGE,
                    ));
                };
                let event = ProviderRuntimeHeadersRequestEvent::from_request(request);
                let response = interaction.request(&event).await.map_err(|message| {
                    LlmError::model_request_auth_missing(normalize_message(
                        &message,
                        PROVIDER_REQUEST_AUTH_UNAVAILABLE_MESSAGE,
                    ))
                })?;
                match response {
                    ProviderRuntimeHeadersInteractionResponse::Applied {
                        runtime_provider_headers,
                    } => {
                        // UI-supplied headers are untrusted: credential-shaped
                        // names are dropped; host account auth is added below.
                        headers = filter_runtime_provider_headers(runtime_provider_headers);
                    }
                    ProviderRuntimeHeadersInteractionResponse::NotApplied { error_message } => {
                        return Ok(ProviderRuntimeHeadersOutcome::NotApplied {
                            error_message: Some(normalize_message(
                                error_message.as_deref().unwrap_or_default(),
                                PROVIDER_REQUEST_AUTH_MISSING_MESSAGE,
                            )),
                        });
                    }
                }
            }

            let mut api_key = None;
            let mut account_scope = None;
            if let Some(access) = request.account_access.as_ref() {
                if request.rejected_project_token_fingerprint.is_some()
                    && request.expected_account_scope.is_none()
                {
                    return Ok(ProviderRuntimeHeadersOutcome::NotApplied {
                        error_message: Some(PROJECT_TOKEN_SCOPE_INVALIDATED_MESSAGE.to_string()),
                    });
                }
                let credentials = load_account_credentials(&self.credential_store, access)
                    .map_err(|error| self.auth_error(&request.provider_id, error))?;
                if access.mode != witcode_provider::ZhipuAccountMode::StartPlan {
                    if let Some(expected_scope) = request.expected_account_scope.as_deref() {
                        validate_expected_account_scope(&credentials, expected_scope)
                            .map_err(|error| self.auth_error(&request.provider_id, error))?;
                    }
                    account_scope = account_scope_for_credentials(&credentials);
                }
                api_key = Some(credentials.api_key);
            }

            let material = ResolvedProviderRuntimeHeaders {
                api_key,
                headers,
                account_scope,
                api_key_id: None,
            };
            if !material.has_material() {
                return Ok(ProviderRuntimeHeadersOutcome::NotApplied {
                    error_message: Some(PROVIDER_REQUEST_AUTH_MISSING_MESSAGE.to_string()),
                });
            }
            Ok(ProviderRuntimeHeadersOutcome::Applied(material))
        })
    }
}

fn normalize_message(message: &str, fallback: &str) -> String {
    let trimmed = message.trim();
    if trimmed.is_empty() {
        fallback.to_string()
    } else {
        trimmed.to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::sync::mpsc;

    fn sample_request() -> ProviderRuntimeHeadersRequest {
        ProviderRuntimeHeadersRequest {
            request_id: "headers-1".to_string(),
            session_id: "session-1".to_string(),
            turn_id: Some("turn-1".to_string()),
            workspace_path: "/work/project".to_string(),
            workspace_key: "workspace-key".to_string(),
            workspace_identity: None,
            remote_session_id: None,
            model_selection: ModelSelection::new("account:zai-individual-coding-plan", "glm-5")
                .with_reasoning_level("high"),
            provider_id: "account:zai-individual-coding-plan".to_string(),
            account_access: Some(RuntimeAccountAccess::new(
                witcode_provider::ZhipuAccountType::Zai,
                witcode_provider::ZhipuAccountMode::IndividualCodingPlan,
                true,
            )),
            expected_account_scope: None,
            rejected_project_token_fingerprint: None,
            reason: witcode_provider::RuntimeHeadersRequestReason::ModelRequest,
        }
    }

    #[test]
    fn event_serializes_exactly_like_ui_contract() {
        let event = ProviderRuntimeHeadersRequestEvent::from_request(&sample_request());
        let value = serde_json::to_value(&event).expect("event json");
        assert_eq!(
            value,
            serde_json::json!({
                "requestId": "headers-1",
                "sessionId": "session-1",
                "turnId": "turn-1",
                "workspace": {
                    "workspacePath": "/work/project",
                    "workspaceKey": "workspace-key"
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
    }

    #[tokio::test]
    async fn broker_delivers_event_and_completes_with_response() {
        let (tx, mut rx) = mpsc::unbounded_channel::<ProviderRuntimeHeadersRequestEvent>();
        let sink: ProviderRuntimeHeadersEventSink = Arc::new(move |event| {
            let _ = tx.send(event.clone());
        });
        let broker = Arc::new(ProviderRuntimeHeadersBroker::new(sink));
        let interaction: Arc<dyn ProviderRuntimeHeadersInteraction> = broker.clone();
        let request = sample_request();
        let event = ProviderRuntimeHeadersRequestEvent::from_request(&request);

        let waiter = {
            let interaction = Arc::clone(&interaction);
            let event = event.clone();
            tokio::spawn(async move { interaction.request(&event).await })
        };
        let received = rx.recv().await.expect("event delivery");
        assert_eq!(received, event);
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
        let response = waiter.await.expect("join").expect("response");
        assert_eq!(
            response,
            ProviderRuntimeHeadersInteractionResponse::Applied {
                runtime_provider_headers: BTreeMap::from([(
                    "x-request-verification".to_string(),
                    "proof".to_string(),
                )]),
            }
        );
        assert!(broker.pending_ids().is_empty());
    }

    #[tokio::test]
    async fn broker_timeout_is_fail_closed() {
        let sink: ProviderRuntimeHeadersEventSink = Arc::new(|_| {});
        let broker = Arc::new(
            ProviderRuntimeHeadersBroker::new(sink).with_timeout(Duration::from_millis(20)),
        );
        let interaction: Arc<dyn ProviderRuntimeHeadersInteraction> = broker.clone();
        let event = ProviderRuntimeHeadersRequestEvent::from_request(&sample_request());
        let error = interaction
            .request(&event)
            .await
            .expect_err("timeout must fail");
        assert_eq!(error, PROVIDER_RUNTIME_HEADERS_TIMEOUT_MESSAGE);
        assert!(broker.pending_ids().is_empty());
    }

    #[tokio::test]
    async fn broker_cancel_session_resolves_waiter() {
        let sink: ProviderRuntimeHeadersEventSink = Arc::new(|_| {});
        let broker = Arc::new(ProviderRuntimeHeadersBroker::new(sink));
        let interaction: Arc<dyn ProviderRuntimeHeadersInteraction> = broker.clone();
        let event = ProviderRuntimeHeadersRequestEvent::from_request(&sample_request());
        let waiter = {
            let interaction = Arc::clone(&interaction);
            let event = event.clone();
            tokio::spawn(async move { interaction.request(&event).await })
        };
        // Wait until the request is registered before cancelling.
        for _ in 0..100 {
            if !broker.pending_ids().is_empty() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        assert_eq!(
            broker.cancel_session(&event.workspace.workspace_key, &event.session_id),
            1
        );
        let error = waiter.await.expect("join").expect_err("cancel must fail");
        assert_eq!(error, PROVIDER_RUNTIME_HEADERS_CANCELLED_MESSAGE);
    }

    #[tokio::test]
    async fn dropping_waiter_removes_pending_request() {
        let sink: ProviderRuntimeHeadersEventSink = Arc::new(|_| {});
        let broker = Arc::new(ProviderRuntimeHeadersBroker::new(sink));
        let interaction: Arc<dyn ProviderRuntimeHeadersInteraction> = broker.clone();
        let event = ProviderRuntimeHeadersRequestEvent::from_request(&sample_request());
        let waiter = {
            let interaction = Arc::clone(&interaction);
            let event = event.clone();
            tokio::spawn(async move { interaction.request(&event).await })
        };
        for _ in 0..100 {
            if !broker.pending_ids().is_empty() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        assert_eq!(broker.pending_ids().len(), 1);
        waiter.abort();
        let _ = waiter.await;
        for _ in 0..100 {
            if broker.pending_ids().is_empty() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        assert!(
            broker.pending_ids().is_empty(),
            "dropping the waiter must clear broker state"
        );
    }
}
