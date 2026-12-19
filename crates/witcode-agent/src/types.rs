//! Wire-compatible model message, tool and usage types mirrored from the
//! upstream `@witcode/contracts` model/tool contracts (camelCase JSON fields).

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::fmt;
use uuid::Uuid;

pub type SessionId = String;
pub type TurnId = String;
pub type TraceId = String;
pub type ToolCallId = String;
pub type MessageId = String;
pub type PartId = String;
pub type EventId = String;

pub fn create_session_id() -> SessionId {
    Uuid::new_v4().to_string()
}
pub fn create_turn_id() -> TurnId {
    format!("turn_{}", Uuid::new_v4())
}
pub fn create_trace_id() -> TraceId {
    Uuid::new_v4().to_string()
}
pub fn create_message_id() -> MessageId {
    format!("msg_{}", Uuid::new_v4())
}
pub fn create_part_id() -> PartId {
    format!("part_{}", Uuid::new_v4())
}
pub fn create_event_id() -> EventId {
    format!("evt_{}", Uuid::new_v4())
}
pub fn create_request_id() -> String {
    format!("perm_{}", Uuid::new_v4())
}

/// Upstream `ModelMessageRole`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ModelRole {
    System,
    User,
    Assistant,
    Tool,
}

impl ModelRole {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::System => "system",
            Self::User => "user",
            Self::Assistant => "assistant",
            Self::Tool => "tool",
        }
    }
}

impl fmt::Display for ModelRole {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Upstream `ModelCacheControl`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ModelCacheControl {
    #[serde(rename = "type")]
    pub cache_type: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ttl: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub scope: Option<String>,
}

impl ModelCacheControl {
    pub fn ephemeral() -> Self {
        Self {
            cache_type: "ephemeral".to_string(),
            ttl: None,
            scope: None,
        }
    }
}

/// Upstream `AttachmentKind`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AttachmentKind {
    LocalFile,
    Resource,
    Inline,
}

/// Upstream `AttachmentRef`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AttachmentRef {
    pub id: String,
    pub kind: AttachmentKind,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub uri: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mime_type: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub size_bytes: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sha256: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub page_count: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub placeholder: Option<String>,
}

/// Upstream `ModelMessageContentBlock` (type-tagged union, camelCase fields).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(
    tag = "type",
    rename_all = "snake_case",
    rename_all_fields = "camelCase"
)]
pub enum ContentBlock {
    ToolReference {
        tool_name: String,
    },
    Text {
        text: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        block_index: Option<u32>,
        #[serde(skip_serializing_if = "Option::is_none")]
        provider_replay: Option<Value>,
    },
    Reasoning {
        text: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        provider_options: Option<Value>,
        #[serde(skip_serializing_if = "Option::is_none")]
        block_index: Option<u32>,
    },
    Image {
        media_type: String,
        data_url: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        detail: Option<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        source: Option<AttachmentRef>,
    },
    Video {
        media_type: String,
        data_url: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        source: Option<AttachmentRef>,
    },
    File {
        media_type: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        name: Option<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        uri: Option<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        data_url: Option<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        text: Option<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        source: Option<AttachmentRef>,
    },
    ResourceLink {
        uri: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        name: Option<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        title: Option<String>,
    },
}

impl ContentBlock {
    pub fn text(text: impl Into<String>) -> Self {
        Self::Text {
            text: text.into(),
            block_index: None,
            provider_replay: None,
        }
    }

    pub fn reasoning(text: impl Into<String>, provider_options: Option<Value>) -> Self {
        Self::Reasoning {
            text: text.into(),
            provider_options,
            block_index: None,
        }
    }

    /// Upstream `modelMessageContentBlockToText`: visible body projection.
    /// Reasoning blocks are intentionally hidden.
    pub fn to_visible_text(&self) -> Option<String> {
        match self {
            Self::Text { text, .. } => Some(text.clone()),
            Self::Reasoning { .. } => Some(String::new()),
            Self::ToolReference { tool_name } => Some(tool_name.clone()),
            Self::Image {
                media_type, source, ..
            } => Some(attachment_placeholder(
                "Attached",
                media_type,
                source.as_ref(),
            )),
            Self::Video {
                media_type, source, ..
            } => Some(attachment_placeholder(
                "Attached",
                media_type,
                source.as_ref(),
            )),
            Self::File {
                media_type,
                name,
                text,
                source,
                ..
            } => {
                if let Some(text) = text.as_deref().filter(|text| !text.is_empty()) {
                    return Some(text.to_string());
                }
                let placeholder = name
                    .clone()
                    .or_else(|| source.as_ref().and_then(|s| s.placeholder.clone()));
                Some(attachment_placeholder_with_name(
                    "Attached",
                    media_type,
                    placeholder.as_deref(),
                ))
            }
            Self::ResourceLink { uri, name, title } => Some(format!(
                "[Resource: {}]",
                title.as_deref().or(name.as_deref()).unwrap_or(uri)
            )),
        }
    }

    /// Projection used for token estimation: includes reasoning text.
    pub fn to_token_estimate_text(&self) -> String {
        match self {
            Self::Reasoning { text, .. } => text.clone(),
            _ => self.to_visible_text().unwrap_or_default(),
        }
    }
}

fn attachment_placeholder(
    prefix: &str,
    media_type: &str,
    source: Option<&AttachmentRef>,
) -> String {
    attachment_placeholder_with_name(
        prefix,
        media_type,
        source.and_then(|s| s.placeholder.as_deref()),
    )
}

fn attachment_placeholder_with_name(prefix: &str, media_type: &str, name: Option<&str>) -> String {
    match name.filter(|name| !name.is_empty()) {
        Some(name) => format!("[{prefix} {media_type}: {name}]"),
        None => format!("[{prefix} {media_type}]"),
    }
}

/// Upstream `ModelMessageContent = string | ModelMessageContentBlock[]`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum MessageContent {
    Text(String),
    Blocks(Vec<ContentBlock>),
}

impl From<&str> for MessageContent {
    fn from(value: &str) -> Self {
        Self::Text(value.to_string())
    }
}
impl From<String> for MessageContent {
    fn from(value: String) -> Self {
        Self::Text(value)
    }
}
impl From<Vec<ContentBlock>> for MessageContent {
    fn from(value: Vec<ContentBlock>) -> Self {
        Self::Blocks(value)
    }
}

impl MessageContent {
    pub fn blocks(&self) -> Vec<ContentBlock> {
        match self {
            Self::Text(text) => vec![ContentBlock::text(text.clone())],
            Self::Blocks(blocks) => blocks.clone(),
        }
    }

    pub fn has_media_blocks(&self) -> bool {
        match self {
            Self::Text(_) => false,
            Self::Blocks(blocks) => blocks.iter().any(|block| {
                matches!(
                    block,
                    ContentBlock::Image { .. }
                        | ContentBlock::Video { .. }
                        | ContentBlock::File { .. }
                )
            }),
        }
    }
}

/// Upstream `modelMessageContentToText`: text blocks join with a blank line,
/// reasoning blocks are omitted, media becomes a stable placeholder.
pub fn model_message_content_to_text(content: &MessageContent) -> String {
    match content {
        MessageContent::Text(text) => text.clone(),
        MessageContent::Blocks(blocks) => blocks
            .iter()
            .filter_map(|block| block.to_visible_text())
            .filter(|text| !text.is_empty())
            .collect::<Vec<_>>()
            .join("\n\n"),
    }
}

/// Upstream `modelMessageContentToTokenEstimateText` (differs from visible
/// projection only by keeping reasoning blocks).
pub fn model_message_content_to_token_estimate_text(content: &MessageContent) -> String {
    match content {
        MessageContent::Text(text) => text.clone(),
        MessageContent::Blocks(blocks) => blocks
            .iter()
            .map(|block| block.to_token_estimate_text())
            .filter(|text| !text.is_empty())
            .collect::<Vec<_>>()
            .join("\n\n"),
    }
}

/// Upstream `ModelToolCall`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ModelToolCall {
    pub id: String,
    pub name: String,
    #[serde(default)]
    pub input: Value,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub provider_executed: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub block_index: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub provider_replay: Option<Value>,
}

impl ModelToolCall {
    pub fn new(id: impl Into<String>, name: impl Into<String>, input: Value) -> Self {
        Self {
            id: id.into(),
            name: name.into(),
            input,
            provider_executed: None,
            block_index: None,
            provider_replay: None,
        }
    }
}

/// Upstream `ModelInputMessage`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ModelInputMessage {
    pub role: ModelRole,
    pub content: MessageContent,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cache_control: Option<ModelCacheControl>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tool_calls: Option<Vec<ModelToolCall>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tool_call_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tool_name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub is_error: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub provider_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub model_id: Option<String>,
    #[serde(default, skip_serializing_if = "is_false")]
    pub signed_reasoning_reset: bool,
}

fn is_false(value: &bool) -> bool {
    !*value
}

impl ModelInputMessage {
    fn base(role: ModelRole, content: MessageContent) -> Self {
        Self {
            role,
            content,
            cache_control: None,
            tool_calls: None,
            tool_call_id: None,
            tool_name: None,
            is_error: None,
            provider_id: None,
            model_id: None,
            signed_reasoning_reset: false,
        }
    }

    pub fn system(content: impl Into<MessageContent>) -> Self {
        Self::base(ModelRole::System, content.into())
    }

    pub fn user(content: impl Into<MessageContent>) -> Self {
        Self::base(ModelRole::User, content.into())
    }

    pub fn assistant(content: impl Into<MessageContent>) -> Self {
        Self::base(ModelRole::Assistant, content.into())
    }

    pub fn assistant_with_tool_calls(
        content: impl Into<MessageContent>,
        tool_calls: Vec<ModelToolCall>,
    ) -> Self {
        let mut message = Self::base(ModelRole::Assistant, content.into());
        message.tool_calls = Some(tool_calls);
        message
    }

    pub fn tool(
        content: impl Into<MessageContent>,
        tool_call_id: impl Into<String>,
        tool_name: impl Into<String>,
    ) -> Self {
        let mut message = Self::base(ModelRole::Tool, content.into());
        message.tool_call_id = Some(tool_call_id.into());
        message.tool_name = Some(tool_name.into());
        message
    }

    pub fn with_cache_control(mut self, cache_control: ModelCacheControl) -> Self {
        self.cache_control = Some(cache_control);
        self
    }

    pub fn with_is_error(mut self, is_error: bool) -> Self {
        self.is_error = Some(is_error);
        self
    }

    pub fn text(&self) -> String {
        model_message_content_to_text(&self.content)
    }
}

/// Upstream `ModelToolSideEffectScope`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum ToolSideEffectScope {
    None,
    Workspace,
    Git,
    Network,
    System,
    Session,
    UserInteraction,
}

impl ToolSideEffectScope {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::None => "none",
            Self::Workspace => "workspace",
            Self::Git => "git",
            Self::Network => "network",
            Self::System => "system",
            Self::Session => "session",
            Self::UserInteraction => "userInteraction",
        }
    }
}

impl fmt::Display for ToolSideEffectScope {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RiskLevel {
    Low,
    Medium,
    High,
    Critical,
}

impl RiskLevel {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Low => "low",
            Self::Medium => "medium",
            Self::High => "high",
            Self::Critical => "critical",
        }
    }
}

impl fmt::Display for RiskLevel {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Upstream `CollaborationMode`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum CollaborationMode {
    Plan,
    #[default]
    Build,
    Edit,
    Yolo,
    Guarded,
    Auto,
}

impl CollaborationMode {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Plan => "plan",
            Self::Build => "build",
            Self::Edit => "edit",
            Self::Yolo => "yolo",
            Self::Guarded => "guarded",
            Self::Auto => "auto",
        }
    }
}

impl fmt::Display for CollaborationMode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub enum ToolPermissionPatternSource {
    #[default]
    None,
    ToolName,
    Input,
    Path,
    Command,
    Network,
    Custom,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum ToolPermissionDenyPriority {
    BeforeAsk,
    AfterStaticAllow,
}

/// Upstream `ToolPermissionSpec`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ToolPermissionSpec {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub confirmation_handled_by_tool: Option<bool>,
    pub permission: String,
    pub reason: String,
    pub risk_level: RiskLevel,
    pub side_effect_scope: ToolSideEffectScope,
    pub needs_approval: bool,
    #[serde(default)]
    pub pattern_sources: Vec<ToolPermissionPatternSource>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub always_allow_pattern_sources: Option<Vec<ToolPermissionPatternSource>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub deny_priority: Option<ToolPermissionDenyPriority>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub always_ask: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ask_options: Option<Value>,
}

impl ToolPermissionSpec {
    pub fn simple(
        permission: impl Into<String>,
        reason: impl Into<String>,
        risk_level: RiskLevel,
        side_effect_scope: ToolSideEffectScope,
        needs_approval: bool,
    ) -> Self {
        Self {
            confirmation_handled_by_tool: None,
            permission: permission.into(),
            reason: reason.into(),
            risk_level,
            side_effect_scope,
            needs_approval,
            pattern_sources: Vec::new(),
            always_allow_pattern_sources: None,
            deny_priority: None,
            always_ask: None,
            ask_options: None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProviderNativeToolSpec {
    pub logical_name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub args: Option<Value>,
    #[serde(flatten)]
    pub extra: serde_json::Map<String, Value>,
}

fn default_input_schema() -> Value {
    serde_json::json!({ "type": "object", "properties": {} })
}

/// Upstream `ModelToolContract` (provider-facing tool declaration plus
/// permission metadata used to build approval requests).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ModelToolContract {
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    #[serde(default = "default_input_schema")]
    pub input_schema: Value,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output_schema: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub capability: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub execution_mode: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider_native: Option<ProviderNativeToolSpec>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub defer_loading: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub strict: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub read_only: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub destructive: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub concurrent_safe: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub requires_user_interaction: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_output_bytes: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timeout_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub needs_approval: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub side_effect_scope: Option<ToolSideEffectScope>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub permission: Option<ToolPermissionSpec>,
}

impl ModelToolContract {
    pub fn simple(
        name: impl Into<String>,
        description: impl Into<String>,
        input_schema: Value,
    ) -> Self {
        Self {
            name: name.into(),
            description: Some(description.into()),
            input_schema,
            output_schema: None,
            capability: None,
            execution_mode: None,
            provider_native: None,
            defer_loading: None,
            strict: None,
            read_only: None,
            destructive: None,
            concurrent_safe: None,
            requires_user_interaction: None,
            max_output_bytes: None,
            timeout_ms: None,
            needs_approval: None,
            side_effect_scope: None,
            permission: None,
        }
    }
}

/// Upstream `ModelServerToolUsage`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ModelServerToolUsage {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub web_search_requests: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub web_fetch_requests: Option<u64>,
}

/// Upstream `ModelUsage`. `input_tokens` is the provider-normalized total
/// input (cache read/write already included when the provider reports so).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ModelUsage {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub input_tokens: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub output_tokens: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub total_tokens: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cache_read_tokens: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cache_write_tokens: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reasoning_tokens: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub server_tool_use: Option<ModelServerToolUsage>,
}

impl ModelUsage {
    pub fn has_usage(usage: Option<&Self>) -> bool {
        let Some(usage) = usage else {
            return false;
        };
        usage.input_tokens.is_some()
            || usage.output_tokens.is_some()
            || usage.total_tokens.is_some()
            || usage.cache_read_tokens.is_some()
            || usage.cache_write_tokens.is_some()
            || usage.reasoning_tokens.is_some()
            || usage.server_tool_use.as_ref().is_some_and(|server| {
                server.web_search_requests.is_some() || server.web_fetch_requests.is_some()
            })
    }

    /// Upstream `getModelUsageTotalTokens`.
    pub fn total_tokens_value(&self) -> u64 {
        let input = self
            .input_tokens
            .unwrap_or(self.cache_read_tokens.unwrap_or(0) + self.cache_write_tokens.unwrap_or(0));
        self.total_tokens
            .unwrap_or(input + self.output_tokens.unwrap_or(0))
    }

    fn positive(value: Option<u64>) -> Option<u64> {
        value.filter(|value| *value > 0)
    }

    /// Upstream `getModelUsageInputWindowTokens`.
    pub fn input_window_tokens(&self) -> Option<u64> {
        if let Some(input) = Self::positive(self.input_tokens) {
            return Some(input);
        }
        if let Some(total) = Self::positive(self.total_tokens) {
            let output = self.output_tokens.unwrap_or(0);
            return Some(total.saturating_sub(output));
        }
        let cache = self.cache_read_tokens.unwrap_or(0) + self.cache_write_tokens.unwrap_or(0);
        (cache > 0).then_some(cache)
    }

    /// Upstream `getModelUsageContextTokens`.
    pub fn context_tokens(&self) -> Option<u64> {
        let input = self.input_window_tokens();
        let output = self.output_tokens.unwrap_or(0);
        let context = input.unwrap_or(0) + output;
        if context > 0 {
            return Some(context);
        }
        self.total_tokens.filter(|value| *value > 0)
    }

    /// Merge partial streaming usage updates: later `Some` values replace.
    pub fn merge_from(&mut self, update: &ModelUsage) {
        if update.input_tokens.is_some() {
            self.input_tokens = update.input_tokens;
        }
        if update.output_tokens.is_some() {
            self.output_tokens = update.output_tokens;
        }
        if update.total_tokens.is_some() {
            self.total_tokens = update.total_tokens;
        }
        if update.cache_read_tokens.is_some() {
            self.cache_read_tokens = update.cache_read_tokens;
        }
        if update.cache_write_tokens.is_some() {
            self.cache_write_tokens = update.cache_write_tokens;
        }
        if update.reasoning_tokens.is_some() {
            self.reasoning_tokens = update.reasoning_tokens;
        }
        if let Some(server) = &update.server_tool_use {
            let target = self.server_tool_use.get_or_insert_with(Default::default);
            if server.web_search_requests.is_some() {
                target.web_search_requests = server.web_search_requests;
            }
            if server.web_fetch_requests.is_some() {
                target.web_fetch_requests = server.web_fetch_requests;
            }
        }
    }
}

/// Upstream `ModelUsageSummary`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ModelUsageSummary {
    pub source: String,
    pub model_request_count: u64,
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub total_tokens: u64,
    pub cache_read_tokens: u64,
    pub cache_write_tokens: u64,
    pub reasoning_tokens: u64,
    pub web_search_requests: u64,
    pub web_fetch_requests: u64,
}

impl ModelUsageSummary {
    pub fn empty() -> Self {
        Self {
            source: "provider".to_string(),
            model_request_count: 0,
            input_tokens: 0,
            output_tokens: 0,
            total_tokens: 0,
            cache_read_tokens: 0,
            cache_write_tokens: 0,
            reasoning_tokens: 0,
            web_search_requests: 0,
            web_fetch_requests: 0,
        }
    }
}

/// Upstream `createModelUsageSummary`.
pub fn create_model_usage_summary(usages: &[ModelUsage]) -> Option<ModelUsageSummary> {
    let real: Vec<&ModelUsage> = usages
        .iter()
        .filter(|usage| ModelUsage::has_usage(Some(usage)))
        .collect();
    if real.is_empty() {
        return None;
    }
    let mut summary = ModelUsageSummary::empty();
    for usage in real {
        summary.model_request_count += 1;
        summary.input_tokens += usage.input_tokens.unwrap_or(0);
        summary.output_tokens += usage.output_tokens.unwrap_or(0);
        summary.total_tokens += usage.total_tokens_value();
        summary.cache_read_tokens += usage.cache_read_tokens.unwrap_or(0);
        summary.cache_write_tokens += usage.cache_write_tokens.unwrap_or(0);
        summary.reasoning_tokens += usage.reasoning_tokens.unwrap_or(0);
        if let Some(server) = &usage.server_tool_use {
            summary.web_fetch_requests += server.web_fetch_requests.unwrap_or(0);
            summary.web_search_requests += server.web_search_requests.unwrap_or(0);
        }
    }
    Some(summary)
}

/// Event-level usage shape from `contracts/src/events/session.events.ts`
/// (`TokenUsage`).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TokenUsage {
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub total_tokens: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cache_tokens: Option<u64>,
}

impl From<&ModelUsage> for TokenUsage {
    fn from(usage: &ModelUsage) -> Self {
        let input = usage.input_tokens.unwrap_or(
            usage.cache_read_tokens.unwrap_or(0) + usage.cache_write_tokens.unwrap_or(0),
        );
        let output = usage.output_tokens.unwrap_or(0);
        let cache = usage.cache_read_tokens.unwrap_or(0) + usage.cache_write_tokens.unwrap_or(0);
        Self {
            input_tokens: input,
            output_tokens: output,
            total_tokens: usage.total_tokens_value(),
            cache_tokens: (cache > 0).then_some(cache),
        }
    }
}

/// Upstream `ModelTextContentBlock`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TextContentBlock {
    pub text: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub block_index: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub provider_replay: Option<Value>,
}

/// Upstream `ModelReasoningContentBlock`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ReasoningContentBlock {
    pub text: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub provider_options: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub block_index: Option<u32>,
}

/// Upstream `ModelSource`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ModelSource {
    #[serde(rename = "type")]
    pub kind: String,
    pub source_type: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub media_type: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub filename: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub provider_metadata: Option<Value>,
}

/// Upstream `ModelTextResult`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ModelTextResult {
    pub text: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub text_blocks: Option<Vec<TextContentBlock>>,
    pub finish_reason: String,
    #[serde(default)]
    pub usage: ModelUsage,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning: Option<Vec<ReasoningContentBlock>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_calls: Option<Vec<ModelToolCall>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sources: Option<Vec<ModelSource>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider_metadata: Option<Value>,
    #[serde(default, skip_serializing_if = "is_false")]
    pub signed_reasoning_reset: bool,
}

/// Timestamp helper used by events.
pub fn now_utc() -> DateTime<Utc> {
    Utc::now()
}

/// Upstream `RuntimeInputPresentation` (`contracts/src/interfaces/runtime-input-presentation.ts`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RuntimeInputPresentation {
    UserSteer,
    CoordinatorSteer,
    CoordinatorInput,
    SubagentReplySteer,
    SubagentReply,
    TaskNotificationSteer,
    TaskNotification,
}
