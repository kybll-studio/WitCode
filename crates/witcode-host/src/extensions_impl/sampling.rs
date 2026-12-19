//! Host-side `plugin-ui-sampling` execution backend.
//!
//! Mirrors the upstream `sampleModel` path: the sampling request is executed
//! against the host's resolved provider/model (the runtime default model
//! selection; `modelPreferences.hints` never switch accounts or models), the
//! host converts MCP sampling messages into agent model input messages, and
//! only a text completion with a supported finish reason is returned.
//!
//! Ledger, per-instance / per-session / global concurrency limits, timeout and
//! cancellation are owned by [`witcode_plugin_ui::PluginUiSamplingService`]. The
//! backend still observes the cancellation token so an in-flight HTTP request
//! is cancelled through the provider call context. Failures are fail-closed:
//! resolution, provider, cancellation and unsupported-completion errors never
//! fabricate a sampling result.

use std::path::PathBuf;
use std::sync::Arc;

use witcode_agent::cancel::CancelToken;
use witcode_agent::error::CoreError;
use witcode_agent::provider::{ModelRequest, ModelStreamEvent, ProviderCallContext};
use witcode_agent::types::{ContentBlock, MessageContent, ModelInputMessage};
use witcode_plugin_ui::error::{plain, protocol_error};
use witcode_plugin_ui::{
    McpAppsSamplingContent, McpAppsSamplingResult, PluginUiFuture, PluginUiSamplingBackend,
    PluginUiSamplingParams, SamplingContent, SamplingContentBlock, SamplingMessage,
};
use witcode_rpc::{CancellationToken, Error};

use crate::agent::{AgentProviderRequest, AgentProviderResolver};

const SAMPLING_CANCELLED_MESSAGE: &str = "Sampling cancelled";
const SAMPLING_UNSUPPORTED_COMPLETION_MESSAGE: &str =
    "Sampling did not produce a supported completion";

/// Executes `plugin-ui-sampling` requests through the host's provider
/// resolver (`ModelProvider` / `RuntimeProviderResolver`).
pub struct HostPluginUiSamplingBackend {
    resolver: Arc<dyn AgentProviderResolver>,
}

impl std::fmt::Debug for HostPluginUiSamplingBackend {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("HostPluginUiSamplingBackend")
            .field("resolver", &"<provider resolver>")
            .finish()
    }
}

impl HostPluginUiSamplingBackend {
    pub fn new(resolver: Arc<dyn AgentProviderResolver>) -> Self {
        Self { resolver }
    }

    pub fn resolver(&self) -> &Arc<dyn AgentProviderResolver> {
        &self.resolver
    }

    async fn sample_inner(
        &self,
        params: PluginUiSamplingParams,
        cancellation: CancellationToken,
    ) -> Result<McpAppsSamplingResult, Error> {
        if cancellation.is_cancellation_requested() {
            return Err(cancelled_error());
        }

        let messages = convert_messages(&params)?;
        let provider_request = AgentProviderRequest {
            session_id: params.scope.session_id.clone(),
            workspace_path: PathBuf::from(&params.scope.workspace_path),
            provider_id: None,
            model_id: None,
        };
        let resolved = tokio::select! {
            biased;
            _ = cancellation.cancelled() => return Err(cancelled_error()),
            result = self.resolver.resolve(&provider_request) => {
                result.map_err(|error| sampling_failure(&error))?
            }
        };

        let mut model_request = ModelRequest::new(
            resolved.provider_id.clone(),
            resolved.model_id.clone(),
            messages,
        );
        model_request.max_tokens = Some(params.request.max_tokens as u64);

        let cancel = CancelToken::new();
        let on_event = |_: ModelStreamEvent| {};
        let turn_id = format!("mcp-sampling-{}", params.operation_id);
        let trace_id = format!(
            "mcp-sampling-{}:{}",
            params.scope.session_id, params.operation_id
        );
        let ctx = ProviderCallContext {
            session_id: &params.scope.session_id,
            turn_id: &turn_id,
            trace_id: &trace_id,
            cancel: &cancel,
            on_event: &on_event,
        };
        let result = tokio::select! {
            biased;
            _ = cancellation.cancelled() => {
                cancel.cancel();
                return Err(cancelled_error());
            }
            result = resolved.provider.stream_text(model_request, ctx) => result,
        };
        if cancellation.is_cancellation_requested() {
            return Err(cancelled_error());
        }
        let result = result.map_err(|error| sampling_failure(&error))?;

        let finish_reason = result.finish_reason.trim();
        let has_tool_calls = result
            .tool_calls
            .as_ref()
            .is_some_and(|calls| !calls.is_empty());
        if finish_reason.is_empty()
            || matches!(finish_reason, "error" | "unknown" | "tool-calls")
            || has_tool_calls
        {
            return Err(plain(SAMPLING_UNSUPPORTED_COMPLETION_MESSAGE));
        }
        let stop_reason = match finish_reason {
            "length" => "maxTokens".to_string(),
            "stop" => "endTurn".to_string(),
            other => other.to_string(),
        };
        Ok(McpAppsSamplingResult {
            role: "assistant".to_string(),
            model: resolved.model_id,
            content: McpAppsSamplingContent {
                kind: "text".to_string(),
                text: result.text,
            },
            stop_reason,
        })
    }
}

impl PluginUiSamplingBackend for HostPluginUiSamplingBackend {
    fn sample(
        &self,
        params: PluginUiSamplingParams,
        cancellation: CancellationToken,
    ) -> PluginUiFuture<'_, McpAppsSamplingResult> {
        Box::pin(async move { self.sample_inner(params, cancellation).await })
    }
}

fn cancelled_error() -> Error {
    protocol_error(-32000, SAMPLING_CANCELLED_MESSAGE)
}

fn sampling_failure(error: &CoreError) -> Error {
    if error.is_cancellation() {
        cancelled_error()
    } else {
        plain(format!("Sampling failed: {}", error.message))
    }
}

fn convert_messages(params: &PluginUiSamplingParams) -> Result<Vec<ModelInputMessage>, Error> {
    let mut messages = Vec::with_capacity(params.request.messages.len() + 1);
    if let Some(system_prompt) = &params.request.system_prompt {
        messages.push(ModelInputMessage::system(system_prompt.clone()));
    }
    for message in &params.request.messages {
        messages.push(convert_message(message)?);
    }
    Ok(messages)
}

fn convert_message(message: &SamplingMessage) -> Result<ModelInputMessage, Error> {
    let blocks: Vec<&SamplingContentBlock> = match &message.content {
        SamplingContent::Single(block) => vec![block],
        SamplingContent::Multiple(blocks) => blocks.iter().collect(),
    };
    let mut converted = Vec::with_capacity(blocks.len());
    let mut has_image = false;
    for block in blocks {
        match block {
            SamplingContentBlock::Text { text, .. } => {
                converted.push(ContentBlock::text(text.clone()));
            }
            SamplingContentBlock::Image {
                mime_type, data, ..
            } => {
                has_image = true;
                converted.push(ContentBlock::Image {
                    media_type: mime_type.clone(),
                    data_url: format!("data:{mime_type};base64,{data}"),
                    detail: None,
                    source: None,
                });
            }
        }
    }
    let content = if !has_image && converted.len() == 1 {
        match &converted[0] {
            ContentBlock::Text { text, .. } => MessageContent::Text(text.clone()),
            _ => MessageContent::Blocks(converted),
        }
    } else {
        MessageContent::Blocks(converted)
    };
    match message.role.as_str() {
        "user" => Ok(ModelInputMessage::user(content)),
        "assistant" => Ok(ModelInputMessage::assistant(content)),
        other => Err(plain(format!(
            "Sampling message role must be user or assistant (got `{other}`)"
        ))),
    }
}
