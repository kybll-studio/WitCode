//! Native port of `feedbackHttpClient.ts`.
//!
//! Implements the feedback backend protocol (feedback ticket CRUD, anonymous
//! access-token issuance and OSS multipart uploads) over `reqwest`, including
//! the upstream response-envelope unwrapping, mapping helpers and redaction.

use std::future::Future;
use std::path::Path;
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use base64::Engine;
use futures_util::stream;
use regex::Regex;
use reqwest::{Method, StatusCode};
use serde_json::{Map, Value as Json};
use tokio::io::AsyncReadExt;
use tokio::sync::watch;
use witcode_storage::paths::WitcodeEnv;

use crate::error::{ServiceError, ServiceResult};
use crate::http::{slot_client, HttpClientSlot};
use crate::wire::json_to_value;
use witcode_rpc::Value;

use super::device::{node_arch, node_platform};
use super::json_lite::write_json_string;
use super::privacy::redact_feedback_text;

const FEEDBACK_MAX_ATTACHMENT_BYTES: u64 = 100 * 1024 * 1024;
const FEEDBACK_MAX_LOG_ATTACHMENT_BYTES: u64 = 1024 * 1024 * 1024;
const FEEDBACK_CREATE_TIMEOUT: Duration = Duration::from_secs(30);
const DEFAULT_REQUEST_TIMEOUT: Duration = Duration::from_secs(30);
const FEEDBACK_ACCESS_TOKEN_INVALID_CODE: i64 = 3601;

pub(crate) const FEEDBACK_UPLOAD_CANCELED_NAME: &str = "FeedbackUploadCanceledError";
pub(crate) const FEEDBACK_API_ERROR_NAME: &str = "FeedbackApiError";

pub(crate) type Headers = Vec<(String, String)>;
pub(crate) type UploadProgressCallback = Arc<dyn Fn(u64, u64) + Send + Sync>;

// ── Abort controller ────────────────────────────────────────────────────────

#[derive(Debug)]
struct AbortState {
    tx: watch::Sender<bool>,
    rx: watch::Receiver<bool>,
}

#[derive(Debug, Clone)]
pub(crate) struct AbortSignal {
    rx: watch::Receiver<bool>,
}

impl AbortSignal {
    pub(crate) fn is_aborted(&self) -> bool {
        *self.rx.borrow()
    }

    pub(crate) async fn wait_aborted(&self) {
        if *self.rx.borrow() {
            return;
        }
        let mut rx = self.rx.clone();
        let _ = rx.wait_for(|aborted| *aborted).await;
    }
}

#[derive(Debug)]
pub(crate) struct AbortController {
    state: Arc<AbortState>,
}

impl AbortController {
    pub(crate) fn new() -> Self {
        let (tx, rx) = watch::channel(false);
        Self {
            state: Arc::new(AbortState { tx, rx }),
        }
    }

    pub(crate) fn signal(&self) -> AbortSignal {
        AbortSignal {
            rx: self.state.rx.clone(),
        }
    }

    pub(crate) fn abort(&self) {
        let _ = self.state.tx.send(true);
    }
}

impl Default for AbortController {
    fn default() -> Self {
        Self::new()
    }
}

fn abort_error() -> ServiceError {
    ServiceError::named("AbortError", "This operation was aborted")
}

pub(crate) fn upload_canceled_error() -> ServiceError {
    ServiceError::named(FEEDBACK_UPLOAD_CANCELED_NAME, "Feedback upload canceled")
}

pub(crate) fn is_upload_canceled_error(error: &ServiceError) -> bool {
    error.name == FEEDBACK_UPLOAD_CANCELED_NAME
}

fn feedback_api_error(message: impl Into<String>, code: &Json) -> ServiceError {
    ServiceError::named(FEEDBACK_API_ERROR_NAME, message).with_code(value_to_rpc_code(code))
}

fn value_to_rpc_code(code: &Json) -> Value {
    match code {
        Json::Number(number) => {
            if let Some(integer) = number.as_i64() {
                if let Ok(value) = i32::try_from(integer) {
                    Value::Int(value)
                } else {
                    Value::Float(integer as f64)
                }
            } else if let Some(value) = number.as_f64() {
                Value::Float(value)
            } else {
                Value::Null
            }
        }
        Json::String(text) => Value::String(text.clone()),
        Json::Bool(flag) => Value::Bool(*flag),
        Json::Null => Value::Null,
        other => json_to_value(other.clone()),
    }
}

fn error_code_as_f64(error: &ServiceError) -> Option<f64> {
    match error.code.as_ref()? {
        Value::Int(value) => Some(f64::from(*value)),
        Value::Float(value) => Some(*value),
        _ => None,
    }
}

pub(crate) fn is_feedback_access_token_invalid_error(error: &ServiceError) -> bool {
    error.name == FEEDBACK_API_ERROR_NAME
        && error_code_as_f64(error) == Some(FEEDBACK_ACCESS_TOKEN_INVALID_CODE as f64)
}

// ── Header helpers ──────────────────────────────────────────────────────────

pub(crate) fn user_request_auth_headers(jwt_token: &str) -> Headers {
    vec![("Authorization".to_owned(), format!("Bearer {jwt_token}"))]
}

pub(crate) fn anonymous_request_auth_headers(access_token: &str) -> Headers {
    vec![("X-Feedback-AccessToken".to_owned(), access_token.to_owned())]
}

fn get_header_value<'a>(headers: &'a [(String, String)], name: &str) -> Option<&'a str> {
    headers
        .iter()
        .find(|(key, _)| key.eq_ignore_ascii_case(name))
        .map(|(_, value)| value.as_str())
}

fn with_request_id_header(mut headers: Headers) -> Headers {
    if get_header_value(&headers, "x-request-id").is_none() {
        headers.push(("x-request-id".to_owned(), uuid::Uuid::new_v4().to_string()));
    }
    headers
}

fn merge_request_headers(auth_headers: &[(String, String)], extra: &[(String, String)]) -> Headers {
    let mut merged: Headers = auth_headers.to_vec();
    for (key, value) in extra {
        if let Some(existing) = merged
            .iter_mut()
            .find(|(candidate, _)| candidate.eq_ignore_ascii_case(key))
        {
            existing.1 = value.clone();
        } else {
            merged.push((key.clone(), value.clone()));
        }
    }
    with_request_id_header(merged)
}

fn json_body_headers() -> Headers {
    vec![("Content-Type".to_owned(), "application/json".to_owned())]
}

// ── Small JSON/JS helpers ───────────────────────────────────────────────────

fn read_string(value: Option<&Json>) -> Option<String> {
    let text = value?.as_str()?;
    let trimmed = text.trim();
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed.to_owned())
    }
}

fn truthy_json(value: &Json) -> bool {
    match value {
        Json::Null => false,
        Json::Bool(flag) => *flag,
        Json::Number(number) => number.as_f64().map(|value| value != 0.0).unwrap_or(false),
        Json::String(text) => !text.is_empty(),
        Json::Array(_) | Json::Object(_) => true,
    }
}

fn format_js_number(value: f64) -> String {
    if value.is_finite() && value.fract() == 0.0 && value.abs() < 1e21 {
        format!("{}", value as i64)
    } else {
        format!("{value}")
    }
}

fn js_value_to_string(value: &Json) -> String {
    match value {
        Json::Null => "null".to_owned(),
        Json::Bool(flag) => flag.to_string(),
        Json::Number(number) => number
            .as_f64()
            .map(format_js_number)
            .unwrap_or_else(|| number.to_string()),
        Json::String(text) => text.clone(),
        other => other.to_string(),
    }
}

fn now_utc_iso(now_ms: i64) -> String {
    chrono::DateTime::<chrono::Utc>::from_timestamp_millis(now_ms)
        .map(|datetime| datetime.format("%Y-%m-%dT%H:%M:%S%.3fZ").to_string())
        .unwrap_or_else(|| "1970-01-01T00:00:00.000Z".to_owned())
}

fn number_to_iso(seconds: f64, fallback_now_ms: i64) -> String {
    let millis = (seconds * 1000.0).trunc();
    if millis.is_finite() && millis.abs() <= 8_640_000_000_000_000.0 {
        let ms = millis as i64;
        if let Some(datetime) = chrono::DateTime::<chrono::Utc>::from_timestamp_millis(ms) {
            return datetime.format("%Y-%m-%dT%H:%M:%S%.3fZ").to_string();
        }
    }
    now_utc_iso(fallback_now_ms)
}

fn numeric_string_regex() -> &'static Regex {
    static REGEX: OnceLock<Regex> = OnceLock::new();
    REGEX.get_or_init(|| Regex::new(r"^\d+$").expect("numeric string regex"))
}

fn iso_date_prefix_regex() -> &'static Regex {
    static REGEX: OnceLock<Regex> = OnceLock::new();
    REGEX.get_or_init(|| Regex::new(r"^\d{4}-\d{2}-\d{2}T").expect("iso date prefix regex"))
}

fn iso_with_zone_suffix_regex() -> &'static Regex {
    static REGEX: OnceLock<Regex> = OnceLock::new();
    REGEX.get_or_init(|| Regex::new(r"(?:Z|[+-]\d{2}:?\d{2})$").expect("iso zone suffix regex"))
}

pub(crate) fn normalize_feedback_time(
    value: Option<&Json>,
    fallback: Option<&str>,
    now_ms: i64,
) -> String {
    if let Some(Json::Number(number)) = value {
        if let Some(seconds) = number.as_f64() {
            if seconds.is_finite() {
                return number_to_iso(seconds, now_ms);
            }
        }
    }
    let Some(string_value) = read_string(value) else {
        return fallback
            .map(ToOwned::to_owned)
            .unwrap_or_else(|| now_utc_iso(now_ms));
    };
    if numeric_string_regex().is_match(&string_value) {
        if let Ok(seconds) = string_value.parse::<f64>() {
            return number_to_iso(seconds, now_ms);
        }
    }
    if iso_date_prefix_regex().is_match(&string_value)
        && !iso_with_zone_suffix_regex().is_match(&string_value)
    {
        return format!("{string_value}Z");
    }
    string_value
}

pub(crate) fn to_stable_numeric_id(value: Option<&Json>, fallback_id: i64) -> Json {
    if let Some(Json::Number(number)) = value {
        if number.as_f64().map(f64::is_finite).unwrap_or(false) {
            return value.cloned().unwrap_or(Json::Null);
        }
    }
    let Some(text) = read_string(value) else {
        return Json::Number(fallback_id.into());
    };
    let mut hash: u32 = 0;
    for unit in text.encode_utf16() {
        hash = hash.wrapping_mul(31).wrapping_add(u32::from(unit));
    }
    if hash == 0 {
        Json::Number(fallback_id.into())
    } else {
        Json::Number(u64::from(hash).into())
    }
}

fn image_kind_regex() -> &'static Regex {
    static REGEX: OnceLock<Regex> = OnceLock::new();
    REGEX.get_or_init(|| {
        Regex::new(r"(?i)\.(?:png|jpe?g|gif|webp|bmp)$").expect("image extension regex")
    })
}

fn zip_extension_regex() -> &'static Regex {
    static REGEX: OnceLock<Regex> = OnceLock::new();
    REGEX.get_or_init(|| Regex::new(r"(?i)\.zip$").expect("zip extension regex"))
}

fn infer_attachment_kind(filename: &str, content_type: Option<&str>) -> &'static str {
    if content_type
        .map(|value| value.starts_with("image/"))
        .unwrap_or(false)
    {
        return "image";
    }
    if zip_extension_regex().is_match(filename) {
        return "log";
    }
    if image_kind_regex().is_match(filename) {
        return "image";
    }
    "other"
}

fn map_feedback_status(status: Option<&Json>) -> &'static str {
    match read_string(status).as_deref() {
        Some("closed") | Some("已归档") => "已归档",
        _ => "已提交",
    }
}

fn parse_feedback_ticket_type(value: Option<&Json>, fallback: &str) -> String {
    match read_string(value).as_deref() {
        Some("usage") => "usage".to_owned(),
        Some("feature") => "feature".to_owned(),
        Some("performance") => "performance".to_owned(),
        Some("bug") => "bug".to_owned(),
        _ => fallback.to_owned(),
    }
}

fn parse_feedback_ticket_severity(value: Option<&Json>) -> Option<String> {
    match read_string(value).as_deref() {
        Some("P1-高") => Some("P1-高".to_owned()),
        Some("P2-中") => Some("P2-中".to_owned()),
        Some("P3-低") => Some("P3-低".to_owned()),
        _ => None,
    }
}

fn property<'a>(object: Option<&'a Json>, key: &str) -> Option<&'a Json> {
    object?.get(key)
}

fn nullish<'a>(first: Option<&'a Json>, second: Option<&'a Json>) -> Option<&'a Json> {
    match first {
        Some(Json::Null) | None => second,
        Some(value) => Some(value),
    }
}

fn map_attachment(attachment: Option<&Json>, fallback_id: i64, now_ms: i64) -> Json {
    let filename = read_string(property(attachment, "file_name"))
        .or_else(|| read_string(property(attachment, "filename")))
        .unwrap_or_else(|| "attachment".to_owned());
    let content_type = read_string(property(attachment, "content_type"));
    let id_source = nullish(
        property(attachment, "attachment_id"),
        property(attachment, "id"),
    );
    let size = match property(attachment, "size") {
        Some(Json::Number(number)) => Json::Number(number.clone()),
        _ => Json::Number(0.into()),
    };
    let mut map = Map::new();
    map.insert(
        "id".to_owned(),
        to_stable_numeric_id(id_source, fallback_id),
    );
    map.insert(
        "kind".to_owned(),
        Json::String(infer_attachment_kind(&filename, content_type.as_deref()).to_owned()),
    );
    map.insert("filename".to_owned(), Json::String(filename));
    map.insert("size".to_owned(), size);
    map.insert("redacted".to_owned(), Json::Bool(false));
    map.insert(
        "content_type".to_owned(),
        content_type.clone().map(Json::String).unwrap_or(Json::Null),
    );
    map.insert(
        "download_url".to_owned(),
        read_string(property(attachment, "download_url"))
            .map(Json::String)
            .unwrap_or(Json::Null),
    );
    map.insert(
        "preview_url".to_owned(),
        read_string(property(attachment, "preview_url"))
            .map(Json::String)
            .unwrap_or(Json::Null),
    );
    map.insert(
        "created_at".to_owned(),
        Json::String(normalize_feedback_time(
            property(attachment, "created_at"),
            None,
            now_ms,
        )),
    );
    Json::Object(map)
}

fn map_attachment_to_comment_attachment(
    attachment: Option<&Json>,
    fallback_id: i64,
    now_ms: i64,
) -> Json {
    let mapped = map_attachment(attachment, fallback_id, now_ms);
    let mut map = Map::new();
    for key in [
        "id",
        "filename",
        "size",
        "content_type",
        "download_url",
        "preview_url",
    ] {
        if let Some(value) = mapped.get(key) {
            map.insert(key.to_owned(), value.clone());
        }
    }
    Json::Object(map)
}

fn map_message_to_comment(message: Option<&Json>, fallback_id: i64, now_ms: i64) -> Json {
    let sender_type = read_string(property(message, "sender_type"));
    let is_staff = matches!(sender_type.as_deref(), Some("staff") | Some("admin"));
    let message_id_raw = property(message, "message_id");
    let id = to_stable_numeric_id(message_id_raw, fallback_id);
    let body = read_string(property(property(message, "content"), "text")).unwrap_or_default();
    let attachments: Vec<Json> = property(message, "attachments")
        .and_then(Json::as_array)
        .map(|items| {
            items
                .iter()
                .enumerate()
                .map(|(index, item)| {
                    map_attachment_to_comment_attachment(Some(item), index as i64 + 1, now_ms)
                })
                .collect()
        })
        .unwrap_or_default();
    let mut map = Map::new();
    map.insert("id".to_owned(), id);
    map.insert(
        "message_id".to_owned(),
        message_id_raw.cloned().unwrap_or(Json::Null),
    );
    map.insert("body".to_owned(), Json::String(body));
    map.insert("is_staff".to_owned(), Json::Bool(is_staff));
    map.insert("attachments".to_owned(), Json::Array(attachments));
    map.insert(
        "created_at".to_owned(),
        Json::String(normalize_feedback_time(
            property(message, "created_at"),
            None,
            now_ms,
        )),
    );
    Json::Object(map)
}

fn build_detail_events(created_at: &str, comments: &[Json]) -> Vec<Json> {
    let mut events = vec![{
        let mut map = Map::new();
        map.insert("id".to_owned(), Json::Number(1.into()));
        map.insert("type".to_owned(), Json::String("created".to_owned()));
        map.insert("summary".to_owned(), Json::String("已提交".to_owned()));
        map.insert("created_at".to_owned(), Json::String(created_at.to_owned()));
        Json::Object(map)
    }];
    for (index, comment) in comments.iter().enumerate() {
        let is_staff = comment
            .get("is_staff")
            .and_then(Json::as_bool)
            .unwrap_or(false);
        let mut payload = Map::new();
        payload.insert(
            "comment_id".to_owned(),
            comment.get("id").cloned().unwrap_or(Json::Null),
        );
        let mut map = Map::new();
        map.insert("id".to_owned(), Json::Number(((index as i64) + 2).into()));
        map.insert(
            "type".to_owned(),
            Json::String(
                if is_staff {
                    "staff_replied"
                } else {
                    "user_replied"
                }
                .to_owned(),
            ),
        );
        map.insert(
            "summary".to_owned(),
            Json::String(
                if is_staff {
                    "客服已回复"
                } else {
                    "用户补充了反馈"
                }
                .to_owned(),
            ),
        );
        map.insert("payload".to_owned(), Json::Object(payload));
        map.insert(
            "created_at".to_owned(),
            comment.get("created_at").cloned().unwrap_or(Json::Null),
        );
        events.push(Json::Object(map));
    }
    events
}

fn map_ticket_summary(ticket: Option<&Json>, now_ms: i64) -> Json {
    let created_at = normalize_feedback_time(property(ticket, "created_at"), None, now_ms);
    let ticket_id = property(ticket, "ticket_id").cloned().unwrap_or(Json::Null);
    let title = read_string(property(ticket, "title"))
        .map(Json::String)
        .unwrap_or_else(|| ticket_id.clone());
    let mut map = Map::new();
    map.insert("id".to_owned(), ticket_id);
    map.insert("title".to_owned(), title);
    map.insert("type".to_owned(), Json::String("bug".to_owned()));
    map.insert(
        "status".to_owned(),
        Json::String(map_feedback_status(property(ticket, "status")).to_owned()),
    );
    map.insert("created_at".to_owned(), Json::String(created_at.clone()));
    map.insert(
        "updated_at".to_owned(),
        Json::String(normalize_feedback_time(
            property(ticket, "updated_at"),
            Some(&created_at),
            now_ms,
        )),
    );
    Json::Object(map)
}

fn map_ticket_detail(ticket: Option<&Json>, now_ms: i64) -> Json {
    let summary = map_ticket_summary(ticket, now_ms);
    let content = property(ticket, "content");
    let fallback_type = summary
        .get("type")
        .and_then(Json::as_str)
        .unwrap_or("bug")
        .to_owned();
    let ticket_type = parse_feedback_ticket_type(property(content, "category"), &fallback_type);
    let severity = parse_feedback_ticket_severity(property(content, "severity"));
    let device = environment_to_device_info(property(ticket, "environment"));
    let comments: Vec<Json> = property(ticket, "messages")
        .and_then(Json::as_array)
        .map(|items| {
            items
                .iter()
                .enumerate()
                .map(|(index, item)| map_message_to_comment(Some(item), index as i64 + 1, now_ms))
                .collect()
        })
        .unwrap_or_default();
    let attachments: Vec<Json> = property(ticket, "attachments")
        .and_then(Json::as_array)
        .map(|items| {
            items
                .iter()
                .enumerate()
                .map(|(index, item)| map_attachment(Some(item), index as i64 + 1, now_ms))
                .collect()
        })
        .unwrap_or_default();
    let created_at = summary
        .get("created_at")
        .and_then(Json::as_str)
        .unwrap_or("")
        .to_owned();
    let events = build_detail_events(&created_at, &comments);
    let mut map = summary.as_object().cloned().unwrap_or_default();
    map.insert("type".to_owned(), Json::String(ticket_type));
    map.insert(
        "description".to_owned(),
        Json::String(read_string(property(content, "description")).unwrap_or_default()),
    );
    map.insert("attachments".to_owned(), Json::Array(attachments));
    map.insert("comments".to_owned(), Json::Array(comments));
    map.insert("events".to_owned(), Json::Array(events));
    if let Some(severity) = severity {
        map.insert("severity".to_owned(), Json::String(severity));
    }
    map.insert("device".to_owned(), device);
    Json::Object(map)
}

fn map_created_ticket(ticket: Option<&Json>, input: &Json, now_ms: i64) -> Json {
    let ticket_created_at = normalize_feedback_time(property(ticket, "created_at"), None, now_ms);
    let mut detail = Map::new();
    detail.insert(
        "id".to_owned(),
        property(ticket, "ticket_id").cloned().unwrap_or(Json::Null),
    );
    detail.insert(
        "title".to_owned(),
        input.get("title").cloned().unwrap_or(Json::Null),
    );
    detail.insert(
        "type".to_owned(),
        input.get("type").cloned().unwrap_or(Json::Null),
    );
    detail.insert(
        "status".to_owned(),
        Json::String(map_feedback_status(property(ticket, "status")).to_owned()),
    );
    detail.insert(
        "created_at".to_owned(),
        Json::String(ticket_created_at.clone()),
    );
    detail.insert(
        "updated_at".to_owned(),
        Json::String(normalize_feedback_time(
            property(ticket, "updated_at"),
            Some(&ticket_created_at),
            now_ms,
        )),
    );
    detail.insert(
        "description".to_owned(),
        input.get("description").cloned().unwrap_or(Json::Null),
    );
    detail.insert("attachments".to_owned(), Json::Array(Vec::new()));
    detail.insert("comments".to_owned(), Json::Array(Vec::new()));
    detail.insert("events".to_owned(), Json::Array(Vec::new()));
    for key in ["severity", "module", "framework"] {
        if let Some(value) = input.get(key) {
            if truthy_json(value) {
                detail.insert(key.to_owned(), value.clone());
            }
        }
    }
    detail.insert(
        "reporter".to_owned(),
        match input.get("reporter") {
            Some(Json::Null) | None => Json::Null,
            Some(value) => value.clone(),
        },
    );
    detail.insert(
        "device".to_owned(),
        match input.get("device") {
            Some(Json::Null) | None => Json::Null,
            Some(value) => value.clone(),
        },
    );
    Json::Object(detail)
}

fn environment_to_device_info(environment: Option<&Json>) -> Json {
    let Some(environment) = environment else {
        return Json::Null;
    };
    if environment.is_null() {
        return Json::Null;
    }
    let Some(environment) = environment.as_object() else {
        return Json::Null;
    };
    let mut device = Map::new();
    let string_fields: [(&str, &str); 14] = [
        ("appVersion", "app_version"),
        ("buildCommitId", "build_commit_id"),
        ("buildTime", "build_time"),
        ("electronVersion", "electron_version"),
        ("nodeVersion", "node_version"),
        ("osType", "os_type"),
        ("osPlatform", "os_platform"),
        ("osRelease", "os_release"),
        ("osVersion", "os_version"),
        ("osArch", "os_arch"),
        ("agentProvider", "agent_provider"),
        ("agentFramework", "agent_framework"),
        ("agentModel", "agent_model"),
        ("agentModelDisplay", "agent_model_display"),
    ];
    for (target, source) in string_fields {
        if target == "osPlatform" {
            let value = nullish(
                environment.get("os_platform"),
                environment.get("os_category"),
            );
            if let Some(text) = read_string(value) {
                device.insert(target.to_owned(), Json::String(text));
            }
            continue;
        }
        if let Some(text) = read_string(environment.get(source)) {
            device.insert(target.to_owned(), Json::String(text));
        }
    }
    if let Some(Json::Number(number)) = environment.get("agent_model_option_count") {
        device.insert(
            "agentModelOptionCount".to_owned(),
            Json::Number(number.clone()),
        );
    }
    if let Some(Json::Array(preview)) = environment.get("agent_model_options_preview") {
        let filtered: Vec<Json> = preview
            .iter()
            .filter(|item| item.is_string())
            .cloned()
            .collect();
        device.insert("agentModelOptionsPreview".to_owned(), Json::Array(filtered));
    }
    if device.is_empty() {
        Json::Null
    } else {
        Json::Object(device)
    }
}

// ── Request plumbing ────────────────────────────────────────────────────────

async fn with_abort<F: Future>(future: F, signal: Option<&AbortSignal>) -> Result<F::Output, ()> {
    match signal {
        None => Ok(future.await),
        Some(signal) => {
            if signal.is_aborted() {
                return Err(());
            }
            let mut future = Box::pin(future);
            tokio::select! {
                biased;
                _ = signal.wait_aborted() => Err(()),
                output = &mut future => Ok(output),
            }
        }
    }
}

async fn delay_or_abort(duration: Duration, signal: Option<&AbortSignal>) -> Result<(), ()> {
    match signal {
        None => {
            tokio::time::sleep(duration).await;
            Ok(())
        }
        Some(signal) => {
            tokio::select! {
                biased;
                _ = signal.wait_aborted() => Err(()),
                _ = tokio::time::sleep(duration) => Ok(()),
            }
        }
    }
}

fn is_retryable_handshake_error(error: &reqwest::Error) -> bool {
    error.is_connect()
        || (error.is_timeout() && {
            let message = error.to_string().to_ascii_lowercase();
            message.contains("connection attempts timed out")
                || message.contains("connect etimedout")
                || message.contains("connection timed out")
        })
}

fn read_response_error(text: &str, status: StatusCode) -> String {
    if let Ok(parsed) = serde_json::from_str::<Json>(text) {
        if let Some(object) = parsed.as_object() {
            if let Some(message) = object.get("msg").and_then(Json::as_str) {
                if !message.trim().is_empty() {
                    return message.to_owned();
                }
            }
            if let Some(detail) = object.get("detail").and_then(Json::as_str) {
                return detail.to_owned();
            }
        }
    }
    if text.is_empty() {
        format!("HTTP {}", status.as_u16())
    } else {
        text.to_owned()
    }
}

fn unwrap_feedback_response(value: Json) -> ServiceResult<Json> {
    let Some(object) = value.as_object() else {
        return Ok(value);
    };
    if !object.contains_key("code") {
        return Ok(value);
    }
    let code = object.get("code").cloned().unwrap_or(Json::Null);
    let is_zero = matches!(&code, Json::Number(number) if number.as_f64() == Some(0.0));
    if !is_zero {
        let message = object
            .get("msg")
            .and_then(Json::as_str)
            .map(str::trim)
            .filter(|text| !text.is_empty())
            .map(ToOwned::to_owned)
            .unwrap_or_else(|| format!("Feedback API error {}", js_value_to_string(&code)));
        return Err(feedback_api_error(message, &code));
    }
    Ok(object.get("data").cloned().unwrap_or(Json::Null))
}

pub(crate) fn encode_uri_component(value: &str) -> String {
    let mut output = String::new();
    for byte in value.as_bytes() {
        let character = *byte as char;
        let unreserved = character.is_ascii_alphanumeric()
            || matches!(
                character,
                '-' | '_' | '.' | '~' | '!' | '*' | '\'' | '(' | ')'
            );
        if unreserved && *byte < 0x80 {
            output.push(character);
        } else {
            output.push_str(&format!("%{byte:02X}"));
        }
    }
    output
}

pub(crate) fn basename_platform(path: &str) -> String {
    let is_separator = |character: char| character == '/' || (cfg!(windows) && character == '\\');
    let trimmed = path.trim_end_matches(is_separator);
    if trimmed.is_empty() {
        return String::new();
    }
    trimmed
        .rsplit(is_separator)
        .next()
        .unwrap_or(trimmed)
        .to_owned()
}

pub(crate) fn build_feedback_list_path(query: Option<&Json>) -> String {
    let object = query.and_then(Json::as_object);
    let mut params = Vec::new();
    if let Some(limit) = object.and_then(|map| map.get("limit")) {
        if let Some(number) = limit.as_f64() {
            if limit_is_set(number) {
                params.push(format!(
                    "limit={}",
                    encode_query_value(&format_js_number(number))
                ));
            }
        }
    }
    if let Some(offset) = object.and_then(|map| map.get("offset")) {
        if let Some(number) = offset.as_f64() {
            if limit_is_set(number) {
                params.push(format!(
                    "offset={}",
                    encode_query_value(&format_js_number(number))
                ));
            }
        }
    }
    if params.is_empty() {
        "/feedback/ticket".to_owned()
    } else {
        format!("/feedback/ticket?{}", params.join("&"))
    }
}

fn limit_is_set(number: f64) -> bool {
    number.is_finite() && number >= 0.0
}

fn encode_query_value(value: &str) -> String {
    // URLSearchParams uses application/x-www-form-urlencoded serialization.
    let mut output = String::new();
    for byte in value.as_bytes() {
        match *byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'*' | b'-' | b'.' | b'_' => {
                output.push(*byte as char)
            }
            b' ' => output.push('+'),
            other => output.push_str(&format!("%{other:02X}")),
        }
    }
    output
}

fn assign_defined(target: &mut Map<String, Json>, key: &str, value: Option<Json>) {
    let Some(value) = value else {
        return;
    };
    if value.is_null() {
        return;
    }
    if let Json::String(text) = &value {
        if text.is_empty() {
            return;
        }
        target.insert(
            key.to_owned(),
            Json::String(redact_feedback_text(text, false)),
        );
        return;
    }
    target.insert(key.to_owned(), value);
}

fn read_env_trimmed(env: &WitcodeEnv, key: &str) -> Option<String> {
    env.get_trimmed(key)
}

fn device_field<'a>(device: Option<&'a Json>, key: &str) -> Option<&'a Json> {
    device?.get(key)
}

fn feedback_client_platform(
    env: &WitcodeEnv,
    os_platform: Option<&Json>,
    os_arch: Option<&Json>,
) -> String {
    if let Some(override_platform) = read_env_trimmed(env, "WITCODE_TEST_CLIENT_CONFIG_PLATFORM") {
        return override_platform;
    }
    let platform = match os_platform {
        None => node_platform().to_owned(),
        Some(value) => js_value_to_string(value),
    };
    let arch = match os_arch {
        None => node_arch().to_owned(),
        Some(value) => js_value_to_string(value),
    };
    let target = match read_env_trimmed(env, "WITCODE_TEST_RELEASE_TARGET") {
        Some(override_target) => override_target,
        None => match platform.as_str() {
            "darwin" => "darwin".to_owned(),
            "linux" => "linux".to_owned(),
            "win32" => "windows".to_owned(),
            other => other.to_owned(),
        },
    };
    let resolved_arch = match read_env_trimmed(env, "WITCODE_TEST_RELEASE_ARCH") {
        Some(override_arch) => override_arch,
        None => match arch.as_str() {
            "x64" => "x86_64".to_owned(),
            "arm64" => "aarch64".to_owned(),
            other => other.to_owned(),
        },
    };
    format!("{target}-{resolved_arch}")
}

fn feedback_environment(env: &WitcodeEnv, input: &Json) -> Json {
    let device = input.get("device").filter(|value| !value.is_null());
    let mut environment = Map::new();
    assign_defined(
        &mut environment,
        "app_version",
        device_field(device, "appVersion").cloned(),
    );
    let platform = feedback_client_platform(
        env,
        device_field(device, "osPlatform"),
        device_field(device, "osArch"),
    );
    assign_defined(&mut environment, "platform", Some(Json::String(platform)));
    let release_channel =
        read_env_trimmed(env, "WITCODE_ENV").unwrap_or_else(|| "stable".to_owned());
    assign_defined(
        &mut environment,
        "release_channel",
        Some(Json::String(release_channel)),
    );
    let os_category = match device_field(device, "osPlatform") {
        Some(Json::Null) | None => Json::String(node_platform().to_owned()),
        Some(value) => value.clone(),
    };
    assign_defined(&mut environment, "os_category", Some(os_category));
    let os_version = match nullish(
        device_field(device, "osVersion"),
        device_field(device, "osRelease"),
    ) {
        Some(value) => Some(value.clone()),
        None => Some(Json::String("unknown".to_owned())),
    };
    assign_defined(&mut environment, "os_version", os_version);
    assign_defined(
        &mut environment,
        "build_commit_id",
        device_field(device, "buildCommitId").cloned(),
    );
    assign_defined(
        &mut environment,
        "build_time",
        device_field(device, "buildTime").cloned(),
    );
    assign_defined(
        &mut environment,
        "electron_version",
        device_field(device, "electronVersion").cloned(),
    );
    assign_defined(
        &mut environment,
        "node_version",
        device_field(device, "nodeVersion").cloned(),
    );
    assign_defined(
        &mut environment,
        "os_type",
        device_field(device, "osType").cloned(),
    );
    assign_defined(
        &mut environment,
        "os_platform",
        device_field(device, "osPlatform").cloned(),
    );
    assign_defined(
        &mut environment,
        "os_release",
        device_field(device, "osRelease").cloned(),
    );
    assign_defined(
        &mut environment,
        "os_arch",
        device_field(device, "osArch").cloned(),
    );
    assign_defined(
        &mut environment,
        "agent_provider",
        device_field(device, "agentProvider").cloned(),
    );
    let agent_framework = match device_field(device, "agentFramework") {
        Some(Json::Null) | None => input.get("framework").cloned(),
        Some(value) => Some(value.clone()),
    };
    assign_defined(&mut environment, "agent_framework", agent_framework);
    assign_defined(
        &mut environment,
        "agent_model",
        device_field(device, "agentModel").cloned(),
    );
    assign_defined(
        &mut environment,
        "agent_model_display",
        device_field(device, "agentModelDisplay").cloned(),
    );
    assign_defined(&mut environment, "source", input.get("source").cloned());
    Json::Object(environment)
}

fn build_oss_form_fields(credential: &Json) -> Vec<(String, String)> {
    let callback = credential.get("callback");
    let callback_url = callback
        .and_then(|value| value.get("url"))
        .and_then(Json::as_str)
        .unwrap_or("");
    let callback_body = callback
        .and_then(|value| value.get("body"))
        .and_then(Json::as_str)
        .unwrap_or("");
    let callback_content_type = callback
        .and_then(|value| value.get("content_type"))
        .and_then(Json::as_str)
        .unwrap_or("");
    let mut callback_json = String::from("{");
    callback_json.push_str("\"callbackUrl\":");
    write_json_string(&mut callback_json, callback_url);
    callback_json.push_str(",\"callbackBody\":");
    write_json_string(&mut callback_json, callback_body);
    callback_json.push_str(",\"callbackBodyType\":");
    write_json_string(&mut callback_json, callback_content_type);
    callback_json.push('}');
    let encoded_callback =
        base64::engine::general_purpose::STANDARD.encode(callback_json.as_bytes());
    let oss = credential.get("oss");
    let oss_value = |key: &str| -> String {
        oss.and_then(|value| value.get(key))
            .and_then(Json::as_str)
            .unwrap_or("")
            .to_owned()
    };
    let fields = vec![
        ("key".to_owned(), oss_value("path")),
        ("policy".to_owned(), oss_value("policy")),
        ("x-oss-signature".to_owned(), oss_value("x_oss_signature")),
        (
            "x-oss-signature-version".to_owned(),
            oss_value("x_oss_signature_version"),
        ),
        ("x-oss-credential".to_owned(), oss_value("x_oss_credential")),
        (
            "x-oss-security-token".to_owned(),
            oss_value("x_oss_security_token"),
        ),
        ("x-oss-date".to_owned(), oss_value("x_oss_date")),
        ("callback".to_owned(), encoded_callback),
        ("success_action_status".to_owned(), "200".to_owned()),
    ];
    fields
        .into_iter()
        .filter(|(_, value)| !value.is_empty())
        .collect()
}

fn escape_multipart_value(value: &str) -> String {
    value
        .chars()
        .map(|character| match character {
            '"' | '\r' | '\n' => '_',
            other => other,
        })
        .collect()
}

fn create_multipart_field(boundary: &str, name: &str, value: &str) -> Vec<u8> {
    format!(
        "--{boundary}\r\nContent-Disposition: form-data; name=\"{}\"\r\n\r\n{value}\r\n",
        escape_multipart_value(name)
    )
    .into_bytes()
}

fn credential_string(credential: &Json, path: &[&str]) -> String {
    let mut current = Some(credential);
    for segment in path {
        current = current.and_then(|value| value.get(*segment));
    }
    current.and_then(Json::as_str).unwrap_or("").to_owned()
}

pub(crate) struct FeedbackHttpClient {
    base_url: String,
    http: HttpClientSlot,
    env: WitcodeEnv,
    now: Arc<dyn Fn() -> i64 + Send + Sync>,
}

pub(crate) struct FeedbackUploadFileOptions {
    pub auth_headers: Headers,
    pub message_id: Option<String>,
    pub on_progress: Option<UploadProgressCallback>,
    pub signal: Option<AbortSignal>,
}

impl FeedbackHttpClient {
    pub(crate) fn new(
        base_url: String,
        http: HttpClientSlot,
        env: WitcodeEnv,
        now: Arc<dyn Fn() -> i64 + Send + Sync>,
    ) -> Self {
        Self {
            base_url: base_url.trim_end_matches('/').to_owned(),
            http,
            env,
            now,
        }
    }

    fn now_ms(&self) -> i64 {
        (self.now)()
    }

    pub(crate) fn base_url(&self) -> &str {
        &self.base_url
    }

    #[allow(clippy::too_many_arguments)]
    async fn request(
        &self,
        method: Method,
        path: &str,
        auth_headers: &[(String, String)],
        extra_headers: &[(String, String)],
        body: Option<String>,
        timeout: Duration,
        signal: Option<&AbortSignal>,
    ) -> ServiceResult<Json> {
        let headers = merge_request_headers(auth_headers, extra_headers);
        let url = format!("{}{}", self.base_url, path);
        let mut attempt: u32 = 1;
        let http = slot_client(&self.http)?;
        let response = loop {
            let mut builder = http.request(method.clone(), &url).timeout(timeout);
            for (name, value) in &headers {
                builder = builder.header(name.as_str(), value.as_str());
            }
            if let Some(body) = &body {
                builder = builder.body(body.clone());
            }
            let send_result = with_abort(builder.send(), signal).await;
            let send_result = match send_result {
                Ok(result) => result,
                Err(()) => return Err(abort_error()),
            };
            match send_result {
                Ok(response) => break response,
                Err(error) => {
                    if attempt >= 3 || !is_retryable_handshake_error(&error) {
                        return Err(ServiceError::named("Error", error.to_string()));
                    }
                    if delay_or_abort(Duration::from_millis(300 * u64::from(attempt)), signal)
                        .await
                        .is_err()
                    {
                        return Err(abort_error());
                    }
                    attempt += 1;
                }
            }
        };
        let status = response.status();
        let text_result = with_abort(response.text(), signal).await;
        let text = match text_result {
            Ok(Ok(text)) => text,
            Ok(Err(error)) => {
                if signal.map(AbortSignal::is_aborted).unwrap_or(false) {
                    return Err(abort_error());
                }
                return Err(ServiceError::named("Error", error.to_string()));
            }
            Err(()) => return Err(abort_error()),
        };
        if !status.is_success() {
            return Err(ServiceError::new(read_response_error(&text, status)));
        }
        if status.as_u16() == 204 {
            return Ok(Json::Null);
        }
        let parsed: Json = serde_json::from_str(&text)
            .map_err(|error| ServiceError::named("SyntaxError", error.to_string()))?;
        unwrap_feedback_response(parsed)
    }

    pub(crate) async fn issue_access_token(&self, signal: &AbortSignal) -> ServiceResult<String> {
        let result = self
            .request(
                Method::POST,
                "/feedback/access-token",
                &[],
                &[],
                None,
                FEEDBACK_CREATE_TIMEOUT,
                Some(signal),
            )
            .await?;
        match result.get("access_token") {
            Some(Json::String(token)) if !token.is_empty() => Ok(token.clone()),
            _ => Err(ServiceError::new(
                "Feedback access token missing in response",
            )),
        }
    }

    pub(crate) async fn create_ticket(
        &self,
        input: &Json,
        auth_headers: &[(String, String)],
        signal: &AbortSignal,
    ) -> ServiceResult<Json> {
        let title_raw = input
            .get("title")
            .and_then(Json::as_str)
            .unwrap_or("")
            .to_owned();
        let description_raw = input
            .get("description")
            .and_then(Json::as_str)
            .unwrap_or("")
            .to_owned();
        let mut content = Map::new();
        content.insert(
            "description".to_owned(),
            Json::String(redact_feedback_text(&description_raw, false)),
        );
        if let Some(category) = input.get("type") {
            content.insert("category".to_owned(), category.clone());
        }
        if let Some(function) = input.get("module") {
            content.insert("function".to_owned(), function.clone());
        }
        if let Some(severity) = input.get("severity") {
            content.insert("severity".to_owned(), severity.clone());
        }
        let mut body = Map::new();
        body.insert(
            "title".to_owned(),
            Json::String(redact_feedback_text(&title_raw, false)),
        );
        body.insert("content".to_owned(), Json::Object(content));
        if let Some(contact) = input.get("contact") {
            body.insert("contact".to_owned(), contact.clone());
        }
        body.insert(
            "environment".to_owned(),
            feedback_environment(&self.env, input),
        );
        let mut headers = json_body_headers();
        if let Some(locale) = input.get("locale") {
            if truthy_json(locale) {
                headers.push(("Accept-Language".to_owned(), js_value_to_string(locale)));
            }
        }
        let ticket = self
            .request(
                Method::POST,
                "/feedback/ticket",
                auth_headers,
                &headers,
                Some(Json::Object(body).to_string()),
                FEEDBACK_CREATE_TIMEOUT,
                Some(signal),
            )
            .await?;
        Ok(map_created_ticket(Some(&ticket), input, self.now_ms()))
    }

    pub(crate) async fn list(
        &self,
        query: Option<&Json>,
        auth_headers: &[(String, String)],
    ) -> ServiceResult<Json> {
        let path = build_feedback_list_path(query);
        let result = self
            .request(
                Method::GET,
                &path,
                auth_headers,
                &[],
                None,
                DEFAULT_REQUEST_TIMEOUT,
                None,
            )
            .await?;
        let now_ms = self.now_ms();
        let items = if let Some(object) = result.as_object() {
            match object.get("items") {
                None | Some(Json::Null) => Vec::new(),
                Some(Json::Array(items)) => items.clone(),
                Some(_) => return Err(ServiceError::new("Feedback list items must be an array")),
            }
        } else {
            return Err(ServiceError::new("Invalid feedback list response"));
        };
        let mapped: Vec<Json> = items
            .iter()
            .map(|item| map_ticket_summary(Some(item), now_ms))
            .collect();
        let query_object = query.and_then(Json::as_object);
        let status_filter = query_object
            .and_then(|map| map.get("status"))
            .filter(|value| truthy_json(value));
        let type_filter = query_object
            .and_then(|map| map.get("type"))
            .filter(|value| truthy_json(value));
        let filtered: Vec<Json> = mapped
            .into_iter()
            .filter(|item| {
                if let Some(status) = status_filter {
                    match (item.get("status"), status) {
                        (Some(Json::String(item_status)), Json::String(expected)) => {
                            if item_status != expected {
                                return false;
                            }
                        }
                        _ => return false,
                    }
                }
                if let Some(ticket_type) = type_filter {
                    match (item.get("type"), ticket_type) {
                        (Some(Json::String(item_type)), Json::String(expected)) => {
                            if item_type != expected {
                                return false;
                            }
                        }
                        _ => return false,
                    }
                }
                true
            })
            .collect();
        let total = filtered.len();
        let mut map = Map::new();
        map.insert("items".to_owned(), Json::Array(filtered));
        map.insert("total".to_owned(), Json::Number((total as u64).into()));
        Ok(Json::Object(map))
    }

    pub(crate) async fn get(
        &self,
        id: &str,
        auth_headers: &[(String, String)],
    ) -> ServiceResult<Json> {
        let path = format!("/feedback/ticket/{}", encode_uri_component(id));
        let ticket = self
            .request(
                Method::GET,
                &path,
                auth_headers,
                &[],
                None,
                DEFAULT_REQUEST_TIMEOUT,
                None,
            )
            .await?;
        Ok(map_ticket_detail(Some(&ticket), self.now_ms()))
    }

    pub(crate) async fn comment(
        &self,
        id: &str,
        body: &str,
        auth_headers: &[(String, String)],
    ) -> ServiceResult<Json> {
        let path = format!("/feedback/ticket/{}/message", encode_uri_component(id));
        let mut content = Map::new();
        content.insert(
            "text".to_owned(),
            Json::String(redact_feedback_text(body, false)),
        );
        let mut payload = Map::new();
        payload.insert("content".to_owned(), Json::Object(content));
        let message = self
            .request(
                Method::POST,
                &path,
                auth_headers,
                &json_body_headers(),
                Some(Json::Object(payload).to_string()),
                DEFAULT_REQUEST_TIMEOUT,
                None,
            )
            .await?;
        Ok(map_message_to_comment(Some(&message), 1, self.now_ms()))
    }

    pub(crate) async fn upload_file(
        &self,
        ticket_id: &str,
        kind: &str,
        file_path: &Path,
        filename: &str,
        content_type: &str,
        options: FeedbackUploadFileOptions,
    ) -> ServiceResult<Json> {
        if options
            .signal
            .as_ref()
            .map(AbortSignal::is_aborted)
            .unwrap_or(false)
        {
            return Err(upload_canceled_error());
        }
        let metadata = tokio::fs::metadata(file_path)
            .await
            .map_err(|error| ServiceError::new(error.to_string()))?;
        let size = metadata.len();
        let max_attachment_bytes = if kind == "log" {
            FEEDBACK_MAX_LOG_ATTACHMENT_BYTES
        } else {
            FEEDBACK_MAX_ATTACHMENT_BYTES
        };
        if size > max_attachment_bytes {
            return Err(ServiceError::new(format!(
                "Feedback attachment exceeds max size {max_attachment_bytes}"
            )));
        }
        let mut credential_body = Map::new();
        credential_body.insert("ticket_id".to_owned(), Json::String(ticket_id.to_owned()));
        let message_id = options
            .message_id
            .as_deref()
            .filter(|value| !value.is_empty());
        if let Some(message_id) = message_id {
            credential_body.insert("message_id".to_owned(), Json::String(message_id.to_owned()));
        }
        credential_body.insert("file_name".to_owned(), Json::String(filename.to_owned()));
        credential_body.insert("size".to_owned(), Json::Number(size.into()));
        let credential = self
            .request(
                Method::POST,
                "/feedback/attachment/upload-credential",
                &options.auth_headers,
                &json_body_headers(),
                Some(Json::Object(credential_body).to_string()),
                DEFAULT_REQUEST_TIMEOUT,
                None,
            )
            .await?;
        if let Some(max_size) = credential.get("max_size").and_then(Json::as_f64) {
            if (size as f64) > max_size {
                return Err(ServiceError::new(format!(
                    "Feedback attachment exceeds max size {}",
                    format_js_number(max_size)
                )));
            }
        }
        self.upload_oss_form(
            &credential,
            file_path,
            filename,
            content_type,
            size,
            options.on_progress,
            options.signal.as_ref(),
        )
        .await?;
        let attachment_id = credential.get("attachment_id");
        let mut attachment = Map::new();
        attachment.insert("id".to_owned(), to_stable_numeric_id(attachment_id, 1));
        attachment.insert("kind".to_owned(), Json::String(kind.to_owned()));
        attachment.insert("filename".to_owned(), Json::String(filename.to_owned()));
        attachment.insert("size".to_owned(), Json::Number(size.into()));
        attachment.insert("redacted".to_owned(), Json::Bool(false));
        attachment.insert(
            "content_type".to_owned(),
            Json::String(content_type.to_owned()),
        );
        attachment.insert("download_url".to_owned(), Json::Null);
        attachment.insert("preview_url".to_owned(), Json::Null);
        attachment.insert(
            "created_at".to_owned(),
            Json::String(now_utc_iso(self.now_ms())),
        );
        Ok(Json::Object(attachment))
    }

    #[allow(clippy::too_many_arguments)]
    async fn upload_oss_form(
        &self,
        credential: &Json,
        file_path: &Path,
        filename: &str,
        content_type: &str,
        size: u64,
        on_progress: Option<UploadProgressCallback>,
        signal: Option<&AbortSignal>,
    ) -> ServiceResult<()> {
        let http = slot_client(&self.http)?;
        let upload_host = credential_string(credential, &["oss", "host"]);
        let upload_url = url::Url::parse(&upload_host)
            .map_err(|error| ServiceError::new(format!("Invalid URL: {error}")))?;
        let boundary = format!("----witcode-feedback-{}", uuid::Uuid::new_v4());
        let fields = build_oss_form_fields(credential);
        let field_buffers: Vec<Vec<u8>> = fields
            .iter()
            .map(|(name, value)| create_multipart_field(&boundary, name, value))
            .collect();
        let file_header = format!(
            "--{boundary}\r\nContent-Disposition: form-data; name=\"file\"; filename=\"{}\"\r\nContent-Type: {content_type}\r\n\r\n",
            escape_multipart_value(filename)
        )
        .into_bytes();
        let closing = format!("\r\n--{boundary}--\r\n").into_bytes();
        let mut prefix = Vec::new();
        for buffer in &field_buffers {
            prefix.extend_from_slice(buffer);
        }
        prefix.extend_from_slice(&file_header);
        let content_length = prefix.len() as u64 + size + closing.len() as u64;
        if signal.map(AbortSignal::is_aborted).unwrap_or(false) {
            return Err(upload_canceled_error());
        }
        let file = tokio::fs::File::open(file_path)
            .await
            .map_err(|error| ServiceError::new(error.to_string()))?;
        struct UploadStreamState {
            prefix: Vec<u8>,
            prefix_sent: bool,
            file: tokio::fs::File,
            remaining: u64,
            closing: Vec<u8>,
            closing_sent: bool,
            uploaded: u64,
            size: u64,
            on_progress: Option<UploadProgressCallback>,
        }
        let progress_for_complete = on_progress.clone();
        let state = UploadStreamState {
            prefix,
            prefix_sent: false,
            file,
            remaining: size,
            closing,
            closing_sent: false,
            uploaded: 0,
            size,
            on_progress,
        };
        let body_stream = stream::unfold(state, |mut state| async move {
            if !state.prefix_sent {
                state.prefix_sent = true;
                let bytes = std::mem::take(&mut state.prefix);
                return Some((Ok::<Vec<u8>, std::io::Error>(bytes), state));
            }
            if state.remaining > 0 {
                let chunk_len = state.remaining.min(64 * 1024) as usize;
                let mut buffer = vec![0u8; chunk_len];
                match state.file.read(&mut buffer).await {
                    Ok(0) => {
                        let error = std::io::Error::new(
                            std::io::ErrorKind::UnexpectedEof,
                            "unexpected end of file",
                        );
                        return Some((Err(error), state));
                    }
                    Ok(read) => {
                        buffer.truncate(read);
                        state.remaining -= read as u64;
                        state.uploaded = (state.uploaded + read as u64).min(state.size);
                        if let Some(progress) = &state.on_progress {
                            progress(state.uploaded, state.size);
                        }
                        return Some((Ok(buffer), state));
                    }
                    Err(error) => return Some((Err(error), state)),
                }
            }
            if !state.closing_sent {
                state.closing_sent = true;
                let bytes = std::mem::take(&mut state.closing);
                return Some((Ok(bytes), state));
            }
            None
        });
        let request_future = http
            .post(upload_url)
            .header(
                "Content-Type",
                format!("multipart/form-data; boundary={boundary}"),
            )
            .header("Content-Length", content_length.to_string())
            .body(reqwest::Body::wrap_stream(body_stream))
            .send();
        let response = match with_abort(request_future, signal).await {
            Ok(Ok(response)) => response,
            Ok(Err(error)) => {
                if signal.map(AbortSignal::is_aborted).unwrap_or(false) {
                    return Err(upload_canceled_error());
                }
                return Err(ServiceError::new(error.to_string()));
            }
            Err(()) => return Err(upload_canceled_error()),
        };
        let status = response.status();
        let text_result = with_abort(response.text(), signal).await;
        let body_text = match text_result {
            Ok(Ok(text)) => text,
            Ok(Err(error)) => {
                if signal.map(AbortSignal::is_aborted).unwrap_or(false) {
                    return Err(upload_canceled_error());
                }
                return Err(ServiceError::new(error.to_string()));
            }
            Err(()) => return Err(upload_canceled_error()),
        };
        if !status.is_success() {
            return Err(ServiceError::new(format!(
                "OSS upload failed: HTTP {}{}",
                status.as_u16(),
                if body_text.is_empty() {
                    String::new()
                } else {
                    format!(": {body_text}")
                }
            )));
        }
        if let Some(progress) = &progress_for_complete {
            progress(size, size);
        }
        Ok(())
    }
}
