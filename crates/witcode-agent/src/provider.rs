//! Model provider abstraction and streaming event contract ported from
//! `contracts/src/model/index.ts`.

use crate::cancel::CancelToken;
use crate::error::CoreError;
use crate::types::{
    ModelInputMessage, ModelTextResult, ModelToolCall, ModelToolContract, ModelUsage,
};
use crate::BoxFuture;
use serde::{Deserialize, Serialize};
use serde_json::Value;

/// Provider request. Mirrors the runtime-facing subset of upstream
/// `ModelRequest` / `ModelTextRequest`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ModelRequest {
    pub provider_id: String,
    pub model_id: String,
    pub messages: Vec<ModelInputMessage>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tools: Vec<ModelToolContract>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub temperature: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_tokens: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub response_json_schema: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub metadata: Option<Value>,
}

impl ModelRequest {
    pub fn new(
        provider_id: impl Into<String>,
        model_id: impl Into<String>,
        messages: Vec<ModelInputMessage>,
    ) -> Self {
        Self {
            provider_id: provider_id.into(),
            model_id: model_id.into(),
            messages,
            tools: Vec::new(),
            temperature: None,
            max_tokens: None,
            response_json_schema: None,
            metadata: None,
        }
    }

    pub fn model_ref(&self) -> String {
        format!("{}/{}", self.provider_id, self.model_id)
    }
}

/// Upstream `ModelStreamEvent` (runtime stream events emitted while a model
/// response is produced; compact-only replay boundaries are omitted).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(
    tag = "type",
    rename_all = "snake_case",
    rename_all_fields = "camelCase"
)]
pub enum ModelStreamEvent {
    Start,
    TextStart {
        id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        provider_replay: Option<Value>,
    },
    TextDelta {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        id: Option<String>,
        text: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        provider_replay: Option<Value>,
    },
    TextEnd {
        id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        provider_replay: Option<Value>,
    },
    ReasoningStart {
        id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        provider_metadata: Option<Value>,
    },
    ReasoningDelta {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        id: Option<String>,
        text: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        provider_metadata: Option<Value>,
    },
    ReasoningEnd {
        id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        provider_metadata: Option<Value>,
    },
    ToolInputStart {
        id: String,
        tool_name: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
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
        #[serde(default, skip_serializing_if = "Option::is_none")]
        provider_metadata: Option<Value>,
        usage: ModelUsage,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        signed_reasoning_reset: Option<bool>,
    },
    Error {
        error: Value,
    },
}

/// Runtime context passed to a provider invocation: ids, cancellation and the
/// streaming delta callback that forwards `ModelStreamEvent`s to the runtime.
#[derive(Clone, Copy)]
pub struct ProviderCallContext<'a> {
    pub session_id: &'a str,
    pub turn_id: &'a str,
    pub trace_id: &'a str,
    pub cancel: &'a CancelToken,
    pub on_event: &'a (dyn Fn(ModelStreamEvent) + Send + Sync),
}

impl std::fmt::Debug for ProviderCallContext<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ProviderCallContext")
            .field("session_id", &self.session_id)
            .field("turn_id", &self.turn_id)
            .field("trace_id", &self.trace_id)
            .field("cancel", &self.cancel)
            .finish_non_exhaustive()
    }
}

/// Model provider injection point. Implementations consume the request, may
/// push streaming deltas through `ctx.on_event`, and return the final
/// normalized result. `witcode-provider` protocol parsers can be adapted here.
pub trait ModelProvider: Send + Sync {
    fn stream_text<'a>(
        &'a self,
        request: ModelRequest,
        ctx: ProviderCallContext<'a>,
    ) -> BoxFuture<'a, Result<ModelTextResult, CoreError>>;
}
