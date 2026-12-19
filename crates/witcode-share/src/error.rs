//! `ConversationShareServiceError` equivalent and its RPC wire mapping.

use std::collections::BTreeMap;
use std::fmt;

use serde_json::{json, Map, Value as Json};
use witcode_rpc::{Error as RpcCallError, RpcError, Value};

use crate::issue::{
    normalize_request_id, sanitize_conversation_share_issues, sanitize_failure_diagnostics,
    FailureIssue, ShareRejection,
};

pub type ShareResult<T> = Result<T, ShareError>;

pub const SERVICE_ERROR_NAME: &str = "ConversationShareServiceError";
pub const CLIENT_ERROR_NAME: &str = "ConversationShareClientError";

/// Error raised by the conversation-share service / HTTP client.
#[derive(Debug, Clone)]
pub struct ShareError {
    pub name: String,
    pub kind: String,
    pub message: String,
    pub reason_code: String,
    pub request_id: Option<String>,
    pub client_request_id: Option<String>,
    pub status: Option<u16>,
    pub code: Option<i64>,
    pub retry_after_ms: Option<u64>,
    pub rejection: Option<ShareRejection>,
    pub diagnostics: Option<BTreeMap<String, Json>>,
    pub issues: Option<Vec<FailureIssue>>,
    pub issue_count: usize,
    pub omitted_issue_count: usize,
}

fn infer_failure_reason_code(message: &str) -> &'static str {
    let lower = message.to_ascii_lowercase();
    let has = |needle: &str| lower.contains(&needle.to_ascii_lowercase());
    if has("running turns") {
        "running_turn"
    } else if has("streaming rows") {
        "streaming_row"
    } else if has("active tool calls") {
        "active_tool_call"
    } else if has("active subagents") || has("subagent detail") {
        "active_subagent"
    } else if has("attachment") || has("public input contains local write identity") {
        "input_attachment"
    } else if has("inline tool images") {
        "inline_tool_image"
    } else if has("timeline") || has("fork") || has("checkpoint") || has("summary references") {
        "unsupported_timeline"
    } else if has("local and inline urls") {
        "unsafe_url"
    } else if has("missing its product turn") || has("product turn identity") {
        "missing_product_turn"
    } else if has("selected product turns") || has("selected row") || has("selection") {
        "invalid_selection"
    } else if has("not allowed by server capabilities") {
        "artifact_type_not_allowed"
    } else if has("extension is missing") {
        "artifact_extension_missing"
    } else if has("outside the workspace") {
        "artifact_outside_workspace"
    } else if has("changed after") || has("file changed") || has("size/mtime") {
        "artifact_changed"
    } else if has("artifact ended")
        || has("artifact source")
        || has("artifact chunk")
        || has("artifact readable")
        || has("artifact cannot be read")
    {
        "artifact_read_failed"
    } else if has("artifact identifiers")
        || has("artifact manifest")
        || has("artifact acknowledgement")
        || has("artifact missing")
    {
        "artifact_manifest"
    } else if has("payload") || has("too many rows") || has("too many artifacts") {
        "payload_limit"
    } else {
        "invalid_conversation"
    }
}

impl ShareError {
    pub fn client(kind: impl Into<String>, message: impl Into<String>) -> Self {
        Self::named(CLIENT_ERROR_NAME, kind, message)
    }

    pub fn new(kind: impl Into<String>, message: impl Into<String>) -> Self {
        Self::named(SERVICE_ERROR_NAME, kind, message)
    }

    pub fn named(
        name: impl Into<String>,
        kind: impl Into<String>,
        message: impl Into<String>,
    ) -> Self {
        let message = message.into();
        let reason_code = infer_failure_reason_code(&message).to_owned();
        Self {
            name: name.into(),
            kind: kind.into(),
            message,
            reason_code,
            request_id: None,
            client_request_id: None,
            status: None,
            code: None,
            retry_after_ms: None,
            rejection: None,
            diagnostics: None,
            issues: None,
            issue_count: 0,
            omitted_issue_count: 0,
        }
    }

    pub fn with_name(mut self, name: impl Into<String>) -> Self {
        self.name = name.into();
        self
    }

    pub fn as_service_error(mut self) -> Self {
        self.name = SERVICE_ERROR_NAME.to_owned();
        self
    }

    pub fn with_reason_code(mut self, reason_code: impl Into<String>) -> Self {
        self.reason_code = reason_code.into();
        self
    }

    pub fn with_status(mut self, status: u16) -> Self {
        self.status = Some(status);
        self
    }

    pub fn with_code(mut self, code: i64) -> Self {
        self.code = Some(code);
        self
    }

    pub fn with_retry_after_ms(mut self, retry_after_ms: u64) -> Self {
        self.retry_after_ms = Some(retry_after_ms);
        self
    }

    pub fn with_request_id(mut self, request_id: Option<String>) -> Self {
        self.request_id = request_id.and_then(|value| normalize_request_id(&value));
        self
    }

    pub fn with_client_request_id(mut self, client_request_id: Option<String>) -> Self {
        self.client_request_id = client_request_id.and_then(|value| normalize_request_id(&value));
        self
    }

    pub fn with_rejection(mut self, rejection: Option<ShareRejection>) -> Self {
        self.rejection = rejection;
        self
    }

    pub fn with_issue(mut self, issue: FailureIssue) -> Self {
        self.set_issues(vec![issue]);
        self
    }

    pub fn with_issues(mut self, issues: Vec<FailureIssue>) -> Self {
        self.set_issues(issues);
        self
    }

    fn set_issues(&mut self, issues: Vec<FailureIssue>) {
        let sanitized = sanitize_conversation_share_issues(&issues);
        self.issue_count = sanitized.issue_count;
        self.omitted_issue_count = sanitized.omitted_issue_count;
        self.issues = (!sanitized.issues.is_empty()).then_some(sanitized.issues);
    }

    pub fn with_diagnostics(mut self, diagnostics: BTreeMap<String, Json>) -> Self {
        self.diagnostics = sanitize_failure_diagnostics(&diagnostics);
        self
    }

    /// Carries a diagnostic error code (e.g. `ENOENT`) under the safe `errno` key.
    pub fn with_errno(mut self, errno: &str) -> Self {
        let mut map = BTreeMap::new();
        map.insert("errno".to_owned(), Json::String(errno.to_owned()));
        self.diagnostics = sanitize_failure_diagnostics(&map);
        self
    }

    fn safe_details(&self) -> Option<Json> {
        let mut map = Map::new();
        if let Some(request_id) = &self.request_id {
            map.insert("requestId".to_owned(), Json::String(request_id.clone()));
        }
        if let Some(client_request_id) = &self.client_request_id {
            map.insert(
                "clientRequestId".to_owned(),
                Json::String(client_request_id.clone()),
            );
        }
        if let Some(rejection) = &self.rejection {
            map.insert(
                "rejection".to_owned(),
                serde_json::to_value(rejection).unwrap_or(Json::Null),
            );
        }
        if let Some(status) = self.status {
            map.insert("status".to_owned(), json!(status));
        }
        if let Some(code) = self.code {
            map.insert("code".to_owned(), json!(code));
        }
        map.insert(
            "reasonCode".to_owned(),
            Json::String(self.reason_code.clone()),
        );
        if let Some(diagnostics) = &self.diagnostics {
            map.insert(
                "diagnostics".to_owned(),
                Json::Object(
                    diagnostics
                        .iter()
                        .map(|(key, value)| (key.clone(), value.clone()))
                        .collect(),
                ),
            );
        }
        if let Some(issues) = &self.issues {
            map.insert(
                "issues".to_owned(),
                serde_json::to_value(issues).unwrap_or(Json::Null),
            );
        }
        if self.issue_count > 0 {
            map.insert("issueCount".to_owned(), json!(self.issue_count));
            map.insert(
                "omittedIssueCount".to_owned(),
                json!(self.omitted_issue_count),
            );
        }
        (!map.is_empty()).then_some(Json::Object(map))
    }

    pub fn to_rpc(&self) -> RpcError {
        let mut rpc = RpcError::named(self.name.clone(), self.message.clone());
        rpc = rpc.with_kind(Value::String(self.kind.clone()));
        if let Some(status) = self.status {
            rpc = rpc.with_status(Value::Int(i32::from(status)));
        }
        if let Some(code) = self.code {
            rpc = rpc.with_code(number_value(code));
        }
        if let Some(retry_after_ms) = self.retry_after_ms {
            rpc = rpc.with_retry_after_ms(number_value(retry_after_ms as i64));
        }
        if let Some(details) = self.safe_details() {
            rpc = rpc.with_details(Value::from(details));
        }
        rpc
    }

    pub fn into_rpc(self) -> RpcCallError {
        RpcCallError::rpc(self.to_rpc())
    }
}

fn number_value(value: i64) -> Value {
    i32::try_from(value)
        .map(Value::Int)
        .unwrap_or_else(|_| Value::Float(value as f64))
}

impl fmt::Display for ShareError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.message)
    }
}

impl std::error::Error for ShareError {}

impl From<ShareError> for RpcCallError {
    fn from(error: ShareError) -> Self {
        error.into_rpc()
    }
}

/// Maps HTTP status + business code to the upstream error kind vocabulary.
pub fn classify_share_error(status: u16, code: Option<i64>) -> &'static str {
    if let Some(code) = code {
        let known = match code {
            3001 => Some("invalid_contract"),
            3002 => Some("rate_limited"),
            3200 => Some("feature_disabled"),
            3201 => Some("authentication_required"),
            3203 => Some("unsupported_schema_version"),
            3204 => Some("invalid_contract"),
            3205 => Some("invalid_conversation"),
            3206 => Some("disclosure_required"),
            3207 => Some("unsafe_structure"),
            3208 => Some("artifact_not_allowed"),
            3209 => Some("limit_exceeded"),
            3210 => Some("upload_incomplete"),
            3211 => Some("not_found"),
            3212 => Some("expired"),
            3213 => Some("authentication_required"),
            3214 => Some("import_not_allowed"),
            3215 => Some("safety_check_pending"),
            3216 => Some("safety_check_rejected"),
            3217 => Some("safety_check_unavailable"),
            3218 => Some("revoked"),
            _ => None,
        };
        if let Some(kind) = known {
            return kind;
        }
    }
    if status == 401 {
        return "authentication_required";
    }
    if status == 429 {
        return "rate_limited";
    }
    if status >= 500 {
        return "service_unavailable";
    }
    if status == 403 || status == 404 {
        return "not_found";
    }
    if status == 410 {
        return "expired";
    }
    if status == 413 {
        return "limit_exceeded";
    }
    if (200..300).contains(&status) && code.is_none() {
        return "invalid_contract";
    }
    "unknown"
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classification_matches_upstream_table() {
        assert_eq!(
            classify_share_error(409, Some(3215)),
            "safety_check_pending"
        );
        assert_eq!(classify_share_error(400, Some(3002)), "rate_limited");
        assert_eq!(classify_share_error(401, None), "authentication_required");
        assert_eq!(classify_share_error(429, None), "rate_limited");
        assert_eq!(classify_share_error(503, None), "service_unavailable");
        assert_eq!(classify_share_error(404, None), "not_found");
        assert_eq!(classify_share_error(410, None), "expired");
        assert_eq!(classify_share_error(413, None), "limit_exceeded");
        assert_eq!(classify_share_error(200, None), "invalid_contract");
        assert_eq!(classify_share_error(400, Some(9999)), "unknown");
        assert_eq!(classify_share_error(502, Some(9999)), "service_unavailable");
    }

    #[test]
    fn rpc_payload_carries_kind_and_safe_details() {
        let error = ShareError::client("network", "Conversation share network error")
            .with_status(503)
            .with_code(3215)
            .with_retry_after_ms(1500)
            .with_request_id(Some("req-1".to_owned()))
            .with_client_request_id(Some("bad id / value".to_owned()))
            .with_issues(vec![FailureIssue::new("rows_limit", "conversation")]);
        let rpc = error.to_rpc();
        assert_eq!(rpc.name, CLIENT_ERROR_NAME);
        assert_eq!(rpc.kind, Some(Value::String("network".to_owned())));
        assert_eq!(rpc.status, Some(Value::Int(503)));
        assert_eq!(rpc.code, Some(Value::Int(3215)));
        assert_eq!(rpc.retry_after_ms, Some(Value::Int(1500)));
        let details_json = match rpc.details.as_ref() {
            Some(Value::Object(entries)) => entries
                .iter()
                .map(|(key, value)| (key.clone(), value.clone()))
                .collect::<Vec<_>>(),
            other => panic!("expected details object, got {other:?}"),
        };
        assert!(details_json
            .iter()
            .any(|(key, value)| key == "requestId" && *value == Value::String("req-1".to_owned())));
        assert!(!details_json.iter().any(|(key, _)| key == "clientRequestId"));
        assert!(details_json.iter().any(|(key, value)| key == "reasonCode"
            && *value == Value::String("invalid_conversation".to_owned())));
    }
}
