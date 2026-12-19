//! Local import persistence: layout, markers, import index, shared context
//! formatting and imported-conversation reads.

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use serde_json::Value as Json;

use crate::error::{ShareError, ShareResult};
use crate::rows::decode_rows;
use crate::types::{
    ImportConversationShareResult, ImportedArtifact, ImportedConversationShare,
    IMPORTED_CONVERSATION_SHARE_FORMAT_VERSION,
};
use crate::util::{sanitize_file_segment, sha256_hex};

#[derive(Debug, Clone)]
pub struct InstalledArtifact {
    pub artifact_id: String,
    pub workspace_relative_path: String,
    pub display_name: String,
    pub mime_type: String,
    pub sha256: String,
}

#[derive(Debug, Clone)]
pub struct SharedContextDocument {
    pub markdown: String,
    pub markdown_sha256: String,
    pub unsupported_kinds: Vec<String>,
}

fn fenced(value: &str) -> String {
    let fence = if value.contains("```") { "````" } else { "```" };
    format!("{fence}\n{value}\n{fence}")
}

fn str_of<'a>(row: &'a Json, key: &str) -> &'a str {
    row.get(key).and_then(Json::as_str).unwrap_or("")
}

pub fn format_shared_context_v1(
    share_title: &str,
    rows: &[Json],
    installed_artifacts: &[InstalledArtifact],
) -> ShareResult<SharedContextDocument> {
    let mut paths: HashMap<&str, &InstalledArtifact> = HashMap::new();
    for artifact in installed_artifacts {
        paths.insert(artifact.artifact_id.as_str(), artifact);
    }
    let mut sections: Vec<String> = vec![format!("# Shared conversation: {share_title}")];
    let mut unsupported_kinds: Vec<String> = Vec::new();
    for row in rows {
        match str_of(row, "kind") {
            "turnHeader" => {}
            "userInput" => {
                let mut attachment_lines: Vec<String> = Vec::new();
                if let Some(attachments) = row.get("attachments").and_then(Json::as_array) {
                    for attachment in attachments {
                        let reference = str_of(attachment, "ref");
                        let artifact_id = reference
                            .strip_prefix("witcode-artifact://share/")
                            .unwrap_or("");
                        if let Some(installed) = paths.get(artifact_id) {
                            attachment_lines.push(format!("- {}", installed.display_name));
                            attachment_lines
                                .push(format!("  - Path: {}", installed.workspace_relative_path));
                            attachment_lines.push(format!("  - MIME: {}", installed.mime_type));
                            attachment_lines.push(format!("  - SHA-256: {}", installed.sha256));
                        }
                    }
                }
                let mut section = format!("## User\n\n{}", str_of(row, "text"));
                if !attachment_lines.is_empty() {
                    section.push_str("\n\n### Attachments\n\n");
                    section.push_str(&attachment_lines.join("\n"));
                }
                sections.push(section);
            }
            "assistantText" => sections.push(format!("## Assistant\n\n{}", str_of(row, "text"))),
            "reasoning" => sections.push(format!("## Reasoning\n\n{}", str_of(row, "text"))),
            "toolCall" => {
                let output_text = row
                    .get("output")
                    .and_then(|output| output.get("text"))
                    .and_then(Json::as_str)
                    .unwrap_or("");
                let mut section = format!(
                    "## Tool: {}\n\n### Input\n\n{}",
                    str_of(row, "toolName"),
                    fenced(str_of(row, "inputText"))
                );
                if !output_text.is_empty() {
                    section.push_str("\n\n### Output\n\n");
                    section.push_str(&fenced(output_text));
                }
                sections.push(section);
            }
            "timelineMarker" => {
                let marker = row.get("marker").cloned().unwrap_or(Json::Null);
                let marker_text = serde_json::to_string(&marker).unwrap_or_else(|_| "null".into());
                sections.push(format!("## Timeline\n\n{}", fenced(&marker_text)));
            }
            "artifact" => {
                let artifact_version_id = str_of(row, "artifactVersionId");
                let Some(installed) = paths.get(artifact_version_id) else {
                    return Err(ShareError::new(
                        "invalid_contract",
                        "Shared context artifact was not installed",
                    ));
                };
                sections.push(
                    [
                        format!("## Artifact: {}", installed.display_name),
                        format!("- Path: {}", installed.workspace_relative_path),
                        format!("- MIME: {}", installed.mime_type),
                        format!("- SHA-256: {}", installed.sha256),
                    ]
                    .join("\n"),
                );
            }
            "subagent" | "hookInvocation" => {
                return Err(ShareError::new(
                    "invalid_contract",
                    format!("Unsupported shared context row: {}", str_of(row, "kind")),
                ));
            }
            other => {
                let label = if other.is_empty() { "unknown" } else { other };
                if !unsupported_kinds.iter().any(|kind| kind == label) {
                    unsupported_kinds.push(label.to_owned());
                }
            }
        }
    }
    let markdown = format!("{}\n", sections.join("\n\n"));
    let markdown_sha256 = sha256_hex(markdown.as_bytes());
    Ok(SharedContextDocument {
        markdown,
        markdown_sha256,
        unsupported_kinds,
    })
}

pub fn workspace_key_of(path: Option<&str>, identity: Option<&str>) -> String {
    if let Some(identity) = identity.map(str::trim).filter(|value| !value.is_empty()) {
        return identity.to_owned();
    }
    if let Some(path) = path.map(str::trim).filter(|value| !value.is_empty()) {
        return path.to_owned();
    }
    "__default_conversation_workspace__".to_owned()
}

pub fn import_dedupe_key(share_code: &str, workspace_key: &str) -> String {
    format!("{share_code}\u{0}{workspace_key}")
}

pub fn format_imported_share_session_title(share_title: &str, locale: Option<&str>) -> String {
    let prefix = if locale.is_none() || locale == Some("zh-CN") {
        "来自分享："
    } else {
        "From Share: "
    };
    format!("{prefix}{}", share_title.trim())
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ImportMarker {
    pub import_id: String,
    pub share_code: String,
    pub client_request_id: String,
    pub session_id: String,
    pub share_id: String,
    pub context_id: String,
    pub share_url: String,
    pub workspace_key: String,
    pub phase: String,
    pub created_at: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SharedConversationFile {
    pub format_version: i64,
    pub share_id: String,
    pub context_id: String,
    pub title: String,
    pub rows: Vec<Json>,
    #[serde(
        default,
        rename = "content_blocks",
        skip_serializing_if = "Option::is_none"
    )]
    pub content_blocks: Option<Vec<Json>>,
    pub artifacts: Vec<ImportedArtifact>,
}

#[derive(Debug, Clone)]
pub struct ImportLayout {
    pub share_root: PathBuf,
    pub import_root: PathBuf,
    pub marker_path: PathBuf,
    pub staging_path: PathBuf,
    pub final_artifacts_path: PathBuf,
    pub conversation_path: PathBuf,
    pub sanitized_share_id: String,
}

pub fn import_layout(workspace_path: &str, share_id: &str) -> ImportLayout {
    let share_root = Path::new(workspace_path).join(".witcode-share");
    let sanitized_share_id = sanitize_file_segment(share_id);
    let import_root = share_root.join(&sanitized_share_id);
    ImportLayout {
        marker_path: import_root.join(".witcode-share-import.json"),
        staging_path: import_root.join(".share-import-staging"),
        final_artifacts_path: import_root.join("shared-artifacts"),
        conversation_path: import_root.join("shared-conversation.json"),
        share_root,
        import_root,
        sanitized_share_id,
    }
}

pub async fn write_json_file<T: Serialize>(path: &Path, value: &T) -> ShareResult<()> {
    let bytes = serde_json::to_vec(value).map_err(|error| {
        ShareError::new(
            "invalid_contract",
            format!("Unable to serialize import metadata: {error}"),
        )
    })?;
    tokio::fs::write(path, bytes).await.map_err(|error| {
        ShareError::new(
            "unknown",
            format!("Unable to write import metadata: {}", error.kind()),
        )
    })
}

pub async fn read_marker(path: &Path) -> Option<ImportMarker> {
    let text = tokio::fs::read_to_string(path).await.ok()?;
    serde_json::from_str(&text).ok()
}

impl ImportMarker {
    pub fn with_phase(&self, phase: &str) -> Self {
        Self {
            phase: phase.to_owned(),
            ..self.clone()
        }
    }
}

/// Loads the completed-import index. Returns `(full_key, workspace_keyed_share, result)`
/// entries whose workspace directory still exists.
pub async fn load_completed_import_index(
    index_path: &Path,
) -> Vec<(String, String, ImportConversationShareResult)> {
    let Ok(text) = tokio::fs::read_to_string(index_path).await else {
        return Vec::new();
    };
    let Ok(Json::Object(map)) = serde_json::from_str::<Json>(&text) else {
        return Vec::new();
    };
    let mut entries = Vec::new();
    for (key, value) in map {
        let Some(record) = value.as_object() else {
            continue;
        };
        let string_field = |name: &str| record.get(name).and_then(Json::as_str);
        let (
            Some(workspace_path),
            Some(session_id),
            Some(title),
            Some(context_id),
            Some(share_url),
        ) = (
            string_field("workspacePath"),
            string_field("sessionId"),
            string_field("title"),
            string_field("contextId"),
            string_field("shareUrl"),
        )
        else {
            continue;
        };
        let workspace_path = workspace_path.to_owned();
        match tokio::fs::metadata(&workspace_path).await {
            Ok(metadata) if metadata.is_dir() => {}
            _ => continue,
        }
        let key_parts: Vec<&str> = key.split('\u{0}').collect();
        let share_code = key_parts.first().copied().unwrap_or("");
        let workspace_identity = string_field("workspaceIdentity").map(ToOwned::to_owned);
        let workspace_key = key_parts
            .get(1)
            .map(|value| (*value).to_owned())
            .unwrap_or_else(|| {
                workspace_key_of(Some(&workspace_path), workspace_identity.as_deref())
            });
        let workspace_keyed_share = import_dedupe_key(share_code, &workspace_key);
        entries.push((
            key.clone(),
            workspace_keyed_share,
            ImportConversationShareResult {
                workspace_path,
                workspace_identity,
                session_id: session_id.to_owned(),
                context_id: context_id.to_owned(),
                share_url: share_url.to_owned(),
                title: title.to_owned(),
                reused: true,
                fallback_reason: None,
            },
        ));
    }
    entries
}

pub async fn persist_completed_import_index(
    index_path: &Path,
    completed: &HashMap<String, ImportConversationShareResult>,
) -> ShareResult<()> {
    let bytes = serde_json::to_vec(completed).map_err(|error| {
        ShareError::new(
            "invalid_contract",
            format!("Unable to serialize import index: {error}"),
        )
    })?;
    if let Some(parent) = index_path.parent() {
        tokio::fs::create_dir_all(parent).await.map_err(|error| {
            ShareError::new(
                "unknown",
                format!("Unable to create import index directory: {}", error.kind()),
            )
        })?;
    }
    let temporary =
        index_path.with_extension(format!("json.{}.tmp", uuid::Uuid::new_v4().simple()));
    tokio::fs::write(&temporary, &bytes)
        .await
        .map_err(|error| {
            ShareError::new(
                "unknown",
                format!("Unable to write import index: {}", error.kind()),
            )
        })?;
    if let Err(error) = tokio::fs::rename(&temporary, index_path).await {
        let _ = tokio::fs::remove_file(&temporary).await;
        return Err(ShareError::new(
            "unknown",
            format!("Unable to persist import index: {}", error.kind()),
        ));
    }
    Ok(())
}

pub async fn read_imported_conversation(
    workspace_path: &str,
    context_id: &str,
) -> Option<ImportedConversationShare> {
    let share_root = Path::new(workspace_path).join(".witcode-share");
    let mut entries = match tokio::fs::read_dir(&share_root).await {
        Ok(entries) => entries,
        Err(_) => return None,
    };
    while let Ok(Some(entry)) = entries.next_entry().await {
        let Ok(file_type) = entry.file_type().await else {
            continue;
        };
        if !file_type.is_dir() {
            continue;
        }
        let path = entry.path().join("shared-conversation.json");
        let Ok(text) = tokio::fs::read_to_string(&path).await else {
            continue;
        };
        let Ok(value) = serde_json::from_str::<Json>(&text) else {
            continue;
        };
        let Some(object) = value.as_object() else {
            continue;
        };
        let format_version = object
            .get("formatVersion")
            .and_then(Json::as_i64)
            .filter(|version| *version > 0);
        let share_id = object
            .get("shareId")
            .and_then(Json::as_str)
            .filter(|value| !value.trim().is_empty())
            .map(|value| value.trim().to_owned());
        let file_context_id = object
            .get("contextId")
            .and_then(Json::as_str)
            .filter(|value| !value.trim().is_empty())
            .map(|value| value.trim().to_owned());
        let title = object.get("title").and_then(Json::as_str);
        let rows = object.get("rows").and_then(Json::as_array);
        let (Some(format_version), Some(share_id), Some(file_context_id), Some(title), Some(rows)) =
            (format_version, share_id, file_context_id, title, rows)
        else {
            continue;
        };
        if file_context_id != context_id {
            continue;
        }
        let content_blocks = match object.get("content_blocks") {
            None => None,
            Some(Json::Array(blocks)) => Some(blocks.clone()),
            Some(_) => continue,
        };
        let artifacts_value = object
            .get("artifacts")
            .and_then(Json::as_array)
            .cloned()
            .unwrap_or_default();
        let mut artifacts = Vec::with_capacity(artifacts_value.len());
        let mut artifacts_valid = true;
        for artifact in &artifacts_value {
            let Some(entry) = artifact.as_object() else {
                artifacts_valid = false;
                break;
            };
            let Some(artifact_id) = entry
                .get("artifactId")
                .and_then(Json::as_str)
                .filter(|value| !value.trim().is_empty())
            else {
                artifacts_valid = false;
                break;
            };
            let Some(display_name) = entry.get("displayName").and_then(Json::as_str) else {
                artifacts_valid = false;
                break;
            };
            let mime_type = match entry.get("mimeType") {
                None | Some(Json::Null) => None,
                Some(Json::String(value)) => Some(value.clone()),
                Some(_) => {
                    artifacts_valid = false;
                    break;
                }
            };
            let workspace_relative_path = match entry.get("workspaceRelativePath") {
                None | Some(Json::Null) => None,
                Some(Json::String(value)) => Some(value.clone()),
                Some(_) => {
                    artifacts_valid = false;
                    break;
                }
            };
            artifacts.push(ImportedArtifact {
                artifact_id: artifact_id.trim().to_owned(),
                display_name: display_name.to_owned(),
                mime_type,
                workspace_relative_path,
            });
        }
        if !artifacts_valid {
            continue;
        }
        let decoded = decode_rows(rows);
        let unsupported_row_count = decoded.unsupported_count
            + usize::from(format_version > IMPORTED_CONVERSATION_SHARE_FORMAT_VERSION);
        return Some(ImportedConversationShare {
            content_blocks,
            share_id,
            context_id: file_context_id,
            title: title.to_owned(),
            rows: decoded.rows,
            unsupported_row_count,
            artifacts,
        });
    }
    None
}

pub async fn remove_dir_if_exists(path: &Path) {
    let _ = tokio::fs::remove_dir_all(path).await;
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn formats_shared_context_markdown() {
        let installed = vec![InstalledArtifact {
            artifact_id: "share-input-artifact-1".to_owned(),
            workspace_relative_path: ".witcode-share/share-1/shared-artifacts/a.pdf".to_owned(),
            display_name: "a.pdf".to_owned(),
            mime_type: "application/pdf".to_owned(),
            sha256: "b".repeat(64),
        }];
        let rows = vec![
            json!({"kind": "turnHeader"}),
            json!({"kind": "userInput", "text": "hi", "attachments": [{"ref": "witcode-artifact://share/share-input-artifact-1"}]}),
            json!({"kind": "assistantText", "text": "hello"}),
            json!({"kind": "toolCall", "toolName": "bash", "inputText": "ls", "output": {"text": "```\nok\n```"}}),
        ];
        let document = format_shared_context_v1("Title", &rows, &installed).unwrap();
        assert!(document
            .markdown
            .starts_with("# Shared conversation: Title\n\n## User\n\nhi"));
        assert!(document
            .markdown
            .contains("- Path: .witcode-share/share-1/shared-artifacts/a.pdf"));
        assert!(document.markdown.contains("````\n```\nok\n```\n````"));
        assert!(document.markdown.ends_with('\n'));
        assert_eq!(document.markdown_sha256.len(), 64);
        assert!(document.unsupported_kinds.is_empty());
    }

    #[test]
    fn marker_and_file_round_trip() {
        let file = SharedConversationFile {
            format_version: 1,
            share_id: "share-1".to_owned(),
            context_id: "ctx".to_owned(),
            title: "T".to_owned(),
            rows: vec![json!({"kind": "turnHeader"})],
            content_blocks: None,
            artifacts: Vec::new(),
        };
        let json = serde_json::to_value(&file).unwrap();
        assert_eq!(json["formatVersion"], 1);
        assert!(json.get("content_blocks").is_none());
        let parsed: SharedConversationFile = serde_json::from_value(json).unwrap();
        assert_eq!(parsed.context_id, "ctx");
    }
}
