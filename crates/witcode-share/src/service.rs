//! `ConversationShareService`: preflight, publish, import and management flows.

// Shared proxy settings / HTTP client construction (single source under
// `witcode-settings`), reachable as `witcode_share::service::proxy`.
#[path = "../../witcode-settings/src/proxy.rs"]
pub mod proxy;

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::{json, Value as Json};
use witcode_rpc::{EventListener, Subscription};
use witcode_storage::credentials::{
    CredentialCipher, CredentialEnv, CredentialStore, SystemCredentialCipher,
    SystemCredentialCipherOptions,
};
use witcode_storage::paths::WitcodePaths;

use crate::artifacts::{
    attachment_display_name, build_conversation_share_artifact_snapshot,
    collect_artifact_manifest_issues, match_allowed_artifact, match_share_file_artifact,
    materialize_conversation_share_inline_images, normalize_share_mime_type, share_file_extension,
    validate_artifact_manifest, ArtifactSnapshotInput,
};
use crate::error::{ShareError, ShareResult, CLIENT_ERROR_NAME};
use crate::events::ProgressHub;
use crate::http_client::{confirm_payload_sha256, ConversationShareHttpClient, ShareTokenProvider};
use crate::integrity::build_conversation_share_confirm_request;
use crate::issue::{
    sanitize_conversation_share_issues, FailureIssue, SanitizedIssues, ShareRejection,
};
use crate::preview_refs::{
    build_conversation_preview_artifact_candidates, extract_conversation_preview_file_references,
    PreviewArtifactCandidate, PreviewFileChange, PREVIEW_CARD_VISIBLE_LIMIT,
};
use crate::projection::{
    build_conversation_share_public_projection, collect_legacy_tool_presentation_warnings,
    PublicArtifact,
};
use crate::rows::{
    collect_share_structure_issues, remove_independent_artifact_rows, row_entity_id,
    row_has_shareable_content, row_id, row_kind, row_product_turn_id, row_turn_ordinal,
    sanitize_unsupported_share_artifacts, sanitize_unsupported_share_structures, select_rows,
    turn_ordinal_by_product_turn, validate_loaded_rows,
};
use crate::sources::{
    ArtifactStat, AttachmentTarget, ConversationShareSource, CreateImportedSessionParams,
    LocalConversationShareSource, SessionSummary,
};
use crate::store::{
    format_imported_share_session_title, format_shared_context_v1, import_dedupe_key,
    import_layout, load_completed_import_index, persist_completed_import_index,
    read_imported_conversation, read_marker, remove_dir_if_exists, workspace_key_of,
    write_json_file, ImportMarker, InstalledArtifact, SharedConversationFile,
};
use crate::types::{
    resolve_ttl_options, ArtifactBudget, ArtifactBudgetItem, ArtifactDescriptor, ConfirmProjection,
    ConversationShareCapabilities, ConversationShareConfirmRequest, ConversationShareContinuation,
    ConversationShareContinuationArtifact, ConversationShareContinuationRequest,
    ConversationShareImportProgress, ConversationShareManagedItem, ConversationShareManagedList,
    ConversationSharePreflightInput, ConversationSharePreflightResult, ConversationSharePreview,
    ConversationSharePublishProgress, ConversationShareRecord,
    ConversationShareTurnPreflightResult, DisclosureConfirmation, GetContinuationInput,
    GetImportedConversationInput, ImportConversationShareInput, ImportConversationShareResult,
    ImportedArtifact, ImportedConversationShare, PreparationRequest, PreparationResponse,
    PublishTextConversationInput, RowBudget, ShareAccessMode, ShareSelection,
    CONVERSATION_SHARE_SCHEMA_VERSION, IMPORTED_CONVERSATION_SHARE_FORMAT_VERSION,
};
use crate::util::{encode_uri_component, localize_share_url, sanitize_file_segment, sha256_hex};

use self::proxy::{
    build_http_client, load_proxy_settings_from_env, load_proxy_settings_from_files,
    HttpClientSlot, ProxyConfigError,
};

fn share_proxy_config_error(error: &ProxyConfigError) -> ShareError {
    ShareError::client("proxy_config_error", error.to_string())
}

fn slot_client(slot: &HttpClientSlot) -> ShareResult<&reqwest::Client> {
    slot.client().map_err(share_proxy_config_error)
}

pub type ShareNowFn = Arc<dyn Fn() -> i64 + Send + Sync>;

const DEFAULT_CONFIRM_POLL_INTERVAL_MS: u64 = 5_000;
const DEFAULT_CONFIRM_POLL_TIMEOUT_MS: u64 = 120_000;
const DEFAULT_DOWNLOAD_TIMEOUT_MS: u64 = 120_000;
const DEFAULT_ORIGIN: &str = "https://zcode.z.ai";
const WITCODE_JWT_TOKEN_KEY: &str = "witcodejwt";
const MISSING_ARTIFACT_ERRNOS: [&str; 3] = ["ENOENT", "ENOTDIR", "EISDIR"];

/// Options for [`ConversationShareService`]. Every dependency is injectable.
#[derive(Default)]
pub struct ConversationShareServiceOptions {
    pub paths: Option<WitcodePaths>,
    pub base_url: Option<String>,
    pub origin: Option<String>,
    pub share_web_url: Option<String>,
    pub token: Option<String>,
    pub token_provider: Option<ShareTokenProvider>,
    pub extra_headers: Vec<(String, String)>,
    pub source: Option<Arc<dyn ConversationShareSource>>,
    pub http_client: Option<reqwest::Client>,
    pub now: Option<ShareNowFn>,
    pub confirm_poll_interval_ms: Option<u64>,
    pub confirm_poll_timeout_ms: Option<u64>,
    pub download_timeout_ms: Option<u64>,
    pub request_timeout_ms: Option<u64>,
    pub confirm_timeout_ms: Option<u64>,
    pub conversation_workspace_root: Option<PathBuf>,
}

impl ConversationShareServiceOptions {
    pub fn new(paths: WitcodePaths) -> Self {
        Self {
            paths: Some(paths),
            ..Self::default()
        }
    }

    pub fn with_paths(mut self, paths: WitcodePaths) -> Self {
        self.paths = Some(paths);
        self
    }

    pub fn with_base_url(mut self, base_url: impl Into<String>) -> Self {
        self.base_url = Some(base_url.into());
        self
    }

    pub fn with_origin(mut self, origin: impl Into<String>) -> Self {
        self.origin = Some(origin.into());
        self
    }

    pub fn with_share_web_url(mut self, share_web_url: impl Into<String>) -> Self {
        self.share_web_url = Some(share_web_url.into());
        self
    }

    pub fn with_token(mut self, token: impl Into<String>) -> Self {
        self.token = Some(token.into());
        self
    }

    pub fn with_token_provider(mut self, provider: ShareTokenProvider) -> Self {
        self.token_provider = Some(provider);
        self
    }

    pub fn with_header(mut self, name: impl Into<String>, value: impl Into<String>) -> Self {
        self.extra_headers.push((name.into(), value.into()));
        self
    }

    pub fn with_source(mut self, source: Arc<dyn ConversationShareSource>) -> Self {
        self.source = Some(source);
        self
    }

    pub fn with_http_client(mut self, http_client: reqwest::Client) -> Self {
        self.http_client = Some(http_client);
        self
    }

    pub fn with_now(mut self, now: ShareNowFn) -> Self {
        self.now = Some(now);
        self
    }

    pub fn with_confirm_poll_interval_ms(mut self, interval_ms: u64) -> Self {
        self.confirm_poll_interval_ms = Some(interval_ms);
        self
    }

    pub fn with_confirm_poll_timeout_ms(mut self, timeout_ms: u64) -> Self {
        self.confirm_poll_timeout_ms = Some(timeout_ms);
        self
    }

    pub fn with_download_timeout_ms(mut self, timeout_ms: u64) -> Self {
        self.download_timeout_ms = Some(timeout_ms);
        self
    }

    pub fn with_request_timeout_ms(mut self, timeout_ms: u64) -> Self {
        self.request_timeout_ms = Some(timeout_ms);
        self
    }

    pub fn with_confirm_timeout_ms(mut self, timeout_ms: u64) -> Self {
        self.confirm_timeout_ms = Some(timeout_ms);
        self
    }

    pub fn with_conversation_workspace_root(mut self, root: impl Into<PathBuf>) -> Self {
        self.conversation_workspace_root = Some(root.into());
        self
    }
}

struct ImportState {
    loaded: bool,
    completed: HashMap<String, ImportConversationShareResult>,
    by_workspace: HashMap<String, ImportConversationShareResult>,
}

fn normalize_origin(value: &str) -> Option<String> {
    let trimmed = value.trim();
    if trimmed.is_empty() {
        return None;
    }
    let parsed = url::Url::parse(trimmed).ok()?;
    if !matches!(parsed.scheme(), "http" | "https") {
        return None;
    }
    Some(parsed.origin().ascii_serialization())
}

fn resolve_origin(paths: &WitcodePaths, explicit_origin: Option<&str>) -> String {
    if let Some(origin) = explicit_origin.and_then(normalize_origin) {
        return origin;
    }
    let env = paths.env();
    for key in ["WITCODE_ENDPOINT_ORIGIN", "WITCODE_BASE_URL"] {
        if let Some(value) = env.get_raw_trimmed(key) {
            if let Some(origin) = normalize_origin(&value) {
                return origin;
            }
        }
    }
    let is_production = env
        .get_raw_trimmed("WITCODE_ENV")
        .is_some_and(|value| value.eq_ignore_ascii_case("production"));
    let scoped_key = if is_production {
        "WITCODE_PRODUCTION_BASE_URL"
    } else {
        "WITCODE_TEST_BASE_URL"
    };
    if let Some(value) = env.get_raw_trimmed(scoped_key) {
        if let Some(origin) = normalize_origin(&value) {
            return origin;
        }
    }
    DEFAULT_ORIGIN.to_owned()
}

fn load_default_token(paths: &WitcodePaths) -> Option<String> {
    let file_path = paths.credentials_file().ok()?;
    let env = CredentialEnv::from_witcode_env(paths.env());
    let options = SystemCredentialCipherOptions::new(file_path.clone(), env);
    let cipher: Arc<dyn CredentialCipher> = Arc::new(SystemCredentialCipher::new(options));
    let store = CredentialStore::new(file_path, cipher);
    let token = store.load(WITCODE_JWT_TOKEN_KEY).ok().flatten()?;
    let trimmed = token.trim();
    (!trimmed.is_empty()).then(|| trimmed.to_owned())
}

fn default_token_provider(paths: WitcodePaths) -> ShareTokenProvider {
    Arc::new(move || {
        let paths = paths.clone();
        Box::pin(async move {
            tokio::task::spawn_blocking(move || load_default_token(&paths))
                .await
                .ok()
                .flatten()
        })
    })
}

fn static_token_provider(token: String) -> ShareTokenProvider {
    Arc::new(move || {
        let token = token.clone();
        Box::pin(async move { Some(token) })
    })
}

fn missing_read_error(error: &ShareError) -> bool {
    error.reason_code == "artifact_read_failed"
        && error
            .diagnostics
            .as_ref()
            .and_then(|diagnostics| diagnostics.get("errno"))
            .and_then(Json::as_str)
            .is_some_and(|errno| MISSING_ARTIFACT_ERRNOS.contains(&errno))
}

fn base_attachment_issue(
    code: &str,
    row: &Json,
    attachment: &Json,
    turn_ordinals: &HashMap<String, i64>,
) -> FailureIssue {
    let file_name = attachment
        .get("fileName")
        .and_then(Json::as_str)
        .unwrap_or("");
    let mime = attachment.get("mime").and_then(Json::as_str).unwrap_or("");
    let mut issue = FailureIssue::new(code, "artifact");
    issue.row_id = row_id(row);
    issue.turn_ordinal = row_turn_ordinal(row, turn_ordinals);
    issue.product_turn_id = row_product_turn_id(row).map(ToOwned::to_owned);
    issue.artifact_display_name = Some(attachment_display_name(file_name));
    issue.extension = share_file_extension(file_name);
    issue.mime_type = Some(normalize_share_mime_type(mime));
    issue
}

fn base_preview_issue(
    row: &Json,
    header_row_id: i64,
    turn_ordinal: Option<i64>,
    product_turn_id: &str,
    candidate: &PreviewArtifactCandidate,
    supported: &[crate::issue::ShareAllowedArtifact],
) -> FailureIssue {
    let _ = row;
    let mut issue = FailureIssue::new("", "artifact");
    issue.row_id = Some(header_row_id);
    issue.turn_ordinal = turn_ordinal;
    issue.product_turn_id = Some(product_turn_id.to_owned());
    issue.artifact_display_name = Some(candidate.display_name.clone());
    issue.artifact_type = Some(candidate.artifact_type.clone());
    issue.extension = share_file_extension(&candidate.display_name);
    issue.mime_type = Some(candidate.mime_type.clone());
    issue.allowed_artifacts = Some(supported.to_vec());
    issue
}

fn build_turn_preflight_results(
    product_turn_ids: &[String],
    turn_ordinals: &HashMap<String, i64>,
    blocking: &[FailureIssue],
    warnings: &[FailureIssue],
    deferred: &[FailureIssue],
) -> Vec<ConversationShareTurnPreflightResult> {
    let for_turn = |issues: &[FailureIssue], turn_ordinal: Option<i64>| -> Vec<FailureIssue> {
        issues
            .iter()
            .filter(|issue| {
                issue.turn_ordinal == turn_ordinal
                    || (issue.turn_ordinal.is_none()
                        && issue.row_id.is_none()
                        && issue.artifact_display_name.is_none()
                        && matches!(issue.scope.as_str(), "conversation" | "transport"))
            })
            .cloned()
            .collect()
    };
    product_turn_ids
        .iter()
        .map(|product_turn_id| {
            let turn_ordinal = turn_ordinals.get(product_turn_id).copied();
            ConversationShareTurnPreflightResult {
                row_budget: None,
                artifact_budget: None,
                product_turn_id: product_turn_id.clone(),
                turn_fingerprint: None,
                blocking_issues: for_turn(blocking, turn_ordinal),
                skippable_warnings: for_turn(warnings, turn_ordinal),
                deferred_issues: for_turn(deferred, turn_ordinal),
            }
        })
        .collect()
}

fn add_artifact_budget_item(
    budgets: &mut HashMap<String, Vec<(String, i64)>>,
    product_turn_id: Option<&str>,
    raw_key: &str,
    bytes: i64,
) {
    let Some(product_turn_id) = product_turn_id else {
        return;
    };
    let key = sha256_hex(raw_key.as_bytes())[..24].to_owned();
    let items = budgets.entry(product_turn_id.to_owned()).or_default();
    if let Some(existing) = items
        .iter_mut()
        .find(|(existing_key, _)| *existing_key == key)
    {
        existing.1 = bytes;
    } else {
        items.push((key, bytes));
    }
}

fn source_session_id_of(session_id: &str) -> Option<String> {
    let trimmed = session_id.trim();
    if trimmed.is_empty() || trimmed.len() > 128 {
        None
    } else {
        Some(trimmed.to_owned())
    }
}

fn localize_published_share(
    record: ConversationShareRecord,
    locale: Option<&str>,
) -> ConversationShareRecord {
    let Some(locale) = locale else {
        return record;
    };
    let localized = localize_share_url(&record.share_url, locale);
    if localized == record.share_url {
        record
    } else {
        ConversationShareRecord {
            share_url: localized,
            ..record
        }
    }
}

struct RejectionContext<'a> {
    artifacts: &'a [PublicArtifact],
    rows: &'a [Json],
    local_product_turn_id_by_public_id: HashMap<String, String>,
    turn_ordinals: &'a HashMap<String, i64>,
}

fn issue_code_for_rule(rule: &str) -> Option<&'static str> {
    Some(match rule {
        "base64_key" | "nonshare_artifact_uri" | "nonshare_artifact_reference" => "unsafe_url",
        "node_repl_images_display" => "inline_tool_image",
        "unknown_row_key"
        | "unknown_object_key"
        | "unknown_row_kind"
        | "unknown_marker_type"
        | "unknown_display_kind"
        | "field_type" => "unsupported_content",
        "row_turn_not_selected"
        | "turn_header_count_mismatch"
        | "row_id_not_increasing"
        | "integrity_mismatch"
        | "artifact_row_descriptor_mismatch" => "stale_conversation",
        "field_invalid"
        | "explicit_null"
        | "duplicate"
        | "row_decode_failed"
        | "integrity_compute_failed"
        | "non_visible_row"
        | "invalid_entity_id"
        | "artifact_ref_mismatch" => "invalid_conversation",
        "artifact_type_not_allowed" => "artifact_type_rejected",
        "image_format_mismatch" => "artifact_format_mismatch",
        "image_dimensions_exceeded" => "artifact_dimensions_exceeded",
        "image_corrupted" | "office_structure_invalid" | "pdf_structure_invalid" => {
            "artifact_corrupted"
        }
        "text_encoding_invalid" => "artifact_encoding_invalid",
        "artifact_size_limit" => "artifact_size_limit",
        "artifact_count_limit" => "artifact_count_limit",
        "artifact_total_size_limit" => "artifact_total_size_limit",
        "payload_size_limit" => "payload_size_limit",
        "rows_limit" => "rows_limit",
        "content_blocks_limit" => "content_blocks_limit",
        "artifact_size_mismatch" | "artifact_sha256_mismatch" | "artifact_descriptor_conflict" => {
            "artifact_changed"
        }
        "preparation_state_invalid" => "preparation_stale",
        "artifact_upload_missing" => "artifact_upload_missing",
        "safety_rejected_conversation" => "conversation_safety_rejected",
        "safety_rejected_artifact" => "artifact_safety_rejected",
        _ => return None,
    })
}

fn issue_code_for_code(code: i64) -> Option<&'static str> {
    Some(match code {
        3216 => "conversation_safety_rejected",
        3217 => "safety_check_unavailable",
        3218 => "revoked",
        _ => return None,
    })
}

fn attach_server_rejection_context(
    mut error: ShareError,
    context: &RejectionContext<'_>,
) -> ShareError {
    if error.name != CLIENT_ERROR_NAME {
        return error;
    }
    let Some(code) = error.code else {
        return error;
    };
    let rejection: Option<ShareRejection> = error.rejection.clone();
    let issue_code = rejection
        .as_ref()
        .and_then(|value| issue_code_for_rule(&value.rule))
        .or_else(|| issue_code_for_code(code));
    let Some(issue_code) = issue_code else {
        return error;
    };
    if matches!(
        issue_code,
        "conversation_safety_rejected" | "safety_check_unavailable" | "revoked"
    ) {
        return error;
    }
    let mut issue = FailureIssue::new(issue_code, "turn");
    if let Some(rejection) = &rejection {
        if let Some(artifact_id) = &rejection.artifact_id {
            let Some(artifact) = context
                .artifacts
                .iter()
                .find(|artifact| &artifact.descriptor.artifact_id == artifact_id)
            else {
                return error;
            };
            let descriptor = &artifact.descriptor;
            issue.scope = "artifact".to_owned();
            issue.artifact_display_name = Some(descriptor.display_name.clone());
            issue.artifact_type = Some(descriptor.artifact_type.clone());
            issue.extension = Some(descriptor.extension.clone());
            issue.mime_type = Some(descriptor.mime_type.clone());
            if let Some(local_turn) = context
                .local_product_turn_id_by_public_id
                .get(&descriptor.producer_product_turn_id)
            {
                issue.product_turn_id = Some(local_turn.clone());
                issue.turn_ordinal = context.turn_ordinals.get(local_turn).copied();
            }
        }
        if let Some(row_index) = rejection.row_index {
            if let Some(row) = usize::try_from(row_index)
                .ok()
                .and_then(|index| context.rows.get(index))
            {
                issue.scope = "turn".to_owned();
                issue.row_id = row_id(row);
                if let Some(public_turn) = row_product_turn_id(row) {
                    if let Some(local_turn) =
                        context.local_product_turn_id_by_public_id.get(public_turn)
                    {
                        issue.product_turn_id = Some(local_turn.clone());
                        issue.turn_ordinal = context.turn_ordinals.get(local_turn).copied();
                    }
                }
                if issue.artifact_display_name.is_none() {
                    if let Some(row_kind_value) = &rejection.row_kind {
                        if row_kind(row) != row_kind_value {
                            return error;
                        }
                    }
                }
            }
        }
        if let Some(actual) = rejection.actual {
            issue.actual = Some(actual);
        }
        if let Some(limit) = rejection.limit {
            issue.limit = Some(limit);
        }
    }
    // Keep the original error fields and attach sanitized issues.
    error = error.with_issues(vec![issue]);
    error
}

fn importable_artifact_extension(
    artifact: &ConversationShareContinuationArtifact,
) -> Option<String> {
    let formats: (&[&str], &[&str]) = match artifact.descriptor.artifact_type.as_str() {
        "pdf" => (&["pdf"], &["application/pdf"]),
        "pptx" => (
            &["pptx"],
            &["application/vnd.openxmlformats-officedocument.presentationml.presentation"],
        ),
        "docx" => (
            &["docx"],
            &["application/vnd.openxmlformats-officedocument.wordprocessingml.document"],
        ),
        "xlsx" => (
            &["xlsx"],
            &["application/vnd.openxmlformats-officedocument.spreadsheetml.sheet"],
        ),
        "image" => (
            &["png", "jpg", "jpeg", "webp"],
            &["image/png", "image/jpeg", "image/webp"],
        ),
        "html" => (&["html", "htm"], &["text/html"]),
        "md" => (&["md", "markdown"], &["text/markdown", "text/x-markdown"]),
        "text" => (&["txt"], &["text/plain"]),
        _ => return None,
    };
    let extension = artifact
        .descriptor
        .extension
        .trim()
        .trim_start_matches('.')
        .to_ascii_lowercase();
    let mime_type = artifact
        .descriptor
        .mime_type
        .split(';')
        .next()
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    if formats.0.contains(&extension.as_str()) && formats.1.contains(&mime_type.as_str()) {
        Some(extension)
    } else {
        None
    }
}

fn starts_with_bytes(bytes: &[u8], signature: &[u8]) -> bool {
    bytes.len() >= signature.len() && &bytes[..signature.len()] == signature
}

fn imported_artifact_content_matches(artifact_type: &str, extension: &str, bytes: &[u8]) -> bool {
    match artifact_type {
        "pdf" => starts_with_bytes(bytes, b"%PDF-"),
        "pptx" | "docx" | "xlsx" => starts_with_bytes(bytes, &[0x50, 0x4b, 0x03, 0x04]),
        "image" => match extension {
            "png" => starts_with_bytes(bytes, &[0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a]),
            "jpg" | "jpeg" => starts_with_bytes(bytes, &[0xff, 0xd8, 0xff]),
            _ => starts_with_bytes(bytes, b"RIFF") && bytes.len() >= 12 && &bytes[8..12] == b"WEBP",
        },
        "html" | "md" | "text" => std::str::from_utf8(bytes).is_ok(),
        _ => false,
    }
}

fn imported_artifact_file_name(sanitized_stem: &str, extension: &str) -> String {
    let suffix = format!(".{extension}");
    let stem = if sanitized_stem.to_ascii_lowercase().ends_with(&suffix) {
        sanitized_stem[..sanitized_stem.len() - suffix.len()].trim_end_matches(['.', ' '])
    } else {
        sanitized_stem
    };
    if stem.is_empty() {
        format!("artifact{suffix}")
    } else {
        format!("{stem}{suffix}")
    }
}

fn unique_imported_file_name(
    display_name: &str,
    extension: &str,
    artifact_id: &str,
    used_names: &mut HashSet<String>,
) -> String {
    let normalized = display_name.replace('\\', "/");
    let base_name = normalized.rsplit('/').next().unwrap_or(&normalized);
    let stem: String = sanitize_file_segment(base_name)
        .trim_matches(['.', ' '])
        .chars()
        .take(180)
        .collect();
    let base = imported_artifact_file_name(&stem, extension);
    let mut candidate = base.clone();
    if used_names.contains(&candidate.to_ascii_lowercase()) {
        let dot = base.rfind('.').unwrap_or(base.len());
        let cleaned: String = artifact_id
            .chars()
            .filter(|character| character.is_ascii_alphanumeric())
            .collect();
        let suffix: String = if cleaned.len() > 8 {
            cleaned[cleaned.len() - 8..].to_owned()
        } else if cleaned.is_empty() {
            "artifact".to_owned()
        } else {
            cleaned
        };
        candidate = format!("{}-{}{}", &base[..dot], suffix, &base[dot..]);
    }
    used_names.insert(candidate.to_ascii_lowercase());
    candidate
}

fn artifact_issue(
    code: &str,
    artifact: &ConversationShareContinuationArtifact,
    actual: Option<i64>,
    limit: Option<i64>,
) -> FailureIssue {
    let mut issue = FailureIssue::new(code, "artifact");
    issue.artifact_display_name = Some(artifact.descriptor.display_name.clone());
    issue.artifact_type = Some(artifact.descriptor.artifact_type.clone());
    issue.extension = Some(artifact.descriptor.extension.clone());
    issue.mime_type = Some(artifact.descriptor.mime_type.clone());
    issue.phase = Some("downloading".to_owned());
    issue.actual = actual;
    issue.limit = limit;
    issue
}

async fn download_artifact_bytes(
    client: &reqwest::Client,
    artifact: &ConversationShareContinuationArtifact,
    timeout_ms: u64,
) -> ShareResult<(Vec<u8>, Option<String>)> {
    let response = client
        .get(&artifact.download_url)
        .timeout(Duration::from_millis(timeout_ms))
        .send()
        .await
        .map_err(|error| {
            let message = if error.is_timeout() {
                "Conversation artifact download timed out"
            } else {
                "Conversation artifact download failed"
            };
            ShareError::new("network", message)
                .with_issues(vec![artifact_issue("unknown", artifact, None, None)])
        })?;
    if !response.status().is_success() {
        return Err(
            ShareError::new("network", "Conversation artifact download failed")
                .with_issues(vec![artifact_issue("unknown", artifact, None, None)]),
        );
    }
    let content_length = response
        .headers()
        .get(reqwest::header::CONTENT_LENGTH)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.trim().parse::<i64>().ok());
    if let Some(declared) = content_length {
        if declared > artifact.descriptor.size_bytes {
            return Err(ShareError::new(
                "invalid_contract",
                "Conversation artifact integrity check failed",
            )
            .with_issues(vec![artifact_issue(
                "artifact_changed",
                artifact,
                Some(declared),
                Some(artifact.descriptor.size_bytes),
            )]));
        }
    }
    let response_mime_type = response
        .headers()
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.split(';').next())
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty());
    let bytes = response
        .bytes()
        .await
        .map_err(|error| {
            let message = if error.is_timeout() {
                "Conversation artifact download timed out"
            } else {
                "Conversation artifact download failed"
            };
            ShareError::new("network", message)
                .with_issues(vec![artifact_issue("unknown", artifact, None, None)])
        })?
        .to_vec();
    Ok((bytes, response_mime_type))
}

pub struct ConversationShareService {
    http: ConversationShareHttpClient,
    download_client: HttpClientSlot,
    source: Arc<dyn ConversationShareSource>,
    now: ShareNowFn,
    confirm_poll_interval_ms: u64,
    confirm_poll_timeout_ms: u64,
    download_timeout_ms: u64,
    conversation_workspace_root: PathBuf,
    share_web_url: String,
    import_index_path: PathBuf,
    hub: ProgressHub,
    import_state: Mutex<ImportState>,
    import_guard: tokio::sync::Mutex<()>,
}

impl ConversationShareService {
    pub fn new(paths: WitcodePaths) -> Self {
        Self::with_options(ConversationShareServiceOptions::new(paths))
    }

    pub fn with_options(options: ConversationShareServiceOptions) -> Self {
        let proxy_settings = match options.paths.as_ref() {
            Some(paths) => load_proxy_settings_from_files(
                &paths.setting_file(),
                &paths.bootstrap_setting_file(),
            ),
            None => load_proxy_settings_from_env(),
        };
        let default_client = HttpClientSlot::from_result(
            proxy_settings
                .and_then(|settings| build_http_client(&settings, false, |builder| builder)),
        );
        let paths = options
            .paths
            .unwrap_or_else(|| WitcodePaths::with_base_dir(std::env::temp_dir()));
        let origin = resolve_origin(&paths, options.origin.as_deref());
        let base_url = options
            .base_url
            .map(|value| value.trim().trim_end_matches('/').to_owned())
            .filter(|value| !value.is_empty())
            .unwrap_or_else(|| format!("{origin}/api/v1"));
        let share_web_url = options
            .share_web_url
            .or_else(|| {
                paths
                    .env()
                    .get_raw_trimmed("WITCODE_CONVERSATION_SHARE_WEB_URL")
            })
            .unwrap_or_else(|| format!("{origin}/cn/share"));
        let share_web_url = share_web_url.trim().trim_end_matches('/').to_owned();
        let conversation_workspace_root = options
            .conversation_workspace_root
            .unwrap_or_else(|| paths.conversation_workspace_dir());
        let now: ShareNowFn = options.now.unwrap_or_else(|| Arc::new(crate::util::now_ms));
        let token_provider = if let Some(token) = options.token {
            static_token_provider(token)
        } else if let Some(provider) = options.token_provider {
            provider
        } else {
            default_token_provider(paths.clone())
        };
        let client_slot = options
            .http_client
            .clone()
            .map(HttpClientSlot::explicit)
            .unwrap_or(default_client);
        let download_client = client_slot.clone();
        let http = ConversationShareHttpClient::new_with_slot(
            client_slot,
            base_url,
            token_provider,
            options.extra_headers,
            options.request_timeout_ms,
            options.confirm_timeout_ms,
            Arc::clone(&now),
        );
        let source = options
            .source
            .unwrap_or_else(|| Arc::new(LocalConversationShareSource::new(paths)));
        let import_index_path = conversation_workspace_root.join(".witcode-share-imports.json");
        Self {
            http,
            download_client,
            source,
            now,
            confirm_poll_interval_ms: options
                .confirm_poll_interval_ms
                .unwrap_or(DEFAULT_CONFIRM_POLL_INTERVAL_MS),
            confirm_poll_timeout_ms: options
                .confirm_poll_timeout_ms
                .unwrap_or(DEFAULT_CONFIRM_POLL_TIMEOUT_MS),
            download_timeout_ms: options
                .download_timeout_ms
                .unwrap_or(DEFAULT_DOWNLOAD_TIMEOUT_MS),
            conversation_workspace_root,
            share_web_url,
            import_index_path,
            hub: ProgressHub::new(),
            import_state: Mutex::new(ImportState {
                loaded: false,
                completed: HashMap::new(),
                by_workspace: HashMap::new(),
            }),
            import_guard: tokio::sync::Mutex::new(()),
        }
    }

    pub fn http_base_url(&self) -> String {
        self.http.base_url().to_owned()
    }

    pub fn source(&self) -> &Arc<dyn ConversationShareSource> {
        &self.source
    }

    pub fn subscribe_publish_progress(
        &self,
        operation_id: &str,
        listener: EventListener,
    ) -> Subscription {
        self.hub.subscribe_publish(operation_id, listener)
    }

    pub fn subscribe_import_progress(
        &self,
        operation_id: &str,
        listener: EventListener,
    ) -> Subscription {
        self.hub.subscribe_import(operation_id, listener)
    }

    pub async fn get_capabilities(&self) -> ShareResult<ConversationShareCapabilities> {
        self.http.get_capabilities().await
    }

    pub async fn get_preview(&self, share_code: &str) -> ShareResult<ConversationSharePreview> {
        self.http.get_preview(share_code).await
    }

    pub async fn get_continuation(
        &self,
        input: GetContinuationInput,
    ) -> ShareResult<ConversationShareContinuation> {
        self.http
            .get_continuation(
                &input.share_code,
                &ConversationShareContinuationRequest {
                    schema_version: CONVERSATION_SHARE_SCHEMA_VERSION,
                    client_request_id: input.client_request_id.trim().to_owned(),
                },
            )
            .await
    }

    pub async fn list_managed_shares(
        &self,
        cursor: Option<&str>,
    ) -> ShareResult<ConversationShareManagedList> {
        self.http.list_managed_shares(cursor).await
    }

    pub async fn revoke_managed_share(
        &self,
        share_id: &str,
    ) -> ShareResult<ConversationShareManagedItem> {
        self.http.revoke_managed_share(share_id).await
    }

    pub async fn restore_managed_share(
        &self,
        share_id: &str,
    ) -> ShareResult<ConversationShareManagedItem> {
        self.http.restore_managed_share(share_id).await
    }

    pub async fn delete_managed_share(&self, share_id: &str) -> ShareResult<()> {
        self.http.delete_managed_share(share_id).await
    }

    pub async fn preflight(
        &self,
        input: ConversationSharePreflightInput,
    ) -> ShareResult<ConversationSharePreflightResult> {
        let capabilities = self.http.get_capabilities().await?;
        let supported_artifact_types = capabilities.allowed_artifact_summaries();
        let ttl_options = resolve_ttl_options(&capabilities);
        let raw = self
            .source
            .load_rows(&input.workspace_path, &input.session_id)
            .await?;
        let conversation = validate_loaded_rows(raw.rows, raw.revision, raw.log_epoch)?;
        let rows = conversation.rows;
        let mut blocking_issues: Vec<FailureIssue> = Vec::new();
        let mut skippable_warnings: Vec<FailureIssue> = Vec::new();
        let mut deferred_issues: Vec<FailureIssue> = Vec::new();
        let capabilities_fingerprint = crate::types::sha256_capabilities_fingerprint(&capabilities);
        let selected = match select_rows(&rows, &input.selection) {
            Ok(selected) => selected,
            Err(error) if error.kind == "invalid_selection" => {
                blocking_issues.push(FailureIssue::new("invalid_selection", "conversation"));
                return Ok(ConversationSharePreflightResult {
                    revision: conversation.revision,
                    log_epoch: conversation.log_epoch,
                    capabilities_fingerprint,
                    blocking_issues,
                    skippable_warnings,
                    deferred_issues,
                    supported_artifact_types,
                    ttl_options,
                    turn_results: Vec::new(),
                });
            }
            Err(error) => return Err(error),
        };
        let turn_ordinals = turn_ordinal_by_product_turn(&rows);
        let cleaned = remove_independent_artifact_rows(&sanitize_unsupported_share_structures(
            &selected.rows,
        ));
        let inline =
            materialize_conversation_share_inline_images(&cleaned, &capabilities, &turn_ordinals);
        let (selected_rows, artifact_warnings) =
            sanitize_unsupported_share_artifacts(&inline.rows, &capabilities, &rows);
        if !capabilities.supports_content("tool-presentation", 1) {
            skippable_warnings.extend(collect_legacy_tool_presentation_warnings(
                &selected.rows,
                &turn_ordinals,
            ));
        }
        skippable_warnings.extend(inline.warnings);
        skippable_warnings.extend(artifact_warnings);
        blocking_issues.extend(collect_share_structure_issues(&selected_rows, &rows));
        let mut has_shareable_content = selected_rows.iter().any(row_has_shareable_content);

        let mut artifact_budget_by_turn: HashMap<String, Vec<(String, i64)>> = HashMap::new();

        struct AttachmentCheck {
            row: Json,
            attachment: Json,
            attachment_index: usize,
            allowed: Option<crate::artifacts::MatchedArtifact>,
            base: FailureIssue,
        }
        let mut attachment_checks: Vec<AttachmentCheck> = Vec::new();
        for row in &selected_rows {
            if row_kind(row) != "userInput" {
                continue;
            }
            let Some(attachments) = row.get("attachments").and_then(Json::as_array) else {
                continue;
            };
            for (attachment_index, attachment) in attachments.iter().enumerate() {
                let file_name = attachment
                    .get("fileName")
                    .and_then(Json::as_str)
                    .unwrap_or("");
                let mime = attachment.get("mime").and_then(Json::as_str).unwrap_or("");
                let extension = share_file_extension(file_name);
                let mime_type = normalize_share_mime_type(mime);
                let allowed = match_share_file_artifact(&capabilities, file_name, mime);
                let mut base = base_attachment_issue("", row, attachment, &turn_ordinals);
                base.artifact_type = Some(match &allowed {
                    Some(matched) => matched.artifact_type.clone(),
                    None => extension.clone().unwrap_or_else(|| "unknown".to_owned()),
                });
                base.mime_type = Some(mime_type);
                base.extension = extension;
                base.allowed_artifacts = Some(supported_artifact_types.clone());
                if row_entity_id(row).is_none() {
                    let mut issue = FailureIssue::new("input_attachment", "artifact");
                    issue.row_id = row_id(row);
                    issue.turn_ordinal = row_turn_ordinal(row, &turn_ordinals);
                    issue.product_turn_id = row_product_turn_id(row).map(ToOwned::to_owned);
                    issue.artifact_display_name = Some(attachment_display_name(file_name));
                    blocking_issues.push(issue);
                    continue;
                }
                attachment_checks.push(AttachmentCheck {
                    row: row.clone(),
                    attachment: attachment.clone(),
                    attachment_index,
                    allowed,
                    base,
                });
            }
        }
        for check in &attachment_checks {
            let row = &check.row;
            let row_id_value = row_id(row).unwrap_or(0);
            let entity_id = row_entity_id(row).unwrap_or("");
            let reference = check
                .attachment
                .get("ref")
                .and_then(Json::as_str)
                .unwrap_or("");
            let stat = self
                .source
                .stat_attachment(AttachmentTarget {
                    workspace_path: &input.workspace_path,
                    session_id: &input.session_id,
                    row_id: row_id_value,
                    entity_id,
                    attachment_index: check.attachment_index,
                    reference,
                })
                .await;
            match stat {
                Ok(total_bytes) => {
                    if check.allowed.is_none() {
                        let mut issue = check.base.clone();
                        issue.code = "artifact_type_not_allowed".to_owned();
                        skippable_warnings.push(issue);
                        continue;
                    }
                    if total_bytes > capabilities.max_artifact_bytes {
                        let mut issue = check.base.clone();
                        issue.code = "artifact_size_limit".to_owned();
                        issue.actual = Some(total_bytes);
                        issue.limit = Some(capabilities.max_artifact_bytes);
                        blocking_issues.push(issue);
                        continue;
                    }
                    let declared_bytes = check
                        .attachment
                        .get("bytes")
                        .and_then(Json::as_i64)
                        .unwrap_or(0);
                    if declared_bytes > 0 && total_bytes != declared_bytes {
                        let mut issue = check.base.clone();
                        issue.code = "artifact_changed".to_owned();
                        issue.availability = Some("changed".to_owned());
                        skippable_warnings.push(issue);
                        continue;
                    }
                    has_shareable_content = true;
                    add_artifact_budget_item(
                        &mut artifact_budget_by_turn,
                        row_product_turn_id(row),
                        &format!("input:{row_id_value}:{}", check.attachment_index),
                        total_bytes,
                    );
                }
                Err(error) => {
                    if error.kind == "artifact_protocol_not_ready"
                        || error.reason_code == "artifact_protocol_not_ready"
                    {
                        let mut issue =
                            FailureIssue::new("artifact_protocol_not_ready", "artifact");
                        issue.row_id = Some(row_id_value);
                        issue.turn_ordinal = check.base.turn_ordinal;
                        issue.product_turn_id = check.base.product_turn_id.clone();
                        issue.artifact_display_name = check.base.artifact_display_name.clone();
                        blocking_issues.push(issue);
                    } else if error.reason_code == "artifact_size_limit"
                        || error.kind == "limit_exceeded"
                    {
                        let mut issue = check.base.clone();
                        issue.code = "artifact_size_limit".to_owned();
                        issue.limit = Some(capabilities.max_artifact_bytes);
                        blocking_issues.push(issue);
                    } else if missing_read_error(&error) {
                        let mut issue = check.base.clone();
                        issue.code = "input_attachment_unavailable".to_owned();
                        issue.availability = Some("not_found".to_owned());
                        skippable_warnings.push(issue);
                    } else {
                        has_shareable_content = true;
                        let mut issue = check.base.clone();
                        issue.code = "artifact_read_failed".to_owned();
                        issue.availability = Some("unknown".to_owned());
                        deferred_issues.push(issue);
                    }
                }
            }
        }

        if !has_shareable_content {
            blocking_issues.push(FailureIssue::new("no_shareable_content", "conversation"));
        }

        if !blocking_issues.is_empty() {
            let sanitized_blocking = sanitize_conversation_share_issues(&blocking_issues);
            let sanitized_warnings = sanitize_conversation_share_issues(&skippable_warnings);
            let sanitized_deferred = sanitize_conversation_share_issues(&deferred_issues);
            return Ok(ConversationSharePreflightResult {
                revision: conversation.revision,
                log_epoch: conversation.log_epoch,
                capabilities_fingerprint,
                blocking_issues: sanitized_blocking.issues.clone(),
                skippable_warnings: sanitized_warnings.issues.clone(),
                deferred_issues: sanitized_deferred.issues.clone(),
                supported_artifact_types,
                ttl_options,
                turn_results: build_turn_preflight_results(
                    &selected.product_turn_ids,
                    &turn_ordinals,
                    &sanitized_blocking.issues,
                    &sanitized_warnings.issues,
                    &sanitized_deferred.issues,
                ),
            });
        }

        let registered_projection = build_conversation_share_public_projection(
            &selected_rows,
            &selected.product_turn_ids,
            &[],
        )?;
        if registered_projection.rows.len() as i64 > capabilities.max_rows {
            let mut issue = FailureIssue::new("rows_limit", "conversation");
            issue.actual = Some(registered_projection.rows.len() as i64);
            issue.limit = Some(capabilities.max_rows);
            blocking_issues.push(issue);
        }
        let manifest_issues =
            collect_artifact_manifest_issues(&capabilities, &registered_projection.artifacts)
                .into_iter()
                .map(|mut issue| {
                    if let Some(display_name) = issue.artifact_display_name.clone() {
                        if let Some(row) = selected_rows.iter().find(|row| {
                            row_kind(row) == "artifact"
                                && row
                                    .get("displayName")
                                    .and_then(Json::as_str)
                                    .is_some_and(|value| value == display_name)
                        }) {
                            issue.row_id = row_id(row);
                            issue.product_turn_id = row_product_turn_id(row).map(ToOwned::to_owned);
                            issue.turn_ordinal = row_turn_ordinal(row, &turn_ordinals);
                        }
                    }
                    issue
                })
                .collect::<Vec<_>>();
        blocking_issues.extend(
            manifest_issues
                .iter()
                .filter(|issue| {
                    !matches!(
                        issue.code.as_str(),
                        "artifact_type_not_allowed"
                            | "artifact_count_limit"
                            | "artifact_total_size_limit"
                    )
                })
                .cloned(),
        );
        let local_product_turn_by_public_id: HashMap<String, String> = registered_projection
            .selected_product_turn_ids
            .iter()
            .enumerate()
            .filter_map(|(index, public_id)| {
                selected
                    .product_turn_ids
                    .get(index)
                    .map(|local| (public_id.clone(), local.clone()))
            })
            .collect();
        for artifact in &registered_projection.artifacts {
            let local_turn = local_product_turn_by_public_id
                .get(&artifact.descriptor.producer_product_turn_id)
                .map(String::as_str);
            add_artifact_budget_item(
                &mut artifact_budget_by_turn,
                local_turn,
                &format!("registered:{}", artifact.source_ref),
                artifact.descriptor.size_bytes,
            );
        }
        skippable_warnings.extend(
            manifest_issues
                .into_iter()
                .filter(|issue| issue.code == "artifact_type_not_allowed"),
        );

        // Preview candidate checks (budget + existence + size).
        let mut headers: HashMap<String, &Json> = HashMap::new();
        let mut assistant_texts: Vec<(String, Vec<String>)> = Vec::new();
        for row in &selected_rows {
            if row_kind(row) == "turnHeader" {
                if let Some(product_turn_id) = row_product_turn_id(row) {
                    headers.insert(product_turn_id.to_owned(), row);
                }
            }
            if row_kind(row) == "assistantText"
                && row_product_turn_id(row).is_some()
                && !crate::rows::is_workflow_share_fallback_row(row)
            {
                let product_turn_id = row_product_turn_id(row).unwrap_or("").to_owned();
                let text = row
                    .get("text")
                    .and_then(Json::as_str)
                    .unwrap_or("")
                    .to_owned();
                if let Some((_, parts)) = assistant_texts
                    .iter_mut()
                    .find(|(id, _)| *id == product_turn_id)
                {
                    parts.push(text);
                } else {
                    assistant_texts.push((product_turn_id, vec![text]));
                }
            }
        }
        for (product_turn_id, text_parts) in &assistant_texts {
            let Some(header) = headers.get(product_turn_id).copied() else {
                continue;
            };
            let header_row_id = row_id(header).unwrap_or(0);
            let turn_ordinal = row_turn_ordinal(header, &turn_ordinals);
            let assistant_text = text_parts.join("\n\n");
            let references = extract_conversation_preview_file_references(
                &assistant_text,
                &input.workspace_path,
            );
            let needs_file_changes = references
                .iter()
                .any(|reference| reference.kind == "markdown" || reference.kind == "html");
            let mut file_changes: Option<Vec<PreviewFileChange>> = None;
            let header_reverted = header
                .get("fileChanges")
                .and_then(|changes| changes.get("state"))
                .and_then(Json::as_str)
                == Some("reverted");
            if needs_file_changes && !header_reverted {
                let Some(entity_id) = row_entity_id(header) else {
                    let mut issue = FailureIssue::new("artifact_read_failed", "artifact");
                    issue.row_id = Some(header_row_id);
                    issue.turn_ordinal = turn_ordinal;
                    issue.product_turn_id = Some(product_turn_id.clone());
                    issue.availability = Some("unknown".to_owned());
                    deferred_issues.push(issue);
                    continue;
                };
                let changes = self
                    .source
                    .file_changes(
                        &input.workspace_path,
                        &input.session_id,
                        header_row_id,
                        entity_id,
                    )
                    .await?;
                file_changes = Some(changes);
            }
            let candidates = build_conversation_preview_artifact_candidates(
                &assistant_text,
                product_turn_id,
                &input.workspace_path,
                file_changes.as_deref(),
            );
            let mut visible: Vec<(PreviewArtifactCandidate, ArtifactStat)> = Vec::new();
            let mut preview_canonical_paths: HashSet<String> = HashSet::new();
            for candidate in candidates {
                let mut issue = base_preview_issue(
                    header,
                    header_row_id,
                    turn_ordinal,
                    product_turn_id,
                    &candidate,
                    &supported_artifact_types,
                );
                match self
                    .source
                    .stat_artifact(&input.workspace_path, &candidate.source_ref)
                    .await
                {
                    Ok(stat) => {
                        if preview_canonical_paths.contains(&stat.canonical_path) {
                            continue;
                        }
                        preview_canonical_paths.insert(stat.canonical_path.clone());
                        if visible.len() < PREVIEW_CARD_VISIBLE_LIMIT {
                            visible.push((candidate, stat));
                        }
                    }
                    Err(error) => {
                        if missing_read_error(&error) {
                            continue;
                        }
                        issue.code = "artifact_read_failed".to_owned();
                        issue.availability = Some("unknown".to_owned());
                        deferred_issues.push(issue);
                    }
                }
            }
            for (candidate, stat) in visible {
                let mut issue = base_preview_issue(
                    header,
                    header_row_id,
                    turn_ordinal,
                    product_turn_id,
                    &candidate,
                    &supported_artifact_types,
                );
                if match_allowed_artifact(&capabilities, &candidate).is_none() {
                    issue.code = "artifact_type_not_allowed".to_owned();
                    skippable_warnings.push(issue);
                    continue;
                }
                if stat.size > capabilities.max_artifact_bytes {
                    issue.code = "artifact_size_limit".to_owned();
                    issue.actual = Some(stat.size);
                    issue.limit = Some(capabilities.max_artifact_bytes);
                    blocking_issues.push(issue);
                    continue;
                }
                add_artifact_budget_item(
                    &mut artifact_budget_by_turn,
                    Some(product_turn_id),
                    &format!("preview:{}", stat.canonical_path),
                    stat.size,
                );
            }
        }

        // Batch-level artifact totals.
        let mut batch_items: Vec<(String, i64)> = Vec::new();
        for items in artifact_budget_by_turn.values() {
            for (key, bytes) in items {
                if let Some(existing) = batch_items
                    .iter_mut()
                    .find(|(existing_key, _)| existing_key == key)
                {
                    existing.1 = *bytes;
                } else {
                    batch_items.push((key.clone(), *bytes));
                }
            }
        }
        let batch_bytes: i64 = batch_items.iter().map(|(_, bytes)| *bytes).sum();
        if batch_items.len() as i64 > capabilities.max_artifact_count {
            let mut issue = FailureIssue::new("artifact_count_limit", "conversation");
            issue.actual = Some(batch_items.len() as i64);
            issue.limit = Some(capabilities.max_artifact_count);
            blocking_issues.push(issue);
        }
        if batch_bytes > capabilities.max_total_artifact_bytes {
            let mut issue = FailureIssue::new("artifact_total_size_limit", "conversation");
            issue.actual = Some(batch_bytes);
            issue.limit = Some(capabilities.max_total_artifact_bytes);
            blocking_issues.push(issue);
        }

        let sanitized_blocking = sanitize_conversation_share_issues(&blocking_issues);
        let sanitized_warnings = sanitize_conversation_share_issues(&skippable_warnings);
        let sanitized_deferred = sanitize_conversation_share_issues(&deferred_issues);
        let turn_results = build_turn_preflight_results(
            &selected.product_turn_ids,
            &turn_ordinals,
            &sanitized_blocking
                .issues
                .iter()
                .filter(|issue| {
                    !matches!(
                        issue.code.as_str(),
                        "artifact_count_limit" | "artifact_total_size_limit"
                    )
                })
                .cloned()
                .collect::<Vec<_>>(),
            &sanitized_warnings.issues,
            &sanitized_deferred.issues,
        )
        .into_iter()
        .map(|mut result| {
            let local_turn = result.product_turn_id.clone();
            let public_turn_id = selected
                .product_turn_ids
                .iter()
                .position(|id| id == &local_turn)
                .and_then(|index| registered_projection.selected_product_turn_ids.get(index));
            let row_count = public_turn_id
                .map(|public_id| {
                    registered_projection
                        .rows
                        .iter()
                        .filter(|row| row_product_turn_id(row) == Some(public_id.as_str()))
                        .count() as i64
                })
                .unwrap_or(0);
            result.row_budget = Some(RowBudget {
                count: row_count,
                limit: capabilities.max_rows,
            });
            result.artifact_budget = Some(ArtifactBudget {
                items: artifact_budget_by_turn
                    .get(&local_turn)
                    .map(|items| {
                        items
                            .iter()
                            .map(|(key, bytes)| ArtifactBudgetItem {
                                key: key.clone(),
                                bytes: *bytes,
                            })
                            .collect()
                    })
                    .unwrap_or_default(),
                count_limit: capabilities.max_artifact_count,
                bytes_limit: capabilities.max_total_artifact_bytes,
            });
            result
        })
        .collect();
        Ok(ConversationSharePreflightResult {
            revision: conversation.revision,
            log_epoch: conversation.log_epoch,
            capabilities_fingerprint,
            blocking_issues: sanitized_blocking.issues,
            skippable_warnings: sanitized_warnings.issues,
            deferred_issues: sanitized_deferred.issues,
            supported_artifact_types,
            ttl_options,
            turn_results,
        })
    }

    fn report_publish(
        &self,
        operation_id: &str,
        phase: &str,
        completed_artifacts: i64,
        total_artifacts: i64,
        warnings: Option<&SanitizedIssues>,
    ) {
        if operation_id.is_empty() {
            return;
        }
        let payload = ConversationSharePublishProgress {
            operation_id: operation_id.to_owned(),
            phase: phase.to_owned(),
            completed_artifacts,
            total_artifacts,
            warnings: warnings.map(|sanitized| sanitized.issues.clone()),
            omitted_warning_count: warnings.map(|sanitized| sanitized.omitted_issue_count),
        };
        self.hub.fire_publish(operation_id, &payload);
    }

    fn report_import_progress(
        &self,
        operation_id: &str,
        phase: &str,
        completed_artifacts: i64,
        total_artifacts: i64,
    ) {
        let payload = ConversationShareImportProgress {
            operation_id: operation_id.to_owned(),
            phase: phase.to_owned(),
            completed_artifacts,
            total_artifacts,
        };
        self.hub.fire_import(operation_id, &payload);
    }

    pub async fn publish(
        &self,
        input: PublishTextConversationInput,
        operation_id: &str,
    ) -> ShareResult<ConversationShareRecord> {
        self.report_publish(operation_id, "collecting", 0, 0, None);
        if input.title.trim().is_empty() || input.client_request_id.trim().is_empty() {
            return Err(ShareError::new(
                "invalid_contract",
                "Share title and request identity are required",
            ));
        }
        if input.disclosure_accepted_at <= 0 {
            return Err(ShareError::new(
                "disclosure_required",
                "Explicit disclosure confirmation is required",
            ));
        }
        if matches!(&input.selection, ShareSelection::RowAnchors { row_ids } if row_ids.is_empty())
        {
            return Err(ShareError::new(
                "invalid_selection",
                "At least one conversation row must be selected",
            ));
        }
        let capabilities = self.http.get_capabilities().await?;
        let access_mode = ShareAccessMode::parse(&input.access_mode)
            .filter(|mode| capabilities.supports_access_mode(*mode));
        let Some(access_mode) = access_mode else {
            return Err(ShareError::new(
                "feature_disabled",
                "Requested share access mode is unavailable",
            ));
        };
        let ttl_options = resolve_ttl_options(&capabilities);
        if let Some(ttl_ms) = input.ttl_ms {
            let invalid = match &ttl_options {
                None => true,
                Some(options) => ttl_ms < options.min_ms || ttl_ms > options.max_ms,
            };
            if invalid {
                return Err(ShareError::new(
                    "feature_disabled",
                    "Requested share expiry is unavailable",
                ));
            }
        }
        let raw = self
            .source
            .load_rows(&input.workspace_path, &input.session_id)
            .await?;
        let conversation = validate_loaded_rows(raw.rows, raw.revision, raw.log_epoch)?;
        let rows = conversation.rows;
        let selected = select_rows(&rows, &input.selection)?;
        let turn_ordinals = turn_ordinal_by_product_turn(&rows);
        let cleaned = remove_independent_artifact_rows(&sanitize_unsupported_share_structures(
            &selected.rows,
        ));
        let inline =
            materialize_conversation_share_inline_images(&cleaned, &capabilities, &turn_ordinals);
        let (selected_rows, artifact_warnings) =
            sanitize_unsupported_share_artifacts(&inline.rows, &capabilities, &rows);
        let mut publish_warnings: Vec<FailureIssue> = Vec::new();
        publish_warnings.extend(inline.warnings.clone());
        publish_warnings.extend(artifact_warnings);
        if !capabilities.supports_content("tool-presentation", 1) {
            publish_warnings.extend(collect_legacy_tool_presentation_warnings(
                &selected.rows,
                &turn_ordinals,
            ));
        }
        let structure_issues = collect_share_structure_issues(&selected_rows, &rows);
        if !structure_issues.is_empty() {
            let structure_kind = if structure_issues
                .iter()
                .any(|issue| issue.code == "artifact_protocol_not_ready")
            {
                "artifact_protocol_not_ready"
            } else {
                "invalid_conversation"
            };
            return Err(ShareError::new(
                structure_kind,
                "Selected conversation contains unsupported structure",
            )
            .with_issues(structure_issues));
        }
        let registered_projection = build_conversation_share_public_projection(
            &selected_rows,
            &selected.product_turn_ids,
            &[],
        )?;
        validate_artifact_manifest(&capabilities, &registered_projection.artifacts)?;
        let artifact_snapshot = build_conversation_share_artifact_snapshot(ArtifactSnapshotInput {
            workspace_path: &input.workspace_path,
            workspace_identity: input.workspace_identity.as_deref(),
            remote_session_id: input.remote_session_id.as_deref(),
            session_id: &input.session_id,
            selected_rows: &selected_rows,
            registered_artifacts: &registered_projection.artifacts,
            inline_bytes: &inline.bytes_by_source_ref,
            capabilities: &capabilities,
            turn_ordinals: &turn_ordinals,
            source: self.source.as_ref(),
        })
        .await?;
        if !artifact_snapshot.issues.is_empty() {
            return Err(ShareError::new(
                "artifact_not_allowed",
                "Conversation result artifacts are not allowed by server capabilities",
            )
            .with_issues(artifact_snapshot.issues));
        }
        if !artifact_snapshot.warnings.is_empty() {
            publish_warnings.extend(artifact_snapshot.warnings);
        }
        let public_projection = build_conversation_share_public_projection(
            &artifact_snapshot.rows,
            &selected.product_turn_ids,
            &artifact_snapshot.additional_artifacts,
        )?;
        if !publish_warnings.is_empty() {
            let sanitized = sanitize_conversation_share_issues(&publish_warnings);
            self.report_publish(operation_id, "collecting", 0, 0, Some(&sanitized));
        }
        validate_artifact_manifest(&capabilities, &public_projection.artifacts)?;
        if public_projection.rows.len() as i64 > capabilities.max_rows {
            let mut issue = FailureIssue::new("rows_limit", "conversation");
            issue.actual = Some(public_projection.rows.len() as i64);
            issue.limit = Some(capabilities.max_rows);
            return Err(ShareError::new(
                "limit_exceeded",
                "Conversation contains too many rows to share",
            )
            .with_issues(vec![issue]));
        }
        let descriptors: Vec<ArtifactDescriptor> = public_projection
            .artifacts
            .iter()
            .map(|artifact| artifact.descriptor.clone())
            .collect();
        let confirm_request = build_conversation_share_confirm_request(
            public_projection.selected_product_turn_ids.clone(),
            ConfirmProjection {
                rows: public_projection.rows.clone(),
                content_blocks: None,
            },
            &descriptors,
            DisclosureConfirmation {
                version: 1,
                accepted_at: input.disclosure_accepted_at,
                acknowledged_no_secret_detection: true,
            },
        )?;
        let payload_bytes = serde_json::to_vec(&confirm_request).map_err(|error| {
            ShareError::new(
                "invalid_contract",
                format!("Conversation share confirm request cannot be serialized: {error}"),
            )
        })?;
        if payload_bytes.len() as i64 > capabilities.max_payload_bytes {
            let mut issue = FailureIssue::new("payload_size_limit", "conversation");
            issue.actual = Some(payload_bytes.len() as i64);
            issue.limit = Some(capabilities.max_payload_bytes);
            return Err(ShareError::new(
                "limit_exceeded",
                "Conversation share payload is too large",
            )
            .with_issues(vec![issue]));
        }
        let payload_sha256 = confirm_payload_sha256(&confirm_request)?;
        let total_artifacts = public_projection.artifacts.len() as i64;
        let preparation = self
            .http
            .create_preparation(&PreparationRequest {
                client_request_id: input.client_request_id.trim().to_owned(),
                title: input.title.trim().to_owned(),
                schema_version: CONVERSATION_SHARE_SCHEMA_VERSION,
                access_mode,
                payload_sha256,
                artifact_count: total_artifacts,
                ttl_ms: input.ttl_ms,
                source_session_id: source_session_id_of(&input.session_id),
            })
            .await?;
        let preparation_id = preparation.preparation_id().to_owned();
        if let PreparationResponse::Confirmed { share, .. } = preparation {
            self.report_publish(
                operation_id,
                "complete",
                total_artifacts,
                total_artifacts,
                None,
            );
            return Ok(localize_published_share(share, input.locale.as_deref()));
        }
        self.report_publish(operation_id, "uploading", 0, total_artifacts, None);
        let local_product_turn_id_by_public_id: HashMap<String, String> = public_projection
            .selected_product_turn_ids
            .iter()
            .enumerate()
            .filter_map(|(index, public_id)| {
                selected
                    .product_turn_ids
                    .get(index)
                    .map(|local| (public_id.clone(), local.clone()))
            })
            .collect();
        let rejection_context = RejectionContext {
            artifacts: &public_projection.artifacts,
            rows: &public_projection.rows,
            local_product_turn_id_by_public_id,
            turn_ordinals: &turn_ordinals,
        };
        let mut uploaded_artifacts: i64 = 0;
        for artifact in &public_projection.artifacts {
            let Some(bytes) = artifact_snapshot
                .bytes_by_source_ref
                .get(&artifact.source_ref)
            else {
                return Err(ShareError::new(
                    "invalid_conversation",
                    "Conversation artifact bytes are missing from the publication snapshot",
                ));
            };
            let upload = self
                .http
                .upload_artifact(&preparation_id, &artifact.descriptor, bytes)
                .await
                .map_err(|error| attach_server_rejection_context(error, &rejection_context))?;
            if upload.artifact_id != artifact.descriptor.artifact_id
                || upload.size_bytes != artifact.descriptor.size_bytes
                || upload.sha256 != artifact.descriptor.sha256
            {
                let mut issue = FailureIssue::new("upload_incomplete", "artifact");
                issue.artifact_display_name = Some(artifact.descriptor.display_name.clone());
                issue.artifact_type = Some(artifact.descriptor.artifact_type.clone());
                issue.extension = Some(artifact.descriptor.extension.clone());
                issue.mime_type = Some(artifact.descriptor.mime_type.clone());
                issue.actual = Some(upload.size_bytes);
                issue.limit = Some(artifact.descriptor.size_bytes);
                return Err(ShareError::new(
                    "upload_incomplete",
                    "Conversation artifact upload acknowledgement does not match the manifest",
                )
                .with_issues(vec![issue]));
            }
            uploaded_artifacts += 1;
            self.report_publish(
                operation_id,
                "uploading",
                uploaded_artifacts,
                total_artifacts,
                None,
            );
        }
        self.report_publish(
            operation_id,
            "checking",
            uploaded_artifacts,
            total_artifacts,
            None,
        );
        let share = self
            .confirm_until_ready(&preparation_id, &confirm_request)
            .await
            .map_err(|error| attach_server_rejection_context(error, &rejection_context))?;
        self.report_publish(
            operation_id,
            "complete",
            uploaded_artifacts,
            total_artifacts,
            None,
        );
        Ok(localize_published_share(share, input.locale.as_deref()))
    }

    async fn confirm_until_ready(
        &self,
        preparation_id: &str,
        request: &ConversationShareConfirmRequest,
    ) -> ShareResult<ConversationShareRecord> {
        let mut deadline: Option<i64> = None;
        let mut last_request_id: Option<String> = None;
        let mut last_status: Option<u16> = None;
        let mut last_code: Option<i64> = None;
        loop {
            match self.http.confirm(preparation_id, request).await {
                Ok(record) => return Ok(record),
                Err(error)
                    if error.name == CLIENT_ERROR_NAME && error.kind == "safety_check_pending" =>
                {
                    if error.request_id.is_some() {
                        last_request_id = error.request_id.clone();
                    }
                    if error.status.is_some() {
                        last_status = error.status;
                    }
                    if error.code.is_some() {
                        last_code = error.code;
                    }
                    let current = (self.now)();
                    let deadline_value =
                        *deadline.get_or_insert(current + self.confirm_poll_timeout_ms as i64);
                    let remaining = deadline_value - current;
                    let timeout_error = || {
                        let mut timeout = ShareError::new(
                            "safety_check_timeout",
                            "Conversation share safety check timed out",
                        );
                        timeout.request_id = last_request_id.clone();
                        timeout.status = last_status;
                        timeout.code = last_code;
                        timeout
                    };
                    if remaining <= 0 {
                        return Err(timeout_error());
                    }
                    let requested = error
                        .retry_after_ms
                        .map(|value| value as i64)
                        .unwrap_or(self.confirm_poll_interval_ms as i64);
                    let delay = requested.clamp(0, remaining) as u64;
                    tokio::time::sleep(Duration::from_millis(delay)).await;
                    if (self.now)() >= deadline_value {
                        return Err(timeout_error());
                    }
                }
                Err(error) => return Err(error),
            }
        }
    }

    async fn ensure_import_index_loaded(&self) {
        {
            let state = self
                .import_state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if state.loaded {
                return;
            }
        }
        let entries = load_completed_import_index(&self.import_index_path).await;
        let mut state = self
            .import_state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if state.loaded {
            return;
        }
        for (key, workspace_keyed_share, result) in entries {
            state.completed.entry(key).or_insert_with(|| result.clone());
            state.by_workspace.insert(workspace_keyed_share, result);
        }
        state.loaded = true;
    }

    pub async fn import_share(
        &self,
        input: ImportConversationShareInput,
        operation_id: &str,
    ) -> ShareResult<ImportConversationShareResult> {
        let _guard = self.import_guard.lock().await;
        self.ensure_import_index_loaded().await;
        let workspace_key = workspace_key_of(
            input.target_workspace_path.as_deref(),
            input.target_workspace_identity.as_deref(),
        );
        let workspace_keyed_share = import_dedupe_key(&input.share_code, &workspace_key);
        let key = format!("{workspace_keyed_share}\u{0}{}", input.client_request_id);
        if let Some(completed) = {
            let state = self
                .import_state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            state
                .completed
                .get(&key)
                .or_else(|| state.by_workspace.get(&workspace_keyed_share))
                .cloned()
        } {
            let mut reused = completed;
            reused.reused = true;
            return Ok(reused);
        }
        let result = self.import_share_internal(&input, operation_id).await?;
        {
            let mut state = self
                .import_state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            state.completed.insert(key, result.clone());
            state
                .by_workspace
                .insert(workspace_keyed_share, result.clone());
        }
        // Index persistence failures must not lose the successful import.
        let snapshot: HashMap<String, ImportConversationShareResult> = {
            let state = self
                .import_state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            state.completed.clone()
        };
        if let Err(error) = persist_completed_import_index(&self.import_index_path, &snapshot).await
        {
            tracing::warn!(kind = %error.kind, "conversation share import index write failed");
        }
        Ok(result)
    }

    async fn import_share_internal(
        &self,
        input: &ImportConversationShareInput,
        operation_id: &str,
    ) -> ShareResult<ImportConversationShareResult> {
        let continuation = self
            .http
            .get_continuation(
                &input.share_code,
                &ConversationShareContinuationRequest {
                    schema_version: CONVERSATION_SHARE_SCHEMA_VERSION,
                    client_request_id: input.client_request_id.trim().to_owned(),
                },
            )
            .await?;
        let remote_target = input.target_workspace_kind.as_deref() == Some("remote")
            || input.target_workspace_identity.is_some();
        let explicit_target = input
            .target_workspace_path
            .as_deref()
            .filter(|path| !path.is_empty());
        let workspace_path = if let Some(target) = explicit_target.filter(|_| !remote_target) {
            target.to_owned()
        } else {
            self.conversation_workspace_root
                .to_string_lossy()
                .into_owned()
        };
        let workspace_identity = input
            .target_workspace_identity
            .clone()
            .filter(|_| !remote_target);
        let layout = import_layout(&workspace_path, &continuation.share.share_id);
        let import_id = uuid::Uuid::new_v4().to_string();
        let context_id = format!("shared-context-{}", uuid::Uuid::new_v4());
        let session_id = format!("share-import-{}", uuid::Uuid::new_v4());
        let share_url = format!(
            "{}/{}",
            self.share_web_url,
            encode_uri_component(&input.share_code)
        );
        tokio::fs::create_dir_all(&layout.share_root)
            .await
            .map_err(|error| {
                ShareError::new(
                    "unknown",
                    format!("Unable to create share directory: {}", error.kind()),
                )
            })?;
        if let Some(marker) = read_marker(&layout.marker_path).await {
            if marker.share_code == input.share_code
                && marker.session_id.starts_with("share-import-")
            {
                let existing_session = self
                    .source
                    .list_sessions(&workspace_path, 100)
                    .await
                    .ok()
                    .and_then(|sessions| {
                        sessions
                            .into_iter()
                            .find(|session| session.session_id == marker.session_id)
                    });
                if let Some(existing) = existing_session {
                    if !marker.context_id.is_empty() && !marker.share_url.is_empty() {
                        return Ok(ImportConversationShareResult {
                            workspace_path,
                            workspace_identity,
                            session_id: existing.session_id,
                            context_id: marker.context_id,
                            share_url: marker.share_url,
                            title: existing.title,
                            reused: true,
                            fallback_reason: None,
                        });
                    }
                }
                remove_dir_if_exists(&layout.import_root).await;
            }
        }
        match tokio::fs::create_dir(&layout.import_root).await {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
                return Err(ShareError::new(
                    "unknown",
                    "Conversation share import is already in progress",
                ));
            }
            Err(error) => {
                return Err(ShareError::new(
                    "unknown",
                    format!("Unable to create import directory: {}", error.kind()),
                ));
            }
        }
        let marker = ImportMarker {
            import_id,
            share_code: input.share_code.clone(),
            client_request_id: input.client_request_id.clone(),
            session_id: session_id.clone(),
            share_id: continuation.share.share_id.clone(),
            context_id: context_id.clone(),
            share_url: share_url.clone(),
            workspace_key: workspace_key_of(Some(&workspace_path), workspace_identity.as_deref()),
            phase: "preparing".to_owned(),
            created_at: (self.now)(),
        };
        if let Err(error) = write_json_file(&layout.marker_path, &marker).await {
            remove_dir_if_exists(&layout.import_root).await;
            return Err(error);
        }
        let total_artifacts = continuation.artifacts.len() as i64;
        let outcome: ShareResult<ImportConversationShareResult> = async {
            tokio::fs::create_dir(&layout.staging_path)
                .await
                .map_err(|error| {
                    ShareError::new(
                        "unknown",
                        format!(
                            "Unable to create import staging directory: {}",
                            error.kind()
                        ),
                    )
                })?;
            let mut installed: Vec<InstalledArtifact> = Vec::new();
            let mut used_names: HashSet<String> = HashSet::new();
            let mut completed_artifacts: i64 = 0;
            self.report_import_progress(operation_id, "downloading", 0, total_artifacts);
            write_json_file(&layout.marker_path, &marker.with_phase("downloading")).await?;
            for artifact in &continuation.artifacts {
                let Some(extension) = importable_artifact_extension(artifact) else {
                    return Err(ShareError::new(
                        "invalid_contract",
                        "Conversation artifact type is not importable",
                    )
                    .with_issues(vec![artifact_issue(
                        "artifact_type_not_allowed",
                        artifact,
                        None,
                        None,
                    )]));
                };
                let download_client = slot_client(&self.download_client)?;
                let (bytes, response_mime_type) =
                    download_artifact_bytes(download_client, artifact, self.download_timeout_ms)
                        .await?;
                let sha256 = sha256_hex(&bytes);
                if bytes.len() as i64 != artifact.descriptor.size_bytes
                    || sha256 != artifact.descriptor.sha256
                {
                    return Err(ShareError::new(
                        "invalid_contract",
                        "Conversation artifact integrity check failed",
                    )
                    .with_issues(vec![artifact_issue(
                        "artifact_changed",
                        artifact,
                        Some(bytes.len() as i64),
                        Some(artifact.descriptor.size_bytes),
                    )]));
                }
                if let Some(response_mime_type) = &response_mime_type {
                    if !response_mime_type.eq_ignore_ascii_case(&artifact.descriptor.mime_type) {
                        tracing::info!(
                            artifactType = %artifact.descriptor.artifact_type,
                            extension = %artifact.descriptor.extension,
                            "conversation share artifact content-type differs"
                        );
                    }
                }
                if !imported_artifact_content_matches(
                    &artifact.descriptor.artifact_type,
                    &extension,
                    &bytes,
                ) {
                    return Err(ShareError::new(
                        "invalid_contract",
                        "Conversation artifact content does not match its declared type",
                    )
                    .with_issues(vec![artifact_issue(
                        "artifact_format_mismatch",
                        artifact,
                        None,
                        None,
                    )]));
                }
                let file_name = unique_imported_file_name(
                    &artifact.descriptor.display_name,
                    &extension,
                    &artifact.descriptor.artifact_id,
                    &mut used_names,
                );
                let file_path = layout.staging_path.join(&file_name);
                tokio::fs::write(&file_path, &bytes)
                    .await
                    .map_err(|error| {
                        ShareError::new(
                            "unknown",
                            format!("Unable to write imported artifact: {}", error.kind()),
                        )
                    })?;
                #[cfg(windows)]
                {
                    let zone_path = format!("{}:Zone.Identifier", file_path.display());
                    let _ = tokio::fs::write(&zone_path, "[ZoneTransfer]\r\nZoneId=3\r\n").await;
                }
                installed.push(InstalledArtifact {
                    artifact_id: artifact.descriptor.artifact_id.clone(),
                    workspace_relative_path: format!(
                        ".witcode-share/{}/shared-artifacts/{file_name}",
                        layout.sanitized_share_id
                    ),
                    display_name: artifact.descriptor.display_name.clone(),
                    mime_type: artifact.descriptor.mime_type.clone(),
                    sha256: artifact.descriptor.sha256.clone(),
                });
                completed_artifacts += 1;
                self.report_import_progress(
                    operation_id,
                    "downloading",
                    completed_artifacts,
                    total_artifacts,
                );
            }
            self.report_import_progress(
                operation_id,
                "installing",
                completed_artifacts,
                total_artifacts,
            );
            write_json_file(&layout.marker_path, &marker.with_phase("installing")).await?;
            tokio::fs::rename(&layout.staging_path, &layout.final_artifacts_path)
                .await
                .map_err(|error| {
                    ShareError::new(
                        "unknown",
                        format!("Unable to install imported artifacts: {}", error.kind()),
                    )
                })?;
            let conversation_file = SharedConversationFile {
                format_version: IMPORTED_CONVERSATION_SHARE_FORMAT_VERSION,
                share_id: continuation.share.share_id.clone(),
                context_id: context_id.clone(),
                title: continuation.share.title.clone(),
                rows: continuation.raw_rows.clone(),
                content_blocks: continuation.content_blocks.clone(),
                artifacts: continuation
                    .artifacts
                    .iter()
                    .map(|artifact| ImportedArtifact {
                        artifact_id: artifact.descriptor.artifact_id.clone(),
                        display_name: artifact.descriptor.display_name.clone(),
                        mime_type: Some(artifact.descriptor.mime_type.clone()),
                        workspace_relative_path: installed
                            .iter()
                            .find(|installed_artifact| {
                                installed_artifact.artifact_id == artifact.descriptor.artifact_id
                            })
                            .map(|installed_artifact| {
                                installed_artifact.workspace_relative_path.clone()
                            }),
                    })
                    .collect(),
            };
            write_json_file(&layout.conversation_path, &conversation_file).await?;
            let context = format_shared_context_v1(
                &continuation.share.title,
                &continuation.rows,
                &installed,
            )?;
            if !context.unsupported_kinds.is_empty() {
                tracing::info!(
                    kinds = ?context.unsupported_kinds,
                    "shared context skipped row kinds this build cannot format"
                );
            }
            self.report_import_progress(
                operation_id,
                "committing",
                completed_artifacts,
                total_artifacts,
            );
            write_json_file(&layout.marker_path, &marker.with_phase("committing")).await?;
            let session_title = format_imported_share_session_title(
                &continuation.share.title,
                input.locale.as_deref(),
            );
            let provenance = json!({
                "shareId": continuation.share.share_id.clone(),
                "contextId": context_id.clone(),
                "shareUrl": share_url.clone(),
                "status": "pending",
                "projectionSha256": continuation.integrity.projection_sha256.clone(),
                "artifactSetSha256": continuation.integrity.artifact_set_sha256.clone(),
                "formatterVersion": 1,
                "markdownSha256": context.markdown_sha256.clone(),
                "installedArtifacts": installed.iter().map(|artifact| json!({
                    "artifactId": artifact.artifact_id,
                    "workspaceRelativePath": artifact.workspace_relative_path,
                })).collect::<Vec<_>>(),
            });
            let created: SessionSummary = self
                .source
                .create_imported_session(CreateImportedSessionParams {
                    workspace_path: workspace_path.clone(),
                    workspace_identity: workspace_identity.clone(),
                    session_id,
                    title: session_title,
                    markdown: context.markdown,
                    provenance,
                })
                .await?;
            let _ = tokio::fs::remove_file(&layout.marker_path).await;
            self.report_import_progress(
                operation_id,
                "complete",
                completed_artifacts,
                total_artifacts,
            );
            let fallback_reason = if remote_target {
                Some("remote_workspace".to_owned())
            } else if explicit_target.is_none() {
                Some("default_workspace".to_owned())
            } else {
                None
            };
            Ok(ImportConversationShareResult {
                workspace_path,
                workspace_identity,
                session_id: created.session_id,
                context_id,
                share_url,
                title: continuation.share.title,
                reused: false,
                fallback_reason,
            })
        }
        .await;
        if outcome.is_err() {
            remove_dir_if_exists(&layout.import_root).await;
        }
        outcome
    }

    pub async fn get_imported_conversation(
        &self,
        input: GetImportedConversationInput,
    ) -> ShareResult<Option<ImportedConversationShare>> {
        Ok(read_imported_conversation(&input.workspace_path, &input.context_id).await)
    }
}
