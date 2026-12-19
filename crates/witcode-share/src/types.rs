//! Conversation-share protocol types (wire formats match WitCode v4.2.0
//! `packages/shared/src/conversation-share.ts` and the service interfaces).

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use serde_json::Value as Json;

use crate::issue::{FailureIssue, ShareAllowedArtifact, ShareRejection};

pub const CONVERSATION_SHARE_SCHEMA_VERSION: i64 = 1;
pub const IMPORTED_CONVERSATION_SHARE_FORMAT_VERSION: i64 = 1;
pub const CONVERSATION_SHARE_MANAGE_PAGE_SIZE: i64 = 20;
pub const SHARE_CONTENT_BLOCKS_LIMIT: usize = 200;

pub const CONVERSATION_SHARE_CHANNEL: &str = "conversation-share";
pub const PUBLISH_PROGRESS_EVENT: &str = "onDynamicPublishProgress";
pub const IMPORT_PROGRESS_EVENT: &str = "onDynamicImportProgress";

pub const ARTIFACT_TYPES: [&str; 8] =
    ["pdf", "pptx", "docx", "xlsx", "image", "html", "md", "text"];

pub fn is_known_artifact_type(value: &str) -> bool {
    ARTIFACT_TYPES.contains(&value)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ShareAccessMode {
    Private,
    PublicReadonly,
    PublicImportable,
}

impl ShareAccessMode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Private => "private",
            Self::PublicReadonly => "public_readonly",
            Self::PublicImportable => "public_importable",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "private" => Some(Self::Private),
            "public_readonly" => Some(Self::PublicReadonly),
            "public_importable" => Some(Self::PublicImportable),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AllowedArtifact {
    #[serde(rename = "type")]
    pub artifact_type: String,
    pub extensions: Vec<String>,
    pub mime_types: Vec<String>,
}

impl AllowedArtifact {
    pub fn summary(&self) -> ShareAllowedArtifact {
        ShareAllowedArtifact {
            artifact_type: self.artifact_type.clone(),
            extensions: self.extensions.clone(),
            mime_types: self.mime_types.clone(),
            display_name: None,
        }
    }

    pub fn allows(&self, artifact_type: &str, extension: &str, mime_type: &str) -> bool {
        self.artifact_type == artifact_type
            && self.extensions.iter().any(|value| {
                value
                    .trim_start_matches('.')
                    .eq_ignore_ascii_case(extension)
            })
            && self
                .mime_types
                .iter()
                .any(|value| value.eq_ignore_ascii_case(mime_type))
    }
}

/// Narrowed server capabilities (`ConversationShareCapabilities`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConversationShareCapabilities {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub content_block_versions: Option<BTreeMap<String, i64>>,
    pub ttl_ms: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub min_ttl_ms: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_ttl_ms: Option<i64>,
    pub max_rows: i64,
    pub max_payload_bytes: i64,
    pub max_artifact_count: i64,
    pub max_artifact_bytes: i64,
    pub max_total_artifact_bytes: i64,
    pub schema_version: i64,
    pub access_modes: Vec<ShareAccessMode>,
    pub allowed_artifacts: Vec<AllowedArtifact>,
}

impl ConversationShareCapabilities {
    pub fn supports_access_mode(&self, mode: ShareAccessMode) -> bool {
        self.access_modes.contains(&mode)
    }

    pub fn supports_content(&self, kind: &str, version: i64) -> bool {
        self.content_block_versions
            .as_ref()
            .and_then(|versions| versions.get(kind))
            .is_some_and(|supported| *supported >= version)
    }

    pub fn allowed_artifact_summaries(&self) -> Vec<ShareAllowedArtifact> {
        self.allowed_artifacts
            .iter()
            .map(AllowedArtifact::summary)
            .collect()
    }

    pub fn allowed_format_labels(&self) -> Vec<String> {
        self.allowed_artifacts
            .iter()
            .flat_map(|allowed| {
                allowed.extensions.iter().map(move |extension| {
                    format!(
                        "{} (.{})",
                        allowed.artifact_type.to_ascii_uppercase(),
                        extension.trim_start_matches('.')
                    )
                })
            })
            .collect()
    }

    pub fn allows_artifact(&self, artifact_type: &str, extension: &str, mime_type: &str) -> bool {
        self.allowed_artifacts
            .iter()
            .any(|allowed| allowed.allows(artifact_type, extension, mime_type))
    }

    pub fn find_allowed_artifact(
        &self,
        artifact_type: &str,
        extension: &str,
        mime_type: &str,
    ) -> Option<&AllowedArtifact> {
        self.allowed_artifacts
            .iter()
            .find(|allowed| allowed.allows(artifact_type, extension, mime_type))
    }
}

fn int_field(object: &serde_json::Map<String, Json>, key: &str) -> Result<i64, String> {
    object
        .get(key)
        .and_then(Json::as_i64)
        .ok_or_else(|| format!("capabilities.{key} must be an integer"))
}

fn positive_int_field(object: &serde_json::Map<String, Json>, key: &str) -> Result<i64, String> {
    let value = int_field(object, key)?;
    if value <= 0 {
        return Err(format!("capabilities.{key} must be positive"));
    }
    Ok(value)
}

fn nonneg_int_field(object: &serde_json::Map<String, Json>, key: &str) -> Result<i64, String> {
    let value = int_field(object, key)?;
    if value < 0 {
        return Err(format!("capabilities.{key} must be non-negative"));
    }
    Ok(value)
}

fn optional_positive_int_field(
    object: &serde_json::Map<String, Json>,
    key: &str,
) -> Result<Option<i64>, String> {
    match object.get(key) {
        None => Ok(None),
        Some(_) => positive_int_field(object, key).map(Some),
    }
}

fn trimmed_non_empty(value: &Json, label: &str) -> Result<String, String> {
    let text = value
        .as_str()
        .ok_or_else(|| format!("{label} must be a string"))?;
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return Err(format!("{label} must be non-empty"));
    }
    Ok(trimmed.to_owned())
}

fn parse_string_array(value: Option<&Json>, label: &str) -> Result<Vec<String>, String> {
    let items = value
        .and_then(Json::as_array)
        .ok_or_else(|| format!("{label} must be an array"))?;
    items
        .iter()
        .enumerate()
        .map(|(index, item)| trimmed_non_empty(item, &format!("{label}[{index}]")))
        .collect()
}

/// Parses the wire capabilities response, validates constraints and narrows
/// unknown access modes / artifact types (dropping them, never failing).
pub fn parse_capabilities_wire(value: &Json) -> Result<ConversationShareCapabilities, String> {
    let object = value
        .as_object()
        .ok_or_else(|| "capabilities must be an object".to_owned())?;
    let schema_version = positive_int_field(object, "schema_version")?;
    let content_block_versions = match object.get("content_block_versions") {
        None => None,
        Some(Json::Object(entries)) => {
            let mut versions = BTreeMap::new();
            for (key, entry) in entries {
                let version = entry
                    .as_i64()
                    .filter(|version| *version > 0)
                    .ok_or_else(|| {
                        format!("capabilities.content_block_versions.{key} must be positive")
                    })?;
                versions.insert(key.clone(), version);
            }
            Some(versions)
        }
        Some(_) => return Err("capabilities.content_block_versions must be an object".to_owned()),
    };
    let ttl_ms = positive_int_field(object, "ttl_ms")?;
    let min_ttl_ms = optional_positive_int_field(object, "min_ttl_ms")?;
    let max_ttl_ms = optional_positive_int_field(object, "max_ttl_ms")?;
    let max_rows = positive_int_field(object, "max_rows")?;
    let max_payload_bytes = positive_int_field(object, "max_payload_bytes")?;
    let max_artifact_count = nonneg_int_field(object, "max_artifact_count")?;
    let max_artifact_bytes = positive_int_field(object, "max_artifact_bytes")?;
    let max_total_artifact_bytes = positive_int_field(object, "max_total_artifact_bytes")?;

    let raw_modes = parse_string_array(object.get("access_modes"), "capabilities.access_modes")?;
    let mut access_modes = Vec::new();
    for mode in raw_modes {
        if let Some(parsed) = ShareAccessMode::parse(&mode) {
            if !access_modes.contains(&parsed) {
                access_modes.push(parsed);
            }
        }
    }

    let raw_artifacts = object
        .get("allowed_artifacts")
        .and_then(Json::as_array)
        .ok_or_else(|| "capabilities.allowed_artifacts must be an array".to_owned())?;
    let mut allowed_artifacts = Vec::new();
    for (index, entry) in raw_artifacts.iter().enumerate() {
        let entry = entry
            .as_object()
            .ok_or_else(|| format!("capabilities.allowed_artifacts[{index}] must be an object"))?;
        let artifact_type = trimmed_non_empty(
            entry.get("type").unwrap_or(&Json::Null),
            &format!("capabilities.allowed_artifacts[{index}].type"),
        )?;
        let extensions = parse_string_array(
            entry.get("extensions"),
            &format!("capabilities.allowed_artifacts[{index}].extensions"),
        )?;
        let mime_types = parse_string_array(
            entry.get("mime_types"),
            &format!("capabilities.allowed_artifacts[{index}].mime_types"),
        )?;
        if is_known_artifact_type(&artifact_type) {
            allowed_artifacts.push(AllowedArtifact {
                artifact_type,
                extensions,
                mime_types,
            });
        }
    }

    Ok(ConversationShareCapabilities {
        content_block_versions,
        ttl_ms,
        min_ttl_ms,
        max_ttl_ms,
        max_rows,
        max_payload_bytes,
        max_artifact_count,
        max_artifact_bytes,
        max_total_artifact_bytes,
        schema_version,
        access_modes,
        allowed_artifacts,
    })
}

pub fn sha256_capabilities_fingerprint(capabilities: &ConversationShareCapabilities) -> String {
    let serialized = serde_json::to_string(capabilities).unwrap_or_default();
    crate::util::sha256_hex(serialized.as_bytes())
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ShareTtlOptions {
    pub default_ms: i64,
    pub min_ms: i64,
    pub max_ms: i64,
}

pub fn resolve_ttl_options(
    capabilities: &ConversationShareCapabilities,
) -> Option<ShareTtlOptions> {
    let min_ms = capabilities.min_ttl_ms?;
    let max_ms = capabilities.max_ttl_ms?;
    if min_ms > max_ms {
        return None;
    }
    if capabilities.ttl_ms < min_ms || capabilities.ttl_ms > max_ms {
        return None;
    }
    Some(ShareTtlOptions {
        default_ms: capabilities.ttl_ms,
        min_ms,
        max_ms,
    })
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind")]
pub enum ShareSelection {
    #[serde(rename = "all")]
    All,
    #[serde(rename = "productTurns")]
    ProductTurns {
        #[serde(rename = "productTurnIds")]
        product_turn_ids: Vec<String>,
    },
    #[serde(rename = "rowAnchors")]
    RowAnchors {
        #[serde(rename = "rowIds")]
        row_ids: Vec<i64>,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ConversationSharePreflightInput {
    pub workspace_path: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workspace_identity: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub remote_session_id: Option<String>,
    pub session_id: String,
    pub selection: ShareSelection,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PublishTextConversationInput {
    pub workspace_path: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workspace_identity: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub remote_session_id: Option<String>,
    pub session_id: String,
    pub title: String,
    pub access_mode: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ttl_ms: Option<i64>,
    pub selection: ShareSelection,
    pub client_request_id: String,
    pub disclosure_accepted_at: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub locale: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ImportConversationShareInput {
    pub share_code: String,
    pub client_request_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target_workspace_path: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target_workspace_identity: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target_workspace_kind: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub locale: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GetImportedConversationInput {
    pub workspace_path: String,
    pub context_id: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GetContinuationInput {
    pub share_code: String,
    pub client_request_id: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct ListManagedSharesInput {
    #[serde(default)]
    pub cursor: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RowBudget {
    pub count: i64,
    pub limit: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ArtifactBudgetItem {
    pub key: String,
    pub bytes: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ArtifactBudget {
    pub items: Vec<ArtifactBudgetItem>,
    pub count_limit: i64,
    pub bytes_limit: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ConversationShareTurnPreflightResult {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub row_budget: Option<RowBudget>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub artifact_budget: Option<ArtifactBudget>,
    pub product_turn_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub turn_fingerprint: Option<String>,
    pub blocking_issues: Vec<FailureIssue>,
    pub skippable_warnings: Vec<FailureIssue>,
    pub deferred_issues: Vec<FailureIssue>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ConversationSharePreflightResult {
    pub revision: i64,
    pub log_epoch: String,
    pub capabilities_fingerprint: String,
    pub blocking_issues: Vec<FailureIssue>,
    pub skippable_warnings: Vec<FailureIssue>,
    pub deferred_issues: Vec<FailureIssue>,
    pub supported_artifact_types: Vec<ShareAllowedArtifact>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ttl_options: Option<ShareTtlOptions>,
    pub turn_results: Vec<ConversationShareTurnPreflightResult>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ConversationSharePublishProgress {
    pub operation_id: String,
    pub phase: String,
    pub completed_artifacts: i64,
    pub total_artifacts: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub warnings: Option<Vec<FailureIssue>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub omitted_warning_count: Option<usize>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ConversationShareImportProgress {
    pub operation_id: String,
    pub phase: String,
    pub completed_artifacts: i64,
    pub total_artifacts: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ImportedArtifact {
    pub artifact_id: String,
    pub display_name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mime_type: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workspace_relative_path: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ImportedConversationShare {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub content_blocks: Option<Vec<Json>>,
    pub share_id: String,
    pub context_id: String,
    pub title: String,
    pub rows: Vec<Json>,
    pub unsupported_row_count: usize,
    pub artifacts: Vec<ImportedArtifact>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ImportConversationShareResult {
    pub workspace_path: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workspace_identity: Option<String>,
    pub session_id: String,
    pub context_id: String,
    pub share_url: String,
    pub title: String,
    pub reused: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fallback_reason: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SharePublicMetadata {
    pub title: String,
    pub access_mode: ShareAccessMode,
    pub created_at: i64,
    pub expires_at: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ShareContinuationMetadata {
    pub title: String,
    pub access_mode: ShareAccessMode,
    pub created_at: i64,
    pub expires_at: i64,
    pub share_id: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConversationShareRecord {
    pub share_code: String,
    pub share_url: String,
    pub access_mode: ShareAccessMode,
    pub expires_at: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ShareIntegrity {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub content_blocks_sha256: Option<String>,
    pub projection_sha256: String,
    pub artifact_set_sha256: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InboundArtifactDescriptor {
    pub artifact_id: String,
    pub logical_artifact_key: String,
    pub producer_product_turn_id: String,
    pub artifact_version: i64,
    pub state: String,
    #[serde(rename = "ref")]
    pub reference: String,
    pub artifact_type: String,
    pub display_name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub original_path: Option<String>,
    pub extension: String,
    pub mime_type: String,
    pub size_bytes: i64,
    pub sha256: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConversationSharePreviewArtifact {
    #[serde(flatten)]
    pub descriptor: InboundArtifactDescriptor,
    pub url: String,
    pub url_expires_at: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConversationShareContinuationArtifact {
    #[serde(flatten)]
    pub descriptor: InboundArtifactDescriptor,
    pub download_url: String,
    pub download_url_expires_at: i64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ConversationSharePreview {
    pub schema_version: i64,
    pub share: SharePublicMetadata,
    pub rows: Vec<Json>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub content_blocks: Option<Vec<Json>>,
    pub artifacts: Vec<ConversationSharePreviewArtifact>,
    pub integrity: ShareIntegrity,
    #[serde(rename = "unsupportedRowCount")]
    pub unsupported_row_count: usize,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ConversationShareContinuation {
    pub schema_version: i64,
    pub import_grant_id: String,
    pub import_grant_expires_at: i64,
    pub share: ShareContinuationMetadata,
    pub rows: Vec<Json>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub content_blocks: Option<Vec<Json>>,
    pub artifacts: Vec<ConversationShareContinuationArtifact>,
    pub integrity: ShareIntegrity,
    #[serde(rename = "rawRows")]
    pub raw_rows: Vec<Json>,
    #[serde(rename = "unsupportedRowCount")]
    pub unsupported_row_count: usize,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ArtifactDescriptor {
    pub artifact_id: String,
    pub logical_artifact_key: String,
    pub producer_product_turn_id: String,
    pub artifact_version: i64,
    pub state: String,
    #[serde(rename = "ref")]
    pub reference: String,
    pub artifact_type: String,
    pub display_name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub original_path: Option<String>,
    pub extension: String,
    pub mime_type: String,
    pub size_bytes: i64,
    pub sha256: String,
}

impl ArtifactDescriptor {
    pub fn validate(&self) -> Result<(), String> {
        for (label, value) in [
            ("artifact_id", &self.artifact_id),
            ("logical_artifact_key", &self.logical_artifact_key),
            ("producer_product_turn_id", &self.producer_product_turn_id),
            ("artifact_type", &self.artifact_type),
            ("display_name", &self.display_name),
            ("extension", &self.extension),
            ("mime_type", &self.mime_type),
        ] {
            if value.trim().is_empty() || value.trim() != value {
                return Err(format!(
                    "artifact descriptor {label} must be a trimmed non-empty string"
                ));
            }
        }
        if self.artifact_version <= 0 {
            return Err("artifact descriptor artifact_version must be positive".to_owned());
        }
        if self.state != "current" {
            return Err("artifact descriptor state must be current".to_owned());
        }
        if !is_public_artifact_ref(&self.reference) {
            return Err("artifact descriptor ref must be witcode-artifact://share/<id>".to_owned());
        }
        if !is_known_artifact_type(&self.artifact_type) {
            return Err("artifact descriptor artifact_type is unknown".to_owned());
        }
        if self.size_bytes < 0 {
            return Err("artifact descriptor size_bytes must be non-negative".to_owned());
        }
        if !crate::util::is_sha256_hex(&self.sha256) {
            return Err("artifact descriptor sha256 must be 64 lowercase hex chars".to_owned());
        }
        if let Some(original_path) = &self.original_path {
            if original_path.is_empty() {
                return Err("artifact descriptor original_path must be non-empty".to_owned());
            }
        }
        Ok(())
    }
}

pub fn is_public_artifact_ref(value: &str) -> bool {
    let Some(rest) = value.strip_prefix("witcode-artifact://share/") else {
        return false;
    };
    !rest.is_empty()
        && rest
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b'~' | b'-'))
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConversationShareArtifactUpload {
    pub artifact_id: String,
    pub size_bytes: i64,
    pub sha256: String,
    pub status: String,
    pub safety_status: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PreparationRequest {
    pub client_request_id: String,
    pub title: String,
    pub schema_version: i64,
    pub access_mode: ShareAccessMode,
    pub payload_sha256: String,
    pub artifact_count: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ttl_ms: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_session_id: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PreparationResponse {
    Preparing {
        preparation_id: String,
        access_mode: ShareAccessMode,
        expires_at: i64,
    },
    Confirmed {
        preparation_id: String,
        access_mode: ShareAccessMode,
        expires_at: i64,
        share: ConversationShareRecord,
    },
}

impl PreparationResponse {
    pub fn preparation_id(&self) -> &str {
        match self {
            Self::Preparing { preparation_id, .. } | Self::Confirmed { preparation_id, .. } => {
                preparation_id
            }
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ConfirmProjection {
    pub rows: Vec<Json>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub content_blocks: Option<Vec<Json>>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DisclosureConfirmation {
    pub version: i64,
    pub accepted_at: i64,
    pub acknowledged_no_secret_detection: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ConversationShareConfirmRequest {
    pub selected_product_turn_ids: Vec<String>,
    pub projection: ConfirmProjection,
    pub integrity: ShareIntegrity,
    pub disclosure_confirmation: DisclosureConfirmation,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConversationShareContinuationRequest {
    pub schema_version: i64,
    pub client_request_id: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConversationShareManagedItem {
    pub share_id: String,
    pub share_code: String,
    pub share_url: String,
    pub title: String,
    pub access_mode: ShareAccessMode,
    pub status: String,
    pub created_at: i64,
    pub expires_at: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_session_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub artifact_url_max_ttl_seconds: Option<i64>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConversationShareManagedList {
    pub items: Vec<ConversationShareManagedItem>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_cursor: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedErrorEnvelope {
    pub code: i64,
    pub msg: String,
    pub logid: Option<String>,
    pub rejection: Option<ShareRejection>,
}

pub fn is_valid_http_url(value: &str) -> bool {
    matches!(
        url::Url::parse(value),
        Ok(parsed) if matches!(parsed.scheme(), "http" | "https")
    )
}

pub fn is_valid_url(value: &str) -> bool {
    url::Url::parse(value).is_ok()
}

pub fn validate_public_metadata(metadata: &SharePublicMetadata) -> Result<(), String> {
    if metadata.created_at < 0 || metadata.expires_at < 0 {
        return Err("share timestamps must be non-negative".to_owned());
    }
    Ok(())
}

pub fn validate_record(record: &ConversationShareRecord) -> Result<(), String> {
    if record.share_code.trim().is_empty() {
        return Err("share_code must be non-empty".to_owned());
    }
    if !is_valid_url(&record.share_url) {
        return Err("share_url must be a valid URL".to_owned());
    }
    if record.expires_at < 0 {
        return Err("expires_at must be non-negative".to_owned());
    }
    Ok(())
}

pub fn validate_inbound_descriptor(descriptor: &InboundArtifactDescriptor) -> Result<(), String> {
    for (label, value) in [
        ("artifact_id", &descriptor.artifact_id),
        ("logical_artifact_key", &descriptor.logical_artifact_key),
        (
            "producer_product_turn_id",
            &descriptor.producer_product_turn_id,
        ),
        ("artifact_type", &descriptor.artifact_type),
        ("display_name", &descriptor.display_name),
        ("extension", &descriptor.extension),
        ("mime_type", &descriptor.mime_type),
    ] {
        if value.trim().is_empty() || value.trim() != value {
            return Err(format!(
                "artifact descriptor {label} must be a trimmed non-empty string"
            ));
        }
    }
    if descriptor.artifact_version <= 0 {
        return Err("artifact_version must be positive".to_owned());
    }
    if descriptor.state != "current" {
        return Err("artifact state must be current".to_owned());
    }
    if !is_public_artifact_ref(&descriptor.reference) {
        return Err("artifact ref must be witcode-artifact://share/<id>".to_owned());
    }
    if !is_known_artifact_type(&descriptor.artifact_type) {
        return Err("artifact_type must be a known artifact type".to_owned());
    }
    if descriptor.size_bytes < 0 {
        return Err("size_bytes must be non-negative".to_owned());
    }
    if !crate::util::is_sha256_hex(&descriptor.sha256) {
        return Err("sha256 must be 64 lowercase hex chars".to_owned());
    }
    if let Some(original_path) = &descriptor.original_path {
        if original_path.is_empty() {
            return Err("original_path must be non-empty".to_owned());
        }
    }
    Ok(())
}

pub fn validate_integrity(integrity: &ShareIntegrity) -> Result<(), String> {
    for (label, value) in [
        ("projection_sha256", &integrity.projection_sha256),
        ("artifact_set_sha256", &integrity.artifact_set_sha256),
    ] {
        if !crate::util::is_sha256_hex(value) {
            return Err(format!("integrity.{label} must be 64 lowercase hex chars"));
        }
    }
    if let Some(value) = &integrity.content_blocks_sha256 {
        if !crate::util::is_sha256_hex(value) {
            return Err(
                "integrity.content_blocks_sha256 must be 64 lowercase hex chars".to_owned(),
            );
        }
    }
    Ok(())
}

pub fn validate_managed_item(item: &ConversationShareManagedItem) -> Result<(), String> {
    if item.share_id.trim().is_empty() || item.share_code.trim().is_empty() {
        return Err("managed share identity must be non-empty".to_owned());
    }
    if !is_valid_url(&item.share_url) {
        return Err("managed share_url must be a valid URL".to_owned());
    }
    if item.status != "active" && item.status != "revoked" {
        return Err("managed share status must be active or revoked".to_owned());
    }
    if item.created_at < 0 || item.expires_at < 0 {
        return Err("managed share timestamps must be non-negative".to_owned());
    }
    if let Some(source_session_id) = &item.source_session_id {
        if source_session_id.is_empty() {
            return Err("managed source_session_id must be non-empty".to_owned());
        }
    }
    if let Some(ttl) = item.artifact_url_max_ttl_seconds {
        if ttl < 0 {
            return Err("artifact_url_max_ttl_seconds must be non-negative".to_owned());
        }
    }
    Ok(())
}

pub fn validate_continuation_artifact(
    artifact: &ConversationShareContinuationArtifact,
) -> Result<(), String> {
    validate_inbound_descriptor(&artifact.descriptor)?;
    if !is_valid_http_url(&artifact.download_url) {
        return Err("download_url must be an http(s) URL".to_owned());
    }
    if artifact.download_url_expires_at < 0 {
        return Err("download_url_expires_at must be non-negative".to_owned());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_capabilities_json() -> Json {
        serde_json::json!({
            "schema_version": 1,
            "content_block_versions": { "workflow": 1 },
            "ttl_ms": 86_400_000_i64,
            "min_ttl_ms": 3_600_000_i64,
            "max_ttl_ms": 2_592_000_000_i64,
            "access_modes": ["private", "public_readonly", "future_mode"],
            "max_rows": 10_000,
            "max_payload_bytes": 10_485_760,
            "max_artifact_count": 20,
            "max_artifact_bytes": 52_428_800,
            "max_total_artifact_bytes": 209_715_200_i64,
            "allowed_artifacts": [
                {"type": "pdf", "extensions": ["pdf"], "mime_types": ["application/pdf"]},
                {"type": "future", "extensions": ["x"], "mime_types": ["application/x-future"]}
            ]
        })
    }

    #[test]
    fn capabilities_narrow_unknown_values() {
        let capabilities = parse_capabilities_wire(&sample_capabilities_json()).unwrap();
        assert_eq!(
            capabilities.access_modes,
            vec![ShareAccessMode::Private, ShareAccessMode::PublicReadonly]
        );
        assert_eq!(capabilities.allowed_artifacts.len(), 1);
        assert_eq!(capabilities.allowed_artifacts[0].artifact_type, "pdf");
        assert!(capabilities.supports_content("workflow", 1));
        assert!(!capabilities.supports_content("workflow", 2));
        let ttl = resolve_ttl_options(&capabilities).unwrap();
        assert_eq!(ttl.default_ms, 86_400_000);
    }

    #[test]
    fn capabilities_reject_bad_shape() {
        let mut json = sample_capabilities_json();
        json["max_rows"] = serde_json::json!(0);
        assert!(parse_capabilities_wire(&json).is_err());
        json["max_rows"] = serde_json::json!(10);
        json["allowed_artifacts"] =
            serde_json::json!([{"type": "pdf", "extensions": [], "mime_types": "bad"}]);
        assert!(parse_capabilities_wire(&json).is_err());
    }

    #[test]
    fn selection_serde_matches_wire_shape() {
        let parsed: ShareSelection = serde_json::from_value(
            serde_json::json!({"kind": "productTurns", "productTurnIds": ["p1"]}),
        )
        .unwrap();
        assert_eq!(
            parsed,
            ShareSelection::ProductTurns {
                product_turn_ids: vec!["p1".to_owned()]
            }
        );
        assert_eq!(
            serde_json::to_value(ShareSelection::RowAnchors {
                row_ids: vec![1, 2]
            })
            .unwrap(),
            serde_json::json!({"kind": "rowAnchors", "rowIds": [1, 2]})
        );
        assert_eq!(
            serde_json::to_value(ShareSelection::All).unwrap(),
            serde_json::json!({"kind": "all"})
        );
    }
}
