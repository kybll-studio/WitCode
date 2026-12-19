//! Shared HTTP helpers for the client services (reqwest based).
//!
//! Default clients apply the persisted `httpProxy` / `httpProxyNoProxy` /
//! `httpProxyCaCertPath` settings through the shared proxy module. Construction
//! failures (invalid proxy URL, unsupported scheme, unreadable/invalid CA
//! certificate) are kept in a slot and returned as explicit `ProxyConfigError`
//! service errors on outbound requests instead of falling back to direct access.

use std::time::Duration;

use reqwest::header::{HeaderMap, HeaderName, HeaderValue};
use reqwest::{Client, Method, Response, StatusCode};
use serde_json::Value as Json;
use witcode_storage::paths::WitcodePaths;

use crate::error::{ServiceError, ServiceResult};

pub use crate::proxy::{
    apply_proxy, build_http_client, load_proxy_settings_from_files, HttpClientSlot,
    ProxyConfigError, ProxyConfigErrorKind, ProxySettings,
};

const DIAGNOSTIC_RESPONSE_HEADER_NAMES: [&str; 4] =
    ["x-request-id", "x-trace-id", "x-span-id", "retry-after"];

/// Builds the default client-services client with proxy/CA settings applied,
/// preserving the existing `WitCode/<version>` user agent.
pub fn build_default_http_client(settings: &ProxySettings) -> Result<Client, ProxyConfigError> {
    build_http_client(settings, true, |builder| {
        builder.user_agent(format!("WitCode/{}", crate::settings::WITCODE_VERSION))
    })
}

/// Builds the default client-services client from the persisted settings files
/// referenced by `paths` (setting file + bootstrap pointer).
pub fn default_http_client_for_paths(paths: &WitcodePaths) -> Result<Client, ProxyConfigError> {
    let settings =
        load_proxy_settings_from_files(&paths.setting_file(), &paths.bootstrap_setting_file())?;
    build_default_http_client(&settings)
}

pub(crate) fn default_http_client_slot(
    explicit: Option<Client>,
    paths: &WitcodePaths,
) -> HttpClientSlot {
    match explicit {
        Some(client) => HttpClientSlot::explicit(client),
        None => HttpClientSlot::from_result(default_http_client_for_paths(paths)),
    }
}

pub(crate) fn proxy_config_error(error: &ProxyConfigError) -> ServiceError {
    ServiceError::named("ProxyConfigError", error.to_string())
}

pub(crate) fn slot_client(slot: &HttpClientSlot) -> ServiceResult<&Client> {
    slot.client().map_err(proxy_config_error)
}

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

pub fn response_header_value(headers: &HeaderMap, name: &str) -> Option<String> {
    headers
        .get(name)
        .and_then(|value| value.to_str().ok())
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(ToOwned::to_owned)
}

fn apply_headers(
    mut builder: reqwest::RequestBuilder,
    headers: &[(String, String)],
) -> ServiceResult<reqwest::RequestBuilder> {
    for (name, value) in headers {
        let header_name = HeaderName::from_bytes(name.as_bytes())
            .map_err(|error| ServiceError::new(format!("Invalid request header name: {error}")))?;
        let header_value = HeaderValue::from_str(value)
            .map_err(|error| ServiceError::new(format!("Invalid request header value: {error}")))?;
        builder = builder.header(header_name, header_value);
    }
    Ok(builder)
}

pub async fn send_request(
    client: &Client,
    method: Method,
    url: &str,
    headers: &[(String, String)],
    body: Option<Vec<u8>>,
    timeout: Duration,
) -> ServiceResult<Response> {
    let builder = client.request(method, url).timeout(timeout);
    let mut builder = apply_headers(builder, headers)?;
    if let Some(body) = body {
        builder = builder.body(body);
    }
    builder.send().await.map_err(|error| {
        if error.is_timeout() {
            ServiceError::named("TimeoutError", error.to_string())
        } else {
            ServiceError::named("Error", error.to_string())
        }
    })
}

pub fn read_response_message(body: &str, status: StatusCode) -> String {
    let trimmed = body.trim();
    if trimmed.is_empty() {
        return format!("HTTP {}", status.as_u16());
    }
    if let Ok(parsed) = serde_json::from_str::<Json>(trimmed) {
        if let Some(object) = parsed.as_object() {
            for key in ["error", "message", "msg", "detail"] {
                if let Some(value) = object
                    .get(key)
                    .and_then(Json::as_str)
                    .map(str::trim)
                    .filter(|value| !value.is_empty())
                {
                    return value.to_owned();
                }
            }
        }
    }
    trimmed.to_owned()
}

/// Mirrors upstream `readApiJson`: non-2xx responses become an `ApiError`
/// carrying status and diagnostic headers; invalid JSON becomes an `ApiError`.
pub async fn read_api_json(
    client: &Client,
    method: Method,
    url: &str,
    headers: &[(String, String)],
    body: Option<Vec<u8>>,
    timeout: Duration,
) -> ServiceResult<Json> {
    let response = send_request(client, method, url, headers, body, timeout).await?;
    let status = response.status();
    let response_headers = diagnostic_response_headers(response.headers());
    let text = response.text().await.map_err(|error| {
        ServiceError::named("ApiError", format!("Failed to read response body: {error}"))
            .with_status(status.as_u16())
    })?;
    if !status.is_success() {
        let message = read_response_message(&text, status);
        return Err(ServiceError::named("ApiError", message)
            .with_status(status.as_u16())
            .with_response_headers(response_headers));
    }
    serde_json::from_str::<Json>(&text).map_err(|error| {
        ServiceError::named("ApiError", error.to_string())
            .with_status(status.as_u16())
            .with_response_headers(response_headers)
    })
}

/// Maps an error to the upstream `ApiError` fields used by reset handlers.
pub fn api_error_code(error: &ServiceError) -> Option<&str> {
    error.code.as_ref().and_then(|code| match code {
        witcode_rpc::Value::String(text) => Some(text.as_str()),
        _ => None,
    })
}

pub fn value_code_number(error: &ServiceError) -> Option<i64> {
    error.code.as_ref().and_then(|code| match code {
        witcode_rpc::Value::Int(value) => Some(i64::from(*value)),
        _ => None,
    })
}

pub fn error_from_json_payload(payload: &Json, fallback: &str) -> String {
    if let Some(object) = payload.as_object() {
        for key in ["error", "message", "msg", "detail"] {
            if let Some(value) = object
                .get(key)
                .and_then(Json::as_str)
                .map(str::trim)
                .filter(|value| !value.is_empty())
            {
                return value.to_owned();
            }
        }
    }
    fallback.to_owned()
}
