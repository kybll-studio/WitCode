//! Injectable callback traits for `respondProviderRuntimeHeaders`.
//!
//! Upstream `respondProviderRuntimeHeaders` consults a pending
//! request map, asks the account auth resolver for request auth material and
//! sends the final response back to the runtime client. In the native Rust host
//! those runtime/account callbacks are injected; when no responder is configured
//! the service returns an explicit error and never reports a fake success.

use std::collections::BTreeMap;

use witcode_rpc::BoxFuture;

/// A pending provider runtime headers request registered by the runtime side.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProviderRuntimeHeadersRequest {
    pub workspace_key: String,
    pub session_id: String,
    pub request_id: String,
    /// Only requests that have finished their async decision phase require UI interaction.
    pub interaction_required: bool,
}

impl ProviderRuntimeHeadersRequest {
    pub fn new(
        workspace_key: impl Into<String>,
        session_id: impl Into<String>,
        request_id: impl Into<String>,
        interaction_required: bool,
    ) -> Self {
        Self {
            workspace_key: workspace_key.into(),
            session_id: session_id.into(),
            request_id: request_id.into(),
            interaction_required,
        }
    }

    pub fn session_key(&self) -> String {
        format!("{}\0{}", self.workspace_key, self.session_id)
    }

    pub fn pending_key(&self) -> String {
        format!(
            "{}\0{}\0{}",
            self.workspace_key, self.session_id, self.request_id
        )
    }
}

/// Account auth material resolved by the injected responder for a pending request.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ProviderRequestAuth {
    pub api_key: Option<String>,
    pub api_key_id: Option<String>,
    pub account_scope: Option<String>,
    pub headers: BTreeMap<String, String>,
}

impl ProviderRequestAuth {
    pub fn has_material(&self) -> bool {
        self.api_key
            .as_deref()
            .map(|value| !value.trim().is_empty())
            .unwrap_or(false)
            || !self.headers.is_empty()
    }
}

/// Final response delivered back to the provider runtime.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProviderRuntimeHeadersResponderResponse {
    Applied { request_auth: ProviderRequestAuth },
    NotApplied { error_message: Option<String> },
}

/// Injectable callback port for provider runtime header resolution and delivery.
pub trait ProviderRuntimeHeadersResponder: Send + Sync {
    /// Resolves account request auth (mirrors `resolveAccountRequestAuth`).
    ///
    /// The default returns no account auth, which causes a `headersApplied: true`
    /// UI response to be delivered as `{ headersApplied: false, errorMessage:
    /// "Provider request auth is missing" }` exactly like the upstream native path.
    fn resolve_account_request_auth<'a>(
        &'a self,
        _request: &'a ProviderRuntimeHeadersRequest,
    ) -> BoxFuture<'a, Result<Option<ProviderRequestAuth>, String>> {
        Box::pin(async { Ok(None) })
    }

    /// Delivers the final response to the runtime client. Returning `Err` is
    /// surfaced as an RPC error; the service never treats it as success.
    fn respond<'a>(
        &'a self,
        request: &'a ProviderRuntimeHeadersRequest,
        response: ProviderRuntimeHeadersResponderResponse,
    ) -> BoxFuture<'a, Result<(), String>>;
}
