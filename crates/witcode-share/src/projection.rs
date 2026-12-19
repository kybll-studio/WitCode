//! Public conversation projection (allow-list rebuild + closure assertion).
//!
//! Port of upstream `conversationSharePublicProjection.ts`. Workflow and
//! tool-presentation content blocks are intentionally not built here; rows and
//! artifacts are projected with the same allow-list and public identity scheme.

use std::collections::{HashMap, HashSet};

use serde_json::{Map, Value as Json};

use crate::error::{ShareError, ShareResult};
use crate::issue::FailureIssue;
use crate::rows::{
    row_created_at, row_created_at_seq, row_entity_id, row_id, row_kind, row_product_turn_id,
    row_state, row_status, row_turn_id,
};
use crate::types::{is_public_artifact_ref, ArtifactDescriptor, SHARE_CONTENT_BLOCKS_LIMIT};

pub const PUBLIC_CONTENT_BLOCKS_LIMIT: usize = SHARE_CONTENT_BLOCKS_LIMIT;

#[derive(Debug, Clone, PartialEq)]
pub struct PublicArtifact {
    pub source_ref: String,
    pub descriptor: ArtifactDescriptor,
}

#[derive(Debug, Clone, PartialEq)]
pub struct PublicProjection {
    pub rows: Vec<Json>,
    pub selected_product_turn_ids: Vec<String>,
    pub artifacts: Vec<PublicArtifact>,
    pub content_blocks: Option<Vec<Json>>,
}

fn projection_error(
    kind: &str,
    message: impl Into<String>,
    row_kind: Option<&str>,
    row_id: Option<i64>,
    field: Option<&str>,
) -> ShareError {
    let mut diagnostics = std::collections::BTreeMap::new();
    if let Some(row_kind) = row_kind {
        diagnostics.insert("rowKind".to_owned(), Json::String(row_kind.to_owned()));
    }
    if let Some(row_id) = row_id {
        diagnostics.insert("rowId".to_owned(), Json::from(row_id));
    }
    if let Some(field) = field {
        diagnostics.insert("field".to_owned(), Json::String(field.to_owned()));
    }
    let mut error = ShareError::new(kind, message);
    if !diagnostics.is_empty() {
        error = error.with_diagnostics(diagnostics);
    }
    error
}

fn str_field<'a>(row: &'a Json, key: &str) -> Option<&'a str> {
    row.get(key).and_then(Json::as_str)
}

fn required_str<'a>(row: &'a Json, key: &str) -> ShareResult<&'a str> {
    str_field(row, key).ok_or_else(|| {
        projection_error(
            "invalid_conversation",
            format!("Conversation row field {key} is missing"),
            row_kind(row).into(),
            row_id(row),
            Some(key),
        )
    })
}

fn insert_non_null(map: &mut Map<String, Json>, key: &str, value: Option<&Json>) {
    if let Some(value) = value {
        if !value.is_null() {
            map.insert(key.to_owned(), value.clone());
        }
    }
}

fn insert_truthy(map: &mut Map<String, Json>, key: &str, value: Option<&Json>) {
    if let Some(value) = value {
        let truthy = match value {
            Json::Null => false,
            Json::Bool(flag) => *flag,
            Json::String(text) => !text.is_empty(),
            Json::Number(number) => number.as_f64().is_some_and(|value| value != 0.0),
            Json::Array(items) => !items.is_empty(),
            Json::Object(entries) => !entries.is_empty(),
        };
        if truthy {
            map.insert(key.to_owned(), value.clone());
        }
    }
}

fn visit_strings(
    value: &Json,
    visitor: &mut impl FnMut(&str) -> ShareResult<()>,
) -> ShareResult<()> {
    match value {
        Json::String(text) => visitor(text),
        Json::Array(items) => {
            for item in items {
                visit_strings(item, visitor)?;
            }
            Ok(())
        }
        Json::Object(entries) => {
            for entry in entries.values() {
                visit_strings(entry, visitor)?;
            }
            Ok(())
        }
        _ => Ok(()),
    }
}

fn assert_safe_string(value: &str) -> ShareResult<()> {
    if value
        .get(..19)
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case("witcode-artifact://"))
    {
        return Err(projection_error(
            "artifact_protocol_not_ready",
            "Artifact references must be represented by formal conversation artifact rows",
            None,
            None,
            None,
        ));
    }
    Ok(())
}

fn project_tool_display(row: &Json) -> ShareResult<Json> {
    let Some(display) = row.get("display") else {
        return Ok(Json::Null);
    };
    let Some(entries) = display.as_object() else {
        return Err(projection_error(
            "invalid_conversation",
            "Invalid tool display in shared conversation",
            Some(row_kind(row)),
            row_id(row),
            Some("display"),
        ));
    };
    if !entries.get("kind").is_some_and(Json::is_string) {
        return Err(projection_error(
            "invalid_conversation",
            "Invalid tool display in shared conversation",
            Some(row_kind(row)),
            row_id(row),
            Some("display"),
        ));
    }
    let mut projected = entries.clone();
    if str_field(display, "kind") == Some("mcp_tool") {
        // Plugin UI resources are host capabilities; only the static MCP description is public.
        projected.remove("ui");
    }
    Ok(Json::Object(projected))
}

fn assert_terminal_and_safe(rows: &[Json]) -> ShareResult<()> {
    for row in rows {
        let kind = row_kind(row);
        let row_id_value = row_id(row);
        if row_product_turn_id(row).is_none() {
            return Err(projection_error(
                "invalid_conversation",
                "Conversation row is missing its product turn identity",
                None,
                None,
                None,
            ));
        }
        if kind == "turnHeader" && row_state(row) == Some("running") {
            return Err(projection_error(
                "invalid_conversation",
                "Running turns cannot be shared",
                Some(kind),
                row_id_value,
                None,
            ));
        }
        if matches!(kind, "assistantText" | "reasoning") && row_state(row) == Some("streaming") {
            return Err(projection_error(
                "invalid_conversation",
                "Streaming rows cannot be shared",
                Some(kind),
                row_id_value,
                None,
            ));
        }
        if kind == "toolCall"
            && matches!(
                row_status(row),
                Some("inputStreaming" | "pendingApproval" | "running")
            )
        {
            return Err(projection_error(
                "invalid_conversation",
                "Active tool calls cannot be shared",
                Some(kind),
                row_id_value,
                None,
            ));
        }
        if kind == "subagent" && row_status(row) == Some("running") {
            return Err(projection_error(
                "invalid_conversation",
                "Active subagents cannot be shared",
                Some(kind),
                row_id_value,
                None,
            ));
        }
        let marker = row.get("marker").unwrap_or(&Json::Null);
        if kind == "timelineMarker"
            && ((str_field(marker, "type") == Some("compact")
                && str_field(marker, "status") == Some("running"))
                || (str_field(marker, "type") == Some("goalVerify")
                    && str_field(marker, "outcome") == Some("running")))
        {
            return Err(projection_error(
                "invalid_conversation",
                "Active timeline operations cannot be shared",
                None,
                None,
                None,
            ));
        }
        if kind == "toolCall"
            && row
                .get("display")
                .and_then(|display| str_field(display, "kind"))
                == Some("node_repl_images")
        {
            return Err(projection_error(
                "unsafe_structure",
                "Inline tool images cannot be shared",
                Some(kind),
                row_id_value,
                None,
            ));
        }
        if kind == "timelineMarker" {
            let marker_type = str_field(marker, "type").unwrap_or("");
            if matches!(
                marker_type,
                "forkNotice" | "forkCreated" | "checkpointRestored"
            ) {
                return Err(projection_error(
                    "invalid_conversation",
                    "Timeline references outside the shared projection are not supported",
                    None,
                    None,
                    None,
                ));
            }
            if marker_type == "compact" && marker.get("summaryRef").is_some() {
                return Err(projection_error(
                    "artifact_protocol_not_ready",
                    "Conversation summary references require the artifact row protocol",
                    None,
                    None,
                    None,
                ));
            }
        }
        if kind == "artifact" {
            if let Some(entries) = row.as_object() {
                let mut safe_fields = entries.clone();
                safe_fields.remove("ref");
                visit_strings(&Json::Object(safe_fields), &mut assert_safe_string)?;
            }
        } else if kind == "toolCall" && row.get("output").is_some() {
            let mut sanitized = row.clone();
            let output_text = row
                .get("output")
                .and_then(|output| output.get("text"))
                .cloned()
                .unwrap_or(Json::Null);
            if let Some(entries) = sanitized.as_object_mut() {
                entries.insert(
                    "output".to_owned(),
                    serde_json::json!({ "text": output_text }),
                );
            }
            visit_strings(&sanitized, &mut assert_safe_string)?;
        } else if kind == "userInput" {
            if let Some(entries) = row.as_object() {
                let mut safe_fields = entries.clone();
                safe_fields.remove("attachments");
                visit_strings(&Json::Object(safe_fields), &mut assert_safe_string)?;
            }
        } else {
            visit_strings(row, &mut assert_safe_string)?;
        }
    }
    Ok(())
}

fn allocate_ids<'a>(
    values: impl IntoIterator<Item = &'a str>,
    prefix: &str,
) -> HashMap<String, String> {
    let mut result = HashMap::new();
    for value in values {
        if !result.contains_key(value) {
            let next = result.len() + 1;
            result.insert(value.to_owned(), format!("{prefix}-{next}"));
        }
    }
    result
}

fn required_mapped_id(
    ids: &HashMap<String, String>,
    source_id: &str,
    label: &str,
) -> ShareResult<String> {
    ids.get(source_id).cloned().ok_or_else(|| {
        projection_error(
            "invalid_conversation",
            format!("Conversation {label} reference is outside the shared projection"),
            None,
            None,
            None,
        )
    })
}

struct PublicIdMaps {
    product_turn_ids: HashMap<String, String>,
    turn_ids: HashMap<String, String>,
    entity_ids: HashMap<String, String>,
    tool_call_ids: HashMap<String, String>,
    artifact_ids: HashMap<String, String>,
    artifact_keys: HashMap<String, String>,
}

fn build_id_maps(rows: &[Json], selected_product_turn_ids: &[String]) -> PublicIdMaps {
    PublicIdMaps {
        product_turn_ids: allocate_ids(
            selected_product_turn_ids.iter().map(String::as_str),
            "share-product-turn",
        ),
        turn_ids: allocate_ids(rows.iter().filter_map(row_turn_id), "share-turn"),
        entity_ids: allocate_ids(rows.iter().filter_map(row_entity_id), "share-entity"),
        tool_call_ids: allocate_ids(
            rows.iter()
                .filter(|row| row_kind(row) == "toolCall")
                .filter_map(|row| str_field(row, "toolCallId")),
            "share-tool-call",
        ),
        artifact_ids: allocate_ids(
            rows.iter()
                .filter(|row| row_kind(row) == "artifact")
                .filter_map(|row| str_field(row, "artifactVersionId")),
            "share-artifact",
        ),
        artifact_keys: allocate_ids(
            rows.iter()
                .filter(|row| row_kind(row) == "artifact")
                .filter_map(|row| str_field(row, "logicalArtifactKey")),
            "share-artifact-key",
        ),
    }
}

fn project_base(row: &Json, index: usize, ids: &PublicIdMaps) -> ShareResult<Map<String, Json>> {
    let product_turn_id = row_product_turn_id(row).ok_or_else(|| {
        projection_error(
            "invalid_conversation",
            "Conversation row is missing its product turn identity",
            None,
            None,
            None,
        )
    })?;
    let mut base = Map::new();
    base.insert("rowId".to_owned(), Json::from((index + 1) as i64));
    base.insert(
        "turnId".to_owned(),
        Json::String(required_mapped_id(
            &ids.turn_ids,
            row_turn_id(row).unwrap_or(""),
            "turn",
        )?),
    );
    if let Some(entity_id) = row_entity_id(row) {
        base.insert(
            "entityId".to_owned(),
            Json::String(required_mapped_id(&ids.entity_ids, entity_id, "entity")?),
        );
    }
    base.insert(
        "productTurnId".to_owned(),
        Json::String(required_mapped_id(
            &ids.product_turn_ids,
            product_turn_id,
            "product turn",
        )?),
    );
    insert_truthy(&mut base, "visibility", row.get("visibility"));
    base.insert("createdAt".to_owned(), Json::from(row_created_at(row)));
    base.insert(
        "createdAtSeq".to_owned(),
        Json::from(row_created_at_seq(row)),
    );
    Ok(base)
}

fn project_timeline_marker(marker: &Json) -> ShareResult<Json> {
    let marker_type = str_field(marker, "type").unwrap_or("");
    match marker_type {
        "compact" => {
            let mut projected = Map::new();
            projected.insert("type".to_owned(), Json::String("compact".to_owned()));
            projected.insert(
                "origin".to_owned(),
                marker.get("origin").cloned().unwrap_or(Json::Null),
            );
            projected.insert(
                "status".to_owned(),
                marker.get("status").cloned().unwrap_or(Json::Null),
            );
            insert_non_null(&mut projected, "tokensBefore", marker.get("tokensBefore"));
            insert_non_null(&mut projected, "tokensAfter", marker.get("tokensAfter"));
            Ok(Json::Object(projected))
        }
        "modelChange" | "goalSet" | "goalVerify" | "retryNotice" => Ok(marker.clone()),
        _ => Err(projection_error(
            "invalid_conversation",
            "Timeline references outside the shared projection are not supported",
            None,
            None,
            None,
        )),
    }
}

fn project_row(row: &Json, index: usize, ids: &PublicIdMaps) -> ShareResult<Json> {
    let base = project_base(row, index, ids)?;
    let kind = row_kind(row);
    let mut projected = base;
    projected.insert("kind".to_owned(), Json::String(kind.to_owned()));
    match kind {
        "turnHeader" => {
            projected.insert(
                "origin".to_owned(),
                row.get("origin").cloned().unwrap_or(Json::Null),
            );
            insert_truthy(&mut projected, "executionKind", row.get("executionKind"));
            insert_non_null(
                &mut projected,
                "historyRoundCount",
                row.get("historyRoundCount"),
            );
            projected.insert(
                "state".to_owned(),
                row.get("state").cloned().unwrap_or(Json::Null),
            );
            // 终止原因决定接收方看到的是「轮数用尽 / 预算耗尽 / 崩溃」中的哪一种；
            // 只分享 state 会把所有异常收尾都压成同一个「失败」。
            insert_non_null(&mut projected, "resultType", row.get("resultType"));
            projected.insert(
                "startedAt".to_owned(),
                row.get("startedAt").cloned().unwrap_or(Json::Null),
            );
            insert_non_null(&mut projected, "endedAt", row.get("endedAt"));
            insert_non_null(&mut projected, "activeMs", row.get("activeMs"));
            if let Some(segments) = row.get("workSegments").and_then(Json::as_array) {
                let mut projected_segments = Vec::with_capacity(segments.len());
                for segment in segments {
                    let mut projected_segment = Map::new();
                    projected_segment.insert(
                        "segmentId".to_owned(),
                        segment.get("segmentId").cloned().unwrap_or(Json::Null),
                    );
                    if let Some(trigger) = segment
                        .get("triggerEntityId")
                        .and_then(Json::as_str)
                        .filter(|value| !value.is_empty())
                    {
                        projected_segment.insert(
                            "triggerEntityId".to_owned(),
                            Json::String(required_mapped_id(
                                &ids.entity_ids,
                                trigger,
                                "work segment entity",
                            )?),
                        );
                    }
                    projected_segment.insert(
                        "startedAt".to_owned(),
                        segment.get("startedAt").cloned().unwrap_or(Json::Null),
                    );
                    insert_non_null(&mut projected_segment, "endedAt", segment.get("endedAt"));
                    insert_non_null(&mut projected_segment, "activeMs", segment.get("activeMs"));
                    projected_segments.push(Json::Object(projected_segment));
                }
                projected.insert("workSegments".to_owned(), Json::Array(projected_segments));
            }
            if let Some(file_changes) = row.get("fileChanges") {
                projected.insert("fileChanges".to_owned(), file_changes.clone());
            }
        }
        "userInput" => {
            projected.insert(
                "text".to_owned(),
                row.get("text").cloned().unwrap_or(Json::Null),
            );
            projected.insert(
                "origin".to_owned(),
                row.get("origin").cloned().unwrap_or(Json::Null),
            );
            if let Some(origin_meta) = row.get("originMeta") {
                let mut meta = Map::new();
                insert_truthy(
                    &mut meta,
                    "backgroundSource",
                    origin_meta.get("backgroundSource"),
                );
                insert_truthy(&mut meta, "senderLabel", origin_meta.get("senderLabel"));
                if !meta.is_empty() {
                    projected.insert("originMeta".to_owned(), Json::Object(meta));
                }
            }
            insert_truthy(&mut projected, "guided", row.get("guided"));
            if let Some(attachments) = row.get("attachments").and_then(Json::as_array) {
                let mut public_attachments = Vec::new();
                for attachment in attachments {
                    let Some(reference) = str_field(attachment, "ref") else {
                        continue;
                    };
                    if !is_public_artifact_ref(reference) {
                        continue;
                    }
                    let preview_ref = str_field(attachment, "previewRef");
                    if preview_ref.is_some_and(|value| !is_public_artifact_ref(value)) {
                        continue;
                    }
                    let mut public_attachment = Map::new();
                    public_attachment.insert("ref".to_owned(), Json::String(reference.to_owned()));
                    public_attachment.insert(
                        "fileName".to_owned(),
                        attachment.get("fileName").cloned().unwrap_or(Json::Null),
                    );
                    public_attachment.insert(
                        "mime".to_owned(),
                        attachment.get("mime").cloned().unwrap_or(Json::Null),
                    );
                    public_attachment.insert(
                        "bytes".to_owned(),
                        attachment.get("bytes").cloned().unwrap_or(Json::Null),
                    );
                    if let Some(preview_ref) = preview_ref {
                        public_attachment.insert(
                            "previewRef".to_owned(),
                            Json::String(preview_ref.to_owned()),
                        );
                    }
                    public_attachments.push(Json::Object(public_attachment));
                }
                if !public_attachments.is_empty() {
                    projected.insert("attachments".to_owned(), Json::Array(public_attachments));
                }
            }
        }
        "assistantText" => {
            projected.insert(
                "text".to_owned(),
                row.get("text").cloned().unwrap_or(Json::Null),
            );
            projected.insert(
                "state".to_owned(),
                row.get("state").cloned().unwrap_or(Json::Null),
            );
            insert_truthy(&mut projected, "model", row.get("model"));
        }
        "reasoning" => {
            projected.insert(
                "text".to_owned(),
                row.get("text").cloned().unwrap_or(Json::Null),
            );
            projected.insert(
                "state".to_owned(),
                row.get("state").cloned().unwrap_or(Json::Null),
            );
            insert_non_null(&mut projected, "durationMs", row.get("durationMs"));
        }
        "toolCall" => {
            projected.insert(
                "toolCallId".to_owned(),
                Json::String(required_mapped_id(
                    &ids.tool_call_ids,
                    str_field(row, "toolCallId").unwrap_or(""),
                    "tool call",
                )?),
            );
            projected.insert(
                "toolName".to_owned(),
                row.get("toolName").cloned().unwrap_or(Json::Null),
            );
            projected.insert(
                "status".to_owned(),
                row.get("status").cloned().unwrap_or(Json::Null),
            );
            projected.insert(
                "inputText".to_owned(),
                row.get("inputText").cloned().unwrap_or(Json::Null),
            );
            insert_non_null(&mut projected, "input", row.get("input"));
            if let Some(output) = row.get("output") {
                let mut projected_output = Map::new();
                projected_output.insert(
                    "text".to_owned(),
                    output.get("text").cloned().unwrap_or(Json::Null),
                );
                projected.insert("output".to_owned(), Json::Object(projected_output));
            }
            if row.get("display").is_some_and(|display| !display.is_null()) {
                projected.insert("display".to_owned(), project_tool_display(row)?);
            }
            insert_non_null(&mut projected, "error", row.get("error"));
            insert_truthy(&mut projected, "backgrounded", row.get("backgrounded"));
            insert_non_null(&mut projected, "startedAt", row.get("startedAt"));
            insert_non_null(&mut projected, "endedAt", row.get("endedAt"));
        }
        "artifact" => {
            let artifact_version_id = required_mapped_id(
                &ids.artifact_ids,
                str_field(row, "artifactVersionId").unwrap_or(""),
                "artifact",
            )?;
            projected.insert(
                "artifactVersionId".to_owned(),
                Json::String(artifact_version_id.clone()),
            );
            projected.insert(
                "logicalArtifactKey".to_owned(),
                Json::String(required_mapped_id(
                    &ids.artifact_keys,
                    str_field(row, "logicalArtifactKey").unwrap_or(""),
                    "artifact key",
                )?),
            );
            for key in [
                "displayName",
                "artifactType",
                "mimeType",
                "sizeBytes",
                "sha256",
                "state",
            ] {
                projected.insert(key.to_owned(), row.get(key).cloned().unwrap_or(Json::Null));
            }
            projected.insert(
                "ref".to_owned(),
                Json::String(format!("witcode-artifact://share/{artifact_version_id}")),
            );
        }
        "timelineMarker" => {
            insert_truthy(&mut projected, "lane", row.get("lane"));
            let marker = row.get("marker").unwrap_or(&Json::Null);
            projected.insert("marker".to_owned(), project_timeline_marker(marker)?);
        }
        "subagent" => {
            return Err(projection_error(
                "invalid_conversation",
                "Subagent detail rows must be filtered before public projection",
                None,
                None,
                None,
            ));
        }
        "hookInvocation" => {
            return Err(projection_error(
                "invalid_conversation",
                "Hook invocation rows are not part of the V1 public projection",
                None,
                None,
                None,
            ));
        }
        other => {
            return Err(projection_error(
                "invalid_conversation",
                format!("Conversation row kind is unsupported: {other}"),
                Some(other),
                row_id(row),
                None,
            ));
        }
    }
    Ok(Json::Object(projected))
}

fn assert_unique(values: impl IntoIterator<Item = String>, label: &str) -> ShareResult<()> {
    let mut seen = HashSet::new();
    for value in values {
        if !seen.insert(value) {
            return Err(projection_error(
                "invalid_conversation",
                format!("Conversation public {label} identities must be unique"),
                None,
                None,
                None,
            ));
        }
    }
    Ok(())
}

fn extension_of(display_name: &str) -> ShareResult<String> {
    let file_name = display_name.trim();
    let Some(dot) = file_name.rfind('.') else {
        return Err(projection_error(
            "invalid_conversation",
            "Conversation artifact extension is missing",
            None,
            None,
            None,
        ));
    };
    if dot == 0 || dot + 1 == file_name.len() {
        return Err(projection_error(
            "invalid_conversation",
            "Conversation artifact extension is missing",
            None,
            None,
            None,
        ));
    }
    Ok(file_name[dot + 1..].to_ascii_lowercase())
}

fn matches_public_id(value: &str, prefix: &str) -> bool {
    let Some(rest) = value.strip_prefix(prefix) else {
        return false;
    };
    let Some(rest) = rest.strip_prefix('-') else {
        return false;
    };
    !rest.is_empty() && !rest.starts_with('0') && rest.bytes().all(|byte| byte.is_ascii_digit())
}

/// Validates a public projection payload (public IDs, allow-list closure, header
/// uniqueness and entity references).
pub fn assert_conversation_share_public_projection(
    rows: &[Json],
    selected_product_turn_ids: &[String],
) -> ShareResult<()> {
    if rows.is_empty() || selected_product_turn_ids.is_empty() {
        return Err(projection_error(
            "invalid_conversation",
            "Conversation public projection cannot be empty",
            None,
            None,
            None,
        ));
    }
    assert_terminal_and_safe(rows)?;
    assert_unique(selected_product_turn_ids.iter().cloned(), "product turn")?;
    if selected_product_turn_ids
        .iter()
        .any(|value| !matches_public_id(value, "share-product-turn"))
    {
        return Err(projection_error(
            "invalid_conversation",
            "Conversation public product turn identity is invalid",
            None,
            None,
            None,
        ));
    }
    let selected: HashSet<&str> = selected_product_turn_ids
        .iter()
        .map(String::as_str)
        .collect();
    let mut header_counts: HashMap<String, i64> = HashMap::new();
    let mut entity_ids: HashSet<String> = HashSet::new();
    let mut tool_call_ids: Vec<String> = Vec::new();
    let mut artifact_ids: Vec<String> = Vec::new();
    let mut turn_ids: HashSet<String> = HashSet::new();
    for (index, row) in rows.iter().enumerate() {
        if row_id(row) != Some((index + 1) as i64) {
            return Err(projection_error(
                "invalid_conversation",
                "Conversation public row identities must be contiguous",
                None,
                None,
                None,
            ));
        }
        let turn_id = str_field(row, "turnId").unwrap_or("");
        if !matches_public_id(turn_id, "share-turn") {
            return Err(projection_error(
                "invalid_conversation",
                "Conversation public turn identity is invalid",
                None,
                None,
                None,
            ));
        }
        turn_ids.insert(turn_id.to_owned());
        let Some(product_turn_id) = str_field(row, "productTurnId") else {
            return Err(projection_error(
                "invalid_conversation",
                "Conversation row belongs to an unselected product turn",
                None,
                None,
                None,
            ));
        };
        if !matches_public_id(product_turn_id, "share-product-turn")
            || !selected.contains(product_turn_id)
        {
            return Err(projection_error(
                "invalid_conversation",
                "Conversation row belongs to an unselected product turn",
                None,
                None,
                None,
            ));
        }
        if let Some(entity_id) = row_entity_id(row) {
            if !matches_public_id(entity_id, "share-entity") {
                return Err(projection_error(
                    "invalid_conversation",
                    "Conversation public entity identity is invalid",
                    None,
                    None,
                    None,
                ));
            }
            entity_ids.insert(entity_id.to_owned());
        }
        if row.get("actions").is_some_and(|value| !value.is_null()) {
            return Err(projection_error(
                "invalid_conversation",
                "Conversation public rows cannot contain local actions",
                None,
                None,
                None,
            ));
        }
        match row_kind(row) {
            "turnHeader" => {
                *header_counts.entry(product_turn_id.to_owned()).or_insert(0) += 1;
                if row.get("originMeta").is_some_and(|value| !value.is_null()) {
                    return Err(projection_error(
                        "invalid_conversation",
                        "Conversation public turn headers cannot contain local work identity",
                        None,
                        None,
                        None,
                    ));
                }
            }
            "userInput" => {
                let origin_meta = row.get("originMeta");
                let origin_meta_has = |key: &str| {
                    origin_meta
                        .and_then(|meta| meta.get(key))
                        .is_some_and(|value| !value.is_null())
                };
                if row
                    .get("sourceCommandId")
                    .is_some_and(|value| !value.is_null())
                    || row
                        .get("rootSourceCommandId")
                        .is_some_and(|value| !value.is_null())
                    || row.get("clientId").is_some_and(|value| !value.is_null())
                    || origin_meta_has("workId")
                    || origin_meta_has("senderSessionId")
                {
                    return Err(projection_error(
                        "invalid_conversation",
                        "Conversation public input contains local write identity",
                        None,
                        None,
                        None,
                    ));
                }
                if let Some(attachments) = row.get("attachments").and_then(Json::as_array) {
                    for attachment in attachments {
                        if !str_field(attachment, "ref").is_some_and(is_public_artifact_ref) {
                            return Err(projection_error(
                                "invalid_conversation",
                                "Conversation public input attachment reference is invalid",
                                None,
                                None,
                                None,
                            ));
                        }
                        if let Some(preview_ref) = attachment.get("previewRef") {
                            if !preview_ref.is_null()
                                && !preview_ref.as_str().is_some_and(is_public_artifact_ref)
                            {
                                return Err(projection_error(
                                    "invalid_conversation",
                                    "Conversation public input preview reference is invalid",
                                    None,
                                    None,
                                    None,
                                ));
                            }
                        }
                    }
                }
            }
            "assistantText" => {
                if row.get("feedback").is_some_and(|value| !value.is_null()) {
                    return Err(projection_error(
                        "invalid_conversation",
                        "Conversation public assistant text contains local feedback",
                        None,
                        None,
                        None,
                    ));
                }
            }
            "toolCall" => {
                let tool_call_id = str_field(row, "toolCallId").unwrap_or("");
                if !matches_public_id(tool_call_id, "share-tool-call") {
                    return Err(projection_error(
                        "invalid_conversation",
                        "Conversation public tool call identity is invalid",
                        None,
                        None,
                        None,
                    ));
                }
                tool_call_ids.push(tool_call_id.to_owned());
                if row.get("progress").is_some_and(|value| !value.is_null())
                    || row
                        .get("approvalInteractionId")
                        .is_some_and(|value| !value.is_null())
                    || row.get("workId").is_some_and(|value| !value.is_null())
                {
                    return Err(projection_error(
                        "invalid_conversation",
                        "Conversation public tool call contains local runtime identity",
                        None,
                        None,
                        None,
                    ));
                }
            }
            "artifact" => {
                let artifact_version_id = str_field(row, "artifactVersionId").unwrap_or("");
                if !matches_public_id(artifact_version_id, "share-artifact")
                    || str_field(row, "ref")
                        != Some(format!("witcode-artifact://share/{artifact_version_id}").as_str())
                {
                    return Err(projection_error(
                        "invalid_conversation",
                        "Conversation public artifact identity is invalid",
                        None,
                        None,
                        None,
                    ));
                }
                artifact_ids.push(artifact_version_id.to_owned());
            }
            "timelineMarker" => {
                if row
                    .get("sourceCommandId")
                    .is_some_and(|value| !value.is_null())
                {
                    return Err(projection_error(
                        "invalid_conversation",
                        "Conversation public timeline contains local command identity",
                        None,
                        None,
                        None,
                    ));
                }
            }
            "subagent" => {
                return Err(projection_error(
                    "invalid_conversation",
                    "Conversation public projection cannot contain subagent details",
                    None,
                    None,
                    None,
                ));
            }
            _ => {}
        }
    }
    assert_unique(tool_call_ids, "tool call")?;
    assert_unique(artifact_ids, "artifact")?;
    if turn_ids.is_empty() {
        return Err(projection_error(
            "invalid_conversation",
            "Conversation public projection has no turns",
            None,
            None,
            None,
        ));
    }
    for product_turn_id in selected_product_turn_ids {
        if header_counts.get(product_turn_id) != Some(&1) {
            return Err(projection_error(
                "invalid_conversation",
                "Conversation public product turns require exactly one header",
                None,
                None,
                None,
            ));
        }
    }
    for row in rows {
        if row_kind(row) != "turnHeader" {
            continue;
        }
        if let Some(segments) = row.get("workSegments").and_then(Json::as_array) {
            for segment in segments {
                if let Some(trigger) = segment.get("triggerEntityId").and_then(Json::as_str) {
                    if !entity_ids.contains(trigger) {
                        return Err(projection_error(
                            "invalid_conversation",
                            "Conversation work segment entity reference is unresolved",
                            None,
                            None,
                            None,
                        ));
                    }
                }
            }
        }
    }
    Ok(())
}

pub fn build_conversation_share_public_projection(
    rows: &[Json],
    selected_product_turn_ids: &[String],
    additional_artifacts: &[PublicArtifact],
) -> ShareResult<PublicProjection> {
    assert_terminal_and_safe(rows)?;
    assert_unique(
        selected_product_turn_ids.iter().cloned(),
        "source product turn",
    )?;
    if selected_product_turn_ids.is_empty() {
        return Err(projection_error(
            "invalid_conversation",
            "Conversation product turn selection cannot be empty",
            None,
            None,
            None,
        ));
    }
    let selected: HashSet<&str> = selected_product_turn_ids
        .iter()
        .map(String::as_str)
        .collect();
    if rows.iter().any(|row| {
        row_product_turn_id(row).is_none_or(|product_turn_id| !selected.contains(product_turn_id))
    }) {
        return Err(projection_error(
            "invalid_conversation",
            "Conversation rows fall outside the selected product turns",
            None,
            None,
            None,
        ));
    }
    let retained_rows: Vec<Json> = rows
        .iter()
        .filter(|row| {
            row_kind(row) != "subagent"
                && row_kind(row) != "hookInvocation"
                && !(row_kind(row) == "timelineMarker"
                    && row
                        .get("marker")
                        .and_then(|marker| str_field(marker, "type"))
                        == Some("worktreeCreated"))
        })
        .cloned()
        .collect();
    let source_artifact_rows: Vec<&Json> = retained_rows
        .iter()
        .filter(|row| row_kind(row) == "artifact")
        .collect();
    assert_unique(
        source_artifact_rows
            .iter()
            .map(|row| str_field(row, "artifactVersionId").unwrap_or("").to_owned()),
        "source artifact",
    )?;
    assert_unique(
        source_artifact_rows.iter().map(|row| {
            str_field(row, "logicalArtifactKey")
                .unwrap_or("")
                .to_owned()
        }),
        "source artifact logical key",
    )?;
    let ids = build_id_maps(&retained_rows, selected_product_turn_ids);
    let mut projected_rows = Vec::with_capacity(retained_rows.len());
    for (index, row) in retained_rows.iter().enumerate() {
        projected_rows.push(project_row(row, index, &ids)?);
    }
    let mut artifacts = Vec::with_capacity(source_artifact_rows.len());
    for source_row in &source_artifact_rows {
        let source_artifact_id = str_field(source_row, "artifactVersionId").unwrap_or("");
        let mapped_id = required_mapped_id(&ids.artifact_ids, source_artifact_id, "artifact")?;
        let projected = projected_rows
            .iter()
            .find(|row| {
                row_kind(row) == "artifact"
                    && str_field(row, "artifactVersionId") == Some(mapped_id.as_str())
            })
            .ok_or_else(|| {
                projection_error(
                    "invalid_conversation",
                    "Projected artifact row is missing",
                    None,
                    None,
                    None,
                )
            })?;
        let display_name = required_str(projected, "displayName")?.to_owned();
        let extension = extension_of(&display_name)?;
        let mut original_path = None;
        let descriptor = ArtifactDescriptor {
            artifact_id: required_str(projected, "artifactVersionId")?.to_owned(),
            logical_artifact_key: required_str(projected, "logicalArtifactKey")?.to_owned(),
            producer_product_turn_id: required_str(projected, "productTurnId")?.to_owned(),
            artifact_version: 1,
            state: required_str(projected, "state")?.to_owned(),
            reference: required_str(projected, "ref")?.to_owned(),
            artifact_type: required_str(projected, "artifactType")?.to_owned(),
            display_name,
            original_path: original_path.take(),
            extension,
            mime_type: required_str(projected, "mimeType")?.to_owned(),
            size_bytes: projected
                .get("sizeBytes")
                .and_then(Json::as_i64)
                .ok_or_else(|| {
                    projection_error(
                        "invalid_conversation",
                        "Projected artifact row is missing sizeBytes",
                        None,
                        None,
                        None,
                    )
                })?,
            sha256: required_str(projected, "sha256")?.to_owned(),
        };
        artifacts.push(PublicArtifact {
            source_ref: required_str(source_row, "ref")?.to_owned(),
            descriptor,
        });
    }
    let mut all_additional = Vec::with_capacity(additional_artifacts.len());
    for artifact in additional_artifacts {
        let mut descriptor = artifact.descriptor.clone();
        descriptor.producer_product_turn_id = required_mapped_id(
            &ids.product_turn_ids,
            &artifact.descriptor.producer_product_turn_id,
            "input attachment product turn",
        )?;
        all_additional.push(PublicArtifact {
            source_ref: artifact.source_ref.clone(),
            descriptor,
        });
    }
    let mut all_artifact_ids: Vec<String> = artifacts
        .iter()
        .map(|artifact| artifact.descriptor.artifact_id.clone())
        .collect();
    all_artifact_ids.extend(
        all_additional
            .iter()
            .map(|artifact| artifact.descriptor.artifact_id.clone()),
    );
    assert_unique(all_artifact_ids, "artifact manifest")?;
    let mapped_selected: Vec<String> = selected_product_turn_ids
        .iter()
        .map(|product_turn_id| {
            required_mapped_id(&ids.product_turn_ids, product_turn_id, "product turn")
        })
        .collect::<ShareResult<Vec<_>>>()?;
    let mut combined = artifacts;
    combined.extend(all_additional);
    assert_conversation_share_public_projection(&projected_rows, &mapped_selected)?;
    Ok(PublicProjection {
        rows: projected_rows,
        selected_product_turn_ids: mapped_selected,
        artifacts: combined,
        content_blocks: None,
    })
}

/// Collects legacy tool-presentation warnings when the server does not support
/// tool-presentation content blocks.
pub fn collect_legacy_tool_presentation_warnings(
    rows: &[Json],
    turn_ordinals: &HashMap<String, i64>,
) -> Vec<FailureIssue> {
    let mut lost_by_turn: Vec<(String, i64)> = Vec::new();
    for row in rows {
        if row_kind(row) != "toolCall" {
            continue;
        }
        let Some(product_turn_id) = row_product_turn_id(row) else {
            continue;
        };
        let Some(display) = row
            .get("output")
            .and_then(|output| output.get("display"))
            .filter(|display| display.get("kind").is_some_and(Json::is_string))
        else {
            continue;
        };
        let output_kind = str_field(display, "kind").unwrap_or("");
        let call_kind = row
            .get("display")
            .and_then(|display| str_field(display, "kind"));
        if call_kind == Some(output_kind) {
            continue;
        }
        if let Some((_, count)) = lost_by_turn
            .iter_mut()
            .find(|(id, _)| id == product_turn_id)
        {
            *count += 1;
        } else {
            lost_by_turn.push((product_turn_id.to_owned(), 1));
        }
    }
    lost_by_turn
        .into_iter()
        .map(|(product_turn_id, count)| {
            let mut issue = FailureIssue::new("tool_presentation_unavailable", "turn");
            issue.turn_ordinal = turn_ordinals.get(&product_turn_id).copied();
            issue.product_turn_id = Some(product_turn_id);
            issue.actual = Some(count);
            issue
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn sample_rows() -> Vec<Json> {
        vec![
            json!({
                "rowId": 1, "turnId": "turn-1", "entityId": "ent-1", "productTurnId": "pt-1",
                "createdAt": 1000, "createdAtSeq": 1, "kind": "turnHeader", "origin": "user",
                "state": "completedSuccess", "startedAt": 1000, "endedAt": 1100, "activeMs": 100,
                "fileChanges": {"state": "active", "items": [{"path": "a.md"}]}
            }),
            json!({
                "rowId": 2, "turnId": "turn-1", "entityId": "ent-2", "productTurnId": "pt-1",
                "createdAt": 1001, "createdAtSeq": 2, "kind": "userInput", "text": "hello",
                "origin": "realUser", "sourceCommandId": "cmd-local",
                "originMeta": {"workId": "w-1", "senderLabel": "Me"},
                "attachments": [{"ref": "local://x", "fileName": "x.pdf", "mime": "application/pdf", "bytes": 3}]
            }),
            json!({
                "rowId": 3, "turnId": "turn-1", "entityId": "ent-3", "productTurnId": "pt-1",
                "createdAt": 1002, "createdAtSeq": 3, "kind": "assistantText", "text": "hi",
                "state": "complete", "feedback": "up"
            }),
            json!({
                "rowId": 4, "turnId": "turn-1", "entityId": "ent-4", "productTurnId": "pt-1",
                "createdAt": 1003, "createdAtSeq": 4, "kind": "toolCall", "toolCallId": "tc-1",
                "toolName": "bash", "status": "success", "inputText": "ls", "progress": {"pct": 100},
                "output": {"text": "ok", "truncated": {"ref": "local://big"}},
                "display": {"kind": "mcp_tool", "ui": {"secret": true}, "server": "s"},
                "error": {"message": "ignored"}
            }),
            json!({
                "rowId": 5, "turnId": "turn-1", "entityId": "ent-5", "productTurnId": "pt-1",
                "createdAt": 1004, "createdAtSeq": 5, "kind": "artifact", "artifactVersionId": "av-1",
                "logicalArtifactKey": "key-1", "displayName": "report.pdf", "artifactType": "pdf",
                "mimeType": "application/pdf", "sizeBytes": 10, "sha256": "a".repeat(64),
                "ref": "/workspace/report.pdf", "state": "current"
            }),
        ]
    }

    #[test]
    fn projects_public_rows_and_strips_local_identity() {
        let projection =
            build_conversation_share_public_projection(&sample_rows(), &["pt-1".to_owned()], &[])
                .unwrap();
        assert_eq!(projection.rows.len(), 5);
        assert_eq!(
            projection.selected_product_turn_ids,
            vec!["share-product-turn-1"]
        );
        assert_eq!(projection.artifacts.len(), 1);
        assert_eq!(projection.artifacts[0].source_ref, "/workspace/report.pdf");
        assert_eq!(
            projection.artifacts[0].descriptor.artifact_id,
            "share-artifact-1"
        );
        assert_eq!(
            projection.artifacts[0].descriptor.reference,
            "witcode-artifact://share/share-artifact-1"
        );
        let input = &projection.rows[1];
        assert!(input.get("sourceCommandId").is_none());
        assert_eq!(input["originMeta"], json!({"senderLabel": "Me"}));
        assert!(input.get("attachments").is_none());
        let tool = &projection.rows[3];
        assert_eq!(tool["toolCallId"], "share-tool-call-1");
        assert_eq!(tool["display"], json!({"kind": "mcp_tool", "server": "s"}));
        assert_eq!(tool["output"], json!({"text": "ok"}));
        assert!(tool.get("progress").is_none());
        assert!(projection.rows[2].get("feedback").is_none());
        assert_eq!(
            projection.rows[4]["ref"],
            "witcode-artifact://share/share-artifact-1"
        );
    }

    #[test]
    fn projects_turn_termination_reason() {
        let mut rows = sample_rows();
        rows[0]["state"] = json!("failed");
        rows[0]["resultType"] = json!("error_max_turns");
        rows[0]["historyRoundCount"] = json!(64);
        let projection =
            build_conversation_share_public_projection(&rows, &["pt-1".to_owned()], &[]).unwrap();
        assert_eq!(projection.rows[0]["state"], json!("failed"));
        assert_eq!(projection.rows[0]["resultType"], json!("error_max_turns"));
        assert_eq!(projection.rows[0]["historyRoundCount"], json!(64));

        // 旧快照没有终止原因时不得凭空补字段，接收方靠缺省走通用失败文案。
        let projection =
            build_conversation_share_public_projection(&sample_rows(), &["pt-1".to_owned()], &[])
                .unwrap();
        assert!(projection.rows[0].get("resultType").is_none());
        assert!(projection.rows[0].get("historyRoundCount").is_none());
    }

    #[test]
    fn rejects_running_and_non_public_structures() {
        let mut rows = sample_rows();
        rows[0]["state"] = json!("running");
        let error = build_conversation_share_public_projection(&rows, &["pt-1".to_owned()], &[])
            .unwrap_err();
        assert_eq!(error.kind, "invalid_conversation");
        assert_eq!(error.message, "Running turns cannot be shared");

        let mut rows = sample_rows();
        rows[1]["text"] = json!("witcode-artifact://local/x");
        let error = build_conversation_share_public_projection(&rows, &["pt-1".to_owned()], &[])
            .unwrap_err();
        assert_eq!(error.kind, "artifact_protocol_not_ready");
    }
}
