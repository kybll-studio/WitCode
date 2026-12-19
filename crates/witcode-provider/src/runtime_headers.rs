//! Per-request provider runtime headers / account credentials resolution.
//!
//! Model requests authenticated by an account provider (or gated by request
//! verification) must resolve their wire credentials immediately before each
//! HTTP attempt. The runtime invokes a host-injected
//! [`ProviderRuntimeHeadersResolver`], which returns either applied material or
//! an explicit "not applied" outcome.
//!
//! Fail-closed contract:
//! * a resolver error or a `NotApplied` outcome aborts the attempt before any
//!   HTTP request is built or sent;
//! * an `Applied` outcome without an API key or headers is treated as missing
//!   request auth;
//! * resolvers own the trust boundary for returned headers: UI-originated
//!   headers must be filtered by the resolver before they reach this layer.

use std::collections::{BTreeMap, HashSet};
use std::fmt;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

use serde::{Deserialize, Serialize};

use crate::config::ZhipuAccountType;
use crate::error::LlmError;
use crate::selection::ModelSelection;
use crate::types::ZhipuAccountMode;

/// Future returned by a [`ProviderRuntimeHeadersResolver`].
pub type RuntimeHeadersFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// Wire value of `accountAccess.type` for account providers.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum RuntimeAccountAccessType {
    #[default]
    #[serde(rename = "zhipu-account")]
    ZhipuAccount,
}

impl RuntimeAccountAccessType {
    pub fn as_str(self) -> &'static str {
        match self {
            RuntimeAccountAccessType::ZhipuAccount => "zhipu-account",
        }
    }
}

/// Account access description carried by a runtime headers request.
///
/// Serializes exactly like the UI contract
/// `witcodeProviderAccountAccessSchema`:
/// `{ "type": "zhipu-account", "accountType": "zai" | "bigmodel",
///    "mode": "...", "entitled": boolean }`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct RuntimeAccountAccess {
    #[serde(rename = "type")]
    pub access_type: RuntimeAccountAccessType,
    pub account_type: ZhipuAccountType,
    pub mode: ZhipuAccountMode,
    pub entitled: bool,
}

impl RuntimeAccountAccess {
    pub fn new(account_type: ZhipuAccountType, mode: ZhipuAccountMode, entitled: bool) -> Self {
        Self {
            access_type: RuntimeAccountAccessType::ZhipuAccount,
            account_type,
            mode,
            entitled,
        }
    }
}

/// Upstream `RequestVerificationReason` values accepted by the headers request.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum RuntimeHeadersRequestReason {
    /// The only reason accepted by the current UI contract.
    #[default]
    ModelRequest,
    /// Internal off-peak credential resolution (not sent to the UI contract).
    OffPeak,
    /// Internal usage-stats credential resolution (not sent to the UI contract).
    Usage,
}

impl RuntimeHeadersRequestReason {
    pub fn as_str(self) -> &'static str {
        match self {
            RuntimeHeadersRequestReason::ModelRequest => "model-request",
            RuntimeHeadersRequestReason::OffPeak => "off-peak",
            RuntimeHeadersRequestReason::Usage => "usage",
        }
    }
}

/// Request passed to a [`ProviderRuntimeHeadersResolver`] before an attempt.
///
/// Field names mirror the UI contract
/// `witcodeProviderRuntimeHeadersRequestParamsSchema`; the workspace reference is
/// flattened into `workspace_path` / `workspace_key` / identity fields.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProviderRuntimeHeadersRequest {
    pub request_id: String,
    pub session_id: String,
    pub turn_id: Option<String>,
    pub workspace_path: String,
    pub workspace_key: String,
    pub workspace_identity: Option<String>,
    pub remote_session_id: Option<String>,
    pub model_selection: ModelSelection,
    pub provider_id: String,
    pub account_access: Option<RuntimeAccountAccess>,
    pub expected_account_scope: Option<String>,
    pub rejected_project_token_fingerprint: Option<String>,
    pub reason: RuntimeHeadersRequestReason,
}

/// Credentials resolved by the host for one model attempt.
///
/// `api_key` is applied as the protocol authentication secret (Bearer/API key
/// headers are derived by the protocol builder). `headers` are overlaid on the
/// request after authentication headers, so the resolver must not return
/// UI-originated credential headers it does not trust.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ResolvedProviderRuntimeHeaders {
    pub api_key: Option<String>,
    pub api_key_id: Option<String>,
    pub account_scope: Option<String>,
    pub headers: BTreeMap<String, String>,
}

impl ResolvedProviderRuntimeHeaders {
    /// Whether the material contains anything usable for an outbound request.
    pub fn has_material(&self) -> bool {
        self.api_key
            .as_deref()
            .map(|value| !value.trim().is_empty())
            .unwrap_or(false)
            || self
                .headers
                .iter()
                .any(|(name, value)| !name.trim().is_empty() && !value.is_empty())
    }
}

/// Outcome of runtime headers resolution.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProviderRuntimeHeadersOutcome {
    Applied(ResolvedProviderRuntimeHeaders),
    NotApplied { error_message: Option<String> },
}

impl ProviderRuntimeHeadersOutcome {
    pub fn not_applied(error_message: impl Into<String>) -> Self {
        let message = error_message.into();
        let trimmed = message.trim();
        Self::NotApplied {
            error_message: if trimmed.is_empty() {
                None
            } else {
                Some(trimmed.to_string())
            },
        }
    }
}

/// Host-injected resolver for account credentials / request verification
/// headers. Implementations must be fail-closed: every error outcome prevents
/// the HTTP request from being sent.
pub trait ProviderRuntimeHeadersResolver: Send + Sync {
    fn resolve<'a>(
        &'a self,
        request: &'a ProviderRuntimeHeadersRequest,
    ) -> RuntimeHeadersFuture<'a, Result<ProviderRuntimeHeadersOutcome, LlmError>>;
}

/// `Arc` wrapper with a `Debug` implementation so `ProviderClient` can keep
/// deriving `Debug` while holding a trait object.
#[derive(Clone)]
pub struct RuntimeHeadersResolverHandle(Arc<dyn ProviderRuntimeHeadersResolver>);

impl fmt::Debug for RuntimeHeadersResolverHandle {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("RuntimeHeadersResolverHandle")
            .finish_non_exhaustive()
    }
}

impl RuntimeHeadersResolverHandle {
    pub fn new(resolver: Arc<dyn ProviderRuntimeHeadersResolver>) -> Self {
        Self(resolver)
    }

    pub async fn resolve(
        &self,
        request: &ProviderRuntimeHeadersRequest,
    ) -> Result<ProviderRuntimeHeadersOutcome, LlmError> {
        self.0.resolve(request).await
    }
}

impl From<Arc<dyn ProviderRuntimeHeadersResolver>> for RuntimeHeadersResolverHandle {
    fn from(resolver: Arc<dyn ProviderRuntimeHeadersResolver>) -> Self {
        Self::new(resolver)
    }
}

/// Credential-shaped header names that request-verification UI responses must
/// never supply. Account authentication is synthesized by the host, not the UI.
///
/// Names are normalized by trimming whitespace, lowercasing and treating `_`
/// as `-` so alternate spellings (`api_key`, `X-Goog-Api_Key`,
/// `Proxy_Authenticate`) cannot slip through the filter.
pub fn is_sensitive_credential_header(name: &str) -> bool {
    let normalized = name.trim().to_ascii_lowercase().replace('_', "-");
    if normalized.is_empty() {
        return true;
    }
    matches!(
        normalized.as_str(),
        "authorization"
            | "proxy-authorization"
            | "proxy-authenticate"
            | "www-authenticate"
            | "cookie"
            | "set-cookie"
            | "x-api-key"
            | "x-goog-api-key"
            | "api-key"
    ) || normalized.contains("token")
        || normalized.contains("secret")
        || normalized.contains("api-key")
        || normalized.contains("apikey")
        || normalized.contains("cookie")
        || normalized.contains("credential")
}

/// Drops header names that can carry credentials or are not valid HTTP token
/// names. Used by hosts when merging UI-supplied request verification headers.
/// Duplicate names (case-insensitively) are collapsed to the first occurrence.
pub fn filter_runtime_provider_headers(
    headers: impl IntoIterator<Item = (String, String)>,
) -> BTreeMap<String, String> {
    let mut filtered = BTreeMap::new();
    let mut seen = HashSet::new();
    for (name, value) in headers {
        let trimmed = name.trim();
        if value.is_empty()
            || trimmed.is_empty()
            || is_sensitive_credential_header(trimmed)
            || !is_http_token_name(trimmed)
        {
            continue;
        }
        if !seen.insert(trimmed.to_ascii_lowercase()) {
            continue;
        }
        filtered.insert(trimmed.to_string(), value);
    }
    filtered
}

fn is_http_token_name(name: &str) -> bool {
    !name.is_empty()
        && name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"!#$%&'*+-.^_`|~".contains(&byte))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn account_access_serializes_like_ui_contract() {
        let access = RuntimeAccountAccess::new(
            ZhipuAccountType::Bigmodel,
            ZhipuAccountMode::IndividualCodingPlan,
            true,
        );
        let value = serde_json::to_value(&access).expect("serialize");
        assert_eq!(
            value,
            serde_json::json!({
                "type": "zhipu-account",
                "accountType": "bigmodel",
                "mode": "individual-coding-plan",
                "entitled": true
            })
        );
        let parsed: RuntimeAccountAccess = serde_json::from_value(value).expect("deserialize");
        assert_eq!(parsed, access);
    }

    #[test]
    fn sensitive_headers_are_recognized_and_filtered() {
        for name in [
            "Authorization",
            "  authorization  ",
            "x-api-key",
            "X-Goog-Api-Key",
            "x_goog_api_key",
            "X-Goog-Api_Key",
            "api_key",
            "API_KEY",
            "x_api_key",
            "proxy-authenticate",
            "Proxy_Authenticate",
            "WWW-Authenticate",
            "cookie",
            "Set_Cookie",
            "x-session-token",
            "X-Auth_Token",
            "client-secret",
            "x-credential-id",
        ] {
            assert!(is_sensitive_credential_header(name), "{name}");
        }
        for name in [
            "x-request-verification",
            "x-trace-id",
            "content-type",
            "accept",
        ] {
            assert!(!is_sensitive_credential_header(name), "{name}");
        }
        let filtered = filter_runtime_provider_headers([
            ("authorization".to_string(), "Bearer leaked".to_string()),
            ("X-Request-Verification".to_string(), "first".to_string()),
            ("x-request-verification".to_string(), "second".to_string()),
            (
                "  X-Request-Verification  ".to_string(),
                "third".to_string(),
            ),
            ("x_api_key".to_string(), "leaked".to_string()),
            ("X-Api_Key".to_string(), "leaked-2".to_string()),
            ("bad header".to_string(), "value".to_string()),
            ("empty".to_string(), String::new()),
        ]);
        assert_eq!(filtered.len(), 1, "filtered: {filtered:?}");
        assert_eq!(
            filtered.get("X-Request-Verification").map(String::as_str),
            Some("first")
        );
    }

    #[test]
    fn applied_material_requires_usable_values() {
        let material = ResolvedProviderRuntimeHeaders {
            api_key: Some("  ".to_string()),
            ..ResolvedProviderRuntimeHeaders::default()
        };
        assert!(!material.has_material());
        let material = ResolvedProviderRuntimeHeaders {
            headers: BTreeMap::from([("x-test".to_string(), String::new())]),
            ..ResolvedProviderRuntimeHeaders::default()
        };
        assert!(!material.has_material());
        let material = ResolvedProviderRuntimeHeaders {
            api_key: Some("token".to_string()),
            ..ResolvedProviderRuntimeHeaders::default()
        };
        assert!(material.has_material());
    }
}
