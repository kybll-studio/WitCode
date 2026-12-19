//! Protocol adapters for the five WitCode v4.2.0 model API types.
//!
//! Each adapter builds the exact wire request (auth, URL, headers, messages,
//! tools and option-map patch application) and parses both SSE streams and
//! non-streaming JSON responses into the protocol-neutral `StreamEvent` /
//! `ChatResponse` contracts.

mod anthropic;
mod common;
mod google_generative;
mod google_interactions;
mod openai_chat;
mod openai_responses;

use std::collections::BTreeMap;

use serde_json::Value;

use crate::config::ModelConfig;
use crate::error::LlmError;
use crate::sse::SseEvent;
use crate::types::{ApiType, ChatRequest, ChatResponse, ModelOptions, StreamEvent};

pub use anthropic::AnthropicParser;
pub use google_generative::GoogleGenerativeParser;
pub use google_interactions::GoogleInteractionsParser;
pub use openai_chat::OpenAiChatParser;
pub use openai_responses::OpenAiResponsesParser;

/// Request-time provider configuration and model capability/option specs.
/// Mirrors the information upstream binds into a model execution request.
#[derive(Debug, Clone)]
pub struct RequestContext {
    pub api_type: ApiType,
    pub model: String,
    pub provider_id: Option<String>,
    pub base_url: String,
    pub api_key: Option<String>,
    /// Configured provider headers (already free of derived auth headers).
    pub headers: BTreeMap<String, String>,
    pub model_config: ModelConfig,
    /// Effective validated model options.
    pub options: ModelOptions,
    pub session_id: Option<String>,
    pub request_id: Option<String>,
    pub trace_id: Option<String>,
}

impl RequestContext {
    pub fn new(
        api_type: ApiType,
        model: impl Into<String>,
        base_url: impl Into<String>,
        model_config: ModelConfig,
    ) -> Self {
        Self {
            api_type,
            model: model.into(),
            provider_id: None,
            base_url: base_url.into(),
            api_key: None,
            headers: BTreeMap::new(),
            model_config,
            options: ModelOptions::default(),
            session_id: None,
            request_id: None,
            trace_id: None,
        }
    }

    pub fn with_api_key(mut self, api_key: impl Into<String>) -> Self {
        self.api_key = Some(api_key.into());
        self
    }

    pub fn with_options(mut self, options: ModelOptions) -> Self {
        self.options = options;
        self
    }

    pub fn with_provider_id(mut self, provider_id: impl Into<String>) -> Self {
        self.provider_id = Some(provider_id.into());
        self
    }

    pub fn with_headers(mut self, headers: BTreeMap<String, String>) -> Self {
        self.headers = headers;
        self
    }

    pub fn with_session_id(mut self, session_id: impl Into<String>) -> Self {
        self.session_id = Some(session_id.into());
        self
    }
}

/// Final HTTP request shape produced by a protocol builder.
#[derive(Debug, Clone, PartialEq)]
pub struct PreparedRequest {
    pub url: String,
    pub headers: BTreeMap<String, String>,
    pub body: Value,
}

impl PreparedRequest {
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(key, _)| key.eq_ignore_ascii_case(name))
            .map(|(_, value)| value.as_str())
    }

    pub fn body_object(&self) -> Option<&serde_json::Map<String, Value>> {
        self.body.as_object()
    }
}

/// Build the protocol-specific HTTP request body, headers and URL.
/// Options are validated against the model specs and option maps are applied
/// in the upstream order (`reasoningLevel`, then `maxOutputTokens`).
pub fn build_request(
    ctx: &RequestContext,
    request: &ChatRequest,
) -> Result<PreparedRequest, LlmError> {
    match ctx.api_type {
        ApiType::AnthropicMessages => anthropic::build_request(ctx, request),
        ApiType::OpenAiChatCompletions => openai_chat::build_request(ctx, request),
        ApiType::OpenAiResponses => openai_responses::build_request(ctx, request),
        ApiType::GoogleGenerativeAi => google_generative::build_request(ctx, request),
        ApiType::GoogleInteractions => google_interactions::build_request(ctx, request),
    }
}

/// Protocol-specific incremental parser for SSE events, stream finalization
/// and non-streaming JSON responses.
#[derive(Debug)]
pub enum ProtocolParser {
    Anthropic(AnthropicParser),
    OpenAiChat(OpenAiChatParser),
    OpenAiResponses(OpenAiResponsesParser),
    GoogleGenerative(GoogleGenerativeParser),
    GoogleInteractions(GoogleInteractionsParser),
}

impl ProtocolParser {
    pub fn new(api_type: ApiType) -> Self {
        match api_type {
            ApiType::AnthropicMessages => ProtocolParser::Anthropic(AnthropicParser::new()),
            ApiType::OpenAiChatCompletions => ProtocolParser::OpenAiChat(OpenAiChatParser::new()),
            ApiType::OpenAiResponses => {
                ProtocolParser::OpenAiResponses(OpenAiResponsesParser::new())
            }
            ApiType::GoogleGenerativeAi => {
                ProtocolParser::GoogleGenerative(GoogleGenerativeParser::new())
            }
            ApiType::GoogleInteractions => {
                ProtocolParser::GoogleInteractions(GoogleInteractionsParser::new())
            }
        }
    }

    pub fn api_type(&self) -> ApiType {
        match self {
            ProtocolParser::Anthropic(_) => ApiType::AnthropicMessages,
            ProtocolParser::OpenAiChat(_) => ApiType::OpenAiChatCompletions,
            ProtocolParser::OpenAiResponses(_) => ApiType::OpenAiResponses,
            ProtocolParser::GoogleGenerative(_) => ApiType::GoogleGenerativeAi,
            ProtocolParser::GoogleInteractions(_) => ApiType::GoogleInteractions,
        }
    }

    /// Feed one decoded SSE event (already framed across chunks). `[DONE]`
    /// finalizes the stream and returns the terminal events.
    pub fn feed_sse(&mut self, event: &SseEvent) -> Result<Vec<StreamEvent>, LlmError> {
        if event.is_done() {
            return Ok(self.finalize_stream());
        }
        match self {
            ProtocolParser::Anthropic(parser) => parser.feed_event(event),
            ProtocolParser::OpenAiChat(parser) => parser.feed_event(event),
            ProtocolParser::OpenAiResponses(parser) => parser.feed_event(event),
            ProtocolParser::GoogleGenerative(parser) => parser.feed_event(event),
            ProtocolParser::GoogleInteractions(parser) => parser.feed_event(event),
        }
    }

    /// Flush at EOF (closes open blocks/tool calls and emits the Finish event
    /// once).
    pub fn finish(&mut self) -> Vec<StreamEvent> {
        self.finalize_stream()
    }

    fn finalize_stream(&mut self) -> Vec<StreamEvent> {
        match self {
            ProtocolParser::Anthropic(parser) => parser.finalize(),
            ProtocolParser::OpenAiChat(parser) => parser.finalize(),
            ProtocolParser::OpenAiResponses(parser) => parser.finalize(),
            ProtocolParser::GoogleGenerative(parser) => parser.finalize(),
            ProtocolParser::GoogleInteractions(parser) => parser.finalize(),
        }
    }

    /// Parse a non-streaming JSON response.
    pub fn parse_response_json(&mut self, value: &Value) -> Result<ChatResponse, LlmError> {
        match self {
            ProtocolParser::Anthropic(parser) => parser.parse_response(value),
            ProtocolParser::OpenAiChat(parser) => parser.parse_response(value),
            ProtocolParser::OpenAiResponses(parser) => parser.parse_response(value),
            ProtocolParser::GoogleGenerative(parser) => parser.parse_response(value),
            ProtocolParser::GoogleInteractions(parser) => parser.parse_response(value),
        }
    }
}
