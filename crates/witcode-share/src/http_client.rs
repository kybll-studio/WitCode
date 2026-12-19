//! HTTP client for the conversation-share API (manual envelopes, auth headers,
//! multipart artifact upload, integrity verification and error classification).

use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

use reqwest::header::HeaderMap;
use reqwest::{Client, Method};
use serde_json::Value as Json;
use uuid::Uuid;

use crate::error::{classify_share_error, ShareError, ShareResult, CLIENT_ERROR_NAME};
use crate::integrity::verify_conversation_share_integrity;
use crate::issue::{normalize_request_id, ShareRejection};
use crate::rows::decode_rows;
use crate::service::proxy::HttpClientSlot;
use crate::types::{
    parse_capabilities_wire, validate_continuation_artifact, validate_inbound_descriptor,
    validate_integrity, validate_managed_item, validate_public_metadata, validate_record,
    ArtifactDescriptor, ConversationShareArtifactUpload, ConversationShareCapabilities,
    ConversationShareConfirmRequest, ConversationShareContinuation,
    ConversationShareContinuationArtifact, ConversationShareContinuationRequest,
    ConversationShareManagedItem, ConversationShareManagedList, ConversationSharePreview,
    ConversationSharePreviewArtifact, ConversationShareRecord, PreparationRequest,
    PreparationResponse, ShareAccessMode, ShareContinuationMetadata, ShareIntegrity,
    SharePublicMetadata, CONVERSATION_SHARE_MANAGE_PAGE_SIZE,
};

pub type TokenFuture = Pin<Box<dyn Future<Output = Option<String>> + Send>>;
pub type ShareTokenProvider = Arc<dyn Fn() -> TokenFuture + Send + Sync>;

const REQUEST_ID_HEADER: &str = "x-request-id";
const DEFAULT_TIMEOUT_MS: u64 = 30_000;
const CONFIRM_TIMEOUT_MS: u64 = 120_000;
const UPLOAD_TIMEOUT_BASE_MS: u64 = 30_000;
const UPLOAD_MIN_THROUGHPUT_BYTES_PER_SEC: u64 = 128 * 1024;
const MAX_DISPLAYED_RATE_LIMIT_RETRY_AFTER_MS: u64 = 10 * 60_000;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AuthMode {
    Required,
    Optional,
}

pub struct ConversationShareHttpClient {
    http: HttpClientSlot,
    base_url: String,
    token_provider: ShareTokenProvider,
    extra_headers: Vec<(String, String)>,
    timeout_ms: u64,
    confirm_timeout_ms: u64,
    now: Arc<dyn Fn() -> i64 + Send + Sync>,
}

impl ConversationShareHttpClient {
    pub fn new(
        http: Client,
        base_url: impl Into<String>,
        token_provider: ShareTokenProvider,
        extra_headers: Vec<(String, String)>,
        timeout_ms: Option<u64>,
        confirm_timeout_ms: Option<u64>,
        now: Arc<dyn Fn() -> i64 + Send + Sync>,
    ) -> Self {
        Self::new_with_slot(
            HttpClientSlot::explicit(http),
            base_url,
            token_provider,
            extra_headers,
            timeout_ms,
            confirm_timeout_ms,
            now,
        )
    }

    pub fn new_with_slot(
        http: HttpClientSlot,
        base_url: impl Into<String>,
        token_provider: ShareTokenProvider,
        extra_headers: Vec<(String, String)>,
        timeout_ms: Option<u64>,
        confirm_timeout_ms: Option<u64>,
        now: Arc<dyn Fn() -> i64 + Send + Sync>,
    ) -> Self {
        Self {
            http,
            base_url: base_url.into().trim_end_matches('/').to_owned(),
            token_provider,
            extra_headers,
            timeout_ms: timeout_ms.unwrap_or(DEFAULT_TIMEOUT_MS),
            confirm_timeout_ms: confirm_timeout_ms.unwrap_or(CONFIRM_TIMEOUT_MS),
            now,
        }
    }

    pub fn base_url(&self) -> &str {
        &self.base_url
    }

    fn join_url(&self, path: &str) -> String {
        format!("{}/{}", self.base_url, path.trim_start_matches('/'))
    }

    fn client_error(kind: &str, message: impl Into<String>) -> ShareError {
        ShareError::named(CLIENT_ERROR_NAME, kind, message)
    }

    async fn request_data(
        &self,
        method: Method,
        path: &str,
        body: Option<RequestBody>,
        auth: AuthMode,
        timeout_override_ms: Option<u64>,
    ) -> ShareResult<ApiResponse> {
        let token = (self.token_provider)()
            .await
            .map(|value| value.trim().to_owned());
        let token = token.filter(|value| !value.is_empty());
        if auth == AuthMode::Required && token.is_none() {
            return Err(Self::client_error(
                "authentication_required",
                "Conversation share authentication required",
            )
            .with_status(401));
        }
        let request_id = normalize_request_id(&Uuid::new_v4().to_string())
            .unwrap_or_else(|| "request".to_owned());
        let url = self.join_url(path);
        let timeout = Duration::from_millis(timeout_override_ms.unwrap_or(self.timeout_ms));
        let http = self
            .http
            .client()
            .map_err(|error| Self::client_error("proxy_config_error", error.to_string()))?;
        let mut request = http.request(method, &url).timeout(timeout);
        for (name, value) in &self.extra_headers {
            request = request.header(name.as_str(), value.as_str());
        }
        request = request.header(REQUEST_ID_HEADER, &request_id);
        if let Some(token) = &token {
            request = request.header("Authorization", format!("Bearer {token}"));
        }
        match body {
            Some(RequestBody::Json(value)) => {
                request = request
                    .header("Content-Type", "application/json")
                    .body(serde_json::to_vec(&value).unwrap_or_else(|_| b"{}".to_vec()));
            }
            Some(RequestBody::Multipart { content_type, body }) => {
                request = request.header("Content-Type", content_type).body(body);
            }
            None => {}
        }
        let response = request.send().await.map_err(|error| {
            let message = if error.is_timeout() {
                "Conversation share network timeout".to_owned()
            } else {
                "Conversation share network error".to_owned()
            };
            Self::client_error("network", message).with_client_request_id(Some(request_id.clone()))
        })?;
        let status = response.status().as_u16();
        let headers = response.headers().clone();
        let response_request_id = header_value(&headers, REQUEST_ID_HEADER)
            .and_then(|value| normalize_request_id(&value));
        let text = response.text().await.map_err(|_| {
            Self::client_error("network", "Conversation share response body interrupted")
                .with_status(status)
                .with_request_id(response_request_id.clone())
                .with_client_request_id(Some(request_id.clone()))
        })?;
        if !(200..300).contains(&status) {
            if let Some(parsed) = parse_error_envelope(&text) {
                let kind = classify_share_error(status, Some(parsed.code));
                let retry_after_ms = if parsed.code == 3215 {
                    read_retry_after_ms(&headers, self.now.as_ref())
                } else if kind == "rate_limited" {
                    read_rate_limit_retry_after_ms(&headers, self.now.as_ref())
                } else {
                    None
                };
                let request_id_value = response_request_id.clone().or(parsed.logid.clone());
                let mut error = Self::client_error(kind, parsed.msg)
                    .with_status(status)
                    .with_code(parsed.code)
                    .with_request_id(request_id_value)
                    .with_client_request_id(Some(request_id.clone()))
                    .with_rejection(parsed.rejection);
                if let Some(retry_after_ms) = retry_after_ms {
                    error = error.with_retry_after_ms(retry_after_ms);
                }
                return Err(error);
            }
            let kind = classify_share_error(status, None);
            let retry_after_ms = if kind == "rate_limited" {
                read_rate_limit_retry_after_ms(&headers, self.now.as_ref())
            } else {
                None
            };
            let mut error = Self::client_error(
                kind,
                format!("Conversation share API failed with HTTP {status}"),
            )
            .with_status(status)
            .with_request_id(response_request_id)
            .with_client_request_id(Some(request_id.clone()));
            if let Some(retry_after_ms) = retry_after_ms {
                error = error.with_retry_after_ms(retry_after_ms);
            }
            return Err(error);
        }
        let parsed: Json = serde_json::from_str(&text).map_err(|_| {
            Self::client_error(
                "invalid_contract",
                "Conversation share API response does not match the client contract",
            )
            .with_status(status)
            .with_request_id(response_request_id.clone())
            .with_client_request_id(Some(request_id.clone()))
        })?;
        let Some(object) = parsed.as_object() else {
            return Err(Self::client_error(
                "invalid_contract",
                "Conversation share API response does not match the client contract",
            )
            .with_status(status)
            .with_request_id(response_request_id)
            .with_client_request_id(Some(request_id)));
        };
        let code_ok = object.get("code").and_then(Json::as_i64) == Some(0);
        let msg_ok = object.get("msg").is_some_and(Json::is_string);
        if !code_ok || !msg_ok || !object.contains_key("data") {
            return Err(Self::client_error(
                "invalid_contract",
                "Conversation share API response does not match the client contract",
            )
            .with_status(status)
            .with_request_id(response_request_id)
            .with_client_request_id(Some(request_id)));
        }
        Ok(ApiResponse {
            data: object.get("data").cloned().unwrap_or(Json::Null),
            status,
            request_id: response_request_id,
            client_request_id: Some(request_id),
        })
    }

    pub async fn get_capabilities(&self) -> ShareResult<ConversationShareCapabilities> {
        let response = self
            .request_data(
                Method::GET,
                "/shares/capabilities",
                None,
                AuthMode::Required,
                None,
            )
            .await?;
        parse_capabilities_wire(&response.data).map_err(|_| response.contract_error())
    }

    pub async fn create_preparation(
        &self,
        input: &PreparationRequest,
    ) -> ShareResult<PreparationResponse> {
        let value = serde_json::to_value(input).map_err(|error| {
            Self::client_error(
                "invalid_contract",
                format!("Conversation share preparation request is invalid: {error}"),
            )
        })?;
        let response = self
            .request_data(
                Method::POST,
                "/shares/preparations",
                Some(RequestBody::Json(value)),
                AuthMode::Required,
                None,
            )
            .await?;
        parse_preparation_response(&response.data).map_err(|_| response.contract_error())
    }

    pub async fn upload_artifact(
        &self,
        preparation_id: &str,
        descriptor: &ArtifactDescriptor,
        bytes: &[u8],
    ) -> ShareResult<ConversationShareArtifactUpload> {
        descriptor.validate().map_err(|message| {
            Self::client_error(
                "invalid_contract",
                format!("Conversation share artifact descriptor is invalid: {message}"),
            )
        })?;
        let descriptor_json = serde_json::to_string(descriptor).map_err(|error| {
            Self::client_error(
                "invalid_contract",
                format!("Conversation share artifact descriptor is invalid: {error}"),
            )
        })?;
        let (content_type, body) = build_multipart_upload(&descriptor_json, descriptor, bytes);
        let upload_timeout = compute_upload_timeout_ms(bytes.len() as u64, self.timeout_ms);
        let response = self
            .request_data(
                Method::POST,
                &format!(
                    "/shares/preparations/{}/artifacts",
                    crate::util::encode_uri_component(preparation_id)
                ),
                Some(RequestBody::Multipart { content_type, body }),
                AuthMode::Required,
                Some(upload_timeout),
            )
            .await?;
        let upload: ConversationShareArtifactUpload =
            serde_json::from_value(response.data.clone()).map_err(|_| response.contract_error())?;
        if upload.status != "uploaded"
            || upload.artifact_id.trim().is_empty()
            || upload.size_bytes < 0
            || !crate::util::is_sha256_hex(&upload.sha256)
            || upload.safety_status.trim().is_empty()
        {
            return Err(response.contract_error());
        }
        Ok(upload)
    }

    pub async fn confirm(
        &self,
        preparation_id: &str,
        input: &ConversationShareConfirmRequest,
    ) -> ShareResult<ConversationShareRecord> {
        validate_integrity(&input.integrity).map_err(|_| {
            Self::client_error(
                "invalid_contract",
                "Conversation share confirm request is invalid",
            )
        })?;
        let value = serde_json::to_value(input).map_err(|error| {
            Self::client_error(
                "invalid_contract",
                format!("Conversation share confirm request is invalid: {error}"),
            )
        })?;
        let response = self
            .request_data(
                Method::POST,
                &format!(
                    "/shares/preparations/{}/confirm",
                    crate::util::encode_uri_component(preparation_id)
                ),
                Some(RequestBody::Json(value)),
                AuthMode::Required,
                Some(self.confirm_timeout_ms),
            )
            .await?;
        parse_record(&response.data).map_err(|_| response.contract_error())
    }

    pub async fn get_preview(&self, share_code: &str) -> ShareResult<ConversationSharePreview> {
        let response = self
            .request_data(
                Method::GET,
                &format!(
                    "/shares/{}/preview",
                    crate::util::encode_uri_component(share_code)
                ),
                None,
                AuthMode::Optional,
                None,
            )
            .await?;
        assert_supported_schema_version(&response.data)?;
        let parsed: PreviewWire =
            serde_json::from_value(response.data.clone()).map_err(|_| response.contract_error())?;
        validate_share_version_wire(&parsed.share).map_err(|_| response.contract_error())?;
        validate_integrity(&parsed.integrity).map_err(|_| response.contract_error())?;
        for artifact in &parsed.artifacts {
            validate_preview_artifact(artifact).map_err(|_| response.contract_error())?;
        }
        let decoded = decode_rows(&parsed.rows);
        Ok(ConversationSharePreview {
            schema_version: parsed.schema_version,
            share: parsed.share,
            rows: decoded.rows,
            content_blocks: parsed.content_blocks,
            artifacts: parsed.artifacts,
            integrity: parsed.integrity,
            unsupported_row_count: decoded.unsupported_count,
        })
    }

    pub async fn get_continuation(
        &self,
        share_code: &str,
        input: &ConversationShareContinuationRequest,
    ) -> ShareResult<ConversationShareContinuation> {
        let value = serde_json::to_value(input).map_err(|error| {
            Self::client_error(
                "invalid_contract",
                format!("Conversation share continuation request is invalid: {error}"),
            )
        })?;
        let response = self
            .request_data(
                Method::POST,
                &format!(
                    "/shares/{}/continuation",
                    crate::util::encode_uri_component(share_code)
                ),
                Some(RequestBody::Json(value)),
                AuthMode::Optional,
                None,
            )
            .await?;
        assert_supported_schema_version(&response.data)?;
        let raw_rows = response
            .data
            .get("rows")
            .and_then(Json::as_array)
            .cloned()
            .ok_or_else(|| response.contract_error())?;
        let raw_content_blocks = response.data.get("content_blocks").cloned();
        let raw_artifacts_value = response
            .data
            .get("artifacts")
            .cloned()
            .unwrap_or(Json::Null);
        let raw_integrity: ShareIntegrity = serde_json::from_value(
            response
                .data
                .get("integrity")
                .cloned()
                .unwrap_or(Json::Null),
        )
        .map_err(|_| response.contract_error())?;
        validate_integrity(&raw_integrity).map_err(|_| response.contract_error())?;
        let raw_content_blocks_ref = raw_content_blocks.as_ref().filter(|value| !value.is_null());
        if !verify_conversation_share_integrity(
            &Json::Array(raw_rows.clone()),
            raw_content_blocks_ref,
            &raw_artifacts_value,
            &raw_integrity,
        )
        .unwrap_or(false)
        {
            return Err(Self::client_error(
                "invalid_contract",
                "Conversation share integrity check failed",
            ));
        }
        let parsed: ContinuationWire =
            serde_json::from_value(response.data.clone()).map_err(|_| response.contract_error())?;
        if parsed.schema_version <= 0 || parsed.import_grant_id.trim().is_empty() {
            return Err(response.contract_error());
        }
        validate_continuation_metadata(&parsed.share).map_err(|_| response.contract_error())?;
        for artifact in &parsed.artifacts {
            validate_continuation_artifact(artifact).map_err(|_| response.contract_error())?;
        }
        let decoded = decode_rows(&raw_rows);
        Ok(ConversationShareContinuation {
            schema_version: parsed.schema_version,
            import_grant_id: parsed.import_grant_id,
            import_grant_expires_at: parsed.import_grant_expires_at,
            share: parsed.share,
            rows: decoded.rows,
            content_blocks: parsed.content_blocks,
            artifacts: parsed.artifacts,
            integrity: parsed.integrity,
            raw_rows,
            unsupported_row_count: decoded.unsupported_count,
        })
    }

    pub async fn list_managed_shares(
        &self,
        cursor: Option<&str>,
    ) -> ShareResult<ConversationShareManagedList> {
        let mut query = format!("limit={CONVERSATION_SHARE_MANAGE_PAGE_SIZE}");
        if let Some(cursor) = cursor.filter(|value| !value.is_empty()) {
            query.push_str(&format!(
                "&cursor={}",
                crate::util::encode_uri_component(cursor)
            ));
        }
        let response = self
            .request_data(
                Method::GET,
                &format!("/shares/mine?{query}"),
                None,
                AuthMode::Required,
                None,
            )
            .await?;
        let object = response
            .data
            .as_object()
            .ok_or_else(|| response.contract_error())?;
        let items_value = object
            .get("items")
            .and_then(Json::as_array)
            .ok_or_else(|| response.contract_error())?;
        let mut items = Vec::with_capacity(items_value.len());
        for item_value in items_value {
            let item: ConversationShareManagedItem = serde_json::from_value(item_value.clone())
                .map_err(|_| response.contract_error())?;
            validate_managed_item(&item).map_err(|_| response.contract_error())?;
            items.push(item);
        }
        let next_cursor = match object.get("next_cursor") {
            None | Some(Json::Null) => None,
            Some(Json::String(value)) if !value.is_empty() => Some(value.clone()),
            Some(_) => return Err(response.contract_error()),
        };
        Ok(ConversationShareManagedList { items, next_cursor })
    }

    pub async fn revoke_managed_share(
        &self,
        share_id: &str,
    ) -> ShareResult<ConversationShareManagedItem> {
        self.managed_item_action(share_id, "revoke").await
    }

    pub async fn restore_managed_share(
        &self,
        share_id: &str,
    ) -> ShareResult<ConversationShareManagedItem> {
        self.managed_item_action(share_id, "restore").await
    }

    async fn managed_item_action(
        &self,
        share_id: &str,
        action: &str,
    ) -> ShareResult<ConversationShareManagedItem> {
        let response = self
            .request_data(
                Method::POST,
                &format!(
                    "/shares/mine/{}/{}",
                    crate::util::encode_uri_component(share_id),
                    action
                ),
                None,
                AuthMode::Required,
                None,
            )
            .await?;
        let item: ConversationShareManagedItem =
            serde_json::from_value(response.data.clone()).map_err(|_| response.contract_error())?;
        validate_managed_item(&item).map_err(|_| response.contract_error())?;
        Ok(item)
    }

    pub async fn delete_managed_share(&self, share_id: &str) -> ShareResult<()> {
        self.request_data(
            Method::DELETE,
            &format!(
                "/shares/mine/{}",
                crate::util::encode_uri_component(share_id)
            ),
            None,
            AuthMode::Required,
            None,
        )
        .await?;
        Ok(())
    }
}

enum RequestBody {
    Json(Json),
    Multipart { content_type: String, body: Vec<u8> },
}

struct ApiResponse {
    data: Json,
    status: u16,
    request_id: Option<String>,
    client_request_id: Option<String>,
}

impl ApiResponse {
    fn contract_error(&self) -> ShareError {
        let mut error = ShareError::named(
            CLIENT_ERROR_NAME,
            "invalid_contract",
            "Conversation share API response does not match the client contract",
        )
        .with_status(self.status)
        .with_request_id(self.request_id.clone())
        .with_client_request_id(self.client_request_id.clone());
        error.name = CLIENT_ERROR_NAME.to_owned();
        error
    }
}

fn header_value(headers: &HeaderMap, name: &str) -> Option<String> {
    headers
        .get(name)
        .and_then(|value| value.to_str().ok())
        .map(ToOwned::to_owned)
}

fn read_retry_after_ms(headers: &HeaderMap, now: &(dyn Fn() -> i64 + Send + Sync)) -> Option<u64> {
    if let Some(value) = header_value(headers, "retry-after-ms") {
        let trimmed = value.trim();
        if !trimmed.is_empty() && trimmed.bytes().all(|byte| byte.is_ascii_digit()) {
            if let Ok(ms) = trimmed.parse::<u64>() {
                if ms > 0 {
                    return Some(ms);
                }
            }
        }
    }
    let value = header_value(headers, "retry-after")?;
    let normalized = value.trim();
    if normalized.is_empty() {
        return None;
    }
    if normalized.bytes().all(|byte| byte.is_ascii_digit()) {
        let seconds = normalized.parse::<u64>().ok()?;
        let ms = seconds.checked_mul(1000)?;
        return (ms > 0).then_some(ms);
    }
    let retry_at = parse_http_date_ms(normalized)?;
    let delay = retry_at - now();
    (delay > 0).then_some(delay as u64)
}

fn read_rate_limit_retry_after_ms(
    headers: &HeaderMap,
    now: &(dyn Fn() -> i64 + Send + Sync),
) -> Option<u64> {
    read_retry_after_ms(headers, now)
        .filter(|delay| *delay <= MAX_DISPLAYED_RATE_LIMIT_RETRY_AFTER_MS)
}

/// Parses an IMF-fixdate HTTP date (`Sun, 06 Nov 1994 08:49:37 GMT`).
fn parse_http_date_ms(value: &str) -> Option<i64> {
    let parts: Vec<&str> = value.split_whitespace().collect();
    if parts.len() != 6 || parts[5] != "GMT" {
        return None;
    }
    let weekday = parts[0].trim_end_matches(',');
    if !matches!(
        weekday,
        "Mon" | "Tue" | "Wed" | "Thu" | "Fri" | "Sat" | "Sun"
    ) {
        return None;
    }
    let day: i64 = parts[1].parse().ok()?;
    let month = match parts[2] {
        "Jan" => 1,
        "Feb" => 2,
        "Mar" => 3,
        "Apr" => 4,
        "May" => 5,
        "Jun" => 6,
        "Jul" => 7,
        "Aug" => 8,
        "Sep" => 9,
        "Oct" => 10,
        "Nov" => 11,
        "Dec" => 12,
        _ => return None,
    };
    let year: i64 = parts[3].parse().ok()?;
    let time_parts: Vec<&str> = parts[4].split(':').collect();
    if time_parts.len() != 3 {
        return None;
    }
    let hour: i64 = time_parts[0].parse().ok()?;
    let minute: i64 = time_parts[1].parse().ok()?;
    let second: i64 = time_parts[2].parse().ok()?;
    if !(1..=31).contains(&day)
        || !(0..=23).contains(&hour)
        || !(0..=59).contains(&minute)
        || !(0..=59).contains(&second)
    {
        return None;
    }
    // Days from civil date (Howard Hinnant's algorithm).
    let adjusted_year = if month <= 2 { year - 1 } else { year };
    let era = if adjusted_year >= 0 {
        adjusted_year
    } else {
        adjusted_year - 399
    } / 400;
    let year_of_era = adjusted_year - era * 400;
    let month_index = month + if month > 2 { -3 } else { 9 };
    let day_of_year = (153 * month_index + 2) / 5 + day - 1;
    let day_of_era = year_of_era * 365 + year_of_era / 4 - year_of_era / 100 + day_of_year;
    let days = era * 146_097 + day_of_era - 719_468;
    if days < 0 {
        return None;
    }
    let time_ms = ((hour * 60 + minute) * 60 + second) * 1000;
    Some(days * 86_400_000 + time_ms)
}

fn parse_error_envelope(text: &str) -> Option<crate::types::ParsedErrorEnvelope> {
    if text.trim().is_empty() {
        return None;
    }
    let value: Json = serde_json::from_str(text).ok()?;
    let object = value.as_object()?;
    let code = object.get("code").and_then(Json::as_i64)?;
    let msg = object.get("msg").and_then(Json::as_str)?.to_owned();
    let logid = object
        .get("logid")
        .and_then(Json::as_str)
        .and_then(normalize_request_id);
    let rejection = object.get("data").and_then(ShareRejection::parse);
    Some(crate::types::ParsedErrorEnvelope {
        code,
        msg,
        logid,
        rejection,
    })
}

fn compute_upload_timeout_ms(size_bytes: u64, floor_ms: u64) -> u64 {
    let chunks = size_bytes.div_ceil(UPLOAD_MIN_THROUGHPUT_BYTES_PER_SEC);
    UPLOAD_TIMEOUT_BASE_MS
        .saturating_add(chunks.saturating_mul(1000))
        .max(floor_ms)
}

fn escape_multipart_filename(file_name: &str) -> String {
    file_name
        .replace('"', "%22")
        .replace('\r', "%0D")
        .replace('\n', "%0A")
}

fn build_multipart_upload(
    descriptor_json: &str,
    descriptor: &ArtifactDescriptor,
    bytes: &[u8],
) -> (String, Vec<u8>) {
    let boundary = format!("----witcode-share-{}", Uuid::new_v4().simple());
    let mut body: Vec<u8> = Vec::with_capacity(bytes.len() + descriptor_json.len() + 512);
    body.extend_from_slice(format!("--{boundary}\r\n").as_bytes());
    body.extend_from_slice(b"Content-Disposition: form-data; name=\"descriptor\"\r\n\r\n");
    body.extend_from_slice(descriptor_json.as_bytes());
    body.extend_from_slice(b"\r\n");
    body.extend_from_slice(format!("--{boundary}\r\n").as_bytes());
    body.extend_from_slice(
        format!(
            "Content-Disposition: form-data; name=\"file\"; filename=\"{}\"\r\n",
            escape_multipart_filename(&descriptor.display_name)
        )
        .as_bytes(),
    );
    body.extend_from_slice(format!("Content-Type: {}\r\n\r\n", descriptor.mime_type).as_bytes());
    body.extend_from_slice(bytes);
    body.extend_from_slice(format!("\r\n--{boundary}--\r\n").as_bytes());
    (format!("multipart/form-data; boundary={boundary}"), body)
}

#[derive(serde::Deserialize)]
struct PreviewWire {
    schema_version: i64,
    share: SharePublicMetadata,
    rows: Vec<Json>,
    #[serde(default)]
    content_blocks: Option<Vec<Json>>,
    artifacts: Vec<ConversationSharePreviewArtifact>,
    integrity: ShareIntegrity,
}

#[derive(serde::Deserialize)]
struct ContinuationWire {
    schema_version: i64,
    import_grant_id: String,
    import_grant_expires_at: i64,
    share: ShareContinuationMetadata,
    #[serde(default)]
    content_blocks: Option<Vec<Json>>,
    artifacts: Vec<ConversationShareContinuationArtifact>,
    integrity: ShareIntegrity,
}

fn validate_share_version_wire(share: &SharePublicMetadata) -> Result<(), ()> {
    validate_public_metadata(share).map_err(|_| ())
}

fn validate_continuation_metadata(share: &ShareContinuationMetadata) -> Result<(), ()> {
    if share.share_id.trim().is_empty() || share.created_at < 0 || share.expires_at < 0 {
        return Err(());
    }
    Ok(())
}

fn validate_preview_artifact(artifact: &ConversationSharePreviewArtifact) -> Result<(), String> {
    validate_inbound_descriptor(&artifact.descriptor)?;
    if !crate::types::is_valid_http_url(&artifact.url) {
        return Err("artifact url must be an http(s) URL".to_owned());
    }
    if artifact.url_expires_at < 0 {
        return Err("artifact url_expires_at must be non-negative".to_owned());
    }
    Ok(())
}

fn assert_supported_schema_version(data: &Json) -> ShareResult<()> {
    let version = data
        .get("schema_version")
        .and_then(Json::as_i64)
        .filter(|version| *version > 0);
    let Some(version) = version else {
        return Err(ConversationShareHttpClient::client_error(
            "invalid_contract",
            "Conversation share API response does not match the client contract",
        ));
    };
    if version > crate::types::CONVERSATION_SHARE_SCHEMA_VERSION {
        return Err(ConversationShareHttpClient::client_error(
            "unsupported_schema_version",
            "Conversation share payload requires a newer WitCode version",
        ));
    }
    Ok(())
}

fn parse_record(value: &Json) -> Result<ConversationShareRecord, String> {
    let record: ConversationShareRecord =
        serde_json::from_value(value.clone()).map_err(|error| error.to_string())?;
    validate_record(&record)?;
    Ok(record)
}

fn parse_preparation_response(value: &Json) -> Result<PreparationResponse, String> {
    let object = value
        .as_object()
        .ok_or_else(|| "not an object".to_owned())?;
    let preparation_id = object
        .get("preparation_id")
        .and_then(Json::as_str)
        .filter(|value| !value.trim().is_empty())
        .ok_or_else(|| "missing preparation_id".to_owned())?
        .to_owned();
    let access_mode: ShareAccessMode =
        serde_json::from_value(object.get("access_mode").cloned().unwrap_or(Json::Null))
            .map_err(|error| error.to_string())?;
    let expires_at = object
        .get("expires_at")
        .and_then(Json::as_i64)
        .filter(|value| *value >= 0)
        .ok_or_else(|| "invalid expires_at".to_owned())?;
    match object.get("status").and_then(Json::as_str) {
        Some("preparing") => Ok(PreparationResponse::Preparing {
            preparation_id,
            access_mode,
            expires_at,
        }),
        Some("confirmed") => {
            let share_value = object
                .get("share")
                .ok_or_else(|| "missing share".to_owned())?;
            let share = parse_record(share_value)?;
            Ok(PreparationResponse::Confirmed {
                preparation_id,
                access_mode,
                expires_at,
                share,
            })
        }
        _ => Err("invalid preparation status".to_owned()),
    }
}

/// Computes the payload hash used by the preparation request (`sha256` of the
/// canonical confirm request JSON).
pub fn confirm_payload_sha256(request: &ConversationShareConfirmRequest) -> ShareResult<String> {
    let value = serde_json::to_value(request).map_err(|error| {
        ConversationShareHttpClient::client_error(
            "invalid_contract",
            format!("Conversation share confirm request cannot be serialized: {error}"),
        )
    })?;
    crate::integrity::sha256_conversation_share_json(&value)
        .map_err(|message| ConversationShareHttpClient::client_error("invalid_contract", message))
}
