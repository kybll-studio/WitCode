//! Adapter from `witcode-agent`'s `ModelProvider` trait to the real HTTP/SSE
//! `witcode-provider::ProviderClient`.
//!
//! The two crates define wire-compatible but distinct model types. Message and
//! tool-contract conversion is done through their shared JSON wire shapes
//! (this also proves serde compatibility); stream events and errors are mapped
//! explicitly because the payload shapes differ (`LlmError` vs `Value`, compact
//! boundary events, error codes).

use futures_util::StreamExt;
use serde_json::{json, Value};

use witcode_agent::error::{CoreError, CoreErrorType, ErrorAttribution};
use witcode_agent::provider::{ModelProvider, ModelRequest, ModelStreamEvent, ProviderCallContext};
use witcode_agent::types::{
    ModelInputMessage as AgentModelInputMessage, ModelServerToolUsage as AgentServerToolUsage,
    ModelTextResult, ModelToolCall as AgentModelToolCall,
    ModelToolContract as AgentModelToolContract, ModelUsage as AgentModelUsage,
};
use witcode_agent::BoxFuture;
use witcode_provider::{
    ChatRequest, LlmError, ModelInputMessage as ProviderModelInputMessage, ModelOptions,
    ModelToolCall as ProviderModelToolCall, ModelToolContract as ProviderModelToolContract,
    ModelUsage as ProviderModelUsage, ProviderClient, ProviderStream, StreamEvent,
};

/// Adapts a `witcode_provider::ProviderClient` to the agent runtime's
/// `ModelProvider` injection point.
#[derive(Debug, Clone)]
pub struct ProviderAdapter {
    client: ProviderClient,
    provider_id: String,
}

impl ProviderAdapter {
    pub fn new(client: ProviderClient) -> Self {
        let provider_id = client
            .provider_id
            .clone()
            .unwrap_or_else(|| "provider".to_string());
        Self {
            client,
            provider_id,
        }
    }

    pub fn client(&self) -> &ProviderClient {
        &self.client
    }

    fn build_chat_request(
        &self,
        request: &ModelRequest,
        ctx: &ProviderCallContext<'_>,
    ) -> Result<ChatRequest, CoreError> {
        let mut messages = Vec::with_capacity(request.messages.len());
        for message in &request.messages {
            messages.push(convert_message(message)?);
        }
        let mut tools = Vec::with_capacity(request.tools.len());
        for contract in &request.tools {
            tools.push(convert_tool_contract(contract)?);
        }
        let max_output_tokens = request
            .max_tokens
            .map(|value| value.min(u64::from(u32::MAX)) as u32);
        Ok(ChatRequest {
            model: request.model_id.clone(),
            messages,
            tools,
            tool_choice: None,
            temperature: request.temperature,
            max_output_tokens,
            top_p: None,
            top_k: None,
            presence_penalty: None,
            frequency_penalty: None,
            stop_sequences: Vec::new(),
            seed: None,
            response_json_schema: request.response_json_schema.clone(),
            // `ProviderClient::effective_options` reads only `request.options`
            // (never `ChatRequest::max_output_tokens`), so mirror the runtime's
            // `max_tokens` into the option the provider actually consumes.
            options: ModelOptions {
                reasoning_level: None,
                max_output_tokens,
            },
            stream: true,
            session_id: Some(ctx.session_id.to_string()),
            request_id: Some(format!("req_{}", ctx.turn_id)),
            trace_id: Some(ctx.trace_id.to_string()),
        })
    }
}

impl ModelProvider for ProviderAdapter {
    fn stream_text<'a>(
        &'a self,
        request: ModelRequest,
        ctx: ProviderCallContext<'a>,
    ) -> BoxFuture<'a, Result<ModelTextResult, CoreError>> {
        Box::pin(async move {
            let chat_request = self.build_chat_request(&request, &ctx)?;
            let model_id = request.model_id.clone();

            let stream = tokio::select! {
                biased;
                _ = ctx.cancel.cancelled() => return Err(CoreError::turn_cancelled()),
                result = self.client.stream(&chat_request) => result.map_err(|error| {
                    map_llm_error(&error, &model_id, &self.provider_id)
                })?,
            };

            self.consume_stream(stream, &model_id, &ctx).await
        })
    }
}

impl ProviderAdapter {
    async fn consume_stream(
        &self,
        mut stream: ProviderStream,
        model_id: &str,
        ctx: &ProviderCallContext<'_>,
    ) -> Result<ModelTextResult, CoreError> {
        let mut text = String::new();
        let mut tool_calls: Vec<AgentModelToolCall> = Vec::new();
        let mut finish_reason: Option<String> = None;
        let mut usage = AgentModelUsage::default();
        let mut provider_metadata: Option<Value> = None;
        let mut signed_reasoning_reset = false;

        loop {
            let next = tokio::select! {
                biased;
                _ = ctx.cancel.cancelled() => return Err(CoreError::turn_cancelled()),
                item = stream.next() => item,
            };
            let event = match next {
                Some(Ok(event)) => event,
                Some(Err(error)) => {
                    return Err(map_llm_error(&error, model_id, &self.provider_id));
                }
                None => break,
            };

            match event {
                StreamEvent::Start => {
                    (ctx.on_event)(ModelStreamEvent::Start);
                }
                StreamEvent::CompactStreamBoundary { .. } => {
                    // No counterpart in `witcode_agent::provider::ModelStreamEvent`.
                }
                StreamEvent::TextStart {
                    id,
                    provider_replay,
                } => {
                    (ctx.on_event)(ModelStreamEvent::TextStart {
                        id,
                        provider_replay,
                    });
                }
                StreamEvent::TextDelta {
                    id,
                    text: delta,
                    provider_replay,
                } => {
                    text.push_str(&delta);
                    (ctx.on_event)(ModelStreamEvent::TextDelta {
                        id,
                        text: delta,
                        provider_replay,
                    });
                }
                StreamEvent::TextEnd {
                    id,
                    provider_replay,
                } => {
                    (ctx.on_event)(ModelStreamEvent::TextEnd {
                        id,
                        provider_replay,
                    });
                }
                StreamEvent::ReasoningStart {
                    id,
                    provider_metadata,
                } => {
                    (ctx.on_event)(ModelStreamEvent::ReasoningStart {
                        id,
                        provider_metadata,
                    });
                }
                StreamEvent::ReasoningDelta {
                    id,
                    text: delta,
                    provider_metadata,
                } => {
                    (ctx.on_event)(ModelStreamEvent::ReasoningDelta {
                        id,
                        text: delta,
                        provider_metadata,
                    });
                }
                StreamEvent::ReasoningEnd {
                    id,
                    provider_metadata,
                } => {
                    (ctx.on_event)(ModelStreamEvent::ReasoningEnd {
                        id,
                        provider_metadata,
                    });
                }
                StreamEvent::ToolInputStart {
                    id,
                    tool_name,
                    provider_executed,
                } => {
                    (ctx.on_event)(ModelStreamEvent::ToolInputStart {
                        id,
                        tool_name,
                        provider_executed,
                    });
                }
                StreamEvent::ToolInputDelta { id, delta } => {
                    (ctx.on_event)(ModelStreamEvent::ToolInputDelta { id, delta });
                }
                StreamEvent::ToolInputEnd { id } => {
                    (ctx.on_event)(ModelStreamEvent::ToolInputEnd { id });
                }
                StreamEvent::ToolCall { tool_call } => {
                    let converted = convert_tool_call(tool_call);
                    tool_calls.push(converted.clone());
                    (ctx.on_event)(ModelStreamEvent::ToolCall {
                        tool_call: converted,
                    });
                }
                StreamEvent::ProviderToolResult {
                    tool_call_id,
                    tool_name,
                    output,
                    is_error,
                } => {
                    (ctx.on_event)(ModelStreamEvent::ProviderToolResult {
                        tool_call_id,
                        tool_name,
                        output,
                        is_error,
                    });
                }
                StreamEvent::Finish {
                    finish_reason: reason,
                    provider_metadata: metadata,
                    usage: provider_usage,
                    signed_reasoning_reset: reset,
                } => {
                    let converted_usage = convert_usage(&provider_usage);
                    finish_reason = Some(reason.clone());
                    usage = converted_usage.clone();
                    provider_metadata = metadata.clone();
                    signed_reasoning_reset = reset.unwrap_or(false);
                    (ctx.on_event)(ModelStreamEvent::Finish {
                        finish_reason: reason,
                        provider_metadata: metadata,
                        usage: converted_usage,
                        signed_reasoning_reset: reset,
                    });
                }
                StreamEvent::Error { error } => {
                    return Err(map_llm_error(&error, model_id, &self.provider_id));
                }
            }
        }

        let finish_reason = finish_reason.unwrap_or_else(|| {
            if tool_calls.is_empty() {
                "stop".to_string()
            } else {
                "tool-calls".to_string()
            }
        });
        Ok(ModelTextResult {
            text,
            text_blocks: None,
            finish_reason,
            usage,
            reasoning: None,
            tool_calls: if tool_calls.is_empty() {
                None
            } else {
                Some(tool_calls)
            },
            sources: None,
            provider_metadata,
            signed_reasoning_reset,
        })
    }
}

fn convert_message(
    message: &AgentModelInputMessage,
) -> Result<ProviderModelInputMessage, CoreError> {
    let value = serde_json::to_value(message)
        .map_err(|error| CoreError::invalid_input(format!("serialize agent message: {error}")))?;
    let converted: ProviderModelInputMessage = serde_json::from_value(value).map_err(|error| {
        CoreError::configuration(format!(
            "agent ModelInputMessage -> provider ModelInputMessage conversion failed: {error}"
        ))
    })?;
    Ok(converted)
}

fn convert_tool_contract(
    contract: &AgentModelToolContract,
) -> Result<ProviderModelToolContract, CoreError> {
    let value = serde_json::to_value(contract).map_err(|error| {
        CoreError::invalid_input(format!("serialize agent tool contract: {error}"))
    })?;
    let converted: ProviderModelToolContract = serde_json::from_value(value).map_err(|error| {
        CoreError::configuration(format!(
            "agent ModelToolContract -> provider ModelToolContract conversion failed: {error}"
        ))
    })?;
    Ok(converted)
}

fn convert_tool_call(call: ProviderModelToolCall) -> AgentModelToolCall {
    AgentModelToolCall {
        id: call.id,
        name: call.name,
        input: call.input,
        provider_executed: call.provider_executed,
        block_index: call.block_index,
        provider_replay: call.provider_replay,
    }
}

fn convert_usage(usage: &ProviderModelUsage) -> AgentModelUsage {
    AgentModelUsage {
        input_tokens: usage.input_tokens,
        output_tokens: usage.output_tokens,
        total_tokens: usage.total_tokens,
        cache_read_tokens: usage.cache_read_tokens,
        cache_write_tokens: usage.cache_write_tokens,
        reasoning_tokens: usage.reasoning_tokens,
        server_tool_use: usage
            .server_tool_use
            .as_ref()
            .map(|server| AgentServerToolUsage {
                web_search_requests: server.web_search_requests,
                web_fetch_requests: server.web_fetch_requests,
            }),
    }
}

/// Normalize a `witcode_provider::LlmError` into the agent runtime's `CoreError`.
///
/// The provider crate has no dependency on `witcode-agent`, so this mapping must
/// be supplied by the host adapter. Retryability is preserved so the runtime's
/// own retry loop can act on it.
pub fn map_llm_error(error: &LlmError, model_id: &str, provider_id: &str) -> CoreError {
    let error_type = match error.code.as_str() {
        "model_request_cancelled" => CoreErrorType::Cancelled,
        "model_request_timeout" => CoreErrorType::ModelTimeout,
        "model_rate_limited" => CoreErrorType::ModelRateLimited,
        "model_context_exceeded" => CoreErrorType::ModelContextExceeded,
        _ => match error.reason.as_str() {
            "timeout" | "stream_idle_timeout" => CoreErrorType::ModelTimeout,
            "rate_limited" => CoreErrorType::ModelRateLimited,
            "context_exceeded" => CoreErrorType::ModelContextExceeded,
            "cancelled" => CoreErrorType::Cancelled,
            _ => CoreErrorType::ModelError,
        },
    };

    let mut context = serde_json::Map::new();
    context.insert("providerCode".into(), json!(error.code.as_str()));
    context.insert("reason".into(), json!(error.reason.as_str()));
    context.insert("retryReason".into(), json!(error.retry_reason.as_str()));
    if let Some(status_code) = error.status_code {
        context.insert("statusCode".into(), json!(status_code));
    }
    if let Some(provider_code) = &error.provider_code {
        context.insert("providerCodeDetail".into(), json!(provider_code));
    }
    if let Some(provider_message) = &error.provider_message {
        context.insert("providerMessage".into(), json!(provider_message));
    }
    if let Some(provider_request_id) = &error.provider_request_id {
        context.insert("providerRequestId".into(), json!(provider_request_id));
    }
    if let Some(retry_after_ms) = error.retry_after_ms {
        context.insert("retryAfterMs".into(), json!(retry_after_ms));
    }
    if let Some(idle_ms) = error.idle_ms {
        context.insert("idleMs".into(), json!(idle_ms));
    }
    if let Some(timeout_ms) = error.timeout_ms {
        context.insert("timeoutMs".into(), json!(timeout_ms));
    }

    let mut mapped = CoreError::new(error_type, error.message.clone())
        .with_retryable(error.is_retryable())
        .with_recoverable(true)
        .with_context(Value::Object(context))
        .with_attribution(ErrorAttribution {
            source: Some("witcode-provider".to_string()),
            reason: Some(error.reason.as_str().to_string()),
            error_phase: None,
            exception_kind: Some(error.code.as_str().to_string()),
            provider_id: Some(provider_id.to_string()),
            model_id: Some(model_id.to_string()),
        });
    if let Some(provider_message) = &error.provider_message {
        mapped = mapped.with_cause(provider_message.clone());
    }
    mapped
}
