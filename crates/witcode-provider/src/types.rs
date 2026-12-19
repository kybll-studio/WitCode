//! Protocol-neutral provider types mirroring the upstream `@witcode/contracts`
//! model contracts and `@witcode/provider` config enums.

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::error::LlmError;
use crate::usage::ModelUsage;

/// Supported provider API protocols. Wire names are the same kebab-case
/// strings used by the upstream provider configuration.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub enum ApiType {
    #[serde(rename = "anthropic-messages")]
    AnthropicMessages,
    #[serde(rename = "openai-chat-completions")]
    OpenAiChatCompletions,
    #[serde(rename = "openai-responses")]
    OpenAiResponses,
    #[serde(rename = "google-interactions")]
    GoogleInteractions,
    #[serde(rename = "google-generative-ai")]
    GoogleGenerativeAi,
}

impl ApiType {
    pub const ALL: [ApiType; 5] = [
        ApiType::AnthropicMessages,
        ApiType::OpenAiChatCompletions,
        ApiType::OpenAiResponses,
        ApiType::GoogleInteractions,
        ApiType::GoogleGenerativeAi,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            ApiType::AnthropicMessages => "anthropic-messages",
            ApiType::OpenAiChatCompletions => "openai-chat-completions",
            ApiType::OpenAiResponses => "openai-responses",
            ApiType::GoogleInteractions => "google-interactions",
            ApiType::GoogleGenerativeAi => "google-generative-ai",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "anthropic-messages" => Some(ApiType::AnthropicMessages),
            "openai-chat-completions" => Some(ApiType::OpenAiChatCompletions),
            "openai-responses" => Some(ApiType::OpenAiResponses),
            "google-interactions" => Some(ApiType::GoogleInteractions),
            "google-generative-ai" => Some(ApiType::GoogleGenerativeAi),
            _ => None,
        }
    }
}

impl std::fmt::Display for ApiType {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

impl std::str::FromStr for ApiType {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        ApiType::parse(s).ok_or_else(|| format!("unsupported provider API type: {s}"))
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ProviderGroup {
    StandardPersonal,
    ZaiFamily,
    BigmodelFamily,
}

impl ProviderGroup {
    pub fn as_str(self) -> &'static str {
        match self {
            ProviderGroup::StandardPersonal => "standard-personal",
            ProviderGroup::ZaiFamily => "zai-family",
            ProviderGroup::BigmodelFamily => "bigmodel-family",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ZhipuAccountMode {
    StartPlan,
    IndividualCodingPlan,
    TeamCodingPlan,
    #[serde(rename = "off-peak")]
    Offpeak,
    Highspeed,
}

impl ZhipuAccountMode {
    pub fn as_str(self) -> &'static str {
        match self {
            ZhipuAccountMode::StartPlan => "start-plan",
            ZhipuAccountMode::IndividualCodingPlan => "individual-coding-plan",
            ZhipuAccountMode::TeamCodingPlan => "team-coding-plan",
            ZhipuAccountMode::Offpeak => "off-peak",
            ZhipuAccountMode::Highspeed => "highspeed",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ProviderVisibility {
    Visible,
    Hidden,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "kebab-case")]
pub enum ProviderLogo {
    Builtin { key: String },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ModelRole {
    System,
    User,
    Assistant,
    Tool,
    /// Some OpenAI-compatible gateways accept the developer role. The core
    /// contract only emits system/user/assistant/tool, so this is accepted on
    /// deserialization and projected as a system message by the protocols.
    Developer,
}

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

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AttachmentRef {
    pub id: String,
    pub kind: String,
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

/// Provider-neutral message content block. Matches the `type`-tagged union in
/// the upstream model contract (camelCase field names).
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
        ContentBlock::Text {
            text: text.into(),
            block_index: None,
            provider_replay: None,
        }
    }

    pub fn reasoning(text: impl Into<String>, provider_options: Option<Value>) -> Self {
        ContentBlock::Reasoning {
            text: text.into(),
            provider_options,
            block_index: None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum MessageContent {
    Text(String),
    Blocks(Vec<ContentBlock>),
}

impl From<&str> for MessageContent {
    fn from(value: &str) -> Self {
        MessageContent::Text(value.to_string())
    }
}

impl From<String> for MessageContent {
    fn from(value: String) -> Self {
        MessageContent::Text(value)
    }
}

impl From<Vec<ContentBlock>> for MessageContent {
    fn from(value: Vec<ContentBlock>) -> Self {
        MessageContent::Blocks(value)
    }
}

impl MessageContent {
    pub fn as_text(&self) -> Option<&str> {
        match self {
            MessageContent::Text(text) => Some(text),
            MessageContent::Blocks(_) => None,
        }
    }

    pub fn blocks(&self) -> Vec<ContentBlock> {
        match self {
            MessageContent::Text(text) => vec![ContentBlock::text(text.clone())],
            MessageContent::Blocks(blocks) => blocks.clone(),
        }
    }
}

/// Matches upstream `modelMessageContentToText`: text blocks join with a blank
/// line, reasoning is omitted, media becomes a stable placeholder.
pub fn model_message_content_to_text(content: &MessageContent) -> String {
    match content {
        MessageContent::Text(text) => text.clone(),
        MessageContent::Blocks(blocks) => blocks
            .iter()
            .filter_map(content_block_to_text)
            .filter(|text| !text.is_empty())
            .collect::<Vec<_>>()
            .join("\n\n"),
    }
}

pub fn content_block_to_text(block: &ContentBlock) -> Option<String> {
    match block {
        ContentBlock::Text { text, .. } => Some(text.clone()),
        ContentBlock::Reasoning { .. } => Some(String::new()),
        ContentBlock::ToolReference { tool_name } => Some(tool_name.clone()),
        ContentBlock::Image {
            media_type, source, ..
        } => Some(attachment_placeholder(media_type, source.as_ref())),
        ContentBlock::Video {
            media_type, source, ..
        } => Some(attachment_placeholder(media_type, source.as_ref())),
        ContentBlock::File {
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
                media_type,
                placeholder.as_deref(),
            ))
        }
        ContentBlock::ResourceLink { uri, name, title } => Some(format!(
            "[Resource: {}]",
            title.as_deref().or(name.as_deref()).unwrap_or(uri)
        )),
    }
}

fn attachment_placeholder(media_type: &str, source: Option<&AttachmentRef>) -> String {
    attachment_placeholder_with_name(media_type, source.and_then(|s| s.placeholder.as_deref()))
}

fn attachment_placeholder_with_name(media_type: &str, name: Option<&str>) -> String {
    match name.filter(|name| !name.is_empty()) {
        Some(name) => format!("[Attached {media_type}: {name}]"),
        None => format!("[Attached {media_type}]"),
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
    pub fn user(content: impl Into<MessageContent>) -> Self {
        Self {
            role: ModelRole::User,
            content: content.into(),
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
        Self {
            role: ModelRole::System,
            content: content.into(),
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

    pub fn assistant(content: impl Into<MessageContent>) -> Self {
        Self {
            role: ModelRole::Assistant,
            content: content.into(),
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

    pub fn tool(
        content: impl Into<MessageContent>,
        tool_call_id: impl Into<String>,
        tool_name: impl Into<String>,
    ) -> Self {
        Self {
            role: ModelRole::Tool,
            content: content.into(),
            cache_control: None,
            tool_calls: None,
            tool_call_id: Some(tool_call_id.into()),
            tool_name: Some(tool_name.into()),
            is_error: None,
            provider_id: None,
            model_id: None,
            signed_reasoning_reset: false,
        }
    }
}

/// Upstream `ProviderNativeToolSpec` (only the fields the provider adapter
/// consumes are modelled).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProviderNativeToolSpec {
    pub logical_name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub args: Option<Value>,
    #[serde(flatten)]
    pub extra: serde_json::Map<String, Value>,
}

/// Upstream `ModelToolContract`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ModelToolContract {
    pub name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    #[serde(default = "default_input_schema")]
    pub input_schema: Value,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub output_schema: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub strict: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub capability: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub execution_mode: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub provider_native: Option<ProviderNativeToolSpec>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub defer_loading: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub read_only: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub destructive: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub concurrent_safe: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub requires_user_interaction: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_output_bytes: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub timeout_ms: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub needs_approval: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub side_effect_scope: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub permission: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub result_budget: Option<Value>,
}

fn default_input_schema() -> Value {
    // `zod`/JSON-schema defaults: an unspecified object schema. The upstream
    // contract requires inputSchema; keeping an empty object schema keeps the
    // wire shape valid for hand-built requests.
    serde_json::json!({ "type": "object", "properties": {} })
}

/// Upstream `ModelToolChoice`: `"auto" | "none" | "required" | {type:"tool", toolName}`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum ModelToolChoice {
    Mode(ModelToolChoiceMode),
    Specific(ModelToolChoiceTool),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ModelToolChoiceMode {
    Auto,
    None,
    Required,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ModelToolChoiceTool {
    #[serde(rename = "type")]
    pub choice_type: ModelToolChoiceToolType,
    pub tool_name: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ModelToolChoiceToolType {
    Tool,
}

impl ModelToolChoice {
    pub fn auto() -> Self {
        ModelToolChoice::Mode(ModelToolChoiceMode::Auto)
    }
    pub fn none() -> Self {
        ModelToolChoice::Mode(ModelToolChoiceMode::None)
    }
    pub fn required() -> Self {
        ModelToolChoice::Mode(ModelToolChoiceMode::Required)
    }
    pub fn tool(name: impl Into<String>) -> Self {
        ModelToolChoice::Specific(ModelToolChoiceTool {
            choice_type: ModelToolChoiceToolType::Tool,
            tool_name: name.into(),
        })
    }
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ModelOptions {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reasoning_level: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_output_tokens: Option<u32>,
}

/// Protocol-neutral chat request passed to the request builder/client.
/// Mirrors `ModelTextRequest` plus the streaming toggle.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ChatRequest {
    pub model: String,
    pub messages: Vec<ModelInputMessage>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tools: Vec<ModelToolContract>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tool_choice: Option<ModelToolChoice>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub temperature: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_output_tokens: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub top_p: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub top_k: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub presence_penalty: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub frequency_penalty: Option<f64>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub stop_sequences: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub seed: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub response_json_schema: Option<Value>,
    #[serde(default)]
    pub options: ModelOptions,
    #[serde(default = "default_stream_true")]
    pub stream: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub request_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub trace_id: Option<String>,
}

fn default_stream_true() -> bool {
    true
}

impl Default for ChatRequest {
    fn default() -> Self {
        Self {
            model: String::new(),
            messages: Vec::new(),
            tools: Vec::new(),
            tool_choice: None,
            temperature: None,
            max_output_tokens: None,
            top_p: None,
            top_k: None,
            presence_penalty: None,
            frequency_penalty: None,
            stop_sequences: Vec::new(),
            seed: None,
            response_json_schema: None,
            options: ModelOptions::default(),
            stream: true,
            session_id: None,
            request_id: None,
            trace_id: None,
        }
    }
}

impl ChatRequest {
    pub fn new(model: impl Into<String>, messages: Vec<ModelInputMessage>) -> Self {
        Self {
            model: model.into(),
            messages,
            ..Self::default()
        }
    }
}

/// Cumulative state for one streamed tool call. Protocol parsers emit
/// `ToolCallDelta` chunks and finalize through this helper.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ToolCallDelta {
    #[serde(default)]
    pub index: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub arguments_delta: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub provider_executed: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub provider_replay: Option<Value>,
}

/// Upstream `ModelTextContentBlock`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TextContentBlock {
    #[serde(rename = "type")]
    pub block_type: String,
    pub text: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub block_index: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub provider_replay: Option<Value>,
}

impl TextContentBlock {
    pub fn new(text: impl Into<String>, block_index: Option<u32>) -> Self {
        Self {
            block_type: "text".to_string(),
            text: text.into(),
            block_index,
            provider_replay: None,
        }
    }
}

/// Upstream `ModelReasoningContentBlock`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ReasoningContentBlock {
    #[serde(rename = "type")]
    pub block_type: String,
    pub text: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub provider_options: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub block_index: Option<u32>,
}

impl ReasoningContentBlock {
    pub fn new(text: impl Into<String>, provider_options: Option<Value>) -> Self {
        Self {
            block_type: "reasoning".to_string(),
            text: text.into(),
            provider_options,
            block_index: None,
        }
    }
}

/// Upstream `ModelToolResult`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ModelToolResult {
    pub id: String,
    pub name: String,
    #[serde(default)]
    pub input: Value,
    pub output: Value,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub provider_executed: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub provider_metadata: Option<Value>,
}

/// Upstream `ModelSource`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ModelSource {
    #[serde(rename = "type")]
    pub source_kind: String,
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

/// Upstream `ModelTextResult` / non-streaming chat response.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ChatResponse {
    pub text: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub text_blocks: Option<Vec<TextContentBlock>>,
    pub finish_reason: String,
    pub usage: ModelUsage,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reasoning: Option<Vec<ReasoningContentBlock>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tool_calls: Option<Vec<ModelToolCall>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tool_results: Option<Vec<ModelToolResult>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sources: Option<Vec<ModelSource>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub provider_metadata: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub signed_reasoning_reset: Option<bool>,
}

impl ChatResponse {
    pub fn simple(
        text: impl Into<String>,
        finish_reason: impl Into<String>,
        usage: ModelUsage,
    ) -> Self {
        Self {
            text: text.into(),
            text_blocks: None,
            finish_reason: finish_reason.into(),
            usage,
            reasoning: None,
            tool_calls: None,
            tool_results: None,
            sources: None,
            provider_metadata: None,
            signed_reasoning_reset: None,
        }
    }
}

/// Upstream `ModelStreamEvent` (camelCase fields, `type` tag = snake_case).
/// Variants carry exactly the fields the adapter surfaces to callers.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(
    tag = "type",
    rename_all = "snake_case",
    rename_all_fields = "camelCase"
)]
pub enum StreamEvent {
    Start,
    CompactStreamBoundary {
        boundary: String,
    },
    TextStart {
        id: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        provider_replay: Option<Value>,
    },
    TextDelta {
        #[serde(skip_serializing_if = "Option::is_none")]
        id: Option<String>,
        text: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        provider_replay: Option<Value>,
    },
    TextEnd {
        id: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        provider_replay: Option<Value>,
    },
    ReasoningStart {
        id: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        provider_metadata: Option<Value>,
    },
    ReasoningDelta {
        #[serde(skip_serializing_if = "Option::is_none")]
        id: Option<String>,
        text: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        provider_metadata: Option<Value>,
    },
    ReasoningEnd {
        id: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        provider_metadata: Option<Value>,
    },
    ToolInputStart {
        id: String,
        tool_name: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        provider_executed: Option<bool>,
    },
    ToolInputDelta {
        id: String,
        delta: String,
    },
    ToolInputEnd {
        id: String,
    },
    ToolCall {
        tool_call: ModelToolCall,
    },
    ProviderToolResult {
        tool_call_id: String,
        tool_name: String,
        output: Value,
        is_error: bool,
    },
    Finish {
        finish_reason: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        provider_metadata: Option<Value>,
        usage: ModelUsage,
        #[serde(skip_serializing_if = "Option::is_none")]
        signed_reasoning_reset: Option<bool>,
    },
    Error {
        error: LlmError,
    },
}

impl StreamEvent {
    pub fn text_start(id: impl Into<String>) -> Self {
        StreamEvent::TextStart {
            id: id.into(),
            provider_replay: None,
        }
    }

    pub fn text_delta(id: impl Into<String>, text: impl Into<String>) -> Self {
        StreamEvent::TextDelta {
            id: Some(id.into()),
            text: text.into(),
            provider_replay: None,
        }
    }

    pub fn text_end(id: impl Into<String>) -> Self {
        StreamEvent::TextEnd {
            id: id.into(),
            provider_replay: None,
        }
    }

    pub fn reasoning_start(id: impl Into<String>) -> Self {
        StreamEvent::ReasoningStart {
            id: id.into(),
            provider_metadata: None,
        }
    }

    pub fn reasoning_delta(id: impl Into<String>, text: impl Into<String>) -> Self {
        StreamEvent::ReasoningDelta {
            id: Some(id.into()),
            text: text.into(),
            provider_metadata: None,
        }
    }

    pub fn reasoning_end(id: impl Into<String>) -> Self {
        StreamEvent::ReasoningEnd {
            id: id.into(),
            provider_metadata: None,
        }
    }

    pub fn tool_input_start(
        id: impl Into<String>,
        tool_name: impl Into<String>,
        provider_executed: Option<bool>,
    ) -> Self {
        StreamEvent::ToolInputStart {
            id: id.into(),
            tool_name: tool_name.into(),
            provider_executed,
        }
    }

    pub fn tool_input_delta(id: impl Into<String>, delta: impl Into<String>) -> Self {
        StreamEvent::ToolInputDelta {
            id: id.into(),
            delta: delta.into(),
        }
    }

    pub fn tool_input_end(id: impl Into<String>) -> Self {
        StreamEvent::ToolInputEnd { id: id.into() }
    }

    pub fn tool_call(tool_call: ModelToolCall) -> Self {
        StreamEvent::ToolCall { tool_call }
    }

    pub fn finish(
        finish_reason: impl Into<String>,
        provider_metadata: Option<Value>,
        usage: ModelUsage,
    ) -> Self {
        StreamEvent::Finish {
            finish_reason: finish_reason.into(),
            provider_metadata,
            usage,
            signed_reasoning_reset: None,
        }
    }
}

/// Normalize a parsed tool-input JSON string the way the upstream adapter
/// does: blank -> `{}`, non-object JSON is preserved, invalid JSON falls back
/// to `{}` (with a warning), and JSON `null` becomes `{}`.
pub fn normalize_model_tool_input(input: Value, tool_name: Option<&str>) -> Value {
    let value = match input {
        Value::Null => {
            tracing::warn!(tool_name = ?tool_name, "Model tool input was null; recovered as empty object");
            return Value::Object(serde_json::Map::new());
        }
        Value::String(text) => {
            let stripped = text.strip_prefix('\u{FEFF}').unwrap_or(&text);
            if stripped.trim().is_empty() {
                return Value::Object(serde_json::Map::new());
            }
            match serde_json::from_str::<Value>(stripped) {
                Ok(Value::Null) => {
                    tracing::warn!(
                        tool_name = ?tool_name,
                        "Model tool input JSON was null; recovered as empty object"
                    );
                    return Value::Object(serde_json::Map::new());
                }
                Ok(parsed) => parsed,
                Err(error) => {
                    tracing::warn!(
                        tool_name = ?tool_name,
                        %error,
                        input_length = text.len(),
                        "Model tool input JSON could not be parsed; using empty object"
                    );
                    return Value::Object(serde_json::Map::new());
                }
            }
        }
        other => other,
    };
    value
}

/// Normalize a model-emitted tool name. Mirrors upstream
/// `normalizeModelToolName`: trims; empty names remain valid for client
/// executed calls with a closeable call id, and otherwise fail closed.
pub fn normalize_model_tool_name(
    value: &str,
    provider_executed: Option<bool>,
    tool_call_id: Option<&str>,
) -> Result<String, LlmError> {
    let trimmed = value.trim();
    if !trimmed.is_empty() {
        return Ok(trimmed.to_string());
    }
    let has_closeable_id = tool_call_id
        .map(|id| !id.trim().is_empty())
        .unwrap_or(false);
    if provider_executed != Some(true) && has_closeable_id {
        return Ok(String::new());
    }
    Err(LlmError::invalid_model_response(
        "Model returned an invalid tool call: tool name is empty.",
    ))
}

/// Project an empty tool name onto the provider wire. Anthropic keeps the raw
/// empty name; other protocols send the stable `empty_tool_name` placeholder.
pub fn project_tool_name_for_api(tool_name: &str, api_type: ApiType) -> String {
    if !tool_name.trim().is_empty() {
        return tool_name.to_string();
    }
    match api_type {
        ApiType::AnthropicMessages => tool_name.to_string(),
        _ => "empty_tool_name".to_string(),
    }
}

/// Parse a `data:` URL into `(media_type, base64_data)`. Returns `None` for
/// empty or malformed data URLs, matching the adapter's fail-closed media path.
pub fn data_url_to_data_content(data_url: &str) -> Option<(String, String)> {
    let (meta, data) = data_url.strip_prefix("data:")?.split_once(',')?;
    let media_type = meta.split(';').next().unwrap_or("").trim();
    if media_type.is_empty() || data.trim().is_empty() {
        return None;
    }
    if !meta.to_ascii_lowercase().contains(";base64") {
        return None;
    }
    Some((media_type.to_string(), data.to_string()))
}

/// Tool-result structured content helpers used by the media projection.
pub fn tool_result_has_video_media(content: &MessageContent) -> bool {
    match content {
        MessageContent::Text(_) => false,
        MessageContent::Blocks(blocks) => blocks.iter().any(|block| match block {
            ContentBlock::Video { .. } => true,
            ContentBlock::File { media_type, .. } => {
                media_type.to_ascii_lowercase().starts_with("video/")
            }
            _ => false,
        }),
    }
}

/// Flatten structured tool-result content to text for protocols that require a
/// plain string tool output (`"error-text"` / `"text"`). Matches upstream
/// `toStructuredToolResultText` for common blocks.
pub fn structured_tool_result_text(content: &MessageContent) -> String {
    match content {
        MessageContent::Text(text) => text.clone(),
        MessageContent::Blocks(blocks) => blocks
            .iter()
            .filter_map(|block| match block {
                ContentBlock::Text { text, .. } => Some(text.clone()),
                ContentBlock::Image {
                    media_type, source, ..
                } => Some(format!(
                    "[Image: {}]",
                    source
                        .as_ref()
                        .and_then(|s| s.placeholder.clone())
                        .unwrap_or_else(|| media_type.clone())
                )),
                ContentBlock::Video {
                    media_type, source, ..
                } => Some(format!(
                    "[Video: {}]",
                    source
                        .as_ref()
                        .and_then(|s| s.placeholder.clone())
                        .unwrap_or_else(|| media_type.clone())
                )),
                ContentBlock::File {
                    media_type,
                    name,
                    text,
                    source,
                    ..
                } => {
                    if let Some(text) = text.as_deref().filter(|t| !t.is_empty()) {
                        return Some(text.to_string());
                    }
                    let label = name
                        .clone()
                        .or_else(|| source.as_ref().and_then(|s| s.placeholder.clone()))
                        .unwrap_or_else(|| media_type.clone());
                    Some(format!("[File: {label}]"))
                }
                ContentBlock::Reasoning { .. } => None,
                other => content_block_to_text(other),
            })
            .filter(|text| !text.is_empty())
            .collect::<Vec<_>>()
            .join("\n\n"),
    }
}

/// Normalize legacy reasoning-level aliases used by older sessions.
/// Mirrors known upstream migration values:
/// `minimal`/`none` -> `disabled` where supported, `xhigh`/`max` preserved.
pub fn migrate_legacy_reasoning_level(value: &str, supported: &[String]) -> Option<String> {
    let trimmed = value.trim();
    if trimmed.is_empty() {
        return None;
    }
    if supported.iter().any(|level| level == trimmed) {
        return Some(trimmed.to_string());
    }
    let candidates: &[&str] = match trimmed.to_ascii_lowercase().as_str() {
        "off" | "none" | "minimal" | "disable" | "disabled" => &["disabled", "none", "low"],
        "low" | "light" => &["low", "minimal", "medium"],
        "medium" | "med" | "default" => &["medium", "high"],
        "high" | "deep" => &["high", "max", "xhigh"],
        "xhigh" | "extra-high" => &["xhigh", "max", "high"],
        "max" | "maximum" => &["max", "high", "xhigh"],
        _ => &[],
    };
    candidates
        .iter()
        .find(|candidate| supported.iter().any(|level| level == *candidate))
        .map(|candidate| (*candidate).to_string())
}
