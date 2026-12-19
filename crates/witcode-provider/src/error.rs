//! Error normalization faithful to the upstream WitCode failure classifier.
//!
//! The classifier mirrors `failure-classifier.ts`,
//! `failure-provider-business-codes.ts` and `model-execution.ts` body
//! detection: provider business codes are mapped first, HTTP statuses and
//! transport failures follow, and retryability is derived identically.

use std::collections::BTreeMap;
use std::fmt;

use chrono::{DateTime, NaiveDateTime, TimeZone, Utc};
use serde::{Deserialize, Serialize};
use serde_json::Value;

/// Upstream `ModelErrorCode` values.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ModelErrorCode {
    InvalidModelSelection,
    ModelConfigMissing,
    ProviderNotFound,
    ProviderNotConfigured,
    ModelNotFound,
    InvalidModelRequest,
    InvalidModelResponse,
    ModelRequestFailed,
    ModelRequestAuthMissing,
    #[serde(rename = "model_request_verification_config_network")]
    ModelRequestVerificationConfigNetwork,
    ModelRequestCancelled,
    ModelRequestTimeout,
    ModelRateLimited,
    ModelContextExceeded,
}

impl ModelErrorCode {
    pub fn as_str(self) -> &'static str {
        match self {
            ModelErrorCode::InvalidModelSelection => "invalid_model_selection",
            ModelErrorCode::ModelConfigMissing => "model_config_missing",
            ModelErrorCode::ProviderNotFound => "provider_not_found",
            ModelErrorCode::ProviderNotConfigured => "provider_not_configured",
            ModelErrorCode::ModelNotFound => "model_not_found",
            ModelErrorCode::InvalidModelRequest => "invalid_model_request",
            ModelErrorCode::InvalidModelResponse => "invalid_model_response",
            ModelErrorCode::ModelRequestFailed => "model_request_failed",
            ModelErrorCode::ModelRequestAuthMissing => "model_request_auth_missing",
            ModelErrorCode::ModelRequestVerificationConfigNetwork => {
                "model_request_verification_config_network"
            }
            ModelErrorCode::ModelRequestCancelled => "model_request_cancelled",
            ModelErrorCode::ModelRequestTimeout => "model_request_timeout",
            ModelErrorCode::ModelRateLimited => "model_rate_limited",
            ModelErrorCode::ModelContextExceeded => "model_context_exceeded",
        }
    }
}

impl fmt::Display for ModelErrorCode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Upstream retryable reasons (also form the retryable subset of
/// `ModelFailureReason`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ModelRetryReason {
    RateLimited,
    ProviderOverloaded,
    ServerError,
    NetworkError,
    Timeout,
    StreamIdleTimeout,
    StaleConnection,
    AuthRefresh,
    ReasoningSignatureRepair,
    OffpeakQueued,
}

impl ModelRetryReason {
    pub fn as_str(self) -> &'static str {
        match self {
            ModelRetryReason::RateLimited => "rate_limited",
            ModelRetryReason::ProviderOverloaded => "provider_overloaded",
            ModelRetryReason::ServerError => "server_error",
            ModelRetryReason::NetworkError => "network_error",
            ModelRetryReason::Timeout => "timeout",
            ModelRetryReason::StreamIdleTimeout => "stream_idle_timeout",
            ModelRetryReason::StaleConnection => "stale_connection",
            ModelRetryReason::AuthRefresh => "auth_refresh",
            ModelRetryReason::ReasoningSignatureRepair => "reasoning_signature_repair",
            ModelRetryReason::OffpeakQueued => "offpeak_queued",
        }
    }
}

impl fmt::Display for ModelRetryReason {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Upstream `ModelFailureReason`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ModelFailureReason {
    RateLimited,
    ProviderOverloaded,
    ServerError,
    NetworkError,
    Timeout,
    StreamIdleTimeout,
    StaleConnection,
    AuthRefresh,
    ReasoningSignatureRepair,
    OffpeakQueued,
    AuthFailed,
    Cancelled,
    ContextExceeded,
    InvalidRequest,
    ProviderNotConfigured,
    ProxyError,
    TlsError,
    Unknown,
}

impl ModelFailureReason {
    pub fn as_str(self) -> &'static str {
        match self {
            ModelFailureReason::RateLimited => "rate_limited",
            ModelFailureReason::ProviderOverloaded => "provider_overloaded",
            ModelFailureReason::ServerError => "server_error",
            ModelFailureReason::NetworkError => "network_error",
            ModelFailureReason::Timeout => "timeout",
            ModelFailureReason::StreamIdleTimeout => "stream_idle_timeout",
            ModelFailureReason::StaleConnection => "stale_connection",
            ModelFailureReason::AuthRefresh => "auth_refresh",
            ModelFailureReason::ReasoningSignatureRepair => "reasoning_signature_repair",
            ModelFailureReason::OffpeakQueued => "offpeak_queued",
            ModelFailureReason::AuthFailed => "auth_failed",
            ModelFailureReason::Cancelled => "cancelled",
            ModelFailureReason::ContextExceeded => "context_exceeded",
            ModelFailureReason::InvalidRequest => "invalid_request",
            ModelFailureReason::ProviderNotConfigured => "provider_not_configured",
            ModelFailureReason::ProxyError => "proxy_error",
            ModelFailureReason::TlsError => "tls_error",
            ModelFailureReason::Unknown => "unknown",
        }
    }
}

impl fmt::Display for ModelFailureReason {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl From<ModelRetryReason> for ModelFailureReason {
    fn from(reason: ModelRetryReason) -> Self {
        match reason {
            ModelRetryReason::RateLimited => ModelFailureReason::RateLimited,
            ModelRetryReason::ProviderOverloaded => ModelFailureReason::ProviderOverloaded,
            ModelRetryReason::ServerError => ModelFailureReason::ServerError,
            ModelRetryReason::NetworkError => ModelFailureReason::NetworkError,
            ModelRetryReason::Timeout => ModelFailureReason::Timeout,
            ModelRetryReason::StreamIdleTimeout => ModelFailureReason::StreamIdleTimeout,
            ModelRetryReason::StaleConnection => ModelFailureReason::StaleConnection,
            ModelRetryReason::AuthRefresh => ModelFailureReason::AuthRefresh,
            ModelRetryReason::ReasoningSignatureRepair => {
                ModelFailureReason::ReasoningSignatureRepair
            }
            ModelRetryReason::OffpeakQueued => ModelFailureReason::OffpeakQueued,
        }
    }
}

impl ModelFailureReason {
    pub fn retry_reason(self) -> Option<ModelRetryReason> {
        match self {
            ModelFailureReason::RateLimited => Some(ModelRetryReason::RateLimited),
            ModelFailureReason::ProviderOverloaded => Some(ModelRetryReason::ProviderOverloaded),
            ModelFailureReason::ServerError => Some(ModelRetryReason::ServerError),
            ModelFailureReason::NetworkError => Some(ModelRetryReason::NetworkError),
            ModelFailureReason::Timeout => Some(ModelRetryReason::Timeout),
            ModelFailureReason::StreamIdleTimeout => Some(ModelRetryReason::StreamIdleTimeout),
            ModelFailureReason::StaleConnection => Some(ModelRetryReason::StaleConnection),
            ModelFailureReason::AuthRefresh => Some(ModelRetryReason::AuthRefresh),
            ModelFailureReason::ReasoningSignatureRepair => {
                Some(ModelRetryReason::ReasoningSignatureRepair)
            }
            ModelFailureReason::OffpeakQueued => Some(ModelRetryReason::OffpeakQueued),
            _ => None,
        }
    }
}

/// Normalized model error, compatible with the upstream failure fields
/// (`code`, `message`, `reason`, `retryReason`, `retryable`, `retryAfterMs`,
/// `statusCode`, `providerCode`, `providerErrorMessage`, `providerRequestId`,
/// `responseBodySummary`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LlmError {
    pub code: ModelErrorCode,
    pub message: String,
    pub reason: ModelFailureReason,
    pub retry_reason: ModelRetryReason,
    pub retryable: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub retry_after_ms: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub status_code: Option<u16>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub provider_code: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub provider_message: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub provider_request_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub response_body_summary: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub idle_ms: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub timeout_ms: Option<u64>,
}

impl LlmError {
    fn build(
        code: ModelErrorCode,
        message: impl Into<String>,
        reason: ModelFailureReason,
        retry_reason: ModelRetryReason,
        retryable: bool,
    ) -> Self {
        Self {
            code,
            message: sanitize_error_message(&message.into()),
            reason,
            retry_reason,
            retryable,
            retry_after_ms: None,
            status_code: None,
            provider_code: None,
            provider_message: None,
            provider_request_id: None,
            response_body_summary: None,
            source: None,
            idle_ms: None,
            timeout_ms: None,
        }
    }

    pub fn invalid_model_request(message: impl Into<String>) -> Self {
        Self::build(
            ModelErrorCode::InvalidModelRequest,
            message,
            ModelFailureReason::InvalidRequest,
            ModelRetryReason::NetworkError,
            false,
        )
    }

    pub fn invalid_model_response(message: impl Into<String>) -> Self {
        Self::build(
            ModelErrorCode::InvalidModelResponse,
            message,
            ModelFailureReason::InvalidRequest,
            ModelRetryReason::NetworkError,
            false,
        )
    }

    pub fn invalid_model_selection(message: impl Into<String>) -> Self {
        Self::build(
            ModelErrorCode::InvalidModelSelection,
            message,
            ModelFailureReason::InvalidRequest,
            ModelRetryReason::NetworkError,
            false,
        )
    }

    pub fn model_config_missing(message: impl Into<String>) -> Self {
        Self::build(
            ModelErrorCode::ModelConfigMissing,
            message,
            ModelFailureReason::ProviderNotConfigured,
            ModelRetryReason::AuthRefresh,
            false,
        )
    }

    pub fn provider_not_configured(message: impl Into<String>) -> Self {
        Self::build(
            ModelErrorCode::ProviderNotConfigured,
            message,
            ModelFailureReason::ProviderNotConfigured,
            ModelRetryReason::AuthRefresh,
            false,
        )
    }

    /// Request auth material was missing or rejected before the HTTP attempt.
    pub fn model_request_auth_missing(message: impl Into<String>) -> Self {
        Self::build(
            ModelErrorCode::ModelRequestAuthMissing,
            message,
            ModelFailureReason::AuthFailed,
            ModelRetryReason::AuthRefresh,
            false,
        )
    }

    /// Request verification configuration could not be read (transient
    /// transport failure). Mirrors the upstream RPC error code used to fold
    /// this case into the model network-error retry budget.
    pub fn model_request_verification_config_network(message: impl Into<String>) -> Self {
        let mut error = Self::build(
            ModelErrorCode::ModelRequestVerificationConfigNetwork,
            message,
            ModelFailureReason::NetworkError,
            ModelRetryReason::NetworkError,
            true,
        );
        error.source = Some("network".to_string());
        error
    }

    pub fn model_request_cancelled() -> Self {
        Self::build(
            ModelErrorCode::ModelRequestCancelled,
            "Model request was cancelled.",
            ModelFailureReason::Cancelled,
            ModelRetryReason::NetworkError,
            false,
        )
    }

    pub fn model_request_timeout(message: impl Into<String>) -> Self {
        let mut error = Self::build(
            ModelErrorCode::ModelRequestTimeout,
            message,
            ModelFailureReason::Timeout,
            ModelRetryReason::Timeout,
            true,
        );
        error.source = Some("network".to_string());
        error
    }

    pub fn model_rate_limited(message: impl Into<String>) -> Self {
        Self::build(
            ModelErrorCode::ModelRateLimited,
            message,
            ModelFailureReason::RateLimited,
            ModelRetryReason::RateLimited,
            true,
        )
    }

    pub fn model_context_exceeded(message: impl Into<String>) -> Self {
        Self::build(
            ModelErrorCode::ModelContextExceeded,
            message,
            ModelFailureReason::ContextExceeded,
            ModelRetryReason::NetworkError,
            false,
        )
    }

    pub fn stream_idle_timeout(idle_ms: u64, timeout_ms: u64) -> Self {
        let mut error = Self::build(
            ModelErrorCode::ModelRequestTimeout,
            format!("Model stream stalled: no event received for {timeout_ms}ms."),
            ModelFailureReason::StreamIdleTimeout,
            ModelRetryReason::StreamIdleTimeout,
            true,
        );
        error.idle_ms = Some(idle_ms);
        error.timeout_ms = Some(timeout_ms);
        error.source = Some("network".to_string());
        error
    }

    pub fn network_error(message: impl Into<String>) -> Self {
        let mut error = Self::build(
            ModelErrorCode::ModelRequestFailed,
            message,
            ModelFailureReason::NetworkError,
            ModelRetryReason::NetworkError,
            true,
        );
        error.source = Some("network".to_string());
        error
    }

    pub fn proxy_error(message: impl Into<String>) -> Self {
        let mut error = Self::build(
            ModelErrorCode::ModelRequestFailed,
            message,
            ModelFailureReason::ProxyError,
            ModelRetryReason::NetworkError,
            true,
        );
        error.source = Some("network".to_string());
        error
    }

    pub fn tls_error(message: impl Into<String>) -> Self {
        let mut error = Self::build(
            ModelErrorCode::ModelRequestFailed,
            message,
            ModelFailureReason::TlsError,
            ModelRetryReason::NetworkError,
            false,
        );
        error.source = Some("network".to_string());
        error
    }

    pub fn stream_error(message: impl Into<String>, code: ModelErrorCode) -> Self {
        Self::build(
            code,
            message,
            ModelFailureReason::InvalidRequest,
            ModelRetryReason::NetworkError,
            false,
        )
    }

    /// Whether the upstream runner would consider this failure retryable.
    pub fn is_retryable(&self) -> bool {
        self.retryable && self.reason != ModelFailureReason::Cancelled
    }

    pub fn with_status(mut self, status_code: u16) -> Self {
        self.status_code = Some(status_code);
        self
    }

    pub fn with_retry_after_ms(mut self, retry_after_ms: Option<u64>) -> Self {
        self.retry_after_ms = retry_after_ms;
        self
    }

    pub fn with_provider_details(mut self, details: ProviderFailureDetails) -> Self {
        if self.provider_code.is_none() {
            self.provider_code = details.provider_error_code;
        }
        if self.provider_message.is_none() {
            self.provider_message = details.provider_error_message;
        }
        if self.provider_request_id.is_none() {
            self.provider_request_id = details.provider_request_id;
        }
        self
    }

    /// Redact known secret values from the user-facing message and provider
    /// message before surfacing/logging the error.
    pub fn redacted(&self, secrets: &[&str]) -> Self {
        let mut copy = self.clone();
        copy.message = redact_text(&copy.message, secrets);
        if let Some(message) = copy.provider_message.take() {
            copy.provider_message = Some(redact_text(&message, secrets));
        }
        copy.response_body_summary = copy
            .response_body_summary
            .take()
            .map(|summary| redact_json_value(&summary, secrets));
        copy
    }
}

impl fmt::Display for LlmError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}: {}", self.code, self.message)
    }
}

impl std::error::Error for LlmError {}

/// Compatibility alias matching the upstream `ClassifiedModelFailure` name.
pub type ClassifiedFailure = LlmError;

/// Extracted provider diagnostics (mirrors upstream `ProviderFailureDetails`).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProviderFailureDetails {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub provider_error_code: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub provider_error_message: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub provider_request_id: Option<String>,
}

/// Result of `read_provider_business_failure_from_body`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProviderBusinessFailure {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub provider_code: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub provider_message: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub provider_request_id: Option<String>,
    pub response_body_summary: Value,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub status_code: Option<u16>,
}

const MAX_PROVIDER_MESSAGE_CHARS: usize = 1000;
const PROVIDER_CODE_SHAPE_LEN: usize = 64;
const PROVIDER_BUSINESS_ERROR_WRAPPER_CODE: &str = "PROVIDER_BUSINESS_ERROR";

fn is_provider_code_shaped(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= PROVIDER_CODE_SHAPE_LEN
        && value
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '_' | '.' | ':' | '-'))
}

fn to_provider_code(value: Option<&Value>) -> Option<String> {
    match value {
        Some(Value::Number(number)) => number
            .as_f64()
            .filter(|value| value.is_finite())
            .map(|value| value.trunc().to_string()),
        Some(Value::String(text)) => {
            let trimmed = text.trim();
            if trimmed.is_empty() || !is_provider_code_shaped(trimmed) {
                return None;
            }
            if trimmed.eq_ignore_ascii_case(PROVIDER_BUSINESS_ERROR_WRAPPER_CODE) {
                return None;
            }
            Some(trimmed.to_string())
        }
        _ => None,
    }
}

fn is_non_zero_provider_code(code: Option<&str>) -> bool {
    let Some(code) = code else {
        return false;
    };
    let trimmed = code.trim();
    if trimmed.is_empty() {
        return false;
    }
    match trimmed.parse::<f64>() {
        Ok(number) if number.is_finite() => number != 0.0,
        _ => true,
    }
}

/// Convert a numeric provider code that happens to be an HTTP status code.
pub fn provider_code_to_status(code: &str) -> Option<u16> {
    let trimmed = code.trim();
    if trimmed.is_empty() || !trimmed.chars().all(|ch| ch.is_ascii_digit()) {
        return None;
    }
    let parsed: u32 = trimmed.parse().ok()?;
    (100..=599).contains(&parsed).then_some(parsed as u16)
}

fn normalize_provider_message(value: Option<&Value>) -> Option<String> {
    let value = value?.as_str()?;
    let normalized = value.split_whitespace().collect::<Vec<_>>().join(" ");
    if normalized.is_empty() {
        return None;
    }
    if normalized.chars().count() > MAX_PROVIDER_MESSAGE_CHARS {
        let truncated: String = normalized
            .chars()
            .take(MAX_PROVIDER_MESSAGE_CHARS)
            .collect();
        Some(format!("{truncated}..."))
    } else {
        Some(normalized)
    }
}

fn normalize_provider_id(value: Option<&Value>) -> Option<String> {
    let value = value?.as_str()?;
    let normalized = value.trim();
    if normalized.is_empty() {
        return None;
    }
    if normalized.chars().count() > MAX_PROVIDER_MESSAGE_CHARS {
        let truncated: String = normalized
            .chars()
            .take(MAX_PROVIDER_MESSAGE_CHARS)
            .collect();
        Some(format!("{truncated}..."))
    } else {
        Some(normalized.to_string())
    }
}

fn read_provider_message(record: &serde_json::Map<String, Value>) -> Option<String> {
    let error = record.get("error");
    let error_record = error.and_then(Value::as_object);
    normalize_provider_message(record.get("msg"))
        .or_else(|| normalize_provider_message(record.get("message")))
        .or_else(|| normalize_provider_message(error_record.and_then(|e| e.get("msg"))))
        .or_else(|| normalize_provider_message(error_record.and_then(|e| e.get("message"))))
        .or_else(|| normalize_provider_message(record.get("error")))
}

fn read_provider_request_id(record: &serde_json::Map<String, Value>) -> Option<String> {
    let error_record = record.get("error").and_then(Value::as_object);
    normalize_provider_id(record.get("request_id"))
        .or_else(|| normalize_provider_id(record.get("requestId")))
        .or_else(|| normalize_provider_id(record.get("id")))
        .or_else(|| normalize_provider_id(error_record.and_then(|e| e.get("request_id"))))
        .or_else(|| normalize_provider_id(error_record.and_then(|e| e.get("requestId"))))
        .or_else(|| normalize_provider_id(error_record.and_then(|e| e.get("id"))))
}

fn copy_scalar(
    source: &serde_json::Map<String, Value>,
    target: &mut serde_json::Map<String, Value>,
    key: &str,
) {
    if let Some(value) = source.get(key) {
        if matches!(
            value,
            Value::String(_) | Value::Number(_) | Value::Bool(_) | Value::Null
        ) {
            target.insert(key.to_string(), value.clone());
        }
    }
}

fn summarize_provider_business_body(record: &serde_json::Map<String, Value>) -> Value {
    let mut summary = serde_json::Map::new();
    let keys: Vec<Value> = record
        .keys()
        .take(20)
        .map(|key| Value::String(key.clone()))
        .collect();
    summary.insert("keys".to_string(), Value::Array(keys));
    for key in [
        "success",
        "code",
        "error_code",
        "msg",
        "message",
        "request_id",
        "requestId",
    ] {
        copy_scalar(record, &mut summary, key);
    }
    if let Some(error_record) = record.get("error").and_then(Value::as_object) {
        let mut error_summary = serde_json::Map::new();
        let error_keys: Vec<Value> = error_record
            .keys()
            .take(20)
            .map(|key| Value::String(key.clone()))
            .collect();
        error_summary.insert("keys".to_string(), Value::Array(error_keys));
        for key in [
            "code",
            "error_code",
            "msg",
            "message",
            "type",
            "status",
            "request_id",
            "requestId",
            "providerCode",
        ] {
            copy_scalar(error_record, &mut error_summary, key);
        }
        summary.insert("error".to_string(), Value::Object(error_summary));
    }
    Value::Object(summary)
}

/// Read a provider business failure from an arbitrary parsed JSON body.
/// Mirrors upstream detection (missing `success` or non-zero provider code).
pub fn read_provider_business_failure_from_body(body: &Value) -> Option<ProviderBusinessFailure> {
    let record = body.as_object()?;
    let error_record = record.get("error").and_then(Value::as_object);
    let provider_code = to_provider_code(record.get("providerCode"))
        .or_else(|| to_provider_code(error_record.and_then(|e| e.get("providerCode"))))
        .or_else(|| to_provider_code(record.get("error_code")))
        .or_else(|| to_provider_code(error_record.and_then(|e| e.get("error_code"))))
        .or_else(|| to_provider_code(record.get("code")))
        .or_else(|| to_provider_code(error_record.and_then(|e| e.get("code"))));
    let provider_message = read_provider_message(record);
    let failed_by_success = record.get("success") == Some(&Value::Bool(false));
    let failed_by_code = is_non_zero_provider_code(provider_code.as_deref());
    if !failed_by_success && !failed_by_code {
        return None;
    }
    Some(ProviderBusinessFailure {
        status_code: provider_code.as_deref().and_then(provider_code_to_status),
        provider_code,
        provider_message,
        provider_request_id: read_provider_request_id(record),
        response_body_summary: summarize_provider_business_body(record),
    })
}

/// Read a provider error message without requiring the body to be a business
/// failure (e.g. OpenCode `{type:"error",error:{type,message}}` and Google
/// `{error:{code,status,message}}`).
pub fn extract_provider_details_from_body(body: &Value) -> ProviderFailureDetails {
    let Some(record) = body.as_object() else {
        return ProviderFailureDetails::default();
    };
    let provider_message = read_provider_message(record);
    let provider_request_id = read_provider_request_id(record);
    let nested_code = extract_nested_provider_code(body);
    ProviderFailureDetails {
        provider_error_code: nested_code,
        provider_error_message: provider_message,
        provider_request_id,
    }
}

#[derive(Debug, Clone, Copy)]
struct BusinessCodeMapping {
    code: ModelErrorCode,
    reason: ModelFailureReason,
    retry_reason: ModelRetryReason,
    retryable: bool,
}

/// Exact upstream provider business-code mapping table.
pub fn get_provider_business_code_mapping(
    provider_code: &str,
) -> Option<(ModelErrorCode, ModelFailureReason, ModelRetryReason, bool)> {
    let mapping = lookup_business_code(provider_code)?;
    Some((
        mapping.code,
        mapping.reason,
        mapping.retry_reason,
        mapping.retryable,
    ))
}

fn lookup_business_code(provider_code: &str) -> Option<BusinessCodeMapping> {
    let trimmed = provider_code.trim();
    let normalized = trimmed.to_ascii_lowercase();
    // Numeric / identifier codes in the upstream map are case-sensitive for
    // numerics and lowercase for the identifier aliases; accept the exact code
    // first, then the lowercase form for alphabetic aliases.
    let key = if trimmed.chars().all(|ch| ch.is_ascii_digit()) {
        trimmed
    } else {
        normalized.as_str()
    };

    let server_error = BusinessCodeMapping {
        code: ModelErrorCode::ModelRequestFailed,
        reason: ModelFailureReason::ServerError,
        retry_reason: ModelRetryReason::ServerError,
        retryable: true,
    };
    let rate_limited_retryable = BusinessCodeMapping {
        code: ModelErrorCode::ModelRateLimited,
        reason: ModelFailureReason::RateLimited,
        retry_reason: ModelRetryReason::RateLimited,
        retryable: true,
    };
    let rate_limited_terminal = BusinessCodeMapping {
        retryable: false,
        ..rate_limited_retryable
    };
    let business_terminal = BusinessCodeMapping {
        code: ModelErrorCode::ModelRequestFailed,
        reason: ModelFailureReason::Unknown,
        retry_reason: ModelRetryReason::NetworkError,
        retryable: false,
    };
    let overload_retryable = BusinessCodeMapping {
        code: ModelErrorCode::ModelRequestFailed,
        reason: ModelFailureReason::ProviderOverloaded,
        retry_reason: ModelRetryReason::ProviderOverloaded,
        retryable: true,
    };
    let invalid_request = BusinessCodeMapping {
        code: ModelErrorCode::InvalidModelRequest,
        reason: ModelFailureReason::InvalidRequest,
        retry_reason: ModelRetryReason::NetworkError,
        retryable: false,
    };

    let mapping = match key {
        "500" => server_error,
        "1006" => BusinessCodeMapping {
            code: ModelErrorCode::ProviderNotConfigured,
            reason: ModelFailureReason::AuthFailed,
            retry_reason: ModelRetryReason::AuthRefresh,
            retryable: false,
        },
        "1005" => BusinessCodeMapping {
            code: ModelErrorCode::ModelRequestFailed,
            reason: ModelFailureReason::InvalidRequest,
            retry_reason: ModelRetryReason::NetworkError,
            retryable: false,
        },
        "3006" => BusinessCodeMapping {
            code: ModelErrorCode::ModelNotFound,
            reason: ModelFailureReason::InvalidRequest,
            retry_reason: ModelRetryReason::NetworkError,
            retryable: false,
        },
        "3001" => invalid_request,
        "3007" => BusinessCodeMapping {
            code: ModelErrorCode::InvalidModelRequest,
            reason: ModelFailureReason::AuthFailed,
            retry_reason: ModelRetryReason::AuthRefresh,
            retryable: false,
        },
        "3008" | "3009" | "3010" => rate_limited_terminal,
        "1120" | "1230" | "2007" => server_error,
        "1234" => BusinessCodeMapping {
            code: ModelErrorCode::ModelRequestFailed,
            reason: ModelFailureReason::NetworkError,
            retry_reason: ModelRetryReason::NetworkError,
            retryable: true,
        },
        "1261" => BusinessCodeMapping {
            code: ModelErrorCode::ModelContextExceeded,
            reason: ModelFailureReason::ContextExceeded,
            retry_reason: ModelRetryReason::NetworkError,
            retryable: false,
        },
        "1113" | "1309" | "1311" => business_terminal,
        "1302" | "1303" | "1305" | "3002" => rate_limited_retryable,
        "1304" | "1308" | "1310" | "1313" => rate_limited_terminal,
        "1312" => overload_retryable,
        "1008" | "1314" | "1315" => business_terminal,
        "2056"
        | "20097"
        | "1316"
        | "1317"
        | "1318"
        | "1319"
        | "1320"
        | "1321"
        | "insufficient_quota"
        | "credit_balance_exhausted"
        | "organization_spend_limit_exceeded"
        | "project_spend_limit_exceeded"
        | "organization_usage_limit_exceeded"
        | "exceeded_current_quota_error" => rate_limited_terminal,
        "rate_limit_reached_error" | "rate_limit_error" => rate_limited_retryable,
        "engine_overloaded_error" | "overloaded_error" => overload_retryable,
        _ => return None,
    };
    Some(mapping)
}

fn normalize_provider_code_for_mapping(value: Option<&str>) -> Option<String> {
    let trimmed = value?.trim();
    if trimmed.is_empty() || !is_provider_code_shaped(trimmed) {
        return None;
    }
    if trimmed.eq_ignore_ascii_case(PROVIDER_BUSINESS_ERROR_WRAPPER_CODE) {
        return None;
    }
    Some(trimmed.to_string())
}

fn collect_nested_records(value: &Value) -> Vec<&serde_json::Map<String, Value>> {
    let mut result = Vec::new();
    let mut queue: Vec<&Value> = vec![value];
    while let Some(current) = queue.pop() {
        match current {
            Value::Object(record) => {
                result.push(record);
                for nested in record.values() {
                    if nested.is_object() || nested.is_array() {
                        queue.push(nested);
                    }
                }
            }
            Value::Array(items) => {
                for nested in items {
                    if nested.is_object() || nested.is_array() {
                        queue.push(nested);
                    }
                }
            }
            _ => {}
        }
    }
    result
}

fn first_normalized_record_value(
    records: &[&serde_json::Map<String, Value>],
    key: &str,
) -> Option<String> {
    for record in records {
        if let Some(code) = to_provider_code(record.get(key)) {
            return Some(code);
        }
    }
    None
}

fn read_bigmodel_bracketed_provider_code(value: Option<&Value>) -> Option<String> {
    let text = value?.as_str()?.trim();
    // /^\[(\d{4})\](?=\[)/
    let bytes = text.as_bytes();
    if bytes.len() >= 6
        && bytes[0] == b'['
        && bytes[5] == b']'
        && bytes[6..].first() == Some(&b'[')
        && bytes[1..5].iter().all(|b| b.is_ascii_digit())
    {
        return Some(text[1..5].to_string());
    }
    None
}

fn extract_nested_provider_code(value: &Value) -> Option<String> {
    let records = collect_nested_records(value);
    first_normalized_record_value(&records, "providerCode")
        .or_else(|| first_normalized_record_value(&records, "error_code"))
        .or_else(|| first_normalized_record_value(&records, "code"))
        .or_else(|| {
            for record in &records {
                if let Some(code) = read_bigmodel_bracketed_provider_code(record.get("message")) {
                    return Some(code);
                }
                if let Some(code) =
                    read_bigmodel_bracketed_provider_code(record.get("providerMessage"))
                {
                    return Some(code);
                }
            }
            None
        })
}

fn extract_nested_status_code(value: &Value) -> Option<u16> {
    let records = collect_nested_records(value);
    for key in ["statusCode", "status", "responseStatus"] {
        for record in &records {
            if let Some(number) = record.get(key).and_then(Value::as_u64) {
                if (400..=599).contains(&number) {
                    return Some(number as u16);
                }
            }
        }
    }
    None
}

fn normalize_http_status(value: Option<u16>) -> Option<u16> {
    value.filter(|status| (400..=599).contains(status))
}

fn is_context_exceeded_code(value: Option<&str>) -> bool {
    let Some(value) = value else {
        return false;
    };
    matches!(
        value.to_ascii_lowercase().as_str(),
        "context_length_exceeded"
            | "context_window_exceeded"
            | "model_context_exceeded"
            | "model_context_window_exceeded"
    )
}

/// Upstream `isContextExceededMessage` phrase matching (case-insensitive).
pub fn is_context_exceeded_message(message: &str) -> bool {
    let message = message.to_ascii_lowercase();
    if message.is_empty() {
        return false;
    }
    message == "model_context_window_exceeded"
        || (message.contains("context") && message.contains("exceed"))
        || (message.contains("maximum context length")
            && message.contains("tokens")
            && (message.contains("requested") || message.contains("resulted")))
        || message.contains("prompt is too long")
        || (message.contains("input token count")
            && message.contains("exceed")
            && message.contains("maximum number of tokens allowed"))
        || message.contains("range of input length should be")
        || (message.contains("total message token length")
            && message.contains("exceed")
            && message.contains("model limit"))
}

fn is_context_exceeded_signal(
    code: Option<&str>,
    provider_code: Option<&str>,
    message: Option<&str>,
) -> bool {
    is_context_exceeded_code(code)
        || is_context_exceeded_code(provider_code)
        || message.map(is_context_exceeded_message).unwrap_or(false)
}

fn business_timeout_codes() -> &'static [&'static str] {
    // Timeout-shaped provider codes surfaced through AI SDK / ProviderBusinessError.
    &[
        "ETIMEDOUT",
        "ETIMEOUT",
        "UND_ERR_CONNECT_TIMEOUT",
        "UND_ERR_HEADERS_TIMEOUT",
        "UND_ERR_BODY_TIMEOUT",
        "timeout_error",
        "timeouterror",
    ]
}

fn is_timeout_code(code: Option<&str>, status: Option<u16>) -> bool {
    if status == Some(408) {
        return true;
    }
    let Some(code) = code else {
        return false;
    };
    let upper = code.to_ascii_uppercase();
    business_timeout_codes()
        .iter()
        .any(|candidate| candidate.eq_ignore_ascii_case(&upper))
        || code.eq_ignore_ascii_case("timeout_error")
}

fn is_business_network_code(provider_code: Option<&str>) -> bool {
    let Some(code) = provider_code else {
        return false;
    };
    let upper = code.to_ascii_uppercase();
    let upstream_network = [
        "ECONNRESET",
        "ECONNREFUSED",
        "EAI_AGAIN",
        "ENOTFOUND",
        "ENETUNREACH",
        "EHOSTUNREACH",
        "UND_ERR_SOCKET",
        "UND_ERR_CONNECT_TIMEOUT",
    ];
    upstream_network.iter().any(|candidate| upper == *candidate)
        || code == "1234"
        || code.eq_ignore_ascii_case("network_error")
        || code.eq_ignore_ascii_case("network_error_retryable")
}

fn is_internal_network_failure(summary: Option<&Value>, provider_message: Option<&str>) -> bool {
    let error = summary.and_then(|summary| summary.get("error"));
    let error_type = error
        .and_then(|error| error.get("type"))
        .and_then(Value::as_str)
        .map(|value| value.trim().to_ascii_lowercase());
    if error_type.as_deref() != Some("api_error") {
        return false;
    }
    let messages = [
        provider_message.map(|value| value.trim().to_ascii_lowercase()),
        error
            .and_then(|error| error.get("message"))
            .and_then(Value::as_str)
            .map(|value| value.trim().to_ascii_lowercase()),
    ];
    messages.into_iter().flatten().any(|message| {
        matches!(
            message.as_str(),
            "500 internal network error" | "internal network error" | "internal network failure"
        )
    })
}

fn classify_from_business(
    failure: &ProviderBusinessFailure,
    status_code: Option<u16>,
    retry_after_ms: Option<u64>,
) -> LlmError {
    let provider_code = normalize_provider_code_for_mapping(failure.provider_code.as_deref())
        .or_else(|| extract_nested_provider_code(&failure.response_body_summary));
    let effective_status = normalize_http_status(status_code)
        .or_else(|| {
            failure
                .provider_code
                .as_deref()
                .and_then(provider_code_to_status)
        })
        .or_else(|| extract_nested_status_code(&failure.response_body_summary))
        .or(failure.status_code);
    let provider_message = failure
        .provider_message
        .clone()
        .or_else(|| {
            failure
                .response_body_summary
                .get("error")
                .and_then(|error| error.get("message"))
                .and_then(Value::as_str)
                .map(|text| text.trim().replace(char::is_whitespace, " "))
                .filter(|text| !text.is_empty())
        })
        .unwrap_or_else(|| "Provider returned a business error.".to_string());

    if let Some(code) = provider_code.as_deref() {
        if let Some(mapping) = lookup_business_code(code) {
            let mut error = LlmError::build(
                mapping.code,
                provider_message.clone(),
                mapping.reason,
                mapping.retry_reason,
                mapping.retryable,
            );
            error.status_code = effective_status;
            error.provider_code = Some(code.to_string());
            error.provider_message = failure.provider_message.clone();
            error.provider_request_id = failure.provider_request_id.clone();
            error.response_body_summary = Some(failure.response_body_summary.clone());
            error.retry_after_ms = retry_after_ms;
            error.source = Some("provider".to_string());
            return error;
        }
    }

    let context_exceeded =
        is_context_exceeded_signal(None, provider_code.as_deref(), Some(&provider_message));
    if context_exceeded {
        let mut error = LlmError::build(
            ModelErrorCode::ModelContextExceeded,
            "Model request exceeded the provider context window.",
            ModelFailureReason::ContextExceeded,
            ModelRetryReason::NetworkError,
            false,
        );
        error.status_code = effective_status;
        error.provider_code = provider_code.clone();
        error.provider_message = Some(provider_message);
        error.provider_request_id = failure.provider_request_id.clone();
        error.response_body_summary = Some(failure.response_body_summary.clone());
        error.retry_after_ms = retry_after_ms;
        error.source = Some("provider".to_string());
        return error;
    }

    if is_timeout_code(provider_code.as_deref(), effective_status)
        || is_timeout_code(failure.provider_code.as_deref(), effective_status)
    {
        let mut error = LlmError::build(
            ModelErrorCode::ModelRequestTimeout,
            provider_message.clone(),
            ModelFailureReason::Timeout,
            ModelRetryReason::Timeout,
            true,
        );
        error.status_code = effective_status;
        error.provider_code = provider_code.clone();
        error.provider_message = Some(provider_message);
        error.provider_request_id = failure.provider_request_id.clone();
        error.response_body_summary = Some(failure.response_body_summary.clone());
        error.retry_after_ms = retry_after_ms;
        error.source = Some("provider".to_string());
        return error;
    }

    let retry_reason = if effective_status
        .map(|status| status >= 500)
        .unwrap_or(false)
    {
        ModelRetryReason::ServerError
    } else {
        ModelRetryReason::NetworkError
    };

    let (code, reason, retry_reason, retryable) = match effective_status {
        Some(401) | Some(403) => (
            ModelErrorCode::ProviderNotConfigured,
            ModelFailureReason::AuthFailed,
            ModelRetryReason::AuthRefresh,
            false,
        ),
        Some(404) => (
            ModelErrorCode::ModelNotFound,
            ModelFailureReason::InvalidRequest,
            ModelRetryReason::NetworkError,
            false,
        ),
        Some(400) | Some(422) => (
            ModelErrorCode::InvalidModelRequest,
            ModelFailureReason::InvalidRequest,
            ModelRetryReason::NetworkError,
            false,
        ),
        Some(429) => (
            ModelErrorCode::ModelRateLimited,
            ModelFailureReason::RateLimited,
            ModelRetryReason::RateLimited,
            true,
        ),
        Some(status) if status >= 500 => (
            ModelErrorCode::ModelRequestFailed,
            ModelFailureReason::ServerError,
            retry_reason,
            true,
        ),
        _ if is_business_network_code(provider_code.as_deref())
            || is_business_network_code(failure.provider_code.as_deref())
            || is_internal_network_failure(
                Some(&failure.response_body_summary),
                Some(&provider_message),
            ) =>
        {
            (
                ModelErrorCode::ModelRequestFailed,
                ModelFailureReason::NetworkError,
                ModelRetryReason::NetworkError,
                true,
            )
        }
        _ => (
            ModelErrorCode::ModelRequestFailed,
            ModelFailureReason::Unknown,
            retry_reason,
            false,
        ),
    };

    let mut error = LlmError::build(
        code,
        provider_message.clone(),
        reason,
        retry_reason,
        retryable,
    );
    error.status_code = effective_status;
    error.provider_code = provider_code;
    error.provider_message = Some(provider_message);
    error.provider_request_id = failure.provider_request_id.clone();
    error.response_body_summary = Some(failure.response_body_summary.clone());
    error.retry_after_ms = retry_after_ms;
    error.source = Some("provider".to_string());
    error
}

/// Classify a provider business failure payload the way upstream
/// `classifyProviderBusinessFailure` does.
pub fn classify_provider_business_failure(
    failure: &ProviderBusinessFailure,
    status_code: Option<u16>,
    retry_after_ms: Option<u64>,
) -> LlmError {
    classify_from_business(failure, status_code, retry_after_ms)
}

/// Normalize an HTTP error response (status, headers, parsed or raw body).
///
/// Order matches upstream:
/// 1. business body detection and mapping;
/// 2. generic status branches (408/429/529/401/403/400/422/5xx),
///    with context-exceeded phrase detection on 400/422.
pub fn classify_http_error(
    status: u16,
    headers: &BTreeMap<String, String>,
    body: Option<&Value>,
) -> LlmError {
    let retry_after_ms = parse_retry_after_ms(headers);
    if let Some(body) = body {
        let business_failure = read_provider_business_failure_from_body(body);
        if let Some(failure) = business_failure {
            let mut error = classify_from_business(&failure, Some(status), retry_after_ms);
            let details = extract_provider_details_from_body(body);
            error = error.with_provider_details(details);
            return error;
        }
        let details = extract_provider_details_from_body(body);
        let message_text = details
            .provider_error_message
            .clone()
            .unwrap_or_else(|| body.to_string());
        let context_exceeded = is_context_exceeded_signal(
            None,
            details.provider_error_code.as_deref(),
            Some(&message_text),
        );
        let mut error = classify_status_without_business(
            status,
            retry_after_ms,
            details.provider_error_message.as_deref(),
            context_exceeded,
        );
        error = error.with_provider_details(details);
        return error;
    }
    classify_status_without_business(status, retry_after_ms, None, false)
}

fn classify_status_without_business(
    status: u16,
    retry_after_ms: Option<u64>,
    provider_message: Option<&str>,
    context_exceeded: bool,
) -> LlmError {
    let mut error = match status {
        408 => LlmError::build(
            ModelErrorCode::ModelRequestTimeout,
            "Model request timed out.",
            ModelFailureReason::Timeout,
            ModelRetryReason::Timeout,
            true,
        ),
        429 => LlmError::build(
            ModelErrorCode::ModelRateLimited,
            "Provider rate limited the model request.",
            ModelFailureReason::RateLimited,
            ModelRetryReason::RateLimited,
            true,
        ),
        529 => LlmError::build(
            ModelErrorCode::ModelRequestFailed,
            "Provider is overloaded.",
            ModelFailureReason::ProviderOverloaded,
            ModelRetryReason::ProviderOverloaded,
            true,
        ),
        401 | 403 => LlmError::build(
            ModelErrorCode::ProviderNotConfigured,
            "Provider authentication failed.",
            ModelFailureReason::AuthFailed,
            ModelRetryReason::AuthRefresh,
            false,
        ),
        400 | 422 => {
            if context_exceeded {
                LlmError::build(
                    ModelErrorCode::ModelContextExceeded,
                    "Model request exceeded the provider context window.",
                    ModelFailureReason::ContextExceeded,
                    ModelRetryReason::NetworkError,
                    false,
                )
            } else {
                LlmError::build(
                    ModelErrorCode::InvalidModelRequest,
                    "Provider rejected the model request.",
                    ModelFailureReason::InvalidRequest,
                    ModelRetryReason::NetworkError,
                    false,
                )
            }
        }
        status if status >= 500 => LlmError::build(
            ModelErrorCode::ModelRequestFailed,
            "Provider returned a server error.",
            ModelFailureReason::ServerError,
            ModelRetryReason::ServerError,
            true,
        ),
        _ => LlmError::build(
            ModelErrorCode::ModelRequestFailed,
            "Model request failed.",
            ModelFailureReason::Unknown,
            ModelRetryReason::NetworkError,
            false,
        ),
    };
    error.status_code = Some(status);
    error.retry_after_ms = retry_after_ms;
    error.provider_message = provider_message.map(|message| {
        let normalized = message.split_whitespace().collect::<Vec<_>>().join(" ");
        if normalized.chars().count() > MAX_PROVIDER_MESSAGE_CHARS {
            let truncated: String = normalized
                .chars()
                .take(MAX_PROVIDER_MESSAGE_CHARS)
                .collect();
            format!("{truncated}...")
        } else {
            normalized
        }
    });
    if let Some(message) = provider_message {
        // Surface provider diagnostics for end users; upstream exposes the raw
        // provider message in the error context and (for business bodies) in
        // the top-level error message.
        if !message.trim().is_empty() {
            error.message = message.trim().to_string();
        }
    }
    error.source = Some("provider".to_string());
    error
}

/// Which error bodies count as provider business errors in an HTTP status
/// response (upstream `responseMayContainBusinessJson`):
/// non-2xx always, 2xx JSON, or small non-SSE responses.
pub fn response_may_contain_business_json(
    status: u16,
    content_type: Option<&str>,
    content_length: Option<u64>,
) -> bool {
    if !(200..300).contains(&status) {
        return true;
    }
    let content_type = content_type.unwrap_or("").to_ascii_lowercase();
    if content_type.contains("event-stream") {
        return false;
    }
    if content_type.contains("json") {
        return true;
    }
    matches!(content_length, Some(length) if length <= 64_000)
}

/// Parse Retry-After headers exactly like upstream `parseRetryAfterMs`:
/// `x-should-retry: false|0` suppresses the value; `retry-after-ms` wins;
/// otherwise `retry-after` accepts seconds or an HTTP date.
pub fn parse_retry_after_ms(headers: &BTreeMap<String, String>) -> Option<u64> {
    fn header<'a>(headers: &'a BTreeMap<String, String>, name: &str) -> Option<&'a str> {
        headers
            .iter()
            .find(|(key, _)| key.eq_ignore_ascii_case(name))
            .map(|(_, value)| value.as_str())
    }
    let should_retry =
        header(headers, "x-should-retry").map(|value| value.trim().to_ascii_lowercase());
    if matches!(should_retry.as_deref(), Some("false") | Some("0")) {
        return None;
    }
    if let Some(value) = header(headers, "retry-after-ms") {
        if let Ok(parsed) = value.trim().parse::<f64>() {
            if parsed.is_finite() {
                return Some(parsed.max(0.0).round() as u64);
            }
        }
    }
    let value = header(headers, "retry-after")?.trim();
    if value.is_empty() {
        return None;
    }
    if let Ok(seconds) = value.parse::<f64>() {
        if seconds.is_finite() {
            return Some((seconds.max(0.0) * 1000.0).round() as u64);
        }
    }
    parse_http_date_ms(value)
}

fn parse_http_date_ms(value: &str) -> Option<u64> {
    if let Ok(parsed) = DateTime::parse_from_rfc2822(value) {
        return relative_ms(parsed.with_timezone(&Utc));
    }
    if let Ok(parsed) = DateTime::parse_from_rfc3339(value) {
        return relative_ms(parsed.with_timezone(&Utc));
    }
    // IMF-fixdate / RFC 850 / asctime formats.
    let formats = [
        "%a, %d %b %Y %H:%M:%S GMT",
        "%A, %d-%b-%y %H:%M:%S GMT",
        "%a %b %e %H:%M:%S %Y",
    ];
    for format in formats {
        if let Ok(naive) = NaiveDateTime::parse_from_str(value, format) {
            if let Some(utc) = Utc.from_local_datetime(&naive).single() {
                return relative_ms(utc);
            }
        }
    }
    // `Date.parse` accepts forms like "Sun, 06 Nov 1994 08:49:37 GMT".
    chrono::DateTime::parse_from_str(value, "%a, %d %b %Y %H:%M:%S %z")
        .ok()
        .and_then(|parsed| relative_ms(parsed.with_timezone(&Utc)))
}

fn relative_ms(timestamp: DateTime<Utc>) -> Option<u64> {
    let now = Utc::now();
    let delta = timestamp.signed_duration_since(now).num_milliseconds();
    if delta >= 0 {
        Some(delta as u64)
    } else {
        Some(0)
    }
}

/// Upstream `ProviderBusinessError` classification when only a provider
/// business error (including nested summary/code) is available.
pub fn classify_provider_business_error_payload(
    provider_code: Option<&str>,
    provider_message: Option<&str>,
    provider_request_id: Option<&str>,
    response_body_summary: Option<&Value>,
    status_code: Option<u16>,
    response_headers: Option<&BTreeMap<String, String>>,
) -> LlmError {
    let empty_headers = BTreeMap::new();
    let retry_after_ms = parse_retry_after_ms(response_headers.unwrap_or(&empty_headers));
    let failure = ProviderBusinessFailure {
        provider_code: normalize_provider_code_for_mapping(provider_code),
        provider_message: provider_message.map(|message| message.to_string()),
        provider_request_id: provider_request_id.map(|id| id.to_string()),
        response_body_summary: response_body_summary
            .cloned()
            .unwrap_or_else(|| Value::Object(serde_json::Map::new())),
        status_code,
    };
    classify_from_business(&failure, status_code, retry_after_ms)
}

/// Redact sensitive HTTP header values for diagnostics and logs. Names are
/// matched case-insensitively.
pub fn redact_headers(headers: &BTreeMap<String, String>) -> BTreeMap<String, String> {
    headers
        .iter()
        .map(|(name, value)| {
            let lower = name.to_ascii_lowercase();
            let sensitive = lower == "authorization"
                || lower == "proxy-authorization"
                || lower == "cookie"
                || lower == "set-cookie"
                || lower.contains("api-key")
                || lower.contains("apikey")
                || lower.contains("token")
                || lower.contains("secret")
                || lower == "x-goog-api-key"
                || lower == "x-api-key";
            if sensitive {
                (name.clone(), "[redacted]".to_string())
            } else {
                (name.clone(), value.clone())
            }
        })
        .collect()
}

/// Remove obvious bearer tokens/API keys from a message and replace any
/// caller-provided secret values.
pub fn sanitize_error_message(message: &str) -> String {
    let mut sanitized = message.to_string();
    // Collapse CR/LF into spaces so one-line logs/UI remain intact.
    sanitized = sanitized.replace(['\r', '\n'], " ");
    let patterns = [
        r"(?i)\bbearer\s+[A-Za-z0-9._~+/=-]{4,}",
        r"(?i)\b(?:sk|pk|rk|ghp|gho|github_pat|xoxb|xoxp)[-_][A-Za-z0-9_-]{8,}",
    ];
    for pattern in patterns {
        if let Ok(regex) = regex::Regex::new(pattern) {
            let replacement = if pattern.contains("bearer") {
                "Bearer [redacted]"
            } else {
                "[redacted]"
            };
            sanitized = regex.replace_all(&sanitized, replacement).into_owned();
        }
    }
    sanitized
}

/// Replace all given secret literals with `[redacted]` and scrub common token
/// shapes. Intended for error messages/log fields, never for normal text.
pub fn redact_text(text: &str, secrets: &[&str]) -> String {
    let mut result = text.to_string();
    for secret in secrets {
        if secret.is_empty() {
            continue;
        }
        result = result.replace(secret, "[redacted]");
    }
    sanitize_error_message(&result)
}

fn redact_json_value(value: &Value, secrets: &[&str]) -> Value {
    match value {
        Value::String(text) => Value::String(redact_text(text, secrets)),
        Value::Array(items) => Value::Array(
            items
                .iter()
                .map(|item| redact_json_value(item, secrets))
                .collect(),
        ),
        Value::Object(map) => Value::Object(
            map.iter()
                .map(|(key, entry)| (key.clone(), redact_json_value(entry, secrets)))
                .collect(),
        ),
        other => other.clone(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn maps_business_codes_like_upstream() {
        let body = serde_json::json!({
            "success": false,
            "code": "1302",
            "msg": "rate limited",
            "request_id": "req_1"
        });
        let error = classify_http_error(400, &BTreeMap::new(), Some(&body));
        assert_eq!(error.code, ModelErrorCode::ModelRateLimited);
        assert_eq!(error.reason, ModelFailureReason::RateLimited);
        assert!(error.retryable);
        assert_eq!(error.provider_code.as_deref(), Some("1302"));
        assert_eq!(error.provider_request_id.as_deref(), Some("req_1"));
        assert_eq!(error.message, "rate limited");
    }

    #[test]
    fn terminal_quota_codes_are_not_retried() {
        let body =
            serde_json::json!({ "error": { "code": "insufficient_quota", "message": "quota" } });
        let error = classify_http_error(429, &BTreeMap::new(), Some(&body));
        assert_eq!(error.code, ModelErrorCode::ModelRateLimited);
        assert!(!error.retryable);
    }

    #[test]
    fn detects_context_exceeded_phrases() {
        let body = serde_json::json!({
            "error": { "message": "This model's maximum context length is 128000 tokens. However, you requested 200000 tokens." }
        });
        let error = classify_http_error(400, &BTreeMap::new(), Some(&body));
        assert_eq!(error.code, ModelErrorCode::ModelContextExceeded);
        assert!(!error.retryable);
    }

    #[test]
    fn retry_after_prefers_ms_and_respects_x_should_retry() {
        let mut headers = BTreeMap::new();
        headers.insert("Retry-After".into(), "1.5".into());
        headers.insert("retry-after-ms".into(), "250".into());
        assert_eq!(parse_retry_after_ms(&headers), Some(250));
        headers.insert("x-should-retry".into(), "false".into());
        assert_eq!(parse_retry_after_ms(&headers), None);
    }

    #[test]
    fn normalizes_and_truncates_provider_message() {
        let long = "a".repeat(1200);
        let body = serde_json::json!({ "success": false, "message": long });
        let error = classify_http_error(500, &BTreeMap::new(), Some(&body));
        assert_eq!(error.message.chars().count(), 1003);
        assert!(error.message.ends_with("..."));
    }

    #[test]
    fn redacts_sensitive_headers_and_secrets() {
        let mut headers = BTreeMap::new();
        headers.insert("Authorization".into(), "Bearer abcdef".into());
        headers.insert("X-Api-Key".into(), "secret".into());
        headers.insert("Retry-After".into(), "1".into());
        let redacted = redact_headers(&headers);
        assert_eq!(redacted.get("Authorization").unwrap(), "[redacted]");
        assert_eq!(redacted.get("X-Api-Key").unwrap(), "[redacted]");
        assert_eq!(redacted.get("Retry-After").unwrap(), "1");
        assert_eq!(
            redact_text("key=super-secret-value", &["super-secret-value"]),
            "key=[redacted]"
        );
        assert_eq!(
            sanitize_error_message("failed Bearer sk-abcdefghijkl"),
            "failed Bearer [redacted]"
        );
    }
}
