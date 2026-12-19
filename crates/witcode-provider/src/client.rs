//! `reqwest`-based provider client with SSE streaming, non-streaming
//! completion, error normalization, idle timeout and retry helpers.

// Shared proxy settings / HTTP client construction (single source under
// `witcode-settings`), reachable as `witcode_provider::client::proxy`.
#[path = "../../witcode-settings/src/proxy.rs"]
pub mod proxy;

use std::collections::{BTreeMap, VecDeque};
use std::pin::Pin;
use std::task::{Context, Poll};
use std::time::Duration;

use bytes::Bytes;
use futures_util::stream::{BoxStream, Stream, StreamExt};
use serde_json::Value;
use std::future::Future;
use tokio::time::{Instant, Sleep};

use crate::config::ModelConfig;
use crate::error::{
    classify_http_error, classify_provider_business_failure, extract_provider_details_from_body,
    read_provider_business_failure_from_body, LlmError,
};
use crate::protocol::{build_request, PreparedRequest, ProtocolParser, RequestContext};
use crate::retry::{
    calculate_retry_delay, resolve_ai_sdk_model_retry_options,
    resolve_model_stream_idle_timeout_ms, ModelRetryBudget, ResolvedAiSdkModelRetryOptions,
    DEFAULT_MODEL_STREAM_IDLE_TIMEOUT_MS,
};
use crate::runtime_headers::{
    ProviderRuntimeHeadersOutcome, ProviderRuntimeHeadersRequest, RuntimeAccountAccess,
    RuntimeHeadersRequestReason, RuntimeHeadersResolverHandle,
};
use crate::selection::ModelSelection;
use crate::sse::SseDecoder;
use crate::types::{ApiType, ChatRequest, ChatResponse, ModelOptions, StreamEvent};
use crate::usage::ModelUsage;

static REQUEST_COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);

fn next_identity(prefix: &str) -> String {
    let counter = REQUEST_COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    format!("{prefix}_{counter}")
}

/// Per-request credentials overlay. Applying auth updates the API key and
/// replaces headers with the same names.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RequestAuth {
    pub api_key: Option<String>,
    pub headers: BTreeMap<String, String>,
}

/// High-level provider client bound to one model configuration.
#[derive(Debug, Clone)]
pub struct ProviderClient {
    pub api_type: ApiType,
    pub model: String,
    pub provider_id: Option<String>,
    pub base_url: String,
    pub api_key: Option<String>,
    pub headers: BTreeMap<String, String>,
    pub model_config: ModelConfig,
    /// Default model options when a request does not override them.
    pub options: ModelOptions,
    pub retry: ResolvedAiSdkModelRetryOptions,
    pub retry_budget: Option<ModelRetryBudget>,
    pub stream_idle_timeout_ms: u64,
    pub session_id: Option<String>,
    pub request_id: Option<String>,
    pub trace_id: Option<String>,
    /// Current turn id, propagated into provider runtime headers requests.
    pub turn_id: Option<String>,
    /// Workspace path/key used by provider runtime headers requests.
    pub workspace_path: Option<String>,
    pub workspace_key: Option<String>,
    /// Account access resolved from the provider configuration.
    pub account_access: Option<RuntimeAccountAccess>,
    pub expected_account_scope: Option<String>,
    pub rejected_project_token_fingerprint: Option<String>,
    /// Host-injected resolver producing per-attempt account credentials and
    /// runtime headers. Absent for plain API-key providers.
    pub runtime_headers_resolver: Option<RuntimeHeadersResolverHandle>,
    /// Default proxy-aware client, or an explicitly injected one. Invalid
    /// persisted proxy settings are stored here and surfaced fail-closed on
    /// every outbound request instead of silently connecting directly.
    http: Result<reqwest::Client, proxy::ProxyConfigError>,
}

/// Maps a proxy configuration error onto the provider error model. Invalid
/// proxy settings are deterministic configuration failures, so the error is
/// classified as `ProxyError` and is not retried.
fn proxy_config_error(error: &proxy::ProxyConfigError) -> LlmError {
    let mut error = LlmError::proxy_error(error.to_string());
    error.retryable = false;
    error
}

impl ProviderClient {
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
            retry: resolve_ai_sdk_model_retry_options(None, &std::collections::HashMap::new()),
            retry_budget: None,
            stream_idle_timeout_ms: DEFAULT_MODEL_STREAM_IDLE_TIMEOUT_MS,
            session_id: None,
            request_id: None,
            trace_id: None,
            turn_id: None,
            workspace_path: None,
            workspace_key: None,
            account_access: None,
            expected_account_scope: None,
            rejected_project_token_fingerprint: None,
            runtime_headers_resolver: None,
            http: proxy::load_proxy_settings_from_env()
                .and_then(|settings| proxy::build_http_client(&settings, false, |builder| builder)),
        }
    }

    pub fn with_api_key(mut self, api_key: impl Into<String>) -> Self {
        self.api_key = Some(api_key.into());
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

    pub fn with_options(mut self, options: ModelOptions) -> Self {
        self.options = options;
        self
    }

    pub fn with_retry(mut self, retry: ResolvedAiSdkModelRetryOptions) -> Self {
        self.retry = retry;
        self
    }

    pub fn with_retry_budget(mut self, budget: Option<ModelRetryBudget>) -> Self {
        self.retry_budget = budget;
        self
    }

    pub fn with_stream_idle_timeout_ms(mut self, timeout_ms: u64) -> Self {
        self.stream_idle_timeout_ms = timeout_ms;
        self
    }

    pub fn with_session_id(mut self, session_id: impl Into<String>) -> Self {
        self.session_id = Some(session_id.into());
        self
    }

    pub fn with_request_ids(
        mut self,
        request_id: impl Into<String>,
        trace_id: impl Into<String>,
    ) -> Self {
        self.request_id = Some(request_id.into());
        self.trace_id = Some(trace_id.into());
        self
    }

    pub fn with_turn_id(mut self, turn_id: impl Into<String>) -> Self {
        self.turn_id = Some(turn_id.into());
        self
    }

    pub fn with_workspace(
        mut self,
        workspace_path: impl Into<String>,
        workspace_key: impl Into<String>,
    ) -> Self {
        self.workspace_path = Some(workspace_path.into());
        self.workspace_key = Some(workspace_key.into());
        self
    }

    pub fn with_account_access(mut self, access: RuntimeAccountAccess) -> Self {
        self.account_access = Some(access);
        self
    }

    pub fn with_expected_account_scope(mut self, account_scope: impl Into<String>) -> Self {
        self.expected_account_scope = Some(account_scope.into());
        self
    }

    pub fn with_rejected_project_token_fingerprint(
        mut self,
        fingerprint: impl Into<String>,
    ) -> Self {
        self.rejected_project_token_fingerprint = Some(fingerprint.into());
        self
    }

    /// Enables per-attempt provider runtime headers / account credential
    /// resolution. Without a resolver the client keeps the static API-key path.
    pub fn with_runtime_headers_resolver(
        mut self,
        resolver: impl Into<RuntimeHeadersResolverHandle>,
    ) -> Self {
        self.runtime_headers_resolver = Some(resolver.into());
        self
    }

    /// Overrides the default proxy-aware HTTP client (host injection/tests).
    pub fn with_http_client(mut self, http: reqwest::Client) -> Self {
        self.http = Ok(http);
        self
    }

    /// Rebuilds the default HTTP client from explicit proxy settings.
    pub fn with_proxy_settings(mut self, settings: &proxy::ProxySettings) -> Self {
        self.http = proxy::build_http_client(settings, false, |builder| builder);
        self
    }

    /// Apply per-request credentials (account API key / dynamic headers).
    pub fn apply_request_auth(&mut self, auth: &RequestAuth) {
        if let Some(api_key) = &auth.api_key {
            self.api_key = Some(api_key.clone());
        }
        for (name, value) in &auth.headers {
            replace_header_case_insensitive(&mut self.headers, name, value);
        }
    }

    pub fn with_auth(mut self, auth: &RequestAuth) -> Self {
        self.apply_request_auth(auth);
        self
    }

    fn effective_options(&self, request: &ChatRequest) -> ModelOptions {
        // Precedence: explicit top-level request max_output_tokens > request.options
        // > client default options. The resolved options still pass through the
        // protocol builder's `validate_options` range checks.
        ModelOptions {
            reasoning_level: request
                .options
                .reasoning_level
                .clone()
                .or_else(|| self.options.reasoning_level.clone()),
            max_output_tokens: request
                .max_output_tokens
                .or(request.options.max_output_tokens)
                .or(self.options.max_output_tokens),
        }
    }

    fn request_context(&self, request: &ChatRequest) -> RequestContext {
        let request_id = self
            .request_id
            .clone()
            .unwrap_or_else(|| next_identity("req"));
        let trace_id = self
            .trace_id
            .clone()
            .unwrap_or_else(|| next_identity("trace"));
        RequestContext {
            api_type: self.api_type,
            model: self.model.clone(),
            provider_id: self.provider_id.clone(),
            base_url: self.base_url.clone(),
            api_key: self.api_key.clone(),
            headers: self.headers.clone(),
            model_config: self.model_config.clone(),
            options: self.effective_options(request),
            session_id: self.session_id.clone(),
            request_id: Some(request_id),
            trace_id: Some(trace_id),
        }
    }

    fn secrets(&self) -> Vec<String> {
        self.api_key
            .iter()
            .filter(|key| !key.is_empty())
            .cloned()
            .collect()
    }

    fn prepare(
        &self,
        request: &ChatRequest,
    ) -> Result<(RequestContext, PreparedRequest), LlmError> {
        let ctx = self.request_context(request);
        let prepared = build_request(&ctx, request)?;
        Ok((ctx, prepared))
    }

    fn build_runtime_headers_request(
        &self,
        request: &ChatRequest,
    ) -> Result<ProviderRuntimeHeadersRequest, LlmError> {
        let provider_id = self
            .provider_id
            .clone()
            .map(|value| value.trim().to_string())
            .filter(|value| !value.is_empty())
            .ok_or_else(|| {
                LlmError::invalid_model_request(
                    "provider runtime headers require a non-empty provider id",
                )
            })?;
        let session_id = self
            .session_id
            .clone()
            .map(|value| value.trim().to_string())
            .filter(|value| !value.is_empty())
            .ok_or_else(|| {
                LlmError::invalid_model_request(
                    "provider runtime headers require a non-empty session id",
                )
            })?;
        let workspace_path = self
            .workspace_path
            .clone()
            .map(|value| value.trim().to_string())
            .filter(|value| !value.is_empty())
            .ok_or_else(|| {
                LlmError::invalid_model_request(
                    "provider runtime headers require a non-empty workspace path",
                )
            })?;
        let workspace_key = self
            .workspace_key
            .clone()
            .map(|value| value.trim().to_string())
            .filter(|value| !value.is_empty())
            .unwrap_or_else(|| workspace_path.clone());
        let mut model_selection = ModelSelection::new(provider_id.clone(), self.model.clone());
        if let Some(level) = self.effective_options(request).reasoning_level.as_deref() {
            model_selection = model_selection.with_reasoning_level(level);
        }
        Ok(ProviderRuntimeHeadersRequest {
            request_id: next_identity("provider_headers"),
            session_id,
            turn_id: self.turn_id.clone(),
            workspace_path,
            workspace_key,
            workspace_identity: None,
            remote_session_id: None,
            model_selection,
            provider_id,
            account_access: self.account_access.clone(),
            expected_account_scope: self.expected_account_scope.clone(),
            rejected_project_token_fingerprint: self.rejected_project_token_fingerprint.clone(),
            reason: RuntimeHeadersRequestReason::ModelRequest,
        })
    }

    /// Resolves runtime headers/account credentials for one HTTP attempt.
    ///
    /// Fail-closed: any resolver error or a `NotApplied` outcome returns an
    /// error before the request is prepared or sent. The returned client is a
    /// clone carrying the resolved API key and headers, so retries re-resolve
    /// against the latest account state without mutating `self`.
    async fn resolve_attempt_client(
        &self,
        request: &ChatRequest,
    ) -> Result<ProviderClient, LlmError> {
        let Some(resolver) = self.runtime_headers_resolver.as_ref() else {
            return Ok(self.clone());
        };
        let request = self.build_runtime_headers_request(request)?;
        match resolver.resolve(&request).await? {
            ProviderRuntimeHeadersOutcome::Applied(material) => {
                if !material.has_material() {
                    return Err(LlmError::model_request_auth_missing(
                        "Provider request auth is missing.",
                    ));
                }
                let mut client = self.clone();
                if let Some(api_key) = material.api_key {
                    let api_key = api_key.trim();
                    if !api_key.is_empty() {
                        client.api_key = Some(api_key.to_string());
                    }
                }
                for (name, value) in material.headers {
                    let name = name.trim();
                    if name.is_empty() || value.is_empty() {
                        continue;
                    }
                    replace_header_case_insensitive(&mut client.headers, name, &value);
                }
                Ok(client)
            }
            ProviderRuntimeHeadersOutcome::NotApplied { error_message } => {
                Err(LlmError::model_request_auth_missing(
                    error_message
                        .unwrap_or_else(|| "Provider request auth is missing.".to_string()),
                ))
            }
        }
    }

    async fn send(&self, prepared: &PreparedRequest) -> Result<reqwest::Response, LlmError> {
        let secrets = self.secrets();
        let body = serde_json::to_vec(&prepared.body).map_err(|error| {
            LlmError::invalid_model_request(format!("Failed to encode request body: {error}"))
        })?;
        let client = self.http.as_ref().map_err(proxy_config_error)?.clone();
        let mut builder = client.post(&prepared.url).body(body);
        for (name, value) in &prepared.headers {
            builder = builder.header(name, value);
        }
        builder
            .send()
            .await
            .map_err(|error| map_reqwest_error(error, &secrets))
    }

    async fn error_from_response(response: reqwest::Response, secrets: &[String]) -> LlmError {
        let status = response.status().as_u16();
        let headers = response_headers(&response);
        let body_bytes = response.bytes().await.unwrap_or_default();
        let parsed: Option<Value> = serde_json::from_slice(&body_bytes).ok();
        let error = classify_http_error(status, &headers, parsed.as_ref());
        redact_error(error, secrets)
    }

    /// Send a streaming request (`stream: true`) and return the normalized
    /// event stream. The stream begins with `StreamEvent::Start` and ends with
    /// `StreamEvent::Finish` (or an error).
    pub async fn stream(&self, request: &ChatRequest) -> Result<ProviderStream, LlmError> {
        let mut request = request.clone();
        request.stream = true;
        let client = self.resolve_attempt_client(&request).await?;
        let (ctx, prepared) = client.prepare(&request)?;
        let response = client.send(&prepared).await?;
        let secrets = client.secrets();
        if !response.status().is_success() {
            return Err(Self::error_from_response(response, &secrets).await);
        }
        let timeout_ms =
            resolve_model_stream_idle_timeout_ms(Some(client.stream_idle_timeout_ms), None);
        let stream =
            ProviderStream::new(response, ctx.api_type, timeout_ms, client.api_key.clone());
        Ok(stream)
    }

    /// Send a non-streaming request (`stream: false`) and parse the response.
    pub async fn complete(&self, request: &ChatRequest) -> Result<ChatResponse, LlmError> {
        let mut request = request.clone();
        request.stream = false;
        let client = self.resolve_attempt_client(&request).await?;
        let (ctx, prepared) = client.prepare(&request)?;
        let secrets = client.secrets();
        let response = client.send(&prepared).await?;
        if !response.status().is_success() {
            return Err(Self::error_from_response(response, &secrets).await);
        }
        let bytes = response
            .bytes()
            .await
            .map_err(|error| map_reqwest_error(error, &secrets))?;
        let value: Value = serde_json::from_slice(&bytes).map_err(|_| {
            LlmError::invalid_model_response("Model returned a non-JSON response body.")
        })?;
        if let Some(failure) = read_provider_business_failure_from_body(&value) {
            let status = failure.status_code.or_else(|| {
                failure
                    .provider_code
                    .as_deref()
                    .and_then(crate::error::provider_code_to_status)
            });
            let mut error = classify_provider_business_failure(&failure, status, None);
            error = error.with_provider_details(extract_provider_details_from_body(&value));
            return Err(redact_error(error, &secrets));
        }
        let mut parser = ProtocolParser::new(ctx.api_type);
        parser
            .parse_response_json(&value)
            .map_err(|error| redact_error(error, &secrets))
    }

    fn max_attempts(&self) -> u32 {
        match self.retry_budget {
            Some(ModelRetryBudget::SingleAttempt) => 1,
            Some(ModelRetryBudget::Unbounded) => u32::MAX,
            _ => self.retry.max_attempts.max(1),
        }
    }

    fn retry_delay_ms(&self, attempt: u32, error: &LlmError) -> u64 {
        calculate_retry_delay(&self.retry, attempt, error.retry_after_ms)
    }

    /// Non-streaming completion with the upstream retry policy (retryable
    /// normalized failures, exponential backoff with jitter and Retry-After).
    pub async fn complete_with_retry(
        &self,
        request: &ChatRequest,
    ) -> Result<ChatResponse, LlmError> {
        let max_attempts = self.max_attempts();
        let mut attempt = 1u32;
        loop {
            match self.complete(request).await {
                Ok(response) => return Ok(response),
                Err(error) => {
                    if !error.is_retryable() || attempt >= max_attempts {
                        return Err(error);
                    }
                    let delay = self.retry_delay_ms(attempt, &error);
                    if delay > 0 {
                        tokio::time::sleep(Duration::from_millis(delay)).await;
                    }
                    attempt = attempt.saturating_add(1);
                }
            }
        }
    }

    /// Streaming request retried only on initial HTTP/normalized failures.
    /// Mid-stream failures are surfaced through the `ProviderStream`; upstream
    /// boundary retry for mid-stream failures is documented as not yet ported.
    pub async fn stream_with_retry(
        &self,
        request: &ChatRequest,
    ) -> Result<ProviderStream, LlmError> {
        let max_attempts = self.max_attempts();
        let mut attempt = 1u32;
        loop {
            match self.stream(request).await {
                Ok(stream) => return Ok(stream),
                Err(error) => {
                    if !error.is_retryable() || attempt >= max_attempts {
                        return Err(error);
                    }
                    let delay = self.retry_delay_ms(attempt, &error);
                    if delay > 0 {
                        tokio::time::sleep(Duration::from_millis(delay)).await;
                    }
                    attempt = attempt.saturating_add(1);
                }
            }
        }
    }
}

fn replace_header_case_insensitive(
    headers: &mut BTreeMap<String, String>,
    name: &str,
    value: &str,
) {
    let lower = name.to_ascii_lowercase();
    if let Some(existing) = headers
        .keys()
        .find(|key| key.to_ascii_lowercase() == lower)
        .cloned()
    {
        headers.remove(&existing);
    }
    headers.insert(name.to_string(), value.to_string());
}

fn response_headers(response: &reqwest::Response) -> BTreeMap<String, String> {
    let mut headers = BTreeMap::new();
    for (name, value) in response.headers() {
        if let Ok(value) = value.to_str() {
            headers
                .entry(name.as_str().to_string())
                .or_insert_with(|| value.to_string());
        }
    }
    headers
}

fn map_reqwest_error(error: reqwest::Error, secrets: &[String]) -> LlmError {
    let message = redact_text_string(&error.to_string(), secrets);
    let looks_tls = {
        let mut source: Option<&(dyn std::error::Error + 'static)> =
            std::error::Error::source(&error);
        let mut tls = false;
        let mut depth = 0;
        while let Some(current) = source {
            depth += 1;
            let text = current.to_string().to_ascii_lowercase();
            if text.contains("tls")
                || text.contains("certificate")
                || text.contains("rustls")
                || text.contains("ssl")
            {
                tls = true;
                break;
            }
            if depth > 8 {
                break;
            }
            source = current.source();
        }
        tls
    };
    if error.is_timeout() {
        LlmError::model_request_timeout(message)
    } else if looks_tls {
        LlmError::tls_error(message)
    } else {
        LlmError::network_error(message)
    }
}

fn redact_text_string(text: &str, secrets: &[String]) -> String {
    let refs: Vec<&str> = secrets.iter().map(String::as_str).collect();
    crate::error::redact_text(text, &refs)
}

fn redact_error(error: LlmError, secrets: &[String]) -> LlmError {
    if secrets.is_empty() {
        error
    } else {
        let refs: Vec<&str> = secrets.iter().map(String::as_str).collect();
        error.redacted(&refs)
    }
}

// ---------------------------------------------------------------------------
// Streaming response
// ---------------------------------------------------------------------------

type ByteStream = BoxStream<'static, Result<Bytes, reqwest::Error>>;

/// Normalized streaming event source.
pub struct ProviderStream {
    inner: ByteStream,
    decoder: SseDecoder,
    parser: ProtocolParser,
    queue: VecDeque<Result<StreamEvent, LlmError>>,
    idle_sleep: Option<Pin<Box<Sleep>>>,
    idle_timeout_ms: u64,
    started: bool,
    terminated: bool,
    eof_flushed: bool,
    secret: Option<String>,
}

impl std::fmt::Debug for ProviderStream {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("ProviderStream")
            .field("api_type", &self.parser.api_type())
            .field("idle_timeout_ms", &self.idle_timeout_ms)
            .field("started", &self.started)
            .field("terminated", &self.terminated)
            .finish()
    }
}

impl ProviderStream {
    fn new(
        response: reqwest::Response,
        api_type: ApiType,
        idle_timeout_ms: u64,
        secret: Option<String>,
    ) -> Self {
        let idle_sleep = if idle_timeout_ms > 0 {
            Some(Box::pin(tokio::time::sleep(Duration::from_millis(
                idle_timeout_ms,
            ))))
        } else {
            None
        };
        Self {
            inner: response.bytes_stream().boxed(),
            decoder: SseDecoder::new(),
            parser: ProtocolParser::new(api_type),
            queue: VecDeque::new(),
            idle_sleep,
            idle_timeout_ms,
            started: false,
            terminated: false,
            eof_flushed: false,
            secret: secret.filter(|secret| !secret.is_empty()),
        }
    }

    fn reset_idle(&mut self) {
        if let Some(sleep) = self.idle_sleep.as_mut() {
            if self.idle_timeout_ms > 0 {
                sleep
                    .as_mut()
                    .reset(Instant::now() + Duration::from_millis(self.idle_timeout_ms));
            }
        }
    }

    fn redact(&self, error: LlmError) -> LlmError {
        match &self.secret {
            Some(secret) => error.redacted(&[secret.as_str()]),
            None => error,
        }
    }

    /// Ingest decoded SSE events; returns true when a `[DONE]` sentinel was
    /// seen. On parser error an `Err` item is queued and the stream ends.
    fn ingest_sse_events(&mut self, events: Vec<crate::sse::SseEvent>) -> bool {
        let mut done = false;
        for event in events {
            let is_done = event.is_done();
            match self.parser.feed_sse(&event) {
                Ok(events) => {
                    for event in events {
                        self.queue.push_back(Ok(event));
                    }
                }
                Err(error) => {
                    let error = self.redact(error);
                    self.queue.push_back(Err(error));
                    self.terminated = true;
                    return false;
                }
            }
            if is_done {
                done = true;
                self.terminated = true;
                break;
            }
        }
        done
    }

    fn flush_eof(&mut self) {
        if self.eof_flushed {
            return;
        }
        self.eof_flushed = true;
        let residual = self.decoder.finish();
        if !residual.is_empty() {
            self.ingest_sse_events(residual);
        }
        if !self.terminated || self.queue.iter().all(|item| item.is_ok()) {
            let tail = self.parser.finish();
            for event in tail {
                self.queue.push_back(Ok(event));
            }
        }
        self.terminated = true;
    }

    /// Collect all stream events, returning the first normalized error.
    pub async fn collect_events(mut self) -> Result<Vec<StreamEvent>, LlmError> {
        let mut events = Vec::new();
        while let Some(item) = self.next().await {
            events.push(item?);
        }
        Ok(events)
    }

    /// Collect streamed text deltas plus terminal finish metadata.
    pub async fn collect_text(mut self) -> Result<(String, Option<String>, ModelUsage), LlmError> {
        let mut text = String::new();
        let mut finish_reason = None;
        let mut usage = ModelUsage::default();
        while let Some(item) = self.next().await {
            match item? {
                StreamEvent::TextDelta { text: delta, .. } => text.push_str(&delta),
                StreamEvent::Finish {
                    finish_reason: reason,
                    usage: finish_usage,
                    ..
                } => {
                    finish_reason = Some(reason);
                    usage.merge_from(&finish_usage);
                }
                StreamEvent::Error { error } => return Err(error),
                _ => {}
            }
        }
        Ok((text, finish_reason, usage))
    }
}

impl Stream for ProviderStream {
    type Item = Result<StreamEvent, LlmError>;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        let this = self.as_mut().get_mut();
        loop {
            if let Some(item) = this.queue.pop_front() {
                return Poll::Ready(Some(item));
            }
            if !this.started {
                this.started = true;
                return Poll::Ready(Some(Ok(StreamEvent::Start)));
            }
            if this.terminated {
                return Poll::Ready(None);
            }
            match this.inner.as_mut().poll_next(cx) {
                Poll::Ready(Some(Ok(bytes))) => {
                    this.reset_idle();
                    let events = this.decoder.feed(&bytes);
                    this.ingest_sse_events(events);
                    continue;
                }
                Poll::Ready(Some(Err(error))) => {
                    let secrets: Vec<String> = this.secret.clone().into_iter().collect();
                    let mapped = map_reqwest_error(error, &secrets);
                    this.terminated = true;
                    return Poll::Ready(Some(Err(mapped)));
                }
                Poll::Ready(None) => {
                    this.flush_eof();
                    continue;
                }
                Poll::Pending => {
                    if let Some(sleep) = this.idle_sleep.as_mut() {
                        if sleep.as_mut().poll(cx).is_ready() {
                            let timeout = this.idle_timeout_ms;
                            let error =
                                this.redact(LlmError::stream_idle_timeout(timeout, timeout));
                            this.terminated = true;
                            return Poll::Ready(Some(Err(error)));
                        }
                    }
                    return Poll::Pending;
                }
            }
        }
    }
}
