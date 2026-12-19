//! Native Rust implementation of the WitCode v4.2.0 provider core.
//!
//! This crate mirrors the wire-facing behaviour of WitCode's provider package and
//! model adapter without depending on Node.js or TypeScript code:
//!
//! * provider / model configuration types and rule resolution from the bundled
//!   `witcode-builtin.json` release (included byte-for-byte);
//! * the restricted CEL model option maps and JSON Merge Patch application;
//! * request construction, SSE stream parsing, non-streaming response parsing,
//!   tool-call assembly, usage normalization, error classification and retry
//!   policy for all five API protocols:
//!   `anthropic-messages`, `openai-chat-completions`, `openai-responses`,
//!   `google-generative-ai`, `google-interactions`;
//! * a `reqwest` streaming client and a high-level `ProviderClient` entry point.

// `LlmError` is an intentionally rich public error type mirroring the
// normalized upstream failure shape; boxing it would change the public field
// access contract.
#![allow(clippy::result_large_err)]

pub mod builtin;
pub mod client;
pub mod config;
pub mod error;
pub mod option_map;
pub mod protocol;
pub mod retry;
pub mod rules;
pub mod runtime_headers;
pub mod selection;
pub mod sse;
pub mod types;
pub mod usage;

pub use builtin::{BuiltinConfigRelease, BUNDLED_PROVIDER_CONFIG_JSON};
pub use client::{ProviderClient, ProviderStream, RequestAuth};
pub use config::{
    EnumOptionSpec, LimitOptionSpec, ModelConfig, ModelConfigPatch, ModelInputFormat,
    ModelInputFormatPatch, ModelOptionSpecs, ModelOptionSpecsPatch, ModelOutputFormat,
    ModelOutputFormatPatch, ModelProperties, ModelPropertiesPatch, ProviderAccessConfig,
    ProviderApiConfig, ProviderConfig, ProviderConfigMap, ProviderConfigRule, ProviderTemplate,
    ProviderTemplateMap, ZhipuAccountType,
};
pub use error::{
    classify_http_error, classify_provider_business_failure, parse_retry_after_ms,
    provider_code_to_status, read_provider_business_failure_from_body, redact_headers, redact_text,
    sanitize_error_message, ClassifiedFailure, LlmError, ModelErrorCode, ModelFailureReason,
    ModelRetryReason, ProviderBusinessFailure, ProviderFailureDetails,
};
pub use option_map::{
    apply_ordered_json_merge_patches, compile_model_option_map, compile_model_option_maps,
    evaluate_restricted_cel, CompiledModelOptionMaps, ModelOptionMapError, ModelOptionName,
    ModelOptionValues, RestrictedCelError,
};
pub use protocol::{
    build_request, AnthropicParser, GoogleGenerativeParser, GoogleInteractionsParser,
    OpenAiChatParser, OpenAiResponsesParser, PreparedRequest, ProtocolParser, RequestContext,
};
pub use retry::{
    calculate_retry_delay, resolve_ai_sdk_model_retry_options,
    resolve_model_stream_idle_timeout_ms, resolve_retry_options_for_budget,
    retry_attempt_loop_continues, retry_budget_allows, retry_budget_max_attempts,
    AiSdkModelRetryOptions, ModelRetryBudget, ResolvedAiSdkModelRetryOptions,
    DEFAULT_MODEL_STREAM_IDLE_TIMEOUT_MS, MODEL_STREAM_IDLE_TIMEOUT_RETRY_INCREMENT_MS,
    UNBOUNDED_RETRY_MAX_ATTEMPTS,
};
pub use rules::{CompiledModelConfigRules, RuleResolutionInput};
pub use runtime_headers::{
    filter_runtime_provider_headers, is_sensitive_credential_header, ProviderRuntimeHeadersOutcome,
    ProviderRuntimeHeadersRequest, ProviderRuntimeHeadersResolver, ResolvedProviderRuntimeHeaders,
    RuntimeAccountAccess, RuntimeAccountAccessType, RuntimeHeadersFuture,
    RuntimeHeadersRequestReason, RuntimeHeadersResolverHandle,
};
pub use selection::{
    complete_new_model_selection, default_classify_provider, normalize_model_selection,
    resolve_effective_model_selection, resolve_initial_model_selection,
    validate_model_selection_options, AccountAvailability, AccountProviderState,
    EffectiveModelSelectionInput, EffectiveModelSelectionResult, InitialModelSelectionResolution,
    ModelSelection, ModelSelectionIssue, ModelSelectionOptions, ModelSelectionProviderKind,
    ModelSelectionValidation, SelectionModelView, SelectionProviderView, SelectionRegistryView,
};
pub use sse::{SseDecoder, SseEvent};
pub use types::*;
pub use usage::{
    create_model_usage_summary, get_model_usage_context_tokens,
    get_model_usage_input_window_tokens, get_model_usage_total_tokens, has_model_usage,
    ModelServerToolUsage, ModelUsage, ModelUsageSummary,
};
