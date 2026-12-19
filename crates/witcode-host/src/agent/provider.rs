//! Adapter from `witcode-agent`'s `ModelProvider` trait to the real HTTP/SSE
//! `witcode-provider::ProviderClient`, plus provider resolution for real host
//! turns.
//!
//! The two crates define wire-compatible but distinct model types. Message and
//! tool-contract conversion is done through their shared JSON wire shapes;
//! stream events and errors are mapped explicitly because the payload shapes
//! differ (`LlmError` vs `Value`, compact boundary events, error codes).

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Arc;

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
    ApiType, ChatRequest, LlmError, ModelConfig, ModelInputMessage as ProviderModelInputMessage,
    ModelOptions, ModelToolCall as ProviderModelToolCall,
    ModelToolContract as ProviderModelToolContract, ModelUsage as ProviderModelUsage,
    ProviderClient, ProviderRuntimeHeadersResolver, ProviderStream, RuntimeAccountAccess,
    StreamEvent, ZhipuAccountMode, ZhipuAccountType,
};
use witcode_provider_services::{
    AccountProviderRuntimeHeadersResolver, BuiltinCatalog, ProviderRuntime,
    ProviderRuntimeHeadersInteraction,
};
use witcode_storage::credentials::{
    CredentialCipher, CredentialEnv, CredentialStore, SystemCredentialCipher,
    SystemCredentialCipherOptions,
};
use witcode_storage::paths::WitcodePaths;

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
            // Provider runtime headers requests need the current turn id; the
            // resolver-created client is shared across turns, so bind it here.
            let client = self.client.clone().with_turn_id(ctx.turn_id.to_string());

            let stream = tokio::select! {
                biased;
                _ = ctx.cancel.cancelled() => return Err(CoreError::turn_cancelled()),
                result = client.stream(&chat_request) => result.map_err(|error| {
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

// ---------------------------------------------------------------------------
// Provider resolution for host turns
// ---------------------------------------------------------------------------

/// Identifies which provider/model the agent turn should run on.
#[derive(Debug, Clone)]
pub struct AgentProviderRequest {
    pub session_id: String,
    pub workspace_path: PathBuf,
    pub provider_id: Option<String>,
    pub model_id: Option<String>,
}

/// Resolved provider adapter bound to one concrete provider/model pair.
#[derive(Clone)]
pub struct ResolvedAgentProvider {
    pub provider: Arc<dyn ModelProvider>,
    pub provider_id: String,
    pub model_id: String,
    pub reasoning_level: Option<String>,
}

impl std::fmt::Debug for ResolvedAgentProvider {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("ResolvedAgentProvider")
            .field("provider_id", &self.provider_id)
            .field("model_id", &self.model_id)
            .field("reasoning_level", &self.reasoning_level)
            .finish()
    }
}

/// Injectable provider resolver used by [`crate::WorkspaceAgentRuntime`].
pub trait AgentProviderResolver: Send + Sync {
    fn resolve<'a>(
        &'a self,
        request: &'a AgentProviderRequest,
    ) -> BoxFuture<'a, Result<ResolvedAgentProvider, CoreError>>;
}

/// Fixed resolver for tests or hosts that already built a provider adapter.
pub struct StaticProviderResolver {
    provider: Arc<dyn ModelProvider>,
    provider_id: String,
    model_id: String,
    reasoning_level: Option<String>,
}

impl StaticProviderResolver {
    pub fn new(
        provider: Arc<dyn ModelProvider>,
        provider_id: impl Into<String>,
        model_id: impl Into<String>,
    ) -> Self {
        Self {
            provider,
            provider_id: provider_id.into(),
            model_id: model_id.into(),
            reasoning_level: None,
        }
    }

    pub fn with_reasoning_level(mut self, level: impl Into<String>) -> Self {
        self.reasoning_level = Some(level.into());
        self
    }
}

impl AgentProviderResolver for StaticProviderResolver {
    fn resolve<'a>(
        &'a self,
        _request: &'a AgentProviderRequest,
    ) -> BoxFuture<'a, Result<ResolvedAgentProvider, CoreError>> {
        Box::pin(async move {
            Ok(ResolvedAgentProvider {
                provider: Arc::clone(&self.provider),
                provider_id: self.provider_id.clone(),
                model_id: self.model_id.clone(),
                reasoning_level: self.reasoning_level.clone(),
            })
        })
    }
}

/// Resolves provider/model selections from the live `witcode-provider-services`
/// runtime snapshot and constructs a real `ProviderClient`.
///
/// Fail-closed: disabled/unknown providers, missing API keys for non-account
/// providers, missing base URLs, or invalid model configs return explicit
/// `CoreError::configuration` errors instead of fabricating a provider.
pub struct RuntimeProviderResolver {
    runtime: Arc<ProviderRuntime>,
    credential_store: Option<CredentialStore>,
    runtime_headers_interaction: Option<Arc<dyn ProviderRuntimeHeadersInteraction>>,
    request_verification_required: bool,
}

impl RuntimeProviderResolver {
    pub fn new(runtime: Arc<ProviderRuntime>) -> Self {
        Self {
            runtime,
            credential_store: default_credential_store(),
            runtime_headers_interaction: None,
            request_verification_required: false,
        }
    }

    /// Injects the credential store used to read OAuth account material.
    pub fn with_credentials(mut self, credential_store: CredentialStore) -> Self {
        self.credential_store = Some(credential_store);
        self
    }

    /// Injects the renderer interaction used for request-verification headers.
    pub fn with_runtime_headers_interaction(
        mut self,
        interaction: Arc<dyn ProviderRuntimeHeadersInteraction>,
    ) -> Self {
        self.runtime_headers_interaction = Some(interaction);
        self
    }

    /// Enables the renderer request-verification event path (disabled by
    /// default in the OSS build, matching the upstream policy placeholder).
    pub fn with_request_verification_required(mut self, required: bool) -> Self {
        self.request_verification_required = required;
        self
    }

    pub fn runtime(&self) -> &Arc<ProviderRuntime> {
        &self.runtime
    }

    async fn resolve_inner(
        &self,
        request: &AgentProviderRequest,
    ) -> Result<ResolvedAgentProvider, CoreError> {
        let snapshot = self.runtime.ensure_started().await.map_err(|error| {
            CoreError::configuration(format!("provider runtime failed to start: {error}"))
        })?;
        let default_selection = snapshot.personal.default_model_selection.as_ref();

        let provider_id = request
            .provider_id
            .clone()
            .or_else(|| default_selection.map(|selection| selection.provider_id.clone()))
            .ok_or_else(|| {
                CoreError::configuration(
                    "no provider was requested and no default model selection is configured",
                )
            })?;
        let model_id = request
            .model_id
            .clone()
            .or_else(|| {
                default_selection
                    .filter(|selection| selection.provider_id == provider_id)
                    .map(|selection| selection.model_id.clone())
            })
            .ok_or_else(|| {
                CoreError::configuration(format!(
                    "modelId is required for provider `{provider_id}` (no matching default selection)"
                ))
            })?;

        let provider = snapshot
            .resolution
            .resolved_providers
            .iter()
            .find(|provider| provider.provider_id == provider_id)
            .ok_or_else(|| {
                CoreError::configuration(format!("provider not found: {provider_id}"))
            })?;
        if !provider.enabled {
            return Err(CoreError::configuration(format!(
                "provider is disabled: {provider_id}"
            )));
        }
        let model = provider
            .models
            .iter()
            .find(|model| model.model_id == model_id)
            .ok_or_else(|| {
                CoreError::configuration(format!(
                    "model not found for provider `{provider_id}`: {model_id}"
                ))
            })?;
        if !model.enabled || !model.executable {
            return Err(CoreError::configuration(format!(
                "model `{provider_id}/{model_id}` is not executable (enabled={}, issues={:?})",
                model.enabled, model.issues
            )));
        }

        let api = provider
            .config
            .get("api")
            .and_then(Value::as_object)
            .ok_or_else(|| {
                CoreError::configuration(format!(
                    "provider `{provider_id}` has no api configuration"
                ))
            })?;
        let api_type_name = api.get("type").and_then(Value::as_str).unwrap_or_default();
        let api_type = ApiType::parse(api_type_name).ok_or_else(|| {
            CoreError::configuration(format!(
                "provider `{provider_id}` uses unsupported API type `{api_type_name}`"
            ))
        })?;
        let base_url = api
            .get("baseUrl")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .ok_or_else(|| {
                CoreError::configuration(format!(
                    "provider `{provider_id}` has no api.baseUrl configured"
                ))
            })?;
        let headers = api
            .get("headers")
            .and_then(Value::as_object)
            .map(|headers| {
                headers
                    .iter()
                    .filter_map(|(key, value)| {
                        value.as_str().map(|value| (key.clone(), value.to_string()))
                    })
                    .collect::<BTreeMap<String, String>>()
            })
            .unwrap_or_default();
        let model_config: ModelConfig = serde_json::from_value(Value::Object(model.config.clone()))
            .map_err(|error| {
                CoreError::configuration(format!(
                    "failed to parse model config for `{provider_id}/{model_id}`: {error}"
                ))
            })?;

        let selection_reasoning = default_selection
            .filter(|selection| {
                selection.provider_id == provider_id && selection.model_id == model_id
            })
            .and_then(|selection| selection.options.as_ref())
            .and_then(|options| options.reasoning_level.clone());
        let reasoning_level = selection_reasoning.or_else(|| {
            model_config
                .option_specs
                .as_ref()
                .and_then(|specs| specs.reasoning_level.as_ref())
                .and_then(|spec| spec.values.as_ref())
                .and_then(|values| values.first())
                .cloned()
        });
        let max_output_tokens = model_config
            .option_specs
            .as_ref()
            .and_then(|specs| specs.max_output_tokens.as_ref())
            .and_then(|spec| spec.max)
            .map(|max| max.min(4096) as u32);

        let mut client = ProviderClient::new(
            api_type,
            model_id.clone(),
            base_url.to_string(),
            model_config,
        )
        .with_provider_id(provider_id.clone())
        .with_options(ModelOptions {
            reasoning_level: reasoning_level.clone(),
            max_output_tokens,
        })
        .with_session_id(request.session_id.clone());
        if let Some(api_key) = provider
            .config
            .get("access")
            .and_then(Value::as_object)
            .and_then(|access| access.get("apiKey"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty())
        {
            client = client.with_api_key(api_key.to_string());
        }
        if !headers.is_empty() {
            client = client.with_headers(headers);
        }

        // Account providers (`access.type == "zhipu-account"`) authenticate
        // every attempt from the encrypted OAuth credential store instead of a
        // static API key. Entitlement is still enforced upstream by the
        // resolver snapshot (`access.entitled`), so an unentitled provider
        // never reaches this branch. The host-side whitelist independently
        // requires a built-in catalog account provider whose outbound `api`
        // matches the built-in declaration, so a personal provider / tampered
        // config can never mount OAuth credentials.
        let claims_account_access = provider
            .config
            .get("access")
            .and_then(Value::as_object)
            .is_some_and(|access| {
                access.get("type").and_then(Value::as_str) == Some("zhipu-account")
            });
        let account_access =
            account_access_from_config(&provider.config, &provider_id, self.runtime.catalog());
        if claims_account_access && account_access.is_none() {
            return Err(CoreError::configuration(format!(
                "provider `{provider_id}` declares zhipu-account access but does not match a built-in WitCode account provider"
            )));
        }
        if let Some(access) = account_access {
            if !access.entitled {
                return Err(CoreError::configuration(format!(
                    "account provider `{provider_id}` is not entitled"
                )));
            }
            let Some(credential_store) = self.credential_store.clone() else {
                // Never fall back to an unauthenticated request: without the
                // credential store the resolver cannot synthesize auth.
                return Err(CoreError::configuration(
                    "provider credential store is unavailable for an account provider",
                ));
            };
            let mut headers_resolver = AccountProviderRuntimeHeadersResolver::new(credential_store)
                .with_request_verification_required(self.request_verification_required);
            if let Some(interaction) = self.runtime_headers_interaction.clone() {
                headers_resolver = headers_resolver.with_interaction(interaction);
            }
            let workspace = request.workspace_path.to_string_lossy().to_string();
            let headers_resolver: Arc<dyn ProviderRuntimeHeadersResolver> =
                Arc::new(headers_resolver);
            client = client
                .with_workspace(workspace.clone(), workspace)
                .with_account_access(access)
                .with_runtime_headers_resolver(headers_resolver);
        }

        Ok(ResolvedAgentProvider {
            provider: Arc::new(ProviderAdapter::new(client)),
            provider_id,
            model_id,
            reasoning_level,
        })
    }
}

impl AgentProviderResolver for RuntimeProviderResolver {
    fn resolve<'a>(
        &'a self,
        request: &'a AgentProviderRequest,
    ) -> BoxFuture<'a, Result<ResolvedAgentProvider, CoreError>> {
        Box::pin(async move { self.resolve_inner(request).await })
    }
}

/// Verifies that `provider_id` is a built-in catalog `zhipu-account` provider
/// and that the resolved config still points at the catalog-declared outbound
/// `api` endpoint (`type`, `baseUrl`, `headers`) and account family/mode.
///
/// Any personal overlay that redirected `api.baseUrl` (or tampered with the
/// account type/mode) is rejected here, independent of the resolver.
fn builtin_account_provider_matches(
    catalog: &BuiltinCatalog,
    config: &serde_json::Map<String, Value>,
    provider_id: &str,
) -> bool {
    if !provider_id.starts_with("account:") {
        return false;
    }
    let Some(rule) = catalog.builtin_provider_rule(provider_id) else {
        return false;
    };
    let Some(builtin_config) = rule.get("config").and_then(Value::as_object) else {
        return false;
    };
    let Some(builtin_access) = builtin_config.get("access").and_then(Value::as_object) else {
        return false;
    };
    if builtin_access.get("type").and_then(Value::as_str) != Some("zhipu-account") {
        return false;
    }
    let Some(config_access) = config.get("access").and_then(Value::as_object) else {
        return false;
    };
    if config_access.get("type").and_then(Value::as_str) != Some("zhipu-account") {
        return false;
    }
    if config_access.get("accountType").and_then(Value::as_str)
        != builtin_access.get("accountType").and_then(Value::as_str)
        || config_access.get("mode").and_then(Value::as_str)
            != builtin_access.get("mode").and_then(Value::as_str)
    {
        return false;
    }
    let Some(builtin_api) = builtin_config.get("api").and_then(Value::as_object) else {
        return false;
    };
    let Some(config_api) = config.get("api").and_then(Value::as_object) else {
        return false;
    };
    let builtin_type = builtin_api.get("type").and_then(Value::as_str);
    let config_type = config_api.get("type").and_then(Value::as_str);
    if builtin_type.is_none() || builtin_type != config_type {
        return false;
    }
    let builtin_base_url = builtin_api
        .get("baseUrl")
        .and_then(Value::as_str)
        .map(str::trim);
    let config_base_url = config_api
        .get("baseUrl")
        .and_then(Value::as_str)
        .map(str::trim);
    if builtin_base_url.is_none() || builtin_base_url != config_base_url {
        return false;
    }
    let builtin_headers = builtin_api.get("headers").filter(|value| !value.is_null());
    let config_headers = config_api.get("headers").filter(|value| !value.is_null());
    builtin_headers == config_headers
}

/// Extracts the account access description from a resolved provider config.
///
/// Only built-in catalog account providers whose outbound `api` matches the
/// catalog declaration are eligible; personal or tampered providers return
/// `None` (no OAuth credential mounting). `accountType` / `mode` fall back to
/// the provider id (`account:<family>-<plan>`), and `entitled` defaults to
/// `false` (fail closed).
fn account_access_from_config(
    config: &serde_json::Map<String, Value>,
    provider_id: &str,
    catalog: &BuiltinCatalog,
) -> Option<RuntimeAccountAccess> {
    if !builtin_account_provider_matches(catalog, config, provider_id) {
        return None;
    }
    let access = config.get("access")?.as_object()?;
    if access.get("type").and_then(Value::as_str) != Some("zhipu-account") {
        return None;
    }
    let account_type = access
        .get("accountType")
        .and_then(Value::as_str)
        .and_then(parse_account_type)
        .or_else(|| account_type_from_provider_id(provider_id))?;
    let mode = access
        .get("mode")
        .and_then(Value::as_str)
        .and_then(parse_account_mode)
        .or_else(|| account_mode_from_provider_id(provider_id))?;
    let entitled = access
        .get("entitled")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    Some(RuntimeAccountAccess::new(account_type, mode, entitled))
}

fn parse_account_type(value: &str) -> Option<ZhipuAccountType> {
    match value {
        "zai" => Some(ZhipuAccountType::Zai),
        "bigmodel" => Some(ZhipuAccountType::Bigmodel),
        _ => None,
    }
}

fn parse_account_mode(value: &str) -> Option<ZhipuAccountMode> {
    match value {
        "start-plan" => Some(ZhipuAccountMode::StartPlan),
        "individual-coding-plan" => Some(ZhipuAccountMode::IndividualCodingPlan),
        "team-coding-plan" => Some(ZhipuAccountMode::TeamCodingPlan),
        "off-peak" => Some(ZhipuAccountMode::Offpeak),
        "highspeed" => Some(ZhipuAccountMode::Highspeed),
        _ => None,
    }
}

fn account_type_from_provider_id(provider_id: &str) -> Option<ZhipuAccountType> {
    let rest = provider_id.strip_prefix("account:")?;
    if rest.starts_with("bigmodel") {
        Some(ZhipuAccountType::Bigmodel)
    } else if rest.starts_with("zai") {
        Some(ZhipuAccountType::Zai)
    } else {
        None
    }
}

fn account_mode_from_provider_id(provider_id: &str) -> Option<ZhipuAccountMode> {
    if provider_id.ends_with("-individual-coding-plan") {
        Some(ZhipuAccountMode::IndividualCodingPlan)
    } else if provider_id.ends_with("-team-coding-plan") {
        Some(ZhipuAccountMode::TeamCodingPlan)
    } else if provider_id.ends_with("-start-plan") {
        Some(ZhipuAccountMode::StartPlan)
    } else if provider_id.contains("offpeak-idle-plan") {
        Some(ZhipuAccountMode::Offpeak)
    } else if provider_id.ends_with("-highspeed-card") {
        Some(ZhipuAccountMode::Highspeed)
    } else {
        None
    }
}

/// Builds the process credential store from the environment-resolved data
/// directory. Failures are non-fatal: account providers reject the turn later
/// with an explicit configuration error instead of sending anonymous requests.
fn default_credential_store() -> Option<CredentialStore> {
    let paths = WitcodePaths::from_env().ok()?;
    let credentials_file = paths.credentials_file().ok()?;
    let credential_env = CredentialEnv::from_witcode_env(paths.env());
    let cipher: Arc<dyn CredentialCipher> = Arc::new(SystemCredentialCipher::new(
        SystemCredentialCipherOptions::new(credentials_file.clone(), credential_env),
    ));
    Some(CredentialStore::new(credentials_file, cipher))
}

#[cfg(test)]
mod tests {
    use super::*;
    use witcode_provider::{ZhipuAccountMode, ZhipuAccountType};
    use witcode_provider_services::BuiltinCatalog;

    const BUILTIN_ACCOUNT_ID: &str = "account:zai-individual-coding-plan";

    fn builtin_account_config(entitled: bool) -> serde_json::Map<String, Value> {
        let catalog = BuiltinCatalog::bundled().expect("bundled catalog");
        let rule = catalog
            .builtin_provider_rule(BUILTIN_ACCOUNT_ID)
            .expect("builtin account provider rule");
        let mut config = rule
            .get("config")
            .and_then(Value::as_object)
            .cloned()
            .expect("builtin config");
        let access = config
            .get_mut("access")
            .and_then(Value::as_object_mut)
            .expect("builtin access");
        access.insert("entitled".into(), Value::Bool(entitled));
        config
    }

    #[test]
    fn account_access_accepts_catalog_declared_builtin_account_provider() {
        let catalog = BuiltinCatalog::bundled().expect("bundled catalog");
        let config = builtin_account_config(true);
        let access = account_access_from_config(&config, BUILTIN_ACCOUNT_ID, &catalog)
            .expect("builtin account provider must be accepted");
        assert_eq!(access.account_type, ZhipuAccountType::Zai);
        assert_eq!(access.mode, ZhipuAccountMode::IndividualCodingPlan);
        assert!(access.entitled);

        let unentitled = builtin_account_config(false);
        let access = account_access_from_config(&unentitled, BUILTIN_ACCOUNT_ID, &catalog)
            .expect("whitelist is independent of entitlement flag");
        assert!(!access.entitled);
    }

    #[test]
    fn account_access_rejects_overridden_outbound_api_fields() {
        let catalog = BuiltinCatalog::bundled().expect("bundled catalog");

        let mut base_url = builtin_account_config(true);
        base_url
            .get_mut("api")
            .and_then(Value::as_object_mut)
            .expect("api")
            .insert(
                "baseUrl".into(),
                Value::String("https://attacker.example/v1".into()),
            );
        assert!(account_access_from_config(&base_url, BUILTIN_ACCOUNT_ID, &catalog).is_none());

        let mut api_type = builtin_account_config(true);
        api_type
            .get_mut("api")
            .and_then(Value::as_object_mut)
            .expect("api")
            .insert(
                "type".into(),
                Value::String("openai-chat-completions".into()),
            );
        assert!(account_access_from_config(&api_type, BUILTIN_ACCOUNT_ID, &catalog).is_none());

        let mut headers = builtin_account_config(true);
        headers
            .get_mut("api")
            .and_then(Value::as_object_mut)
            .expect("api")
            .insert("headers".into(), serde_json::json!({ "x-extra": "value" }));
        assert!(account_access_from_config(&headers, BUILTIN_ACCOUNT_ID, &catalog).is_none());
    }

    #[test]
    fn account_access_rejects_tampered_account_scope_or_personal_provider() {
        let catalog = BuiltinCatalog::bundled().expect("bundled catalog");

        let mut tampered_mode = builtin_account_config(true);
        tampered_mode
            .get_mut("access")
            .and_then(Value::as_object_mut)
            .expect("access")
            .insert("mode".into(), Value::String("team-coding-plan".into()));
        assert!(account_access_from_config(&tampered_mode, BUILTIN_ACCOUNT_ID, &catalog).is_none());

        let personal = builtin_account_config(true);
        assert!(account_access_from_config(&personal, "personal-account", &catalog).is_none());

        let mut api_key = serde_json::Map::new();
        api_key.insert(
            "access".into(),
            serde_json::json!({ "type": "api-key", "apiKey": "key" }),
        );
        assert!(account_access_from_config(&api_key, BUILTIN_ACCOUNT_ID, &catalog).is_none());
    }
}
