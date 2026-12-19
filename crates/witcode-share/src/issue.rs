//! Failure issues, diagnostics, rejection coordinates and their cross-RPC
//! sanitization rules (port of upstream `conversationShare.ts`).

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use serde_json::Value as Json;

pub const MAX_FAILURE_ISSUES: usize = 5;

const SAFE_FAILURE_DIAGNOSTIC_KEYS: [&str; 9] = [
    "rowKind",
    "rowId",
    "field",
    "artifactType",
    "extension",
    "phase",
    "expectedBytes",
    "actualBytes",
    "errno",
];

const DEGRADED_ISSUE_CODES: [&str; 3] = [
    "content_unavailable",
    "tool_presentation_unavailable",
    "tool_presentation_limit",
];

/// Allowed artifact summary carried by preflight results and failure issues.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ShareAllowedArtifact {
    #[serde(rename = "type")]
    pub artifact_type: String,
    pub extensions: Vec<String>,
    pub mime_types: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub display_name: Option<String>,
}

/// A structured share failure/warning issue (camelCase on the wire to the UI).
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FailureIssue {
    pub code: String,
    pub scope: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub row_id: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub turn_ordinal: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub product_turn_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub artifact_display_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub artifact_type: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub extension: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mime_type: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub actual: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limit: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub retry_after_ms: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub phase: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub allowed_formats: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub allowed_artifacts: Option<Vec<ShareAllowedArtifact>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub availability: Option<String>,
}

impl FailureIssue {
    pub fn new(code: impl Into<String>, scope: impl Into<String>) -> Self {
        Self {
            code: code.into(),
            scope: scope.into(),
            ..Self::default()
        }
    }

    pub fn with_row_id(mut self, row_id: i64) -> Self {
        self.row_id = Some(row_id);
        self
    }

    pub fn with_turn_ordinal(mut self, turn_ordinal: Option<i64>) -> Self {
        self.turn_ordinal = turn_ordinal;
        self
    }

    pub fn with_product_turn_id(mut self, product_turn_id: Option<String>) -> Self {
        self.product_turn_id = product_turn_id;
        self
    }
}

pub fn is_degraded_issue(issue: &FailureIssue) -> bool {
    DEGRADED_ISSUE_CODES.contains(&issue.code.as_str())
}

/// Result of sanitizing an issue list for transport to the renderer.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct SanitizedIssues {
    pub issues: Vec<FailureIssue>,
    pub issue_count: usize,
    pub omitted_issue_count: usize,
}

fn safe_short_string(value: &str) -> Option<String> {
    let trimmed = value.trim();
    if trimmed.is_empty() || trimmed.len() > 128 || trimmed.contains(['\\', '/']) {
        return None;
    }
    if trimmed.contains("://") {
        return None;
    }
    Some(trimmed.to_owned())
}

fn safe_mime_type(value: &str) -> Option<String> {
    let trimmed = value.trim();
    if trimmed.len() > 128 || !is_valid_mime_type(trimmed) {
        return None;
    }
    Some(trimmed.to_owned())
}

fn is_valid_mime_type(value: &str) -> bool {
    let mut parts = value.split('/');
    let (Some(major), Some(minor), None) = (parts.next(), parts.next(), parts.next()) else {
        return false;
    };
    let valid = |part: &str| {
        !part.is_empty()
            && part
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'+' | b'-'))
    };
    valid(major) && valid(minor)
}

fn sanitize_allowed_artifact(artifact: ShareAllowedArtifact) -> Option<ShareAllowedArtifact> {
    let artifact_type = artifact.artifact_type.trim().to_owned();
    if artifact_type.is_empty() || artifact_type.len() > 128 || artifact_type.contains("://") {
        return None;
    }
    if artifact_type.contains(['\\', '/']) {
        return None;
    }
    let extensions: Vec<String> = artifact
        .extensions
        .iter()
        .map(|value| value.trim().trim_start_matches('.').to_owned())
        .filter(|value| !value.is_empty() && value.len() <= 32)
        .collect();
    if extensions.is_empty() {
        return None;
    }
    let mime_types: Vec<String> = artifact
        .mime_types
        .iter()
        .map(|value| value.trim().to_ascii_lowercase())
        .filter(|value| is_valid_mime_type(value))
        .collect();
    let display_name = artifact
        .display_name
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty() && value.len() <= 64 && !value.contains(['\\', '/', ':']))
        .map(ToOwned::to_owned);
    Some(ShareAllowedArtifact {
        artifact_type,
        extensions,
        mime_types,
        display_name,
    })
}

/// Sanitizes one issue: paths/URLs and oversized values are stripped field by
/// field (the locating code/scope stays intact).
pub fn sanitize_failure_issue(issue: FailureIssue) -> FailureIssue {
    let artifact_display_name = issue
        .artifact_display_name
        .as_deref()
        .map(str::trim)
        .filter(|value| {
            !value.is_empty()
                && value.len() <= 128
                && !value.contains(['\\', '/'])
                && !value.contains("://")
        })
        .map(ToOwned::to_owned);
    let allowed_formats = issue.allowed_formats.as_ref().map(|formats| {
        formats
            .iter()
            .map(|value| value.trim().to_owned())
            .filter(|value| {
                !value.is_empty()
                    && value.len() <= 128
                    && !value.contains(['\\', '/'])
                    && !value.contains("://")
            })
            .collect::<Vec<_>>()
    });
    let allowed_formats = allowed_formats.filter(|formats| !formats.is_empty());
    let allowed_artifacts = issue.allowed_artifacts.and_then(|artifacts| {
        let sanitized: Vec<ShareAllowedArtifact> = artifacts
            .into_iter()
            .filter_map(sanitize_allowed_artifact)
            .collect();
        (!sanitized.is_empty()).then_some(sanitized)
    });
    FailureIssue {
        code: issue.code,
        scope: issue.scope,
        row_id: issue.row_id,
        turn_ordinal: issue.turn_ordinal,
        product_turn_id: issue.product_turn_id.filter(|value| !value.is_empty()),
        artifact_display_name,
        artifact_type: issue.artifact_type.as_deref().and_then(safe_short_string),
        extension: issue.extension.as_deref().and_then(safe_short_string),
        mime_type: issue.mime_type.as_deref().and_then(safe_mime_type),
        actual: issue.actual,
        limit: issue.limit,
        retry_after_ms: issue.retry_after_ms,
        phase: issue.phase,
        allowed_formats,
        allowed_artifacts,
        availability: issue.availability,
    }
}

/// Stable-sorts degraded issues after file/degradation warnings, truncates to 5
/// and sanitizes the payload.
pub fn sanitize_conversation_share_issues(issues: &[FailureIssue]) -> SanitizedIssues {
    let mut ordered: Vec<&FailureIssue> = issues.iter().collect();
    ordered.sort_by_key(|issue| u8::from(is_degraded_issue(issue)));
    let sanitized: Vec<FailureIssue> = ordered
        .into_iter()
        .take(MAX_FAILURE_ISSUES)
        .map(|issue| sanitize_failure_issue(issue.clone()))
        .collect();
    SanitizedIssues {
        issue_count: issues.len(),
        omitted_issue_count: issues.len().saturating_sub(sanitized.len()),
        issues: sanitized,
    }
}

/// Keeps only whitelisted diagnostic keys with safe values.
pub fn sanitize_failure_diagnostics(
    diagnostics: &BTreeMap<String, Json>,
) -> Option<BTreeMap<String, Json>> {
    let mut safe = BTreeMap::new();
    for (key, value) in diagnostics {
        if !SAFE_FAILURE_DIAGNOSTIC_KEYS.contains(&key.as_str()) {
            continue;
        }
        let keep = match value {
            Json::Bool(_) => true,
            Json::Number(_) => true,
            Json::String(text) => {
                text.len() <= 128 && !text.contains(['\\', '/']) && !text.contains("://")
            }
            _ => false,
        };
        if keep {
            safe.insert(key.clone(), value.clone());
        }
    }
    (!safe.is_empty()).then_some(safe)
}

fn is_rejection_coordinate(value: &str, max_len: usize) -> bool {
    !value.is_empty()
        && value.len() <= max_len
        && value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"_.[]~-".contains(&byte))
}

fn is_rejection_rule(value: &str) -> bool {
    let mut bytes = value.bytes();
    let Some(first) = bytes.next() else {
        return false;
    };
    value.len() <= 64
        && first.is_ascii_lowercase()
        && bytes.all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'_')
}

/// Server-side rejection coordinates (`conversationShareRejectionSchema`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ShareRejection {
    pub rule: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub field: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub row_index: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub row_kind: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub artifact_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub actual: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limit: Option<i64>,
}

impl ShareRejection {
    /// Parses and validates rejection coordinates; invalid payloads are dropped
    /// (upstream schema `.catch(undefined)`).
    pub fn parse(value: &Json) -> Option<Self> {
        let object = value.as_object()?;
        let rule = object.get("rule")?.as_str()?;
        if !is_rejection_rule(rule) {
            return None;
        }
        let coordinate = |key: &str, max_len: usize| -> Option<String> {
            object
                .get(key)
                .and_then(Json::as_str)
                .filter(|value| is_rejection_coordinate(value, max_len))
                .map(ToOwned::to_owned)
        };
        let nonneg_int = |key: &str| -> Option<i64> {
            let number = object.get(key)?.as_i64()?;
            (number >= 0).then_some(number)
        };
        let row_index = nonneg_int("row_index");
        let actual = nonneg_int("actual");
        let limit = nonneg_int("limit");
        Some(Self {
            rule: rule.to_owned(),
            path: coordinate("path", 65),
            field: coordinate("field", 65),
            row_index,
            row_kind: coordinate("row_kind", 65),
            artifact_id: coordinate("artifact_id", 129),
            actual,
            limit,
        })
    }
}

/// Validates a server request-id string (`^[A-Za-z0-9._:-]{1,128}$`).
pub fn normalize_request_id(value: &str) -> Option<String> {
    let trimmed = value.trim();
    if trimmed.is_empty()
        || trimmed.len() > 128
        || !trimmed
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b':' | b'-'))
    {
        return None;
    }
    Some(trimmed.to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn request_id_validation_matches_upstream() {
        assert_eq!(
            normalize_request_id(" req-1.a_b:c ").as_deref(),
            Some("req-1.a_b:c")
        );
        assert_eq!(normalize_request_id("bad/slash"), None);
        assert_eq!(normalize_request_id(""), None);
        assert_eq!(normalize_request_id(&"a".repeat(129)), None);
    }

    #[test]
    fn sanitize_orders_degraded_last_and_truncates() {
        let issues = vec![
            FailureIssue::new("content_unavailable", "turn"),
            FailureIssue::new("artifact_read_failed", "artifact").with_turn_ordinal(Some(1)),
            FailureIssue::new("missing_product_turn", "conversation"),
            FailureIssue::new("tool_presentation_limit", "conversation"),
            FailureIssue::new("artifact_size_limit", "artifact"),
            FailureIssue::new("rows_limit", "conversation"),
        ];
        let sanitized = sanitize_conversation_share_issues(&issues);
        assert_eq!(sanitized.issue_count, 6);
        assert_eq!(sanitized.issues.len(), 5);
        assert_eq!(sanitized.omitted_issue_count, 1);
        assert_eq!(sanitized.issues[0].code, "artifact_read_failed");
        assert_eq!(sanitized.issues[4].code, "content_unavailable");
    }

    #[test]
    fn sanitize_strips_paths_and_bad_mime() {
        let issue = FailureIssue {
            code: "artifact_type_not_allowed".to_owned(),
            scope: "artifact".to_owned(),
            artifact_display_name: Some("C:\\secret\\file.txt".to_owned()),
            artifact_type: Some("text".to_owned()),
            extension: Some("txt".to_owned()),
            mime_type: Some("not a mime".to_owned()),
            allowed_artifacts: Some(vec![ShareAllowedArtifact {
                artifact_type: "pdf".to_owned(),
                extensions: vec![".pdf".to_owned()],
                mime_types: vec!["application/pdf".to_owned()],
                display_name: None,
            }]),
            ..FailureIssue::default()
        };
        let sanitized = sanitize_failure_issue(issue);
        assert_eq!(sanitized.artifact_display_name, None);
        assert_eq!(sanitized.mime_type, None);
        let allowed = sanitized.allowed_artifacts.unwrap();
        assert_eq!(allowed[0].extensions, vec!["pdf".to_owned()]);
    }

    #[test]
    fn rejection_parse_validates_coordinates() {
        let parsed = ShareRejection::parse(&serde_json::json!({
            "rule": "artifact_size_limit",
            "path": "rows[0]",
            "row_index": 2,
            "artifact_id": "share-artifact-1~",
            "actual": 10,
            "limit": 5,
            "extra": true
        }))
        .unwrap();
        assert_eq!(parsed.rule, "artifact_size_limit");
        assert_eq!(parsed.row_index, Some(2));
        assert_eq!(parsed.actual, Some(10));
        assert_eq!(parsed.limit, Some(5));
        assert!(ShareRejection::parse(&serde_json::json!({"rule": "BadRule"})).is_none());
        let invalid_fields = ShareRejection::parse(&serde_json::json!({
            "rule": "ok_rule",
            "path": "/etc/passwd",
            "row_index": -1
        }))
        .unwrap();
        assert_eq!(invalid_fields.path, None);
        assert_eq!(invalid_fields.row_index, None);
    }
}
