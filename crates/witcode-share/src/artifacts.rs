//! Inline tool images, artifact discovery materialization and manifest checks.

use std::collections::{HashMap, HashSet};

use base64::Engine as _;
use serde_json::Value as Json;

use crate::error::{ShareError, ShareResult};
use crate::issue::FailureIssue;
use crate::preview_refs::{
    build_conversation_preview_artifact_candidates, extract_conversation_preview_file_references,
    PreviewArtifactCandidate, PreviewFileChange, PREVIEW_CARD_VISIBLE_LIMIT,
};
use crate::projection::PublicArtifact;
use crate::rows::{
    is_workflow_share_fallback_row, row_created_at, row_created_at_seq, row_entity_id, row_id,
    row_kind, row_product_turn_id, row_state, row_turn_id, row_turn_ordinal,
};
use crate::sources::{AttachmentTarget, ConversationShareSource};
use crate::types::{ArtifactDescriptor, ConversationShareCapabilities};
use crate::util::{file_extension, normalize_mime_type, sha256_hex};

#[derive(Debug, Clone)]
pub struct InlineImagesResult {
    pub rows: Vec<Json>,
    pub bytes_by_source_ref: HashMap<String, Vec<u8>>,
    pub warnings: Vec<FailureIssue>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MatchedArtifact {
    pub artifact_type: String,
    pub extension: String,
    pub mime_type: String,
}

pub fn share_file_extension(path: &str) -> Option<String> {
    file_extension(path)
}

pub fn normalize_share_mime_type(mime: &str) -> String {
    normalize_mime_type(mime)
}

pub fn match_share_file_artifact(
    capabilities: &ConversationShareCapabilities,
    path: &str,
    mime: &str,
) -> Option<MatchedArtifact> {
    let extension = share_file_extension(path)?;
    let mime_type = normalize_share_mime_type(mime);
    let allowed = capabilities.allowed_artifacts.iter().find(|candidate| {
        candidate
            .extensions
            .iter()
            .any(|value| value.trim_start_matches('.').to_ascii_lowercase() == extension)
            && candidate
                .mime_types
                .iter()
                .any(|value| value.to_ascii_lowercase() == mime_type)
    })?;
    Some(MatchedArtifact {
        artifact_type: allowed.artifact_type.clone(),
        extension,
        mime_type,
    })
}

pub fn match_allowed_artifact(
    capabilities: &ConversationShareCapabilities,
    candidate: &PreviewArtifactCandidate,
) -> Option<MatchedArtifact> {
    if candidate.preview_kind == "video" || candidate.preview_kind == "audio" {
        return None;
    }
    match_share_file_artifact(capabilities, &candidate.source_ref, &candidate.mime_type)
}

pub fn attachment_display_name(file_name: &str) -> String {
    let normalized = file_name.replace('\\', "/");
    let base = normalized.rsplit('/').next().unwrap_or("");
    if base.is_empty() {
        "附件".to_owned()
    } else {
        base.to_owned()
    }
}

fn base_issue(code: &str, row: &Json, turn_ordinals: &HashMap<String, i64>) -> FailureIssue {
    let mut issue = FailureIssue::new(code, "artifact");
    issue.row_id = row_id(row);
    issue.turn_ordinal = row_turn_ordinal(row, turn_ordinals);
    issue.product_turn_id = row_product_turn_id(row).map(ToOwned::to_owned);
    issue
}

fn field_str<'a>(value: &'a Json, key: &str) -> Option<&'a str> {
    value.get(key).and_then(Json::as_str)
}

fn strip_data_url_prefix(data: &str) -> &str {
    let Some(rest) = data.strip_prefix("data:") else {
        return data;
    };
    let Some(index) = rest.find(";base64,") else {
        return data;
    };
    let media = &rest[..index];
    if media.is_empty() || media.contains(';') {
        return data;
    }
    &rest[index + ";base64,".len()..]
}

fn image_extensions_for_mime(mime: &str) -> &'static [&'static str] {
    match mime {
        "image/png" => &["png"],
        "image/jpeg" => &["jpg", "jpeg"],
        "image/webp" => &["webp"],
        "image/gif" => &["gif"],
        "image/svg+xml" => &["svg"],
        _ => &[],
    }
}

pub fn materialize_conversation_share_inline_images(
    source_rows: &[Json],
    capabilities: &ConversationShareCapabilities,
    turn_ordinals: &HashMap<String, i64>,
) -> InlineImagesResult {
    let mut rows = Vec::new();
    let mut bytes_by_source_ref = HashMap::new();
    let mut warnings = Vec::new();
    let mut next_row_id = source_rows.iter().filter_map(row_id).max().unwrap_or(0);
    let allowed_summaries = capabilities.allowed_artifact_summaries();
    for row in source_rows {
        if row_kind(row) != "toolCall" {
            rows.push(row.clone());
            continue;
        }
        let display = row
            .get("display")
            .filter(|display| field_str(display, "kind") == Some("node_repl_images"));
        let output_display = row.get("output").and_then(|output| output.get("display"));
        let media = output_display
            .filter(|display| field_str(display, "kind") == Some("cua"))
            .and_then(|display| display.get("media"))
            .and_then(Json::as_array);
        if media.is_some_and(|items| {
            items.iter().any(|item| {
                item.get("artifactUri")
                    .is_some_and(|value| !value.is_null())
                    && item.get("data").is_none_or(Json::is_null)
            })
        }) {
            let mut issue = base_issue("content_unavailable", row, turn_ordinals);
            issue.scope = "turn".to_owned();
            warnings.push(issue);
        }
        struct InlineImage {
            base64: String,
            mime_type: String,
        }
        let mut images: Vec<InlineImage> = Vec::new();
        if let Some(display) = display {
            if let Some(entries) = display.get("images").and_then(Json::as_array) {
                for image in entries {
                    let base64 = field_str(image, "base64").unwrap_or("").to_owned();
                    let mime_type = field_str(image, "mimeType").unwrap_or("").to_owned();
                    images.push(InlineImage { base64, mime_type });
                }
            }
        }
        if let Some(items) = media {
            for item in items {
                let Some(data) = field_str(item, "data").filter(|value| !value.is_empty()) else {
                    continue;
                };
                let mime_type = field_str(item, "mimeType").unwrap_or("");
                if !mime_type.starts_with("image/") {
                    continue;
                }
                images.push(InlineImage {
                    base64: strip_data_url_prefix(data).to_owned(),
                    mime_type: mime_type.to_owned(),
                });
            }
        }
        if display.is_some() {
            let mut tool_row = row.clone();
            if let Some(entries) = tool_row.as_object_mut() {
                entries.remove("display");
            }
            rows.push(tool_row);
        } else {
            rows.push(row.clone());
        }
        for (index, image) in images.iter().enumerate() {
            let mime_type = image.mime_type.to_ascii_lowercase();
            let allowed = capabilities.allowed_artifacts.iter().find(|candidate| {
                candidate.artifact_type == "image"
                    && candidate
                        .mime_types
                        .iter()
                        .any(|mime| mime.to_ascii_lowercase() == mime_type)
            });
            let extension = allowed.and_then(|candidate| {
                candidate
                    .extensions
                    .iter()
                    .map(|value| value.trim_start_matches('.').to_ascii_lowercase())
                    .find(|value| image_extensions_for_mime(&mime_type).contains(&value.as_str()))
            });
            let display_name = format!(
                "tool-image-{}-{}.{}",
                row_id(row).unwrap_or(0),
                index + 1,
                extension.as_deref().unwrap_or("image")
            );
            let mut issue = base_issue("artifact_type_not_allowed", row, turn_ordinals);
            issue.artifact_display_name = Some(display_name.clone());
            issue.artifact_type = Some("image".to_owned());
            issue.mime_type = Some(mime_type.clone());
            let Some(_extension) = extension else {
                issue.allowed_artifacts = Some(allowed_summaries.clone());
                warnings.push(issue);
                continue;
            };
            let decoded = base64::engine::general_purpose::STANDARD
                .decode(image.base64.as_bytes())
                .ok();
            let bytes = decoded.filter(|bytes| {
                !bytes.is_empty()
                    && base64::engine::general_purpose::STANDARD
                        .encode(bytes)
                        .trim_end_matches('=')
                        == image.base64.trim_end_matches('=')
            });
            let Some(bytes) = bytes else {
                let mut failed = issue;
                failed.code = "artifact_read_failed".to_owned();
                failed.availability = Some("unknown".to_owned());
                warnings.push(failed);
                continue;
            };
            let reference = format!("inline-tool-image:{}:{}", row_id(row).unwrap_or(0), index);
            let size_bytes = bytes.len() as i64;
            let sha256 = sha256_hex(&bytes);
            bytes_by_source_ref.insert(reference.clone(), bytes);
            next_row_id += 1;
            let artifact_row = serde_json::json!({
                "kind": "artifact",
                "rowId": next_row_id,
                "turnId": row_turn_id(row),
                "productTurnId": row_product_turn_id(row),
                "createdAt": row_created_at(row),
                "createdAtSeq": row_created_at_seq(row),
                "artifactVersionId": reference,
                "logicalArtifactKey": reference,
                "displayName": display_name,
                "artifactType": "image",
                "mimeType": mime_type,
                "sizeBytes": size_bytes,
                "sha256": sha256,
                "ref": reference,
                "state": "current",
            });
            rows.push(artifact_row);
        }
    }
    InlineImagesResult {
        rows,
        bytes_by_source_ref,
        warnings,
    }
}

#[derive(Debug, Clone)]
pub struct ArtifactSnapshot {
    pub rows: Vec<Json>,
    pub bytes_by_source_ref: HashMap<String, Vec<u8>>,
    pub additional_artifacts: Vec<PublicArtifact>,
    pub issues: Vec<FailureIssue>,
    pub warnings: Vec<FailureIssue>,
}

pub struct ArtifactSnapshotInput<'a> {
    pub workspace_path: &'a str,
    pub workspace_identity: Option<&'a str>,
    pub remote_session_id: Option<&'a str>,
    pub session_id: &'a str,
    pub selected_rows: &'a [Json],
    pub registered_artifacts: &'a [PublicArtifact],
    pub inline_bytes: &'a HashMap<String, Vec<u8>>,
    pub capabilities: &'a ConversationShareCapabilities,
    pub turn_ordinals: &'a HashMap<String, i64>,
    pub source: &'a dyn ConversationShareSource,
}

fn missing_read_error(error: &ShareError) -> bool {
    error.reason_code == "artifact_read_failed"
        && error
            .diagnostics
            .as_ref()
            .and_then(|diagnostics| diagnostics.get("errno"))
            .and_then(Json::as_str)
            .is_some_and(|errno| matches!(errno, "ENOENT" | "ENOTDIR" | "EISDIR"))
}

fn read_failed_warning(
    row_id_value: i64,
    turn_ordinal: Option<i64>,
    artifact_display_name: &str,
    artifact_type: &str,
    extension: Option<String>,
    mime_type: &str,
    availability: &str,
) -> FailureIssue {
    let mut issue = FailureIssue::new("artifact_read_failed", "artifact");
    issue.row_id = Some(row_id_value);
    issue.turn_ordinal = turn_ordinal;
    issue.artifact_display_name = Some(artifact_display_name.to_owned());
    issue.artifact_type = Some(artifact_type.to_owned());
    issue.extension = extension;
    issue.mime_type = Some(mime_type.to_owned());
    issue.availability = Some(availability.to_owned());
    issue
}

struct DiscoveredArtifact {
    source_ref: String,
    bytes: Vec<u8>,
    row: Json,
}

async fn discover_input_attachments(
    input: &ArtifactSnapshotInput<'_>,
    warnings: &mut Vec<FailureIssue>,
) -> ShareResult<(Vec<Json>, Vec<PublicArtifact>, HashMap<String, Vec<u8>>)> {
    let mut rows = input.selected_rows.to_vec();
    let mut artifacts = Vec::new();
    let mut bytes_by_source_ref = HashMap::new();
    let mut artifact_index = 0usize;
    let allowed_summaries = input.capabilities.allowed_artifact_summaries();
    for row in &mut rows {
        if row_kind(row) != "userInput" {
            continue;
        }
        let attachments: Vec<Json> = row
            .get("attachments")
            .and_then(Json::as_array)
            .cloned()
            .unwrap_or_default();
        if attachments.is_empty() {
            continue;
        }
        let mut next_attachments: Vec<Json> = Vec::new();
        let row_id_value = row_id(row).unwrap_or(0);
        let turn_ordinal = row_turn_ordinal(row, input.turn_ordinals);
        let product_turn_id = row_product_turn_id(row).map(ToOwned::to_owned);
        let turn_id = row_turn_id(row).unwrap_or("").to_owned();
        for (attachment_index, attachment) in attachments.iter().enumerate() {
            let file_name = field_str(attachment, "fileName").unwrap_or("");
            let mime = field_str(attachment, "mime").unwrap_or("");
            let extension = share_file_extension(file_name);
            let mime_type = normalize_share_mime_type(mime);
            let allowed = match_share_file_artifact(input.capabilities, file_name, mime);
            if allowed.is_none() {
                let mut issue = FailureIssue::new("artifact_type_not_allowed", "artifact");
                issue.row_id = Some(row_id_value);
                issue.turn_ordinal = turn_ordinal;
                issue.product_turn_id = product_turn_id.clone();
                issue.artifact_display_name = Some(attachment_display_name(file_name));
                issue.artifact_type = Some(match extension.as_deref() {
                    Some("txt") => "text".to_owned(),
                    Some(value) => value.to_owned(),
                    None => "unknown".to_owned(),
                });
                issue.extension = extension;
                issue.mime_type = Some(mime_type);
                issue.allowed_artifacts = Some(allowed_summaries.clone());
                warnings.push(issue);
                continue;
            }
            let allowed = allowed.expect("checked");
            let entity_id = row_entity_id(row).unwrap_or("").to_owned();
            let reference = field_str(attachment, "ref").unwrap_or("").to_owned();
            let target = AttachmentTarget {
                workspace_path: input.workspace_path,
                session_id: input.session_id,
                row_id: row_id_value,
                entity_id: &entity_id,
                attachment_index,
                reference: &reference,
            };
            let read = match input
                .source
                .read_attachment(target, input.capabilities.max_artifact_bytes)
                .await
            {
                Ok(read) => read,
                Err(error) => {
                    if error.kind == "artifact_protocol_not_ready"
                        || error.reason_code == "artifact_protocol_not_ready"
                    {
                        return Err(ShareError::new(
                            "artifact_protocol_not_ready",
                            "Conversation input attachment is not authorized",
                        )
                        .with_reason_code("artifact_protocol_not_ready"));
                    }
                    if error.reason_code == "artifact_size_limit" || error.kind == "limit_exceeded"
                    {
                        let mut issue = FailureIssue::new("artifact_size_limit", "artifact");
                        issue.row_id = Some(row_id_value);
                        issue.turn_ordinal = turn_ordinal;
                        issue.product_turn_id = product_turn_id.clone();
                        issue.artifact_display_name = Some(attachment_display_name(file_name));
                        issue.artifact_type = Some(allowed.artifact_type.clone());
                        issue.extension = Some(allowed.extension.clone());
                        issue.mime_type = Some(allowed.mime_type.clone());
                        issue.limit = Some(input.capabilities.max_artifact_bytes);
                        return Err(ShareError::new(
                            "limit_exceeded",
                            "Conversation input attachment exceeds the artifact size limit",
                        )
                        .with_reason_code("artifact_size_limit")
                        .with_issue(issue));
                    }
                    let availability = if missing_read_error(&error) {
                        "not_found"
                    } else {
                        "unknown"
                    };
                    let mut issue = FailureIssue::new("input_attachment_unavailable", "artifact");
                    issue.row_id = Some(row_id_value);
                    issue.turn_ordinal = turn_ordinal;
                    issue.product_turn_id = product_turn_id.clone();
                    issue.artifact_display_name = Some(attachment_display_name(file_name));
                    issue.artifact_type = Some(allowed.artifact_type.clone());
                    issue.extension = Some(allowed.extension.clone());
                    issue.mime_type = Some(allowed.mime_type.clone());
                    issue.availability = Some(availability.to_owned());
                    warnings.push(issue);
                    continue;
                }
            };
            artifact_index += 1;
            let source_ref = format!("input:{row_id_value}:{attachment_index}");
            let artifact_id = format!("share-input-artifact-{artifact_index}");
            let reference_out = format!("witcode-artifact://share/{artifact_id}");
            let sha256 = sha256_hex(&read.bytes);
            let size_bytes = read.bytes.len() as i64;
            artifacts.push(PublicArtifact {
                source_ref: source_ref.clone(),
                descriptor: ArtifactDescriptor {
                    artifact_id,
                    logical_artifact_key: format!("share-input-key-{artifact_index}"),
                    producer_product_turn_id: product_turn_id
                        .clone()
                        .unwrap_or_else(|| turn_id.clone()),
                    artifact_version: 1,
                    state: "current".to_owned(),
                    reference: reference_out.clone(),
                    artifact_type: allowed.artifact_type.clone(),
                    display_name: file_name.to_owned(),
                    original_path: None,
                    extension: allowed.extension.clone(),
                    mime_type: allowed.mime_type.clone(),
                    size_bytes,
                    sha256,
                },
            });
            bytes_by_source_ref.insert(source_ref, read.bytes);
            let mut next = attachment.as_object().cloned().unwrap_or_default();
            next.insert("ref".to_owned(), Json::String(reference_out.clone()));
            next.insert("previewRef".to_owned(), Json::String(reference_out));
            next.insert("bytes".to_owned(), Json::from(size_bytes));
            next_attachments.push(Json::Object(next));
        }
        if let Some(entries) = row.as_object_mut() {
            if next_attachments.is_empty() {
                entries.remove("attachments");
            } else {
                entries.insert("attachments".to_owned(), Json::Array(next_attachments));
            }
        }
    }
    Ok((rows, artifacts, bytes_by_source_ref))
}

struct RegisteredMaterialized {
    source_ref: String,
    canonical_path: String,
    bytes: Vec<u8>,
}

async fn materialize_registered_artifacts(
    input: &ArtifactSnapshotInput<'_>,
) -> ShareResult<Vec<RegisteredMaterialized>> {
    let mut materialized = Vec::with_capacity(input.registered_artifacts.len());
    for artifact in input.registered_artifacts {
        let (bytes, canonical_path) = match input.inline_bytes.get(&artifact.source_ref) {
            Some(bytes) => (bytes.clone(), artifact.source_ref.clone()),
            None => {
                let materialized = input
                    .source
                    .read_artifact(
                        input.workspace_path,
                        &artifact.source_ref,
                        input.capabilities.max_artifact_bytes,
                    )
                    .await?;
                (materialized.bytes, materialized.canonical_path)
            }
        };
        let sha256 = sha256_hex(&bytes);
        if bytes.len() as i64 != artifact.descriptor.size_bytes
            || sha256 != artifact.descriptor.sha256
        {
            return Err(ShareError::new(
                "invalid_conversation",
                "Conversation artifact changed after it was registered",
            ));
        }
        materialized.push(RegisteredMaterialized {
            source_ref: artifact.source_ref.clone(),
            canonical_path,
            bytes,
        });
    }
    Ok(materialized)
}

struct VisibleCandidate {
    candidate: PreviewArtifactCandidate,
    canonical_path: String,
    size: i64,
}

async fn discover_preview_artifacts(
    input: &ArtifactSnapshotInput<'_>,
    existing_canonical_paths: &mut HashSet<String>,
    warnings: &mut Vec<FailureIssue>,
) -> ShareResult<Vec<DiscoveredArtifact>> {
    let mut headers: HashMap<String, &Json> = HashMap::new();
    for row in input.selected_rows {
        if row_kind(row) == "turnHeader"
            && row_product_turn_id(row).is_some()
            && matches!(
                row_state(row),
                Some("completedSuccess" | "completedInterrupted")
            )
        {
            headers.insert(row_product_turn_id(row).unwrap_or("").to_owned(), row);
        }
    }
    let mut assistant_texts: Vec<(String, Vec<String>)> = Vec::new();
    for row in input.selected_rows {
        if row_kind(row) != "assistantText"
            || row_product_turn_id(row).is_none()
            || is_workflow_share_fallback_row(row)
        {
            continue;
        }
        let product_turn_id = row_product_turn_id(row).unwrap_or("").to_owned();
        let text = field_str(row, "text").unwrap_or("").to_owned();
        if let Some((_, parts)) = assistant_texts
            .iter_mut()
            .find(|(id, _)| *id == product_turn_id)
        {
            parts.push(text);
        } else {
            assistant_texts.push((product_turn_id, vec![text]));
        }
    }
    let max_source_row_id = input
        .selected_rows
        .iter()
        .filter_map(row_id)
        .max()
        .unwrap_or(0);
    let mut discovered: Vec<DiscoveredArtifact> = Vec::new();
    let mut preview_canonical_paths: HashSet<String> = HashSet::new();
    let allowed_formats = input.capabilities.allowed_format_labels();
    let allowed_summaries = input.capabilities.allowed_artifact_summaries();
    for (product_turn_id, text_parts) in &assistant_texts {
        let Some(header) = headers.get(product_turn_id).copied() else {
            continue;
        };
        let header_row_id = row_id(header).unwrap_or(0);
        let turn_ordinal = row_turn_ordinal(header, input.turn_ordinals);
        let assistant_text = text_parts.join("\n\n");
        let references =
            extract_conversation_preview_file_references(&assistant_text, input.workspace_path);
        let needs_file_changes = references
            .iter()
            .any(|reference| reference.kind == "markdown" || reference.kind == "html");
        let mut file_changes: Option<Vec<PreviewFileChange>> = None;
        let header_reverted = header
            .get("fileChanges")
            .and_then(|changes| field_str(changes, "state"))
            == Some("reverted");
        if needs_file_changes && !header_reverted {
            let Some(entity_id) = row_entity_id(header) else {
                return Err(ShareError::new(
                    "invalid_conversation",
                    "Conversation file changes are missing a stable turn identity",
                ));
            };
            let changes = input
                .source
                .file_changes(
                    input.workspace_path,
                    input.session_id,
                    header_row_id,
                    entity_id,
                )
                .await?;
            file_changes = Some(changes);
        }
        let candidates = build_conversation_preview_artifact_candidates(
            &assistant_text,
            product_turn_id,
            input.workspace_path,
            file_changes.as_deref(),
        );
        let mut visible: Vec<VisibleCandidate> = Vec::new();
        for candidate in candidates {
            let stat = match input
                .source
                .stat_artifact(input.workspace_path, &candidate.source_ref)
                .await
            {
                Ok(stat) => stat,
                Err(error) if error.reason_code == "artifact_read_failed" => {
                    let availability = if missing_read_error(&error) {
                        "not_found"
                    } else {
                        "unknown"
                    };
                    warnings.push(read_failed_warning(
                        header_row_id,
                        turn_ordinal,
                        &candidate.display_name,
                        &candidate.artifact_type,
                        share_file_extension(&candidate.display_name),
                        &candidate.mime_type,
                        availability,
                    ));
                    continue;
                }
                Err(error) => return Err(error),
            };
            if preview_canonical_paths.contains(&stat.canonical_path) {
                continue;
            }
            preview_canonical_paths.insert(stat.canonical_path.clone());
            if visible.len() < PREVIEW_CARD_VISIBLE_LIMIT {
                visible.push(VisibleCandidate {
                    candidate,
                    canonical_path: stat.canonical_path,
                    size: stat.size,
                });
            }
        }
        for visible_candidate in visible {
            let candidate = visible_candidate.candidate;
            let Some(matched) = match_allowed_artifact(input.capabilities, &candidate) else {
                let mut issue = FailureIssue::new("artifact_type_not_allowed", "artifact");
                issue.row_id = Some(header_row_id);
                issue.turn_ordinal = turn_ordinal;
                issue.artifact_display_name = Some(candidate.display_name.clone());
                issue.artifact_type = Some(candidate.artifact_type.clone());
                issue.extension = share_file_extension(&candidate.display_name);
                issue.mime_type = Some(candidate.mime_type.clone());
                issue.allowed_formats = Some(allowed_formats.clone());
                issue.allowed_artifacts = Some(allowed_summaries.clone());
                warnings.push(issue);
                continue;
            };
            let materialized = match input
                .source
                .read_artifact(
                    input.workspace_path,
                    &candidate.source_ref,
                    input.capabilities.max_artifact_bytes,
                )
                .await
            {
                Ok(materialized) => materialized,
                Err(error) if error.kind == "limit_exceeded" => {
                    let mut issue = FailureIssue::new("artifact_size_limit", "artifact");
                    issue.row_id = Some(header_row_id);
                    issue.turn_ordinal = turn_ordinal;
                    issue.product_turn_id = Some(product_turn_id.clone());
                    issue.artifact_display_name = Some(candidate.display_name.clone());
                    issue.artifact_type = Some(candidate.artifact_type.clone());
                    issue.extension = share_file_extension(&candidate.display_name);
                    issue.mime_type = Some(candidate.mime_type.clone());
                    issue.actual = error
                        .diagnostics
                        .as_ref()
                        .and_then(|diagnostics| diagnostics.get("actualBytes"))
                        .and_then(Json::as_i64);
                    issue.limit = Some(input.capabilities.max_artifact_bytes);
                    return Err(ShareError::new("limit_exceeded", error.message)
                        .with_reason_code("artifact_size_limit")
                        .with_issue(issue));
                }
                Err(error) if error.reason_code != "artifact_read_failed" => return Err(error),
                Err(error) => {
                    let availability = if missing_read_error(&error) {
                        "not_found"
                    } else {
                        "unknown"
                    };
                    warnings.push(read_failed_warning(
                        header_row_id,
                        turn_ordinal,
                        &candidate.display_name,
                        &candidate.artifact_type,
                        share_file_extension(&candidate.display_name),
                        &candidate.mime_type,
                        availability,
                    ));
                    continue;
                }
            };
            if existing_canonical_paths.contains(&materialized.canonical_path) {
                continue;
            }
            existing_canonical_paths.insert(materialized.canonical_path.clone());
            let _ = visible_candidate.canonical_path;
            let _ = visible_candidate.size;
            let local_key = format!("preview:{product_turn_id}:{}", candidate.source_ref);
            let sha256 = sha256_hex(&materialized.bytes);
            let size_bytes = materialized.bytes.len() as i64;
            let created_at = header
                .get("endedAt")
                .and_then(Json::as_i64)
                .unwrap_or_else(|| row_created_at(header));
            let row = serde_json::json!({
                "rowId": max_source_row_id + discovered.len() as i64 + 1,
                "turnId": row_turn_id(header),
                "productTurnId": row_product_turn_id(header),
                "createdAt": created_at,
                "createdAtSeq": row_created_at_seq(header),
                "kind": "artifact",
                "artifactVersionId": local_key,
                "logicalArtifactKey": local_key,
                "displayName": candidate.display_name,
                "artifactType": matched.artifact_type,
                "mimeType": matched.mime_type,
                "sizeBytes": size_bytes,
                "sha256": sha256,
                "ref": candidate.source_ref,
                "state": "current",
            });
            discovered.push(DiscoveredArtifact {
                source_ref: candidate.source_ref.clone(),
                bytes: materialized.bytes,
                row,
            });
        }
    }
    Ok(discovered)
}

fn insert_discovered_artifacts(
    selected_rows: &[Json],
    discovered: &[DiscoveredArtifact],
) -> Vec<Json> {
    if discovered.is_empty() {
        return selected_rows.to_vec();
    }
    let mut artifacts_by_turn: HashMap<String, Vec<Json>> = HashMap::new();
    for artifact in discovered {
        let product_turn_id = row_product_turn_id(&artifact.row).unwrap_or("").to_owned();
        artifacts_by_turn
            .entry(product_turn_id)
            .or_default()
            .push(artifact.row.clone());
    }
    let mut last_index_by_turn: HashMap<String, usize> = HashMap::new();
    for (index, row) in selected_rows.iter().enumerate() {
        if let Some(product_turn_id) = row_product_turn_id(row) {
            last_index_by_turn.insert(product_turn_id.to_owned(), index);
        }
    }
    let mut result = Vec::with_capacity(selected_rows.len() + discovered.len());
    for (index, row) in selected_rows.iter().enumerate() {
        result.push(row.clone());
        if let Some(product_turn_id) = row_product_turn_id(row) {
            if last_index_by_turn.get(product_turn_id) == Some(&index) {
                if let Some(rows) = artifacts_by_turn.get(product_turn_id) {
                    result.extend(rows.iter().cloned());
                }
            }
        }
    }
    result
}

pub async fn build_conversation_share_artifact_snapshot(
    input: ArtifactSnapshotInput<'_>,
) -> ShareResult<ArtifactSnapshot> {
    let mut warnings = Vec::new();
    let (rows, input_artifacts, input_bytes) =
        discover_input_attachments(&input, &mut warnings).await?;
    let registered = materialize_registered_artifacts(&input).await?;
    let mut existing_canonical_paths: HashSet<String> = registered
        .iter()
        .map(|artifact| artifact.canonical_path.clone())
        .collect();
    let preview_input = ArtifactSnapshotInput {
        workspace_path: input.workspace_path,
        workspace_identity: input.workspace_identity,
        remote_session_id: input.remote_session_id,
        session_id: input.session_id,
        selected_rows: &rows,
        registered_artifacts: input.registered_artifacts,
        inline_bytes: input.inline_bytes,
        capabilities: input.capabilities,
        turn_ordinals: input.turn_ordinals,
        source: input.source,
    };
    let discovered =
        discover_preview_artifacts(&preview_input, &mut existing_canonical_paths, &mut warnings)
            .await?;
    let mut bytes_by_source_ref = HashMap::new();
    for artifact in &registered {
        bytes_by_source_ref.insert(artifact.source_ref.clone(), artifact.bytes.clone());
    }
    for artifact in &discovered {
        bytes_by_source_ref.insert(artifact.source_ref.clone(), artifact.bytes.clone());
    }
    for (key, bytes) in input_bytes {
        bytes_by_source_ref.insert(key, bytes);
    }
    Ok(ArtifactSnapshot {
        rows: insert_discovered_artifacts(&rows, &discovered),
        bytes_by_source_ref,
        additional_artifacts: input_artifacts,
        issues: Vec::new(),
        warnings,
    })
}

pub fn collect_artifact_manifest_issues(
    capabilities: &ConversationShareCapabilities,
    artifacts: &[PublicArtifact],
) -> Vec<FailureIssue> {
    let mut artifact_ids: HashSet<&str> = HashSet::new();
    let mut issues = Vec::new();
    if artifacts.len() as i64 > capabilities.max_artifact_count {
        let mut issue = FailureIssue::new("artifact_count_limit", "conversation");
        issue.actual = Some(artifacts.len() as i64);
        issue.limit = Some(capabilities.max_artifact_count);
        issues.push(issue);
    }
    let allowed_formats = capabilities.allowed_format_labels();
    let allowed_summaries = capabilities.allowed_artifact_summaries();
    let mut declared_total_bytes: i64 = 0;
    for artifact in artifacts {
        let descriptor = &artifact.descriptor;
        if !artifact_ids.insert(descriptor.artifact_id.as_str()) {
            let mut issue = FailureIssue::new("artifact_manifest", "artifact");
            issue.artifact_display_name = Some(descriptor.display_name.clone());
            issues.push(issue);
            continue;
        }
        declared_total_bytes += descriptor.size_bytes;
        if descriptor.size_bytes > capabilities.max_artifact_bytes {
            let mut issue = FailureIssue::new("artifact_size_limit", "artifact");
            issue.artifact_display_name = Some(descriptor.display_name.clone());
            issue.artifact_type = Some(descriptor.artifact_type.clone());
            issue.extension = Some(descriptor.extension.clone());
            issue.mime_type = Some(descriptor.mime_type.clone());
            issue.actual = Some(descriptor.size_bytes);
            issue.limit = Some(capabilities.max_artifact_bytes);
            issues.push(issue);
        }
        let allowed = capabilities.allowed_artifacts.iter().any(|candidate| {
            candidate.artifact_type == descriptor.artifact_type
                && candidate.extensions.iter().any(|extension| {
                    extension.trim_start_matches('.').to_ascii_lowercase() == descriptor.extension
                })
                && candidate
                    .mime_types
                    .iter()
                    .any(|mime| mime.eq_ignore_ascii_case(&descriptor.mime_type))
        });
        if !allowed {
            let mut issue = FailureIssue::new("artifact_type_not_allowed", "artifact");
            issue.artifact_display_name = Some(descriptor.display_name.clone());
            issue.artifact_type = Some(descriptor.artifact_type.clone());
            issue.extension = Some(descriptor.extension.clone());
            issue.mime_type = Some(descriptor.mime_type.clone());
            issue.allowed_formats = Some(allowed_formats.clone());
            issue.allowed_artifacts = Some(allowed_summaries.clone());
            issues.push(issue);
        }
    }
    if declared_total_bytes > capabilities.max_total_artifact_bytes {
        let mut issue = FailureIssue::new("artifact_total_size_limit", "conversation");
        issue.actual = Some(declared_total_bytes);
        issue.limit = Some(capabilities.max_total_artifact_bytes);
        issues.push(issue);
    }
    issues
}

pub fn validate_artifact_manifest(
    capabilities: &ConversationShareCapabilities,
    artifacts: &[PublicArtifact],
) -> ShareResult<()> {
    let issues = collect_artifact_manifest_issues(capabilities, artifacts);
    if issues.is_empty() {
        return Ok(());
    }
    let has_type_issue = issues
        .iter()
        .any(|issue| issue.code == "artifact_type_not_allowed");
    let kind = if has_type_issue {
        "artifact_not_allowed"
    } else {
        "limit_exceeded"
    };
    Err(ShareError::new(kind, "Conversation artifacts cannot be shared").with_issues(issues))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::parse_capabilities_wire;
    use serde_json::json;

    fn capabilities() -> ConversationShareCapabilities {
        parse_capabilities_wire(&json!({
            "schema_version": 1,
            "ttl_ms": 86_400_000_i64,
            "access_modes": ["private"],
            "max_rows": 1000,
            "max_payload_bytes": 10_000_000,
            "max_artifact_count": 10,
            "max_artifact_bytes": 1_000_000,
            "max_total_artifact_bytes": 5_000_000,
            "allowed_artifacts": [
                {"type": "image", "extensions": ["png", "jpg"], "mime_types": ["image/png", "image/jpeg"]},
                {"type": "pdf", "extensions": ["pdf"], "mime_types": ["application/pdf"]}
            ]
        }))
        .unwrap()
    }

    #[test]
    fn inline_images_materialize_to_artifact_rows() {
        let png_base64 =
            base64::engine::general_purpose::STANDARD.encode([0x89u8, 0x50, 0x4e, 0x47]);
        let rows = vec![json!({
            "rowId": 1, "turnId": "turn-1", "productTurnId": "pt-1",
            "createdAt": 1, "createdAtSeq": 1, "kind": "toolCall",
            "toolCallId": "tc-1", "toolName": "view", "status": "success",
            "inputText": "x", "display": {
                "kind": "node_repl_images",
                "images": [{"base64": png_base64, "mimeType": "image/png"}]
            }
        })];
        let result =
            materialize_conversation_share_inline_images(&rows, &capabilities(), &HashMap::new());
        assert_eq!(result.rows.len(), 2);
        assert!(result.rows[0].get("display").is_none());
        assert_eq!(result.rows[1]["kind"], "artifact");
        assert_eq!(result.rows[1]["displayName"], "tool-image-1-1.png");
        assert_eq!(result.rows[1]["rowId"], 2);
        assert!(result.warnings.is_empty());
        assert_eq!(result.bytes_by_source_ref.len(), 1);
    }

    #[test]
    fn invalid_inline_image_produces_warning() {
        let rows = vec![json!({
            "rowId": 1, "turnId": "turn-1", "productTurnId": "pt-1",
            "createdAt": 1, "createdAtSeq": 1, "kind": "toolCall",
            "toolCallId": "tc-1", "toolName": "view", "status": "success",
            "inputText": "x", "display": {
                "kind": "node_repl_images",
                "images": [{"base64": "not-base64!!", "mimeType": "image/png"}]
            }
        })];
        let result =
            materialize_conversation_share_inline_images(&rows, &capabilities(), &HashMap::new());
        assert_eq!(result.rows.len(), 1);
        assert_eq!(result.warnings.len(), 1);
        assert_eq!(result.warnings[0].code, "artifact_read_failed");
    }
}
