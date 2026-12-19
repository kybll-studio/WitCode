//! Shared HTTP helpers (reqwest based), mirroring upstream `readApiJson` and
//! `fetchBotProviderJson` semantics.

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

pub const DEFAULT_PROVIDER_TIMEOUT: Duration = Duration::from_secs(15);
pub const DEFAULT_OAUTH_TIMEOUT: Duration = Duration::from_secs(15);

/// Builds the default OAuth HTTP client with persisted proxy/CA settings
/// applied, preserving the existing `WitCode/<version>` user agent.
pub fn build_default_http_client(settings: &ProxySettings) -> Result<Client, ProxyConfigError> {
    build_http_client(settings, true, |builder| {
        builder.user_agent(format!("WitCode/{}", crate::endpoints::WITCODE_VERSION))
    })
}

/// Builds the default OAuth HTTP client from the setting files under `paths`.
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

pub(crate) fn slot_client(slot: &HttpClientSlot) -> ServiceResult<&Client> {
    slot.client()
        .map_err(|error| ServiceError::named("ProxyConfigError", error.to_string()))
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

fn apply_headers(
    mut builder: reqwest::RequestBuilder,
    headers: &[(String, String)],
) -> ServiceResult<reqwest::RequestBuilder> {
    for (name, value) in headers {
        let header_name = HeaderName::from_bytes(name.as_bytes())
            .map_err(|error| ServiceError::new(format!("Invalid request header name: {error}")))?;
        let header_value = HeaderValue::from_str(value).map_err(|error| {
            ServiceError::new(format!("Invalid request header value for {name}: {error}"))
        })?;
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
            ServiceError::named("TimeoutError", format!("Request timed out: {url}"))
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
/// carrying status and diagnostic headers; invalid JSON also becomes `ApiError`.
pub async fn read_api_json(
    client: &Client,
    method: Method,
    url: &str,
    headers: &[(String, String)],
    body: Option<Vec<u8>>,
    timeout: Duration,
) -> ServiceResult<Json> {
    let method_label = method.as_str().to_uppercase();
    let response = send_request(client, method, url, headers, body, timeout).await?;
    let status = response.status();
    let response_headers = diagnostic_response_headers(response.headers());
    let text = response.text().await.map_err(|error| {
        ServiceError::api(
            format!("Failed to read response body: {error}"),
            url,
            &method_label,
            status.as_u16(),
        )
        .with_response_headers(response_headers.clone())
    })?;
    if !status.is_success() {
        let message = read_response_message(&text, status);
        return Err(
            ServiceError::api(message, url, &method_label, status.as_u16())
                .with_response_headers(response_headers),
        );
    }
    serde_json::from_str::<Json>(&text).map_err(|error| {
        let trimmed = text.trim();
        let message = if trimmed.is_empty() {
            "Unexpected end of JSON input".to_owned()
        } else if trimmed.starts_with('<') {
            let snippet: String = trimmed.chars().take(160).collect();
            format!("Unexpected token '<': {snippet}")
        } else {
            error.to_string()
        };
        ServiceError::api(message, url, &method_label, status.as_u16())
            .with_response_headers(response_headers)
    })
}

/// Raw JSON response wrapper used by bot provider calls that inspect HTTP
/// status codes themselves (mirrors `fetchBotProviderJson`).
pub struct ProviderJsonResponse {
    pub ok: bool,
    pub status: u16,
    pub payload: Option<Json>,
    pub response_log_id: Option<String>,
}

pub async fn fetch_provider_json(
    client: &Client,
    method: Method,
    url: &str,
    headers: &[(String, String)],
    body: Option<Vec<u8>>,
    timeout: Duration,
) -> ServiceResult<ProviderJsonResponse> {
    let builder = client.request(method, url).timeout(timeout);
    let mut builder = apply_headers(builder, headers)?;
    if let Some(body) = body {
        builder = builder.body(body);
    }
    let response = builder.send().await.map_err(|error| {
        if error.is_timeout() {
            ServiceError::named(
                "TimeoutError",
                format!("Bot provider request timed out: {url}"),
            )
        } else {
            ServiceError::named("Error", error.to_string())
        }
    })?;
    let status = response.status();
    let response_log_id = response
        .headers()
        .get("x-tt-logid")
        .and_then(|value| value.to_str().ok())
        .map(ToOwned::to_owned);
    let text = response.text().await.map_err(|error| {
        ServiceError::new(format!(
            "Failed to read bot provider response body: {error}"
        ))
    })?;
    let payload = if text.trim().is_empty() {
        None
    } else {
        match serde_json::from_str::<Json>(&text) {
            Ok(value) => Some(value),
            Err(error) => {
                if status.is_success() {
                    return Err(ServiceError::new(format!(
                        "Invalid JSON from bot provider: {error}"
                    )));
                }
                None
            }
        }
    };
    Ok(ProviderJsonResponse {
        ok: status.is_success(),
        status: status.as_u16(),
        payload,
        response_log_id,
    })
}

/// Like [`fetch_provider_json`] but returns only status (mirrors `fetchBotProvider`).
pub async fn fetch_provider_status(
    client: &Client,
    method: Method,
    url: &str,
    headers: &[(String, String)],
    body: Option<Vec<u8>>,
    timeout: Duration,
) -> ServiceResult<(bool, u16)> {
    let builder = client.request(method, url).timeout(timeout);
    let mut builder = apply_headers(builder, headers)?;
    if let Some(body) = body {
        builder = builder.body(body);
    }
    let response = builder
        .send()
        .await
        .map_err(|error| ServiceError::named("Error", error.to_string()))?;
    let status = response.status();
    let _ = response.bytes().await;
    Ok((status.is_success(), status.as_u16()))
}

pub async fn fetch_bytes(
    client: &Client,
    method: Method,
    url: &str,
    headers: &[(String, String)],
    timeout: Duration,
) -> ServiceResult<(bool, u16, Vec<u8>)> {
    let builder = client.request(method, url).timeout(timeout);
    let builder = apply_headers(builder, headers)?;
    let response = builder
        .send()
        .await
        .map_err(|error| ServiceError::new(error.to_string()))?;
    let status = response.status();
    let bytes = response
        .bytes()
        .await
        .map_err(|error| ServiceError::new(error.to_string()))?;
    Ok((status.is_success(), status.as_u16(), bytes.to_vec()))
}
