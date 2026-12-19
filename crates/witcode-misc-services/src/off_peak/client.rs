//! Off-peak ticket server client (mirrors upstream `offPeakServerClient.ts`).
//!
//! Implements the four JSON endpoints used by the host:
//! `GET  /api/v1/off-peak/ticket/availability`
//! `POST /api/v1/off-peak/ticket`
//! `POST /api/v1/off-peak/ticket/status`
//! `POST /api/v1/off-peak/ticket/{ticketId}/settle`

use std::time::Duration;

use reqwest::{Client, Method};
use serde_json::{json, Map, Value as Json};
use uuid::Uuid;
use witcode_rpc::Value;

use crate::cloud_content::cache::encode_uri_component;
use crate::error::{ServiceError, ServiceResult};
use crate::http::{apply_headers, no_redirect_http_client, slot_client, HttpClientSlot};
use crate::off_peak::types::{
    parse_batch_status_result, parse_take_number_availability, parse_take_ticket_result,
    validate_settle_response, OffPeakBatchStatusResult, OffPeakTakeNumberAvailability,
    OffPeakTakeTicketResult,
};
use crate::util::{now_ms, StaticFuture};
use crate::wire::{json_f64, json_integer};

pub const OFF_PEAK_SERVER_ERROR_NAME: &str = "OffPeakServerError";
pub const OFF_PEAK_INVALID_RESPONSE_NAME: &str = "OffPeakInvalidResponse";
pub const OFF_PEAK_REQUEST_TIMEOUT_MS: u64 = 10_000;

/// Injectable ticket server client (HTTP implementation or test double).
pub trait OffPeakServerClient: Send + Sync + 'static {
    fn get_take_number_availability(
        &self,
    ) -> StaticFuture<ServiceResult<OffPeakTakeNumberAvailability>>;
    fn take_ticket(&self, task_id: String) -> StaticFuture<ServiceResult<OffPeakTakeTicketResult>>;
    fn batch_status(
        &self,
        ticket_ids: Vec<String>,
    ) -> StaticFuture<ServiceResult<OffPeakBatchStatusResult>>;
    fn settle(&self, ticket_id: String) -> StaticFuture<ServiceResult<()>>;
}

pub fn invalid_response_error(message: impl Into<String>) -> ServiceError {
    ServiceError::named(OFF_PEAK_INVALID_RESPONSE_NAME, message)
}

pub fn is_off_peak_server_error(error: &ServiceError) -> bool {
    error.name == OFF_PEAK_SERVER_ERROR_NAME
}

pub fn off_peak_error_biz_code(error: &ServiceError) -> Option<i64> {
    match error.code() {
        Some(Value::Int(code)) => Some(i64::from(*code)),
        _ => None,
    }
}

pub fn off_peak_error_http_status(error: &ServiceError) -> Option<i64> {
    error.status()
}

/// Credential snapshot used for the ticket endpoint headers.
#[derive(Debug, Clone)]
pub struct OffPeakCredentials {
    pub jwt: String,
    pub coding_plan_api_key: String,
    /// `zai-personal` | `bigmodel-personal` | `bigmodel-team` | `zai-team`.
    pub kind: String,
    pub organization_id: Option<String>,
    pub project_id: Option<String>,
}

impl OffPeakCredentials {
    pub fn headers(&self) -> Vec<(String, String)> {
        let mut headers = vec![
            ("authorization".to_owned(), format!("Bearer {}", self.jwt)),
            (
                "x-coding-plan-api-key".to_owned(),
                self.coding_plan_api_key.clone(),
            ),
        ];
        if self.kind == "bigmodel-team" {
            let organization_id = self.organization_id.as_deref().map(str::trim).unwrap_or("");
            let project_id = self.project_id.as_deref().map(str::trim).unwrap_or("");
            if !organization_id.is_empty() && !project_id.is_empty() {
                headers.push((
                    "bigmodel-organization".to_owned(),
                    organization_id.to_owned(),
                ));
                headers.push(("bigmodel-project".to_owned(), project_id.to_owned()));
            }
        }
        headers
    }
}

pub struct HttpOffPeakServerClientOptions {
    pub origin: String,
    pub credentials: OffPeakCredentials,
    pub client_language: Option<String>,
    pub client: Option<Client>,
    pub request_timeout: Option<Duration>,
}

impl HttpOffPeakServerClientOptions {
    pub fn new(origin: impl Into<String>, credentials: OffPeakCredentials) -> Self {
        Self {
            origin: origin.into(),
            credentials,
            client_language: None,
            client: None,
            request_timeout: None,
        }
    }

    pub fn with_client_language(mut self, client_language: impl Into<String>) -> Self {
        self.client_language = Some(client_language.into());
        self
    }

    pub fn with_client(mut self, client: Client) -> Self {
        self.client = Some(client);
        self
    }

    pub fn with_request_timeout(mut self, timeout: Duration) -> Self {
        self.request_timeout = Some(timeout);
        self
    }
}

#[derive(Debug, Default)]
struct ErrorBody {
    code: Option<i64>,
    msg: Option<String>,
    message: Option<String>,
    next_take_at: Option<i64>,
}

fn parse_error_body(json: &Json) -> ErrorBody {
    let Some(object) = json.as_object() else {
        return ErrorBody::default();
    };
    let mut parsed = ErrorBody::default();
    if let Some(code) = object.get("code") {
        match json_f64(code).filter(|value| value.is_finite()) {
            Some(value) if value.fract() == 0.0 => parsed.code = Some(value as i64),
            _ => return ErrorBody::default(),
        }
    }
    for key in ["msg", "message"] {
        if let Some(value) = object.get(key) {
            let Some(text) = value.as_str() else {
                return ErrorBody::default();
            };
            if key == "msg" {
                parsed.msg = Some(text.to_owned());
            } else {
                parsed.message = Some(text.to_owned());
            }
        }
    }
    if let Some(next) = object.get("next_take_at").filter(|value| !value.is_null()) {
        let Some(number) = json_f64(next).filter(|value| value.is_finite()) else {
            return ErrorBody::default();
        };
        if number.fract() == 0.0 {
            parsed.next_take_at = Some(number as i64);
        }
    }
    if let Some(data) = object.get("data").filter(|value| !value.is_null()) {
        let Some(data_object) = data.as_object() else {
            return ErrorBody::default();
        };
        if let Some(next) = data_object
            .get("next_take_at")
            .filter(|value| !value.is_null())
        {
            let Some(number) = json_f64(next)
                .filter(|value| value.is_finite() && value.fract() == 0.0 && *value > 0.0)
            else {
                return ErrorBody::default();
            };
            parsed.next_take_at = Some(number as i64);
        }
    }
    parsed
}

pub struct HttpOffPeakServerClient {
    origin: String,
    credentials: OffPeakCredentials,
    client_language: Option<String>,
    client: HttpClientSlot,
    request_timeout: Duration,
}

impl HttpOffPeakServerClient {
    pub fn new(options: HttpOffPeakServerClientOptions) -> Self {
        Self {
            origin: options.origin.trim_end_matches('/').to_owned(),
            credentials: options.credentials,
            client_language: options.client_language,
            client: options
                .client
                .map(HttpClientSlot::explicit)
                .unwrap_or_else(no_redirect_http_client),
            request_timeout: options
                .request_timeout
                .unwrap_or(Duration::from_millis(OFF_PEAK_REQUEST_TIMEOUT_MS)),
        }
    }

    pub fn with_options(options: HttpOffPeakServerClientOptions) -> Self {
        Self::new(options)
    }

    async fn request(&self, method: Method, path: &str, body: Option<Json>) -> ServiceResult<Json> {
        let request_id = Uuid::new_v4().to_string();
        let mut headers = Vec::new();
        if body.is_some() {
            headers.push(("content-type".to_owned(), "application/json".to_owned()));
        }
        headers.extend(self.credentials.headers());
        if let Some(language) = &self.client_language {
            headers.push(("X-Client-Language".to_owned(), language.clone()));
        }
        headers.push(("x-request-id".to_owned(), request_id.clone()));
        let url = format!("{}/api/v1/off-peak{path}", self.origin);
        let client = slot_client(&self.client)?;
        let mut request = client.request(method, &url).timeout(self.request_timeout);
        request = apply_headers(request, &headers);
        if let Some(body) = &body {
            request = request.json(body);
        }
        let response = request
            .send()
            .await
            .map_err(|error| ServiceError::new(error.to_string()))?;
        let status = response.status();
        let response_request_id = response
            .headers()
            .get("x-request-id")
            .and_then(|value| value.to_str().ok())
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(str::to_owned)
            .unwrap_or(request_id);
        let text = response
            .text()
            .await
            .map_err(|error| ServiceError::new(error.to_string()))?;
        let json: Json = if text.is_empty() {
            json!({})
        } else {
            serde_json::from_str(&text).unwrap_or_else(|_| json!({}))
        };
        if !status.is_success() {
            let error_body = parse_error_body(&json);
            let code_text = error_body
                .code
                .filter(|code| *code != 0)
                .map(|code| format!(" code={code}"))
                .unwrap_or_default();
            let raw_message = match (&error_body.msg, &error_body.message) {
                (Some(msg), _) => msg.as_str(),
                (None, Some(message)) => message.as_str(),
                (None, None) => "",
            };
            let message_text = if raw_message.is_empty() {
                String::new()
            } else {
                format!(" {raw_message}")
            };
            let message = format!(
                "off-peak {path} failed: HTTP {}{}{}",
                status.as_u16(),
                code_text,
                message_text
            );
            let mut details = Map::new();
            if let Some(code) = error_body.code {
                details.insert("bizCode".to_owned(), json!(code));
            }
            details.insert("httpStatus".to_owned(), json!(status.as_u16()));
            if let Some(next_take_at) = error_body.next_take_at {
                details.insert("nextTakeAt".to_owned(), json!(next_take_at));
            }
            details.insert("requestId".to_owned(), json!(response_request_id));
            let mut error = ServiceError::named(OFF_PEAK_SERVER_ERROR_NAME, message)
                .with_status(status.as_u16())
                .with_details(Value::from(Json::Object(details)))
                .with_retryable(status.as_u16() >= 500 || status.as_u16() == 429);
            if let Some(code) = error_body.code {
                error = error.with_code(Value::Int(code as i32));
            }
            return Err(error);
        }
        if let Some(object) = json.as_object() {
            let envelope =
                object.get("code").and_then(json_integer) == Some(0) && object.contains_key("data");
            if envelope {
                return Ok(object.get("data").cloned().unwrap_or(Json::Null));
            }
        }
        Ok(json)
    }
}

impl OffPeakServerClient for HttpOffPeakServerClient {
    fn get_take_number_availability(
        &self,
    ) -> StaticFuture<ServiceResult<OffPeakTakeNumberAvailability>> {
        let origin = self.origin.clone();
        let credentials = self.credentials.clone();
        let client_language = self.client_language.clone();
        let client = self.client.clone();
        let timeout = self.request_timeout;
        Box::pin(async move {
            let transport = HttpOffPeakServerClient {
                origin,
                credentials,
                client_language,
                client,
                request_timeout: timeout,
            };
            let raw = transport
                .request(Method::GET, "/ticket/availability", None)
                .await?;
            parse_take_number_availability(&raw).map_err(invalid_response_error)
        })
    }

    fn take_ticket(&self, task_id: String) -> StaticFuture<ServiceResult<OffPeakTakeTicketResult>> {
        let origin = self.origin.clone();
        let credentials = self.credentials.clone();
        let client_language = self.client_language.clone();
        let client = self.client.clone();
        let timeout = self.request_timeout;
        Box::pin(async move {
            let transport = HttpOffPeakServerClient {
                origin,
                credentials,
                client_language,
                client,
                request_timeout: timeout,
            };
            let raw = transport
                .request(Method::POST, "/ticket", Some(json!({ "task_id": task_id })))
                .await?;
            parse_take_ticket_result(&raw, now_ms()).map_err(invalid_response_error)
        })
    }

    fn batch_status(
        &self,
        ticket_ids: Vec<String>,
    ) -> StaticFuture<ServiceResult<OffPeakBatchStatusResult>> {
        let origin = self.origin.clone();
        let credentials = self.credentials.clone();
        let client_language = self.client_language.clone();
        let client = self.client.clone();
        let timeout = self.request_timeout;
        Box::pin(async move {
            if ticket_ids.is_empty() {
                return Ok(OffPeakBatchStatusResult {
                    next_poll_after_ms: None,
                    tickets: Vec::new(),
                });
            }
            let limited: Vec<String> = ticket_ids.into_iter().take(100).collect();
            let transport = HttpOffPeakServerClient {
                origin,
                credentials,
                client_language,
                client,
                request_timeout: timeout,
            };
            let raw = transport
                .request(
                    Method::POST,
                    "/ticket/status",
                    Some(json!({ "ticket_ids": limited })),
                )
                .await?;
            parse_batch_status_result(&raw).map_err(invalid_response_error)
        })
    }

    fn settle(&self, ticket_id: String) -> StaticFuture<ServiceResult<()>> {
        let origin = self.origin.clone();
        let credentials = self.credentials.clone();
        let client_language = self.client_language.clone();
        let client = self.client.clone();
        let timeout = self.request_timeout;
        Box::pin(async move {
            let transport = HttpOffPeakServerClient {
                origin,
                credentials,
                client_language,
                client,
                request_timeout: timeout,
            };
            let raw = transport
                .request(
                    Method::POST,
                    &format!("/ticket/{}/settle", encode_uri_component(&ticket_id)),
                    None,
                )
                .await?;
            validate_settle_response(&raw).map_err(invalid_response_error)
        })
    }
}
