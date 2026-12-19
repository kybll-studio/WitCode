//! Auto-compaction policy ported from `core/src/compact/policy.ts`.

use serde::{Deserialize, Serialize};

use crate::compact::manual::{estimate_message_tokens, has_enough_messages_to_compact};
use crate::compact::microcompact::LocalMicrocompactPolicyConfig;
use crate::types::ModelInputMessage;

pub const DEFAULT_COMPACT_CONTEXT_WINDOW: u64 = 200_000;
pub const DEFAULT_AUTOCOMPACT_OUTPUT_RESERVE_TOKENS: u64 = 32_000;
pub const PREFLIGHT_AUTOCOMPACT_OUTPUT_RESERVE_TOKENS: u64 = 21_000;
pub const AUTOCOMPACT_OUTPUT_RESERVE_CONTEXT_WINDOW_RATIO: f64 = 0.08;
pub const AUTOCOMPACT_BUFFER_TOKENS: u64 = 13_000;
pub const DEFAULT_AUTOCOMPACT_THRESHOLD_PERCENT: u32 = 100;
pub const MAX_CONSECUTIVE_AUTOCOMPACT_FAILURES: u32 = 3;

/// Upstream `DEFAULT_WITCODE_MODEL_CONTEXT_BUDGET_STRATEGY` is `"preflight-v1"`.
pub const DEFAULT_WITCODE_MODEL_CONTEXT_BUDGET_STRATEGY: ModelContextBudgetStrategy =
    ModelContextBudgetStrategy::PreflightV1;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
#[serde(rename_all = "kebab-case")]
pub enum ModelContextBudgetStrategy {
    Legacy,
    #[default]
    PreflightV1,
}

/// Upstream `AutoCompactPolicyConfig`.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AutoCompactPolicyConfig {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub enabled: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context_window: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_output_tokens: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model_context_budget_strategy: Option<ModelContextBudgetStrategy>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub summary_reserve_tokens: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub buffer_tokens: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub threshold_percent_override: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_consecutive_failures: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub microcompact: Option<LocalMicrocompactPolicyConfig>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AutoCompactTokenSource {
    Estimate,
    ProviderUsage,
}

/// Upstream `AutoCompactTokenOverride`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AutoCompactTokenOverride {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub base_token_count: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_read_tokens: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_write_tokens: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context_usage_token_count: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub incremental_token_count: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output_tokens: Option<u64>,
    pub source: AutoCompactTokenSource,
    pub token_count: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AutoCompactReason {
    Disabled,
    NotEnoughMessages,
    CircuitBreaker,
    BelowThreshold,
    AboveThreshold,
}

/// Upstream `AutoCompactDecision`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AutoCompactDecision {
    pub should_compact: bool,
    pub token_count: u64,
    pub token_source: AutoCompactTokenSource,
    pub estimated_token_count: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub provider_cache_read_tokens: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub provider_cache_write_tokens: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub provider_base_token_count: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub provider_context_usage_token_count: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub provider_incremental_token_count: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub provider_output_tokens: Option<u64>,
    pub threshold: u64,
    pub context_window: u64,
    pub effective_context_window: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_output_tokens: Option<u64>,
    pub model_context_budget_strategy: ModelContextBudgetStrategy,
    pub output_reserve_tokens: u64,
    pub threshold_percent: u32,
    pub reason: AutoCompactReason,
}

/// Input for `should_auto_compact`.
pub struct AutoCompactInput<'a> {
    pub messages: &'a [ModelInputMessage],
    pub config: &'a AutoCompactPolicyConfig,
    pub consecutive_failures: u32,
    pub token_override: Option<&'a AutoCompactTokenOverride>,
    /// Caller-provided history sufficiency check; defaults to evaluating
    /// `has_enough_messages_to_compact(messages)`.
    pub has_enough_history: Option<bool>,
}

impl<'a> AutoCompactInput<'a> {
    pub fn new(messages: &'a [ModelInputMessage], config: &'a AutoCompactPolicyConfig) -> Self {
        Self {
            messages,
            config,
            consecutive_failures: 0,
            token_override: None,
            has_enough_history: None,
        }
    }
}

/// Upstream `positiveInt`: a non-negative finite number rounded down.
/// Options are already non-negative integers, so `Some(0)` stays `Some(0)`.
fn configured(value: Option<u64>) -> Option<u64> {
    value
}

pub fn get_effective_context_window_size(config: &AutoCompactPolicyConfig) -> u64 {
    let context_window =
        configured(config.context_window).unwrap_or(DEFAULT_COMPACT_CONTEXT_WINDOW);
    let reserve = get_auto_compact_output_reserve_tokens(config).min(context_window);
    context_window.saturating_sub(reserve)
}

pub fn get_auto_compact_output_reserve_tokens(config: &AutoCompactPolicyConfig) -> u64 {
    let max_output_tokens = configured(config.max_output_tokens);
    let context_window =
        configured(config.context_window).unwrap_or(DEFAULT_COMPACT_CONTEXT_WINDOW);
    let ratio_reserve = ((context_window as u128) * 8 / 100) as u64;
    let window_reserve = PREFLIGHT_AUTOCOMPACT_OUTPUT_RESERVE_TOKENS.max(ratio_reserve);
    max_output_tokens
        .unwrap_or(DEFAULT_AUTOCOMPACT_OUTPUT_RESERVE_TOKENS)
        .min(window_reserve)
}

pub fn get_auto_compact_threshold(config: &AutoCompactPolicyConfig) -> u64 {
    let effective = get_effective_context_window_size(config);
    let buffer = configured(config.buffer_tokens).unwrap_or(AUTOCOMPACT_BUFFER_TOKENS);
    effective.saturating_sub(buffer)
}

pub fn should_auto_compact(input: AutoCompactInput<'_>) -> AutoCompactDecision {
    let config = input.config;
    let context_window =
        configured(config.context_window).unwrap_or(DEFAULT_COMPACT_CONTEXT_WINDOW);
    let effective_context_window = get_effective_context_window_size(config);
    let output_reserve_tokens = get_auto_compact_output_reserve_tokens(config).min(context_window);
    let threshold = get_auto_compact_threshold(config);
    let threshold_percent = DEFAULT_AUTOCOMPACT_THRESHOLD_PERCENT;
    let estimated_token_count = estimate_message_tokens(input.messages);
    let token_count = input
        .token_override
        .map(|value| value.token_count)
        .unwrap_or(estimated_token_count);
    let token_source = input
        .token_override
        .map(|value| value.source)
        .unwrap_or(AutoCompactTokenSource::Estimate);

    let decision_with = |should_compact: bool, reason: AutoCompactReason| AutoCompactDecision {
        should_compact,
        token_count,
        token_source,
        estimated_token_count,
        provider_cache_read_tokens: input.token_override.and_then(|v| v.cache_read_tokens),
        provider_cache_write_tokens: input.token_override.and_then(|v| v.cache_write_tokens),
        provider_base_token_count: input.token_override.and_then(|v| v.base_token_count),
        provider_context_usage_token_count: input
            .token_override
            .and_then(|v| v.context_usage_token_count),
        provider_incremental_token_count: input
            .token_override
            .and_then(|v| v.incremental_token_count),
        provider_output_tokens: input.token_override.and_then(|v| v.output_tokens),
        threshold,
        context_window,
        effective_context_window,
        max_output_tokens: configured(config.max_output_tokens),
        model_context_budget_strategy: DEFAULT_WITCODE_MODEL_CONTEXT_BUDGET_STRATEGY,
        output_reserve_tokens,
        threshold_percent,
        reason,
    };

    if config.enabled == Some(false) {
        return decision_with(false, AutoCompactReason::Disabled);
    }

    let enough_history = input
        .has_enough_history
        .unwrap_or_else(|| has_enough_messages_to_compact(input.messages));
    if !enough_history {
        return decision_with(false, AutoCompactReason::NotEnoughMessages);
    }

    let max_failures = configured(config.max_consecutive_failures.map(u64::from))
        .map(|value| value as u32)
        .unwrap_or(MAX_CONSECUTIVE_AUTOCOMPACT_FAILURES);
    if input.consecutive_failures >= max_failures {
        return decision_with(false, AutoCompactReason::CircuitBreaker);
    }

    if token_count < threshold {
        return decision_with(false, AutoCompactReason::BelowThreshold);
    }

    decision_with(true, AutoCompactReason::AboveThreshold)
}
