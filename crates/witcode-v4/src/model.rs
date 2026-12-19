//! Shared wire types used by commands, rows, snapshots and topics.
//!
//! Field names and optionality mirror the shared protocol-v4 Zod schemas
//! and their dependencies.

use serde::{Deserialize, Serialize};
use serde_json::Value;

pub type ValidationResult = Result<(), String>;

pub fn is_non_empty(value: &str) -> bool {
    !value.trim().is_empty()
}

pub fn is_sha256_hex(value: &str) -> bool {
    value.len() == 64
        && value
            .bytes()
            .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

pub fn is_uuid(value: &str) -> bool {
    let bytes = value.as_bytes();
    if bytes.len() != 36 {
        return false;
    }
    for (index, byte) in bytes.iter().enumerate() {
        match index {
            8 | 13 | 18 | 23 => {
                if *byte != b'-' {
                    return false;
                }
            }
            _ => {
                if !byte.is_ascii_hexdigit() {
                    return false;
                }
            }
        }
    }
    true
}

pub fn utf8_json_byte_length<T: Serialize>(value: &T) -> usize {
    serde_json::to_vec(value)
        .map(|bytes| bytes.len())
        .unwrap_or(usize::MAX)
}

pub fn require_keys(raw: &Value, keys: &[&str]) -> ValidationResult {
    let Some(object) = raw.as_object() else {
        return Err("expected object".to_string());
    };
    for key in keys {
        if !object.contains_key(*key) {
            return Err(format!("missing required field `{key}`"));
        }
    }
    Ok(())
}

/// The shared workspace-reference schema (strict).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct WorkspaceRef {
    pub workspace_path: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workspace_identity: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub remote_session_id: Option<String>,
    pub workspace_key: String,
}

impl WorkspaceRef {
    pub fn validate(&self) -> ValidationResult {
        for (name, value) in [
            ("workspacePath", &self.workspace_path),
            ("workspaceKey", &self.workspace_key),
        ] {
            if !is_non_empty(value) {
                return Err(format!("{name} must be a non-empty string"));
            }
        }
        if let Some(value) = &self.workspace_identity {
            if !is_non_empty(value) {
                return Err("workspaceIdentity must be a non-empty string".to_string());
            }
        }
        if let Some(value) = &self.remote_session_id {
            if !is_non_empty(value) {
                return Err("remoteSessionId must be a non-empty string".to_string());
            }
        }
        Ok(())
    }
}

/// `conversationRowTargetSchema` (strict).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ConversationRowTarget {
    pub row_id: i64,
    pub entity_id: String,
}

impl ConversationRowTarget {
    pub fn validate(&self) -> ValidationResult {
        if self.row_id < 0 {
            return Err("rowId must be a non-negative integer".to_string());
        }
        if !is_non_empty(&self.entity_id) {
            return Err("entityId must be a non-empty string".to_string());
        }
        Ok(())
    }
}

/// `modelSelectionSchema` (strict).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ModelSelection {
    pub provider_id: String,
    pub model_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub options: Option<ModelSelectionOptions>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ModelSelectionOptions {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning_level: Option<String>,
}

impl ModelSelection {
    pub fn validate(&self) -> ValidationResult {
        if !is_non_empty(&self.provider_id) {
            return Err("providerId must be a non-empty string".to_string());
        }
        if !is_non_empty(&self.model_id) {
            return Err("modelId must be a non-empty string".to_string());
        }
        if let Some(options) = &self.options {
            if let Some(level) = &options.reasoning_level {
                if !is_non_empty(level) {
                    return Err("reasoningLevel must be a non-empty string".to_string());
                }
            }
        }
        Ok(())
    }
}

/// `attachmentSourceKindSchema`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum AttachmentSourceKind {
    #[serde(rename = "clipboard-text")]
    ClipboardText,
    #[serde(rename = "topic-history")]
    TopicHistory,
}

/// `attachmentRefSchema` (strict).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct AttachmentRef {
    #[serde(rename = "ref")]
    pub reference: String,
    pub file_name: String,
    pub mime: String,
    pub bytes: f64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_kind: Option<AttachmentSourceKind>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message_count: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub preview_ref: Option<String>,
}

impl AttachmentRef {
    pub fn validate(&self) -> ValidationResult {
        if let Some(count) = self.message_count {
            if count < 0 {
                return Err("messageCount must be a non-negative integer".to_string());
            }
        }
        Ok(())
    }
}

/// `conversationInputSourceSchema` (discriminated union on `kind`, all strict).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ConversationInputSource {
    PluginUi {
        plugin_id: String,
        tool_call_id: String,
    },
    Session {
        session_id: String,
        title: Option<String>,
    },
    GenUi {
        path: String,
        title: Option<String>,
    },
    Extension {
        plugin_id: String,
    },
}

// Serde rename_all is not applied to tagged variant struct fields by default; add manual renames
// through helper wrappers below. To keep exact wire names we define custom renamed type via
// serde attributes on variant fields is not supported, so use a manual representation.

/// Wire-exact serialization helper for `ConversationInputSource`.
impl ConversationInputSource {
    pub fn validate(&self) -> ValidationResult {
        match self {
            ConversationInputSource::PluginUi {
                plugin_id,
                tool_call_id,
            } => {
                if plugin_id.is_empty() {
                    return Err("pluginId must be a non-empty string".to_string());
                }
                if tool_call_id.is_empty() {
                    return Err("toolCallId must be a non-empty string".to_string());
                }
                Ok(())
            }
            ConversationInputSource::Session { session_id, .. } => {
                if session_id.is_empty() {
                    return Err("sessionId must be a non-empty string".to_string());
                }
                Ok(())
            }
            ConversationInputSource::GenUi { path, title } => {
                if path.is_empty() || path.len() > 4096 {
                    return Err("path must be 1..=4096 chars".to_string());
                }
                if let Some(title) = title {
                    if title.len() > 250 {
                        return Err("title must be <= 250 chars".to_string());
                    }
                }
                Ok(())
            }
            ConversationInputSource::Extension { plugin_id } => {
                if plugin_id.is_empty() {
                    return Err("pluginId must be a non-empty string".to_string());
                }
                Ok(())
            }
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind")]
enum ConversationInputSourceWire {
    #[serde(rename = "pluginUi")]
    PluginUi {
        #[serde(rename = "pluginId")]
        plugin_id: String,
        #[serde(rename = "toolCallId")]
        tool_call_id: String,
    },
    #[serde(rename = "session")]
    Session {
        #[serde(rename = "sessionId")]
        session_id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        title: Option<String>,
    },
    #[serde(rename = "genUi")]
    GenUi {
        path: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        title: Option<String>,
    },
    #[serde(rename = "extension")]
    Extension {
        #[serde(rename = "pluginId")]
        plugin_id: String,
    },
}

impl From<&ConversationInputSource> for ConversationInputSourceWire {
    fn from(value: &ConversationInputSource) -> Self {
        match value {
            ConversationInputSource::PluginUi {
                plugin_id,
                tool_call_id,
            } => ConversationInputSourceWire::PluginUi {
                plugin_id: plugin_id.clone(),
                tool_call_id: tool_call_id.clone(),
            },
            ConversationInputSource::Session { session_id, title } => {
                ConversationInputSourceWire::Session {
                    session_id: session_id.clone(),
                    title: title.clone(),
                }
            }
            ConversationInputSource::GenUi { path, title } => ConversationInputSourceWire::GenUi {
                path: path.clone(),
                title: title.clone(),
            },
            ConversationInputSource::Extension { plugin_id } => {
                ConversationInputSourceWire::Extension {
                    plugin_id: plugin_id.clone(),
                }
            }
        }
    }
}

impl TryFrom<ConversationInputSourceWire> for ConversationInputSource {
    type Error = String;
    fn try_from(value: ConversationInputSourceWire) -> Result<Self, Self::Error> {
        Ok(match value {
            ConversationInputSourceWire::PluginUi {
                plugin_id,
                tool_call_id,
            } => ConversationInputSource::PluginUi {
                plugin_id,
                tool_call_id,
            },
            ConversationInputSourceWire::Session { session_id, title } => {
                ConversationInputSource::Session { session_id, title }
            }
            ConversationInputSourceWire::GenUi { path, title } => {
                ConversationInputSource::GenUi { path, title }
            }
            ConversationInputSourceWire::Extension { plugin_id } => {
                ConversationInputSource::Extension { plugin_id }
            }
        })
    }
}

// Manual Serialize/Deserialize so wire field names are exact (camelCase inside tagged variants).
impl Serialize for ConversationInputSource {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        ConversationInputSourceWire::from(self).serialize(serializer)
    }
}

impl<'de> Deserialize<'de> for ConversationInputSource {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let wire = ConversationInputSourceWire::deserialize(deserializer)?;
        Self::try_from(wire).map_err(serde::de::Error::custom)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum InputOrigin {
    Desktop,
    Mobile,
}

/// `submissionModeSchema`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SubmissionMode {
    Build,
    Edit,
    Plan,
    Yolo,
    Guarded,
}

/// `sharedContextRefSchema` (strict).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SharedContextRef {
    pub kind: SharedContextRefKind,
    #[serde(rename = "context_id")]
    pub context_id: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum SharedContextRefKind {
    #[serde(rename = "shared_context_import")]
    SharedContextImport,
}

impl SharedContextRef {
    pub fn validate(&self) -> ValidationResult {
        if !is_non_empty(&self.context_id) {
            return Err("context_id must be a non-empty string".to_string());
        }
        Ok(())
    }
}

/// `conversationQuoteSchema` / `conversationQuotesSchema`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ConversationQuote {
    pub text: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sender_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sender_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sent_at: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub comment: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent: Option<String>,
}

pub const CONVERSATION_SELECTION_MAX_TEXT_LENGTH: usize = 8000;
pub const CONVERSATION_SELECTION_MAX_TOTAL_LENGTH: usize = 16000;
pub const CONVERSATION_SELECTION_MAX_COMMENT_LENGTH: usize = 2000;
pub const CONVERSATION_SELECTION_MAX_AGENT_LENGTH: usize = 200;

pub fn validate_conversation_quotes(quotes: &[ConversationQuote]) -> ValidationResult {
    let mut total = 0usize;
    for quote in quotes {
        if quote.text.chars().count() > CONVERSATION_SELECTION_MAX_TEXT_LENGTH {
            return Err("quote text exceeds max length".to_string());
        }
        if let Some(comment) = &quote.comment {
            if comment.chars().count() > CONVERSATION_SELECTION_MAX_COMMENT_LENGTH {
                return Err("quote comment exceeds max length".to_string());
            }
        }
        if let Some(agent) = &quote.agent {
            if agent.chars().count() > CONVERSATION_SELECTION_MAX_AGENT_LENGTH {
                return Err("quote agent exceeds max length".to_string());
            }
        }
        total += quote.text.chars().count();
    }
    if total > CONVERSATION_SELECTION_MAX_TOTAL_LENGTH {
        return Err("conversation quotes exceed total text length".to_string());
    }
    Ok(())
}

/// `genUiModelContextSchema` (array of `{path, state}` strict entries).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GenUiContextEntry {
    pub path: String,
    pub state: Value,
}

pub const GEN_UI_STATE_MAX_BYTES: usize = 16 * 1024;
pub const GEN_UI_STATE_MAX_ENTRIES: usize = 100;
pub const GEN_UI_CONTEXT_MAX_BYTES: usize = 64 * 1024;

pub fn validate_gen_ui_context(entries: &[GenUiContextEntry]) -> ValidationResult {
    if entries.len() > GEN_UI_STATE_MAX_ENTRIES {
        return Err("genUiContext exceeds max entries".to_string());
    }
    for entry in entries {
        if entry.path.is_empty() || entry.path.len() > 4096 {
            return Err("genUiContext path must be 1..=4096 chars".to_string());
        }
        if entry.path.contains('\0') || entry.path.contains('\r') || entry.path.contains('\n') {
            return Err("genUiContext path contains invalid characters".to_string());
        }
        if utf8_json_byte_length(&entry.state) > GEN_UI_STATE_MAX_BYTES {
            return Err("genUiContext entry state exceeds byte limit".to_string());
        }
    }
    if utf8_json_byte_length(&entries) > GEN_UI_CONTEXT_MAX_BYTES {
        return Err("genUiContext exceeds total byte limit".to_string());
    }
    Ok(())
}

/// `highspeedMessageMetaSchema` (strict).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct HighspeedMessageMeta {
    #[serde(rename = "schemaVersion")]
    pub schema_version: u8,
    pub card_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub owner_key: Option<String>,
    pub task_id: String,
    pub provider: String,
    pub model: String,
    pub issued_at: i64,
    pub expires_at: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub regular_tps: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output_tokens: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub duration_ms: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub highspeed_tps: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub saved_duration_ms: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model_duration_ms: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_duration_ms: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub other_duration_ms: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fallback_at: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fallback_reason: Option<SelectionFallbackReason>,
}

impl HighspeedMessageMeta {
    pub fn validate(&self) -> ValidationResult {
        if self.schema_version != 1 {
            return Err("schemaVersion must be 1".to_string());
        }
        for (name, value) in [
            ("cardId", &self.card_id),
            ("taskId", &self.task_id),
            ("provider", &self.provider),
            ("model", &self.model),
        ] {
            if value.is_empty() {
                return Err(format!("{name} must be non-empty"));
            }
        }
        if let Some(owner) = &self.owner_key {
            if !(owner.starts_with("v1:") && owner.len() == 67 && is_sha256_hex(&owner[3..])) {
                return Err("ownerKey must match v1:<sha256>".to_string());
            }
        }
        if self.issued_at < 0 || self.expires_at < 0 {
            return Err("issuedAt/expiresAt must be non-negative".to_string());
        }
        for (name, value) in [
            ("regularTps", self.regular_tps),
            ("highspeedTps", self.highspeed_tps),
        ] {
            if let Some(value) = value {
                if !(value.is_finite() && value > 0.0) {
                    return Err(format!("{name} must be positive"));
                }
            }
        }
        for (name, value) in [
            ("durationMs", self.duration_ms),
            ("savedDurationMs", self.saved_duration_ms),
            ("modelDurationMs", self.model_duration_ms),
            ("toolDurationMs", self.tool_duration_ms),
            ("otherDurationMs", self.other_duration_ms),
        ] {
            if let Some(value) = value {
                if !(value.is_finite() && value >= 0.0) {
                    return Err(format!("{name} must be non-negative"));
                }
            }
        }
        if let Some(value) = self.output_tokens {
            if value < 0 {
                return Err("outputTokens must be non-negative".to_string());
            }
        }
        if let Some(value) = self.fallback_at {
            if value < 0 {
                return Err("fallbackAt must be non-negative".to_string());
            }
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SelectionFallbackReason {
    HighspeedCardExpired,
    HighspeedRequestFailed,
    HighspeedSelectionUnavailable,
}

/// `modelExecutionSchema` (strict).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ModelExecution {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub memory_extraction: Option<MemoryExtraction>,
    pub selection_scope: SelectionScope,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub off_peak: Option<ModelExecutionOffPeak>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub request_auth: Option<ModelExecutionRequestAuth>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub subagents: Option<ModelExecutionSubagents>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub selection_fallback: Option<ModelExecutionSelectionFallback>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum MemoryExtraction {
    Skip,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SelectionScope {
    Execution,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ModelExecutionOffPeak {
    pub execution_id: String,
    pub ticket_id: String,
    pub provider_error_code: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ModelExecutionRequestAuth {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub api_key: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub api_key_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub account_scope: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub headers: Option<std::collections::BTreeMap<String, String>>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ModelExecutionSubagents {
    pub foreground_model: ForegroundModel,
    pub background: BackgroundSubagents,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ForegroundModel {
    Submission,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum BackgroundSubagents {
    Deny,
    Allow,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ModelExecutionSelectionFallback {
    pub provider_id: String,
    pub rules: Vec<SelectionFallbackRule>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target: Option<ModelSelection>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct SelectionFallbackRule {
    pub reason: SelectionFallbackReason,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider_error_code: Option<String>,
}

impl ModelExecution {
    pub fn validate(&self) -> ValidationResult {
        if let Some(off_peak) = &self.off_peak {
            for value in [
                &off_peak.execution_id,
                &off_peak.ticket_id,
                &off_peak.provider_error_code,
            ] {
                if value.is_empty() {
                    return Err("offPeak fields must be non-empty".to_string());
                }
            }
        }
        if let Some(auth) = &self.request_auth {
            if let Some(api_key) = &auth.api_key {
                if api_key.is_empty() {
                    return Err("apiKey must be non-empty".to_string());
                }
            }
            if let Some(id) = &auth.api_key_id {
                if !is_non_empty(id) {
                    return Err("apiKeyId must be non-empty".to_string());
                }
            }
            if let Some(scope) = &auth.account_scope {
                if !is_sha256_hex(scope) {
                    return Err("accountScope must be 64 hex chars".to_string());
                }
            }
            if let Some(headers) = &auth.headers {
                for (key, value) in headers {
                    if key.is_empty() || value.is_empty() {
                        return Err("headers keys/values must be non-empty".to_string());
                    }
                }
            }
        }
        if let Some(fallback) = &self.selection_fallback {
            if fallback.provider_id.is_empty() {
                return Err("selectionFallback.providerId must be non-empty".to_string());
            }
            if fallback.rules.is_empty() {
                return Err("selectionFallback.rules must be non-empty".to_string());
            }
            for rule in &fallback.rules {
                if let Some(code) = &rule.provider_error_code {
                    if code.is_empty() {
                        return Err("providerErrorCode must be non-empty".to_string());
                    }
                }
            }
            if let Some(target) = &fallback.target {
                target.validate()?;
            }
        }
        Ok(())
    }
}

/// Workspace hook review trust states.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WorkspaceHookReviewTrustState {
    NotApplicable,
    PendingTrust,
    TrustedPersistent,
    BlockedUntrusted,
    BlockedPolicy,
    Revoked,
    StaleDigest,
}

/// `workspaceHookReviewCommandTargetSchema` (strict).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct WorkspaceHookReviewCommandTarget {
    pub session_id: String,
    pub task_id: String,
    pub run_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub remote_session_id: Option<String>,
    pub workspace_identity: String,
    pub bundle_digest: String,
    pub review_flow_id: String,
    pub generation: i64,
    pub interaction_id: String,
}

impl WorkspaceHookReviewCommandTarget {
    pub fn validate(&self) -> ValidationResult {
        for (name, value) in [
            ("sessionId", &self.session_id),
            ("taskId", &self.task_id),
            ("runId", &self.run_id),
            ("workspaceIdentity", &self.workspace_identity),
            ("reviewFlowId", &self.review_flow_id),
            ("interactionId", &self.interaction_id),
        ] {
            if !is_non_empty(value) {
                return Err(format!("{name} must be a non-empty string"));
            }
        }
        if let Some(value) = &self.remote_session_id {
            if !is_non_empty(value) {
                return Err("remoteSessionId must be a non-empty string".to_string());
            }
        }
        if !is_sha256_hex(&self.bundle_digest) {
            return Err("bundleDigest must be a sha256 hex digest".to_string());
        }
        if self.generation <= 0 {
            return Err("generation must be a positive integer".to_string());
        }
        Ok(())
    }
}

/// `workspaceHookReviewDecisionSchema` (strict).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct WorkspaceHookReviewDecision {
    pub action: WorkspaceHookReviewDecisionAction,
    pub review_item_ids: Vec<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WorkspaceHookReviewDecisionAction {
    TrustSelected,
}

impl WorkspaceHookReviewDecision {
    pub fn validate(&self) -> ValidationResult {
        if self.review_item_ids.is_empty() {
            return Err("reviewItemIds must be non-empty".to_string());
        }
        validate_unique_non_empty("reviewItemIds", &self.review_item_ids)
    }
}

pub fn validate_unique_non_empty(name: &str, values: &[String]) -> ValidationResult {
    let mut seen = std::collections::HashSet::new();
    for value in values {
        if !is_non_empty(value) {
            return Err(format!("{name} items must be non-empty"));
        }
        if !seen.insert(value.as_str()) {
            return Err(format!("{name} must be unique"));
        }
    }
    Ok(())
}

/// `workspaceHookTrustRevokeTargetSchema` (strict).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct WorkspaceHookTrustRevokeTarget {
    pub session_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub remote_session_id: Option<String>,
    pub workspace_identity: String,
    pub bundle_digest: String,
    pub hook_declaration_digests: Vec<String>,
}

impl WorkspaceHookTrustRevokeTarget {
    pub fn validate(&self) -> ValidationResult {
        for (name, value) in [
            ("sessionId", &self.session_id),
            ("workspaceIdentity", &self.workspace_identity),
        ] {
            if !is_non_empty(value) {
                return Err(format!("{name} must be a non-empty string"));
            }
        }
        if let Some(value) = &self.remote_session_id {
            if !is_non_empty(value) {
                return Err("remoteSessionId must be a non-empty string".to_string());
            }
        }
        if !is_sha256_hex(&self.bundle_digest) {
            return Err("bundleDigest must be a sha256 hex digest".to_string());
        }
        if self.hook_declaration_digests.is_empty() {
            return Err("hookDeclarationDigests must be non-empty".to_string());
        }
        validate_unique_non_empty("hookDeclarationDigests", &self.hook_declaration_digests)?;
        if !self
            .hook_declaration_digests
            .iter()
            .all(|value| is_sha256_hex(value))
        {
            return Err("hookDeclarationDigests must be sha256 hex digests".to_string());
        }
        Ok(())
    }
}

/// `requestWorkspaceHookReviewTargetSchema` (strict).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct RequestWorkspaceHookReviewTarget {
    pub session_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub remote_session_id: Option<String>,
    pub workspace_identity: String,
    pub bundle_digest: String,
}

impl RequestWorkspaceHookReviewTarget {
    pub fn validate(&self) -> ValidationResult {
        if !is_non_empty(&self.session_id) || !is_non_empty(&self.workspace_identity) {
            return Err("sessionId/workspaceIdentity must be non-empty".to_string());
        }
        if let Some(value) = &self.remote_session_id {
            if !is_non_empty(value) {
                return Err("remoteSessionId must be a non-empty string".to_string());
            }
        }
        if !is_sha256_hex(&self.bundle_digest) {
            return Err("bundleDigest must be a sha256 hex digest".to_string());
        }
        Ok(())
    }
}

/// The shared automation bot delivery-target schema (strict).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct AutomationBotDeliveryTarget {
    pub provider: BotDeliveryProvider,
    pub bot_id: String,
    pub provider_user_id: String,
    pub chat_type: BotChatType,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thread_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub root_message_id: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum BotDeliveryProvider {
    Feishu,
    Lark,
    Weixin,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum BotChatType {
    Private,
    Group,
}

impl AutomationBotDeliveryTarget {
    pub fn validate(&self) -> ValidationResult {
        if !is_non_empty(&self.bot_id) || !is_non_empty(&self.provider_user_id) {
            return Err("botId/providerUserId must be non-empty".to_string());
        }
        if let Some(value) = &self.thread_id {
            if value.is_empty() {
                return Err("threadId must be non-empty".to_string());
            }
        }
        if let Some(value) = &self.root_message_id {
            if value.is_empty() {
                return Err("rootMessageId must be non-empty".to_string());
            }
        }
        Ok(())
    }
}

/// `botIdentitySchema` (strict).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BotIdentity {
    pub name: String,
    #[serde(rename = "openId", default, skip_serializing_if = "Option::is_none")]
    pub open_id: Option<String>,
}

/// `botTopicInputMessageSchema` (strict).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct BotTopicInputMessage {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub content_parts: Option<Value>,
    pub message_id: String,
    pub sender_id: String,
    pub sender_name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mentioned_bot: Option<bool>,
    pub text: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub conversation_quotes: Option<Vec<ConversationQuote>>,
    pub attachment_indexes: Vec<i64>,
}

/// `botTopicHistorySourceSchema` (strict).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BotTopicHistorySource {
    pub checkpoint: String,
    #[serde(rename = "hasGap")]
    pub has_gap: bool,
    #[serde(rename = "messageCount")]
    pub message_count: i64,
    #[serde(rename = "resourceMessages")]
    pub resource_messages: Vec<BotTopicHistoryResourceMessage>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct BotTopicHistoryResourceMessage {
    pub message_id: String,
    pub count: i64,
}

/// `botGroupInputSourceSchema` (strict).
///
/// `contentParts` and `topicContext` are carried as opaque JSON (channel-specific);
/// all other fields are typed and validated.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct BotGroupInputSource {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bot_identity: Option<BotIdentity>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub app_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub content_parts: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub authorization_id: Option<String>,
    pub bot_id: String,
    pub provider: BotGroupProvider,
    pub chat_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thread_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub root_message_id: Option<String>,
    pub sender_id: String,
    pub sender_name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mentioned_bot: Option<bool>,
    pub message_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub messages: Option<Vec<BotTopicInputMessage>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub topic_context: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub topic_history: Option<BotTopicHistorySource>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum BotGroupProvider {
    Feishu,
    Lark,
}

impl BotGroupInputSource {
    pub fn validate(&self) -> ValidationResult {
        if let Some(identity) = &self.bot_identity {
            if identity.name.is_empty() {
                return Err("botIdentity.name must be non-empty".to_string());
            }
            if let Some(open_id) = &identity.open_id {
                if open_id.is_empty() {
                    return Err("botIdentity.openId must be non-empty".to_string());
                }
            }
        }
        for (name, value) in [
            ("botId", Some(&self.bot_id)),
            ("chatId", Some(&self.chat_id)),
            ("senderId", Some(&self.sender_id)),
            ("messageId", Some(&self.message_id)),
            ("appId", self.app_id.as_ref()),
            ("authorizationId", self.authorization_id.as_ref()),
        ] {
            if let Some(value) = value {
                if value.is_empty() {
                    return Err(format!("{name} must be non-empty"));
                }
            }
        }
        if let Some(thread_id) = &self.thread_id {
            if thread_id.is_empty() {
                return Err("threadId must be non-empty".to_string());
            }
        }
        if let Some(messages) = &self.messages {
            if messages.is_empty() || messages.len() > 200 {
                return Err("messages must contain 1..=200 entries".to_string());
            }
            if self.thread_id.is_none() {
                return Err("messages require threadId".to_string());
            }
            if messages.last().map(|m| m.message_id.as_str()) != Some(self.message_id.as_str()) {
                return Err("messages boundary must end with messageId".to_string());
            }
            let mut seen = std::collections::HashSet::new();
            for message in messages {
                if matcher::validate_bot_input_message(message).is_err() {
                    return Err("invalid bot topic input message".to_string());
                }
                if !seen.insert(message.message_id.as_str()) {
                    return Err("messages messageIds must be unique".to_string());
                }
            }
        }
        if let Some(history) = &self.topic_history {
            if self.thread_id.is_none() || history.checkpoint != self.message_id {
                return Err("Topic history scope mismatch".to_string());
            }
            if history.checkpoint.is_empty()
                || history.checkpoint.len() > 256
                || !(0..=201).contains(&history.message_count)
            {
                return Err("invalid topicHistory".to_string());
            }
            if history.resource_messages.len() > 201 {
                return Err("topicHistory.resourceMessages too many".to_string());
            }
            for item in &history.resource_messages {
                if item.message_id.is_empty()
                    || item.message_id.len() > 256
                    || !(1..=1000).contains(&item.count)
                {
                    return Err("invalid topicHistory resource message".to_string());
                }
            }
        }
        if let Some(context) = &self.topic_context {
            let Some(object) = context.as_object() else {
                return Err("topicContext must be an object".to_string());
            };
            if self.thread_id.is_none() {
                return Err("Topic context scope mismatch".to_string());
            }
            if object.get("checkpoint").and_then(Value::as_str) != Some(self.message_id.as_str()) {
                return Err("Topic context scope mismatch".to_string());
            }
            if let Some(messages) = object.get("messages").and_then(Value::as_array) {
                if messages.len() > 201 {
                    return Err("topicContext.messages too many".to_string());
                }
                for message in messages {
                    if message.get("chatId").and_then(Value::as_str) != Some(self.chat_id.as_str())
                        || message.get("threadId").and_then(Value::as_str)
                            != self.thread_id.as_deref()
                    {
                        return Err("Topic context scope mismatch".to_string());
                    }
                }
            } else {
                return Err("topicContext.messages must be an array".to_string());
            }
            if !matches!(object.get("hasGap"), Some(Value::Bool(_))) {
                return Err("topicContext.hasGap must be boolean".to_string());
            }
        }
        Ok(())
    }
}

/// Small validation helpers kept in a nested module to avoid name clashes.
pub mod matcher {
    use super::*;

    pub fn validate_bot_input_message(message: &BotTopicInputMessage) -> ValidationResult {
        if message.message_id.is_empty() || message.sender_id.is_empty() {
            return Err("invalid bot input message".to_string());
        }
        if let Some(quotes) = &message.conversation_quotes {
            validate_conversation_quotes(quotes)?;
        }
        if message.attachment_indexes.iter().any(|index| *index < 0) {
            return Err("attachmentIndexes must be non-negative".to_string());
        }
        Ok(())
    }
}

/// `localTtftContextSchema` (strict).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct LocalTtftContext {
    pub version: u8,
    pub observation_id: String,
    pub local_only: Option<bool>,
    // JSON key is `localOnly`, handled by rename_all; `localOnly` is literal true.
}

impl LocalTtftContext {
    pub fn validate(&self) -> ValidationResult {
        if self.version != 1 {
            return Err("ttft.version must be 1".to_string());
        }
        if !is_uuid(&self.observation_id) {
            return Err("ttft.observationId must be a uuid".to_string());
        }
        if self.local_only == Some(false) {
            return Err("ttft.localOnly must be true".to_string());
        }
        Ok(())
    }
}

/// `localTtftClockSchema` (strict).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct LocalTtftClock {
    pub instance_id: String,
    pub received_at: i64,
    pub sent_at: i64,
}

impl LocalTtftClock {
    pub fn validate(&self) -> ValidationResult {
        if self.instance_id.is_empty() || self.instance_id.len() > 128 {
            return Err("clock.instanceId must be 1..=128 chars".to_string());
        }
        if self.received_at < 0 || self.sent_at < 0 {
            return Err("clock timestamps must be non-negative".to_string());
        }
        Ok(())
    }
}

/// `localTtftFactsSchema` (strict). Diagnostics `details` are kept typed lightly.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct LocalTtftFacts {
    pub version: u8,
    pub observation_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub local_only: Option<bool>,
    pub instance_id: String,
    pub command_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub turn_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub product_turn_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub query_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub request_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub logical_call_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cli_version: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub details: Option<Vec<Value>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub truncated: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub revision: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub send_mode: Option<SendMode>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub clock_invalid: Option<bool>,
    pub received_at: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub admitted_at: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub execution_at: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub request_at: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output_at: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output_kind: Option<LocalTtftOutputKind>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub terminal: Option<LocalTtftTerminal>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub excluded: Option<LocalTtftExcluded>,
}

impl LocalTtftFacts {
    pub fn validate(&self) -> ValidationResult {
        if self.version != 1 {
            return Err("ttft.version must be 1".to_string());
        }
        if !is_uuid(&self.observation_id) {
            return Err("ttft.observationId must be a uuid".to_string());
        }
        if self.local_only == Some(false) {
            return Err("ttft.localOnly must be true".to_string());
        }
        for value in [&self.instance_id, &self.command_id] {
            if value.is_empty() || value.len() > 128 {
                return Err("ttft identifiers must be 1..=128 chars".to_string());
            }
        }
        if let Some(details) = &self.details {
            if details.len() > 64 {
                return Err("ttft.details too many".to_string());
            }
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SendMode {
    Idle,
    Queued,
    Guided,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum LocalTtftOutputKind {
    Text,
    Reasoning,
    Tool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum LocalTtftTerminal {
    Completed,
    Failed,
    Cancelled,
    Rejected,
    Interrupted,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum LocalTtftExcluded {
    Busy,
    Retry,
    Unsupported,
    Failed,
    Capacity,
}

/// `sharedContextImportStateSchema` union (`V2` strict | legacy `{title}` strict).
///
/// Kept as a single struct with optional fields so both shapes round-trip exactly.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct SharedContextImportState {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context_id: Option<String>,
    pub title: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub share_url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub status: Option<SharedContextImportStatus>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SharedContextImportStatus {
    Pending,
    Reserved,
    Attached,
    Discarded,
}

impl SharedContextImportState {
    pub fn validate(&self) -> ValidationResult {
        if !is_non_empty(&self.title) {
            return Err("sharedContextImport.title must be non-empty".to_string());
        }
        let all_absent =
            self.context_id.is_none() && self.share_url.is_none() && self.status.is_none();
        let all_present =
            self.context_id.is_some() && self.share_url.is_some() && self.status.is_some();
        if !all_absent && !all_present {
            return Err(
                "sharedContextImport must be either legacy {title} or full v2 state".to_string(),
            );
        }
        if let Some(context_id) = &self.context_id {
            if !is_non_empty(context_id) {
                return Err("contextId must be non-empty".to_string());
            }
        }
        if let Some(share_url) = &self.share_url {
            if !is_valid_canonical_share_url(share_url) {
                return Err("shareUrl must use the canonical /cn/share/<code> path".to_string());
            }
        }
        Ok(())
    }
}

fn is_valid_canonical_share_url(value: &str) -> bool {
    let Some(rest) = value
        .strip_prefix("https://")
        .or_else(|| value.strip_prefix("http://"))
    else {
        return false;
    };
    if rest.contains('?') || rest.contains('#') || rest.is_empty() {
        return false;
    }
    let Some((_host, path)) = rest.split_once('/') else {
        return false;
    };
    let Some(code) = path.strip_prefix("cn/share/") else {
        return false;
    };
    !code.is_empty() && !code.contains('/')
}

/// The shared permission-decision schema / response.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum PermissionDecision {
    Allow,
    Deny,
    Escalate,
    Modify,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct PermissionResponse {
    pub decision: PermissionDecision,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub modified_input: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub permission_updates: Option<Vec<PermissionUpdate>>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct PermissionUpdate {
    #[serde(rename = "type")]
    pub update_type: PermissionUpdateType,
    pub behavior: PermissionRuleBehavior,
    pub rules: Vec<PermissionRuleValue>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum PermissionUpdateType {
    AddRules,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum PermissionRuleBehavior {
    Allow,
    Deny,
    Ask,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct PermissionRuleValue {
    pub tool_name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rule_content: Option<String>,
}

/// The shared interaction-request origin schema (strict).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct InteractionRequestOrigin {
    pub kind: InteractionOriginKind,
    pub agent_id: String,
    pub agent_type: String,
    pub child_session_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub child_turn_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    pub parent_session_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_tool_call_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_turn_id: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum InteractionOriginKind {
    Subagent,
}

/// The shared session context cache-usage schema (strict).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ContextCacheUsage {
    pub input_tokens: u64,
    pub cache_read_tokens: u64,
    pub cache_write_tokens: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub latest_hit_rate: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hit_rate_request_count: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub total_input_tokens: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub total_cache_read_tokens: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub total_cache_write_tokens: Option<u64>,
    pub hit_rate: Option<f64>,
}

/// The shared context usage breakdown source schema.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ContextUsageBreakdownSource {
    SystemPrompt,
    MetaUserContext,
    Skills,
    ToolPrompt,
    SystemToolSchemas,
    McpToolSchemas,
    Messages,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ContextUsageBreakdownItem {
    pub source: ContextUsageBreakdownSource,
    pub chars: u64,
}

/// `sessionConfigStateSchema`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionConfigState {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model_selection: Option<ModelSelection>,
    pub provider: String,
    pub model: String,
    pub thought: String,
    #[serde(default)]
    pub thought_levels: Vec<String>,
    pub followup_mode: FollowupMode,
    #[serde(default = "default_mode_build")]
    pub mode: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub plan_enabled: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub permission_grant: Option<PermissionGrant>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub plan_transition: Option<PlanTransition>,
}

fn default_mode_build() -> String {
    "build".to_string()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum FollowupMode {
    Queue,
    Guide,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct PermissionGrant {
    pub interaction_id: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PlanTransition {
    pub tool_call_id: String,
    pub plan_enabled: bool,
}

/// `sessionModelTransitionSchema`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionModelTransition {
    pub event_id: String,
    pub origin: RegistryFallbackOrigin,
    pub from: ModelRef,
    pub to: ModelRef,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum RegistryFallbackOrigin {
    RegistryFallback,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ModelRef {
    pub provider: String,
    pub model: String,
}

/// `createSessionRequestedConfigSchema`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CreateSessionRequestedConfig {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model_selection: Option<ModelSelection>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thought: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub followup_mode: Option<FollowupMode>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mode: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub plan_enabled: Option<bool>,
}
