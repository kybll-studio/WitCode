//! Conversation row decoding, selection, sanitization and structure checks.

use std::collections::{HashMap, HashSet};

use serde_json::Value as Json;
use witcode_v4::rows::ConversationRow;

use crate::error::{ShareError, ShareResult};
use crate::issue::{FailureIssue, ShareAllowedArtifact};
use crate::types::{ConversationShareCapabilities, ShareSelection};

#[derive(Debug, Clone, PartialEq)]
pub struct DecodedRows {
    pub rows: Vec<Json>,
    pub unsupported_count: usize,
    pub unsupported_kinds: Vec<String>,
}

/// Validates/decodes wire rows. Unrecognized rows are skipped and counted
/// (mirrors `decodeConversationShareRows`).
pub fn decode_rows(raw_rows: &[Json]) -> DecodedRows {
    let mut rows = Vec::new();
    let mut unsupported_count = 0usize;
    let mut unsupported_kinds: Vec<String> = Vec::new();
    for raw in raw_rows {
        let parsed = serde_json::from_value::<ConversationRow>(raw.clone())
            .ok()
            .filter(|row| row.validate().is_ok());
        match parsed {
            Some(row) => match serde_json::to_value(&row) {
                Ok(value) => rows.push(value),
                Err(_) => {
                    unsupported_count += 1;
                    record_unsupported_kind(raw, &mut unsupported_kinds);
                }
            },
            None => {
                unsupported_count += 1;
                record_unsupported_kind(raw, &mut unsupported_kinds);
            }
        }
    }
    DecodedRows {
        rows,
        unsupported_count,
        unsupported_kinds,
    }
}

fn record_unsupported_kind(raw: &Json, kinds: &mut Vec<String>) {
    let label = raw
        .get("kind")
        .and_then(Json::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .unwrap_or("unknown")
        .to_owned();
    if !kinds.contains(&label) {
        kinds.push(label);
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct ConversationRowsRead {
    pub rows: Vec<Json>,
    pub revision: i64,
    pub log_epoch: String,
}

/// Decodes rows for publish/preflight. Any unreadable row rejects the whole
/// share (a silently truncated conversation is worse than a clear failure).
pub fn validate_loaded_rows(
    raw_rows: Vec<Json>,
    revision: i64,
    log_epoch: String,
) -> ShareResult<ConversationRowsRead> {
    let decoded = decode_rows(&raw_rows);
    if decoded.unsupported_count > 0 {
        return Err(ShareError::new(
            "invalid_conversation",
            "Conversation contains rows this version cannot read; update WitCode and try again",
        ));
    }
    for pair in decoded.rows.windows(2) {
        let previous = row_id(&pair[0]).unwrap_or(i64::MIN);
        let current = row_id(&pair[1]).unwrap_or(i64::MIN);
        if previous >= current {
            return Err(ShareError::new(
                "invalid_contract",
                "Conversation rows are not globally ordered",
            ));
        }
    }
    Ok(ConversationRowsRead {
        rows: decoded.rows,
        revision,
        log_epoch,
    })
}

pub fn row_kind(row: &Json) -> &str {
    row.get("kind").and_then(Json::as_str).unwrap_or("")
}

pub fn row_id(row: &Json) -> Option<i64> {
    row.get("rowId").and_then(Json::as_i64)
}

pub fn row_turn_id(row: &Json) -> Option<&str> {
    row.get("turnId").and_then(Json::as_str)
}

pub fn row_entity_id(row: &Json) -> Option<&str> {
    row.get("entityId").and_then(Json::as_str)
}

pub fn row_product_turn_id(row: &Json) -> Option<&str> {
    row.get("productTurnId").and_then(Json::as_str)
}

pub fn row_state(row: &Json) -> Option<&str> {
    row.get("state").and_then(Json::as_str)
}

pub fn row_status(row: &Json) -> Option<&str> {
    row.get("status").and_then(Json::as_str)
}

pub fn row_created_at(row: &Json) -> i64 {
    row.get("createdAt").and_then(Json::as_i64).unwrap_or(0)
}

pub fn row_created_at_seq(row: &Json) -> i64 {
    row.get("createdAtSeq").and_then(Json::as_i64).unwrap_or(0)
}

/// Sequential ordinal per product turn, assigned by the first `turnHeader`.
pub fn turn_ordinal_by_product_turn(rows: &[Json]) -> HashMap<String, i64> {
    let mut result = HashMap::new();
    for row in rows {
        if row_kind(row) != "turnHeader" {
            continue;
        }
        let Some(product_turn_id) = row_product_turn_id(row) else {
            continue;
        };
        if !result.contains_key(product_turn_id) {
            let ordinal = result.len() as i64 + 1;
            result.insert(product_turn_id.to_owned(), ordinal);
        }
    }
    result
}

pub fn row_turn_ordinal(row: &Json, ordinals: &HashMap<String, i64>) -> Option<i64> {
    row_product_turn_id(row).and_then(|product_turn_id| ordinals.get(product_turn_id).copied())
}

#[derive(Debug, Clone, PartialEq)]
pub struct SelectedRows {
    pub rows: Vec<Json>,
    pub product_turn_ids: Vec<String>,
}

/// Port of upstream `selectRows`.
pub fn select_rows(rows: &[Json], selection: &ShareSelection) -> ShareResult<SelectedRows> {
    let selected_product_turn_ids: HashSet<String> = match selection {
        ShareSelection::All => rows
            .iter()
            .filter(|row| row_kind(row) == "turnHeader")
            .filter_map(|row| row_product_turn_id(row).map(ToOwned::to_owned))
            .collect(),
        ShareSelection::ProductTurns { product_turn_ids } => {
            if product_turn_ids.is_empty() {
                return Err(ShareError::new(
                    "invalid_selection",
                    "At least one product turn must be selected",
                ));
            }
            product_turn_ids.iter().cloned().collect()
        }
        ShareSelection::RowAnchors { row_ids } => {
            if row_ids.is_empty() {
                return Err(ShareError::new(
                    "invalid_selection",
                    "At least one conversation row must be selected",
                ));
            }
            let rows_by_id: HashMap<i64, &Json> = rows
                .iter()
                .filter_map(|row| row_id(row).map(|id| (id, row)))
                .collect();
            let mut selected = HashSet::new();
            let mut seen = HashSet::new();
            for id in row_ids {
                if !seen.insert(*id) {
                    continue;
                }
                let Some(row) = rows_by_id.get(id) else {
                    return Err(ShareError::new(
                        "invalid_selection",
                        "A selected row no longer exists",
                    ));
                };
                let Some(product_turn_id) = row_product_turn_id(row) else {
                    return Err(ShareError::new(
                        "invalid_selection",
                        "A selected row no longer exists",
                    ));
                };
                selected.insert(product_turn_id.to_owned());
            }
            selected
        }
    };

    let mut ordered_product_turn_ids: Vec<String> = Vec::new();
    let mut header_counts: HashMap<String, i64> = HashMap::new();
    for row in rows {
        if row_kind(row) != "turnHeader" {
            continue;
        }
        let Some(product_turn_id) = row_product_turn_id(row) else {
            continue;
        };
        *header_counts.entry(product_turn_id.to_owned()).or_insert(0) += 1;
        if selected_product_turn_ids.contains(product_turn_id) {
            ordered_product_turn_ids.push(product_turn_id.to_owned());
        }
    }
    if ordered_product_turn_ids.is_empty()
        || ordered_product_turn_ids.len() != selected_product_turn_ids.len()
        || ordered_product_turn_ids
            .iter()
            .any(|product_turn_id| header_counts.get(product_turn_id) != Some(&1))
    {
        return Err(ShareError::new(
            "invalid_selection",
            "Selected product turns are incomplete or ambiguous",
        ));
    }

    let selected_turn_ids: HashSet<&str> = rows
        .iter()
        .filter(|row| {
            row_kind(row) == "turnHeader"
                && row_product_turn_id(row).is_some_and(|product_turn_id| {
                    selected_product_turn_ids.contains(product_turn_id)
                })
        })
        .filter_map(row_turn_id)
        .collect();
    let selected_rows: Vec<Json> = rows
        .iter()
        .filter(|row| match row_product_turn_id(row) {
            Some(product_turn_id) => selected_product_turn_ids.contains(product_turn_id),
            None => row_turn_id(row).is_some_and(|turn_id| selected_turn_ids.contains(turn_id)),
        })
        .cloned()
        .collect();
    Ok(SelectedRows {
        rows: selected_rows,
        product_turn_ids: ordered_product_turn_ids,
    })
}

fn marker_is_running(marker: &Json) -> bool {
    match marker.get("type").and_then(Json::as_str) {
        Some("compact") => marker.get("status").and_then(Json::as_str) == Some("running"),
        Some("goalVerify") => marker.get("outcome").and_then(Json::as_str) == Some("running"),
        _ => false,
    }
}

/// Removes finalized internal structures that the V1 public projection cannot
/// carry; running markers are kept so structure checks still block them.
pub fn sanitize_unsupported_share_structures(rows: &[Json]) -> Vec<Json> {
    let mut sanitized = Vec::with_capacity(rows.len());
    for row in rows {
        match row_kind(row) {
            "timelineMarker" => {
                let marker = row.get("marker").cloned().unwrap_or(Json::Null);
                if marker_is_running(&marker) {
                    sanitized.push(row.clone());
                }
                // All finalized timeline markers are stripped silently.
            }
            "toolCall" if row.get("toolName").and_then(Json::as_str) == Some("EnterPlanMode") => {}
            _ => sanitized.push(row.clone()),
        }
    }
    sanitized
}

pub fn remove_independent_artifact_rows(rows: &[Json]) -> Vec<Json> {
    rows.iter()
        .filter(|row| row_kind(row) != "artifact")
        .cloned()
        .collect()
}

/// Removes artifact rows whose declared type is not allowed by capabilities,
/// recording non-blocking `artifact_type_not_allowed` warnings.
pub fn sanitize_unsupported_share_artifacts(
    rows: &[Json],
    capabilities: &ConversationShareCapabilities,
    ordinal_rows: &[Json],
) -> (Vec<Json>, Vec<FailureIssue>) {
    let ordinals = turn_ordinal_by_product_turn(ordinal_rows);
    let allowed_formats = capabilities.allowed_format_labels();
    let allowed_artifacts: Vec<ShareAllowedArtifact> = capabilities.allowed_artifact_summaries();
    let mut warnings = Vec::new();
    let mut retained = Vec::new();
    for row in rows {
        if row_kind(row) != "artifact" {
            retained.push(row.clone());
            continue;
        }
        let display_name = row
            .get("displayName")
            .and_then(Json::as_str)
            .unwrap_or("")
            .to_owned();
        let artifact_type = row
            .get("artifactType")
            .and_then(Json::as_str)
            .unwrap_or("")
            .to_owned();
        let mime_type = row
            .get("mimeType")
            .and_then(Json::as_str)
            .map(crate::util::normalize_mime_type)
            .unwrap_or_else(|| "application/octet-stream".to_owned());
        let extension = crate::util::file_extension(&display_name);
        let allowed = extension.as_deref().is_some_and(|extension| {
            capabilities.allows_artifact(&artifact_type, extension, &mime_type)
        });
        if allowed {
            retained.push(row.clone());
            continue;
        }
        let mut issue = FailureIssue::new("artifact_type_not_allowed", "artifact");
        issue.row_id = row_id(row);
        issue.turn_ordinal = row_turn_ordinal(row, &ordinals);
        issue.product_turn_id = row_product_turn_id(row).map(ToOwned::to_owned);
        issue.artifact_display_name = Some(display_name);
        issue.artifact_type = Some(artifact_type);
        issue.extension = extension;
        issue.mime_type = Some(mime_type);
        issue.allowed_formats = Some(allowed_formats.clone());
        issue.allowed_artifacts = Some(allowed_artifacts.clone());
        warnings.push(issue);
    }
    (retained, warnings)
}

/// Recursively scans for `witcode-artifact://` references, skipping object keys
/// named `ref` (those are validated/replaced separately).
pub fn has_unsupported_artifact_reference(value: &Json) -> bool {
    match value {
        Json::String(text) => text
            .get(..19)
            .is_some_and(|prefix| prefix.eq_ignore_ascii_case("witcode-artifact://")),
        Json::Array(items) => items.iter().any(has_unsupported_artifact_reference),
        Json::Object(entries) => entries
            .iter()
            .any(|(key, entry)| key != "ref" && has_unsupported_artifact_reference(entry)),
        _ => false,
    }
}

/// Port of upstream `collectShareStructureIssues`.
pub fn collect_share_structure_issues(rows: &[Json], ordinal_rows: &[Json]) -> Vec<FailureIssue> {
    let ordinals = turn_ordinal_by_product_turn(ordinal_rows);
    let mut issues = Vec::new();
    let mut add = |row: &Json, code: &str| {
        let scope = if code == "missing_product_turn" {
            "conversation"
        } else {
            "turn"
        };
        let mut issue = FailureIssue::new(code, scope);
        issue.row_id = row_id(row);
        issue.turn_ordinal = row_turn_ordinal(row, &ordinals);
        issue.product_turn_id = row_product_turn_id(row).map(ToOwned::to_owned);
        issues.push(issue);
    };
    for row in rows {
        if row_product_turn_id(row).is_none() {
            add(row, "missing_product_turn");
        }
        match row_kind(row) {
            "turnHeader" if row_state(row) == Some("running") => add(row, "running_turn"),
            "assistantText" | "reasoning" if row_state(row) == Some("streaming") => {
                add(row, "streaming_row")
            }
            "toolCall"
                if matches!(
                    row_status(row),
                    Some("inputStreaming" | "pendingApproval" | "running")
                ) =>
            {
                add(row, "active_tool_call")
            }
            "subagent" if row_status(row) == Some("running") => add(row, "active_subagent"),
            "timelineMarker" => {
                let marker = row.get("marker").cloned().unwrap_or(Json::Null);
                if marker_is_running(&marker) {
                    add(row, "unsupported_timeline");
                }
            }
            _ => {}
        }
        if has_unsupported_artifact_reference(row) {
            add(row, "artifact_protocol_not_ready");
        }
    }
    issues
}

/// Mirrors upstream `hasShareableContent` after structure sanitization.
pub fn row_has_shareable_content(row: &Json) -> bool {
    let text_non_empty = |value: Option<&Json>| {
        value
            .and_then(Json::as_str)
            .is_some_and(|text| !text.trim().is_empty())
    };
    match row_kind(row) {
        "turnHeader" | "timelineMarker" => false,
        "assistantText" | "reasoning" => text_non_empty(row.get("text")),
        "userInput" => text_non_empty(row.get("text")),
        "toolCall" => {
            text_non_empty(row.get("inputText"))
                || row
                    .get("output")
                    .and_then(|output| output.get("text"))
                    .and_then(Json::as_str)
                    .is_some_and(|text| !text.trim().is_empty())
                || row
                    .get("error")
                    .and_then(|error| error.get("message"))
                    .and_then(Json::as_str)
                    .is_some_and(|text| !text.trim().is_empty())
        }
        _ => true,
    }
}

/// Whether a turn header row is in a terminal sharable state.
pub fn is_terminal_turn_header(row: &Json) -> bool {
    row_kind(row) == "turnHeader"
        && matches!(
            row_state(row),
            Some("completedSuccess" | "completedInterrupted")
        )
}

/// Whether an assistant text row is a workflow fallback summary row.
pub fn is_workflow_share_fallback_row(row: &Json) -> bool {
    row_kind(row) == "assistantText"
        && row_entity_id(row)
            .is_some_and(|entity_id| entity_id.starts_with("workflow-share-fallback-"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn base(
        row_id: i64,
        turn_id: &str,
        product_turn_id: &str,
        kind: &str,
    ) -> serde_json::Map<String, Json> {
        let mut map = serde_json::Map::new();
        map.insert("rowId".to_owned(), json!(row_id));
        map.insert("turnId".to_owned(), json!(turn_id));
        map.insert("productTurnId".to_owned(), json!(product_turn_id));
        map.insert(
            "createdAt".to_owned(),
            json!(1_700_000_000_000_i64 + row_id),
        );
        map.insert("createdAtSeq".to_owned(), json!(row_id));
        map.insert("kind".to_owned(), json!(kind));
        map
    }

    fn header(row_id: i64, turn_id: &str, product_turn_id: &str, state: &str) -> Json {
        let mut map = base(row_id, turn_id, product_turn_id, "turnHeader");
        map.insert("origin".to_owned(), json!("userInput"));
        map.insert("state".to_owned(), json!(state));
        map.insert(
            "startedAt".to_owned(),
            json!(1_700_000_000_000_i64 + row_id),
        );
        Json::Object(map)
    }

    fn user_input(row_id: i64, turn_id: &str, product_turn_id: &str, text: &str) -> Json {
        let mut map = base(row_id, turn_id, product_turn_id, "userInput");
        map.insert("origin".to_owned(), json!("realUser"));
        map.insert("text".to_owned(), json!(text));
        Json::Object(map)
    }

    fn assistant(row_id: i64, turn_id: &str, product_turn_id: &str, text: &str) -> Json {
        let mut map = base(row_id, turn_id, product_turn_id, "assistantText");
        map.insert("state".to_owned(), json!("complete"));
        map.insert("text".to_owned(), json!(text));
        Json::Object(map)
    }

    #[test]
    fn decode_rows_skips_unknown_and_counts() {
        let rows = vec![
            header(1, "turn-1", "pt-1", "completedSuccess"),
            json!({"kind": "futureKind", "rowId": 2}),
        ];
        let decoded = decode_rows(&rows);
        assert_eq!(decoded.rows.len(), 1);
        assert_eq!(decoded.unsupported_count, 1);
        assert_eq!(decoded.unsupported_kinds, vec!["futureKind".to_owned()]);
    }

    #[test]
    fn select_rows_validates_selection_and_orders() {
        let rows = vec![
            header(1, "turn-1", "pt-1", "completedSuccess"),
            user_input(2, "turn-1", "pt-1", "hi"),
            header(3, "turn-2", "pt-2", "completedSuccess"),
            assistant(4, "turn-2", "pt-2", "hello"),
        ];
        let all = select_rows(&rows, &ShareSelection::All).unwrap();
        assert_eq!(all.product_turn_ids, vec!["pt-1", "pt-2"]);
        assert_eq!(all.rows.len(), 4);
        let second = select_rows(
            &rows,
            &ShareSelection::ProductTurns {
                product_turn_ids: vec!["pt-2".to_owned()],
            },
        )
        .unwrap();
        assert_eq!(second.rows.len(), 2);
        assert_eq!(second.product_turn_ids, vec!["pt-2"]);
        let anchored =
            select_rows(&rows, &ShareSelection::RowAnchors { row_ids: vec![4] }).unwrap();
        assert_eq!(anchored.product_turn_ids, vec!["pt-2"]);
        let missing =
            select_rows(&rows, &ShareSelection::RowAnchors { row_ids: vec![99] }).unwrap_err();
        assert_eq!(missing.kind, "invalid_selection");
        let incomplete = select_rows(
            &rows,
            &ShareSelection::ProductTurns {
                product_turn_ids: vec!["pt-3".to_owned()],
            },
        )
        .unwrap_err();
        assert_eq!(incomplete.kind, "invalid_selection");
    }

    #[test]
    fn structure_issues_block_running_rows() {
        let rows = vec![
            header(1, "turn-1", "pt-1", "running"),
            json!({
                "rowId": 2, "turnId": "turn-1", "productTurnId": "pt-1",
                "createdAt": 1, "createdAtSeq": 2, "kind": "toolCall",
                "toolCallId": "tc-1", "toolName": "bash", "status": "running",
                "inputText": "echo hi"
            }),
        ];
        let issues = collect_share_structure_issues(&rows, &rows);
        let codes: Vec<&str> = issues.iter().map(|issue| issue.code.as_str()).collect();
        assert!(codes.contains(&"running_turn"));
        assert!(codes.contains(&"active_tool_call"));
        assert_eq!(issues[0].turn_ordinal, Some(1));
    }

    #[test]
    fn sanitize_strips_finalized_markers_but_keeps_running() {
        let rows = vec![
            json!({"rowId": 1, "turnId": "t", "productTurnId": "p", "createdAt": 1, "createdAtSeq": 1,
                   "kind": "timelineMarker", "marker": {"type": "compact", "origin": "auto", "status": "success"}}),
            json!({"rowId": 2, "turnId": "t", "productTurnId": "p", "createdAt": 1, "createdAtSeq": 2,
                   "kind": "timelineMarker", "marker": {"type": "compact", "origin": "auto", "status": "running"}}),
            json!({"rowId": 3, "turnId": "t", "productTurnId": "p", "createdAt": 1, "createdAtSeq": 3,
                   "kind": "toolCall", "toolCallId": "c", "toolName": "EnterPlanMode", "status": "success", "inputText": ""}),
        ];
        let sanitized = sanitize_unsupported_share_structures(&rows);
        assert_eq!(sanitized.len(), 1);
        assert_eq!(row_id(&sanitized[0]), Some(2));
    }
}
