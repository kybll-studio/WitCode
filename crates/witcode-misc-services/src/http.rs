//! Shared HTTP helpers for the misc services (reqwest based).

// Shared proxy settings / HTTP client construction (single source under
// `witcode-settings`), reachable as `witcode_misc_services::http::proxy`.
#[path = "../../witcode-settings/src/proxy.rs"]
pub mod proxy;

use std::time::Duration;

use reqwest::header::{HeaderMap, HeaderName, HeaderValue};
use reqwest::{Client, Method, StatusCode};
use serde_json::Value as Json;
use witcode_rpc::Value;

use crate::error::{ServiceError, ServiceResult};

pub use proxy::{
    apply_proxy, build_http_client, load_proxy_settings_from_env, load_proxy_settings_from_files,
    HttpClientSlot, ProxyConfigError, ProxyConfigErrorKind, ProxySettings,
};

pub const WITCODE_VERSION: &str = "4.2.0";

const DIAGNOSTIC_RESPONSE_HEADER_NAMES: [&str; 4] =
    ["x-request-id", "x-trace-id", "x-span-id", "retry-after"];

/// Builds a reqwest client that never follows redirects (upstream requests use
/// `redirect: "error"` / manual redirect handling) and never stores cookies,
/// with explicit proxy settings applied.
pub fn no_redirect_http_client_with_settings(
    settings: &ProxySettings,
) -> Result<Client, ProxyConfigError> {
    build_http_client(settings, false, |builder| {
        builder
            .user_agent(format!("WitCode/{WITCODE_VERSION}"))
            .redirect(reqwest::redirect::Policy::none())
    })
}

/// Builds the no-redirect client from persisted proxy settings.
pub fn load_no_redirect_http_client() -> Result<Client, ProxyConfigError> {
    let settings = load_proxy_settings_from_env()?;
    no_redirect_http_client_with_settings(&settings)
}

/// Default no-redirect client slot. Service constructors stay infallible and
/// keep a configuration error here, surfacing it on every outbound request
/// instead of silently falling back to a direct client.
pub fn no_redirect_http_client() -> HttpClientSlot {
    HttpClientSlot::from_result(load_no_redirect_http_client())
}

pub(crate) fn slot_client(slot: &HttpClientSlot) -> ServiceResult<&Client> {
    slot.client()
        .map_err(|error| ServiceError::named("ProxyConfigError", error.to_string()))
}

/// Diagnostic response headers collected for error payloads.
pub fn diagnostic_response_headers(headers: &HeaderMap) -> Vec<(String, String)> {
    let mut result = Vec::new();
    for name in DIAGNOSTIC_RESPONSE_HEADER_NAMES {
        if let Some(value) = headers.get(name).and_then(|value| value.to_str().ok()) {
            let trimmed = value.trim();
            if !trimmed.is_empty() {
                result.push((name.to_owned(), trimmed.to_owned()));
            }
        }
    }
    result
}

pub fn diagnostic_headers_value(headers: &HeaderMap) -> Option<Value> {
    let collected = diagnostic_response_headers(headers);
    if collected.is_empty() {
        return None;
    }
    Some(Value::Object(
        collected
            .into_iter()
            .map(|(key, value)| (key, Value::String(value)))
            .collect(),
    ))
}

fn resolve_error_message(status: StatusCode, body: &str) -> String {
    let trimmed = body.trim();
    if trimmed.is_empty() {
        return format!("HTTP {}", status.as_u16());
    }
    if let Ok(parsed) = serde_json::from_str::<Json>(trimmed) {
        for key in ["error", "message", "msg", "detail"] {
            if let Some(text) = parsed.get(key).and_then(Json::as_str) {
                let message = text.trim();
                if !message.is_empty() {
                    return message.to_owned();
                }
            }
        }
    }
    trimmed.to_owned()
}

pub fn apply_headers(
    mut request: reqwest::RequestBuilder,
    headers: &[(String, String)],
) -> reqwest::RequestBuilder {
    for (name, value) in headers {
        if let (Ok(header_name), Ok(header_value)) = (
            HeaderName::from_bytes(name.as_bytes()),
            HeaderValue::from_str(value),
        ) {
            request = request.header(header_name, header_value);
        }
    }
    request
}

/// Sends an HTTP request and reads the body as JSON, mirroring upstream
/// `readApiJson` (non-2xx -> `ApiError` with diagnostic headers).
pub async fn read_api_json(
    client: &Client,
    method: Method,
    url: &str,
    headers: &[(String, String)],
    body: Option<&Json>,
    timeout: Duration,
) -> ServiceResult<Json> {
    let mut request = client.request(method, url).timeout(timeout);
    request = apply_headers(request, headers);
    if let Some(body) = body {
        request = request.json(body);
    }
    let response = request
        .send()
        .await
        .map_err(|error| ServiceError::new(error.to_string()))?;
    let status = response.status();
    let response_headers = response.headers().clone();
    let body_text = response
        .text()
        .await
        .map_err(|error| ServiceError::new(error.to_string()))?;
    if !status.is_success() {
        let message = resolve_error_message(status, &body_text);
        let mut error = ServiceError::named("ApiError", message).with_status(status.as_u16());
        if let Some(details) = diagnostic_headers_value(&response_headers) {
            error = error.with_details(details);
        }
        return Err(error);
    }
    serde_json::from_str::<Json>(&body_text).map_err(|error| {
        let mut api_error =
            ServiceError::named("ApiError", error.to_string()).with_status(status.as_u16());
        if let Some(details) = diagnostic_headers_value(&response_headers) {
            api_error = api_error.with_details(details);
        }
        api_error
    })
}
