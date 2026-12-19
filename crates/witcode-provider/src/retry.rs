//! Retry policy parameters, budgets and delay calculation mirrored from the
//! upstream WitCode adapter (`retry-policy.ts`, `retry-budget.ts`,
//! `runner-retry.ts`, `stream-idle-timeout.ts`).

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

pub const DEFAULT_RETRY_MAX_RETRIES: u32 = 10;
pub const DEFAULT_RETRY_BASE_DELAY_MS: u64 = 2_000;
pub const DEFAULT_RETRY_BACKOFF_FACTOR: f64 = 2.0;
pub const DEFAULT_RETRY_MAX_DELAY_MS: u64 = 60_000;
pub const DEFAULT_MAX_ATTEMPTS: u32 = DEFAULT_RETRY_MAX_RETRIES + 1;

pub const ENV_MODEL_RETRY_MAX_RETRIES: &str = "WITCODE_MODEL_RETRY_MAX_RETRIES";
pub const ENV_MODEL_RETRY_BASE_DELAY_MS: &str = "WITCODE_MODEL_RETRY_BASE_DELAY_MS";
pub const ENV_MODEL_RETRY_BACKOFF_FACTOR: &str = "WITCODE_MODEL_RETRY_BACKOFF_FACTOR";
pub const ENV_MODEL_RETRY_MAX_DELAY_MS: &str = "WITCODE_MODEL_RETRY_MAX_DELAY_MS";

pub const MAX_REASONABLE_RETRY_AFTER_MS: u64 = 5 * 60_000;
const RETRY_WAIT_JITTER_RATIO: f64 = 0.2;
const RETRY_WAIT_JITTER_MAX_MS: f64 = 5_000.0;

/// Retry options before env/default resolution. Mirrors upstream
/// `AiSdkModelRetryOptions`.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AiSdkModelRetryOptions {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_attempts: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub base_delay_ms: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub backoff_factor: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_delay_ms: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub jitter: Option<bool>,
}

/// Fully resolved retry options. Defaults match upstream:
/// maxAttempts 11 (10 retries + first), base 2000ms, factor 2, max 60000ms,
/// jitter enabled.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ResolvedAiSdkModelRetryOptions {
    pub max_attempts: u32,
    pub base_delay_ms: u64,
    pub backoff_factor: f64,
    pub max_delay_ms: u64,
    pub jitter: bool,
}

impl Default for ResolvedAiSdkModelRetryOptions {
    fn default() -> Self {
        Self {
            max_attempts: DEFAULT_MAX_ATTEMPTS,
            base_delay_ms: DEFAULT_RETRY_BASE_DELAY_MS,
            backoff_factor: DEFAULT_RETRY_BACKOFF_FACTOR,
            max_delay_ms: DEFAULT_RETRY_MAX_DELAY_MS,
            jitter: true,
        }
    }
}

/// Runtime-only retry budget tier (`ModelRetryBudget`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ModelRetryBudget {
    Default,
    Unbounded,
    SingleAttempt,
}

/// Sentinel written to status events for "unbounded" max attempts.
pub const UNBOUNDED_RETRY_MAX_ATTEMPTS: u32 = 0;
pub const SINGLE_ATTEMPT_MAX_ATTEMPTS: u32 = 1;

fn parse_non_negative_integer(value: Option<&str>) -> Option<u64> {
    let value = value?.trim();
    if value.is_empty() {
        return None;
    }
    let parsed: f64 = value.parse().ok()?;
    if !parsed.is_finite() || parsed < 0.0 {
        return None;
    }
    Some(parsed.floor() as u64)
}

fn parse_positive_number(value: Option<&str>) -> Option<f64> {
    let value = value?.trim();
    if value.is_empty() {
        return None;
    }
    let parsed: f64 = value.parse().ok()?;
    if !parsed.is_finite() || parsed <= 0.0 {
        return None;
    }
    Some(parsed)
}

fn normalize_positive_integer(value: Option<u32>, fallback: u32) -> u32 {
    value.map(|value| value.max(1)).unwrap_or(fallback)
}

fn normalize_positive_number(value: Option<f64>, fallback: f64) -> f64 {
    match value {
        Some(value) if value.is_finite() && value > 0.0 => value,
        _ => fallback,
    }
}

fn normalize_non_negative_integer_u64(value: Option<u64>, fallback: u64) -> u64 {
    value.unwrap_or(fallback)
}

/// Resolve retry options using a map of environment variables. Matches
/// upstream precedence: explicit option, then env, then default.
pub fn resolve_ai_sdk_model_retry_options(
    options: Option<&AiSdkModelRetryOptions>,
    env: &HashMap<String, String>,
) -> ResolvedAiSdkModelRetryOptions {
    resolve_with_env_lookup(options, |name| env.get(name).cloned())
}

/// Resolve retry options with a custom environment lookup closure (useful
/// with `std::env::var` without allocating a map).
pub fn resolve_ai_sdk_model_retry_options_with<F>(
    options: Option<&AiSdkModelRetryOptions>,
    env: F,
) -> ResolvedAiSdkModelRetryOptions
where
    F: Fn(&str) -> Option<String>,
{
    resolve_with_env_lookup(options, env)
}

fn resolve_with_env_lookup<F>(
    options: Option<&AiSdkModelRetryOptions>,
    env: F,
) -> ResolvedAiSdkModelRetryOptions
where
    F: Fn(&str) -> Option<String>,
{
    let env_max_retries = parse_non_negative_integer(env(ENV_MODEL_RETRY_MAX_RETRIES).as_deref());
    let env_options = AiSdkModelRetryOptions {
        max_attempts: env_max_retries.and_then(|retries| {
            u32::try_from(retries)
                .ok()
                .and_then(|retries| retries.checked_add(1))
        }),
        base_delay_ms: parse_non_negative_integer(env(ENV_MODEL_RETRY_BASE_DELAY_MS).as_deref()),
        backoff_factor: parse_positive_number(env(ENV_MODEL_RETRY_BACKOFF_FACTOR).as_deref()),
        max_delay_ms: parse_non_negative_integer(env(ENV_MODEL_RETRY_MAX_DELAY_MS).as_deref()),
        jitter: None,
    };
    let defaults = ResolvedAiSdkModelRetryOptions::default();
    ResolvedAiSdkModelRetryOptions {
        backoff_factor: normalize_positive_number(
            options.and_then(|value| value.backoff_factor),
            normalize_positive_number(env_options.backoff_factor, defaults.backoff_factor),
        ),
        base_delay_ms: normalize_non_negative_integer_u64(
            options.and_then(|value| value.base_delay_ms),
            env_options.base_delay_ms.unwrap_or(defaults.base_delay_ms),
        ),
        jitter: options
            .and_then(|value| value.jitter)
            .unwrap_or(defaults.jitter),
        max_attempts: normalize_positive_integer(
            options.and_then(|value| value.max_attempts),
            env_options
                .max_attempts
                .filter(|value| *value >= 1)
                .unwrap_or(defaults.max_attempts),
        ),
        max_delay_ms: normalize_non_negative_integer_u64(
            options.and_then(|value| value.max_delay_ms),
            env_options.max_delay_ms.unwrap_or(defaults.max_delay_ms),
        ),
    }
}

pub fn is_unbounded_retry_budget(budget: Option<ModelRetryBudget>) -> bool {
    budget == Some(ModelRetryBudget::Unbounded)
}

pub fn is_single_attempt_retry_budget(budget: Option<ModelRetryBudget>) -> bool {
    budget == Some(ModelRetryBudget::SingleAttempt)
}

/// Resolve effective retry options for the given budget tier. The
/// `single-attempt` tier collapses `max_attempts` to 1; `unbounded` keeps the
/// same backoff curve and is applied at the retry gates.
pub fn resolve_retry_options_for_budget(
    retry: &ResolvedAiSdkModelRetryOptions,
    budget: Option<ModelRetryBudget>,
) -> ResolvedAiSdkModelRetryOptions {
    if is_single_attempt_retry_budget(budget) {
        ResolvedAiSdkModelRetryOptions {
            max_attempts: SINGLE_ATTEMPT_MAX_ATTEMPTS,
            ..retry.clone()
        }
    } else {
        retry.clone()
    }
}

/// Whether another retry is allowed after `retry_budget_attempt` retries
/// (unbounded is always allowed).
pub fn retry_budget_allows(
    budget: Option<ModelRetryBudget>,
    retry_budget_attempt: u32,
    max_attempts: u32,
) -> bool {
    is_unbounded_retry_budget(budget) || retry_budget_attempt < max_attempts
}

/// Whether the attempt loop continues for the 1-based `attempt`.
pub fn retry_attempt_loop_continues(
    budget: Option<ModelRetryBudget>,
    attempt: u32,
    loop_max_attempts: u32,
) -> bool {
    is_unbounded_retry_budget(budget) || attempt <= loop_max_attempts
}

/// `maxAttempts` written into status events: 0 is the unbounded sentinel.
pub fn retry_budget_max_attempts(budget: Option<ModelRetryBudget>, max_attempts: u32) -> u32 {
    if is_unbounded_retry_budget(budget) {
        UNBOUNDED_RETRY_MAX_ATTEMPTS
    } else {
        max_attempts
    }
}

/// Upper bound added after a provider Retry-After / admission cooldown when
/// jitter is enabled: min(20% of wait, 5s).
pub fn retry_wait_jitter_spread_ms(wait_ms: u64) -> u64 {
    if wait_ms == 0 {
        return 0;
    }
    let spread = (wait_ms as f64 * RETRY_WAIT_JITTER_RATIO).min(RETRY_WAIT_JITTER_MAX_MS);
    spread.round() as u64
}

fn is_reasonable_retry_after_ms(value: Option<u64>, exponential_delay_ms: f64) -> Option<u64> {
    let value = value?;
    if value <= MAX_REASONABLE_RETRY_AFTER_MS || (value as f64) < exponential_delay_ms {
        Some(value)
    } else {
        None
    }
}

fn next_unit_sample() -> f64 {
    static STATE: AtomicU64 = AtomicU64::new(0);
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_nanos() as u64)
        .unwrap_or(0);
    let mixed = now ^ STATE.fetch_add(0x9E3779B97F4A7C15, Ordering::Relaxed);
    let mut x = mixed.wrapping_mul(0x2545F4914F6CDD1D);
    x ^= x >> 12;
    x ^= x << 25;
    x ^= x >> 27;
    let value = x.wrapping_mul(0x2545F4914F6CDD1D) >> 11;
    (value as f64) / ((1u64 << 53) as f64)
}

/// Calculate retry delay with upstream semantics:
///
/// * `uncapped = baseDelay * backoffFactor^(attempt-1)`, `capped = min(uncapped, maxDelay)`;
/// * a reasonable provider `retryAfterMs` (`<= 5min` or `< uncapped`) wins;
///   with jitter, add a positive jitter of up to min(20%, 5s);
/// * otherwise return `capped` with 50%-100% downward jitter when enabled;
/// * never wait less than a provider-requested Retry-After.
pub fn calculate_retry_delay(
    retry: &ResolvedAiSdkModelRetryOptions,
    attempt: u32,
    retry_after_ms: Option<u64>,
) -> u64 {
    calculate_retry_delay_with_sample(retry, attempt, retry_after_ms, next_unit_sample())
}

/// Deterministic variant taking a `[0, 1)` random sample (used by tests).
pub fn calculate_retry_delay_with_sample(
    retry: &ResolvedAiSdkModelRetryOptions,
    attempt: u32,
    retry_after_ms: Option<u64>,
    sample: f64,
) -> u64 {
    let sample = sample.clamp(0.0, 1.0);
    let exponent = attempt.saturating_sub(1) as i32;
    let uncapped = retry.base_delay_ms as f64 * retry.backoff_factor.powi(exponent);
    let capped = uncapped.min(retry.max_delay_ms as f64);

    if let Some(retry_after) = is_reasonable_retry_after_ms(retry_after_ms, uncapped) {
        if !retry.jitter {
            return retry_after;
        }
        let spread = retry_wait_jitter_spread_ms(retry_after) as f64;
        return retry_after + (sample * spread).round() as u64;
    }

    if !retry.jitter || capped <= 0.0 {
        return capped.round().max(0.0) as u64;
    }
    (capped * (0.5 + sample * 0.5)).round().max(0.0) as u64
}

/// Admission cooldown: wait `max(local_backoff, min(cooldown, 5min))`.
pub fn apply_admission_retry_cooldown(backoff_ms: u64, cooldown_ms: u64) -> u64 {
    if cooldown_ms == 0 {
        return backoff_ms;
    }
    backoff_ms.max(cooldown_ms.min(MAX_REASONABLE_RETRY_AFTER_MS))
}

/// Final retry wait combining local backoff and admission cooldown, with an
/// optional positive jitter applied only when the cooldown actually extended
/// the wait (capped at 5 minutes overall).
pub fn retry_delay_with_admission_cooldown(
    backoff_ms: u64,
    jitter: bool,
    cooldown_ms: u64,
    sample: f64,
) -> u64 {
    let wait_ms = apply_admission_retry_cooldown(backoff_ms, cooldown_ms);
    if jitter && wait_ms > backoff_ms {
        let spread = retry_wait_jitter_spread_ms(wait_ms) as f64;
        (wait_ms as f64 + (sample.clamp(0.0, 1.0) * spread).round())
            .min(MAX_REASONABLE_RETRY_AFTER_MS as f64)
            .round() as u64
    } else {
        wait_ms
    }
}

pub const DEFAULT_MODEL_STREAM_IDLE_TIMEOUT_MS: u64 = 600_000;
pub const MODEL_STREAM_IDLE_TIMEOUT_RETRY_INCREMENT_MS: u64 = 30_000;

/// Upstream `resolveModelStreamIdleTimeoutMs`: default 600s, adding 30s per
/// retry attempt; a non-positive base disables the timeout.
pub fn resolve_model_stream_idle_timeout_ms(
    base_timeout_ms: Option<u64>,
    retry_number: Option<u32>,
) -> u64 {
    let base = match base_timeout_ms {
        Some(value) if value > 0 => value,
        Some(0) => return 0,
        _ => DEFAULT_MODEL_STREAM_IDLE_TIMEOUT_MS,
    };
    base.saturating_add(
        retry_number.unwrap_or(0) as u64 * MODEL_STREAM_IDLE_TIMEOUT_RETRY_INCREMENT_MS,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_match_upstream() {
        let resolved = resolve_ai_sdk_model_retry_options(None, &HashMap::new());
        assert_eq!(
            resolved,
            ResolvedAiSdkModelRetryOptions {
                max_attempts: 11,
                base_delay_ms: 2_000,
                backoff_factor: 2.0,
                max_delay_ms: 60_000,
                jitter: true,
            }
        );
    }

    #[test]
    fn env_parsing_matches_upstream_names_and_validation() {
        let mut env = HashMap::new();
        env.insert(ENV_MODEL_RETRY_MAX_RETRIES.into(), "3".into());
        env.insert(ENV_MODEL_RETRY_BASE_DELAY_MS.into(), "500".into());
        env.insert(ENV_MODEL_RETRY_BACKOFF_FACTOR.into(), "1.5".into());
        env.insert(ENV_MODEL_RETRY_MAX_DELAY_MS.into(), "10000".into());
        let resolved = resolve_ai_sdk_model_retry_options(None, &env);
        assert_eq!(resolved.max_attempts, 4);
        assert_eq!(resolved.base_delay_ms, 500);
        assert_eq!(resolved.backoff_factor, 1.5);
        assert_eq!(resolved.max_delay_ms, 10_000);

        env.insert(ENV_MODEL_RETRY_MAX_RETRIES.into(), "-1".into());
        env.insert(ENV_MODEL_RETRY_BACKOFF_FACTOR.into(), "0".into());
        let resolved = resolve_ai_sdk_model_retry_options(None, &env);
        assert_eq!(resolved.max_attempts, 11);
        assert_eq!(resolved.backoff_factor, 2.0);

        let explicit = AiSdkModelRetryOptions {
            max_attempts: Some(2),
            ..Default::default()
        };
        let resolved = resolve_ai_sdk_model_retry_options(Some(&explicit), &env);
        assert_eq!(resolved.max_attempts, 2);
    }

    #[test]
    fn delay_backoff_cap_and_jitter() {
        let retry = ResolvedAiSdkModelRetryOptions {
            jitter: false,
            ..Default::default()
        };
        assert_eq!(
            calculate_retry_delay_with_sample(&retry, 1, None, 0.0),
            2_000
        );
        assert_eq!(
            calculate_retry_delay_with_sample(&retry, 2, None, 0.0),
            4_000
        );
        assert_eq!(
            calculate_retry_delay_with_sample(&retry, 10, None, 0.0),
            60_000
        );

        let jitter = ResolvedAiSdkModelRetryOptions::default();
        assert_eq!(
            calculate_retry_delay_with_sample(&jitter, 1, None, 0.0),
            1_000
        );
        assert_eq!(
            calculate_retry_delay_with_sample(&jitter, 1, None, 1.0),
            2_000
        );
    }

    #[test]
    fn retry_after_rules_match_upstream() {
        let retry = ResolvedAiSdkModelRetryOptions {
            jitter: false,
            ..Default::default()
        };
        assert_eq!(
            calculate_retry_delay_with_sample(&retry, 1, Some(5_000), 0.0),
            5_000
        );
        // A Retry-After above 5 minutes is ignored when it exceeds the backoff.
        assert_eq!(calculate_retry_delay(&retry, 1, Some(600_000)), 2_000);
        // ...unless it is still smaller than the uncapped exponential delay.
        assert_eq!(calculate_retry_delay(&retry, 10, Some(600_000)), 600_000);

        let jitter = ResolvedAiSdkModelRetryOptions::default();
        // Jitter only adds (never subtracts) on top of provider Retry-After.
        assert_eq!(
            calculate_retry_delay_with_sample(&jitter, 1, Some(120_000), 1.0),
            125_000
        );
        assert_eq!(
            calculate_retry_delay_with_sample(&jitter, 1, Some(100), 0.5),
            110
        );
    }

    #[test]
    fn budget_rules_match_upstream() {
        let retry = ResolvedAiSdkModelRetryOptions::default();
        let single =
            resolve_retry_options_for_budget(&retry, Some(ModelRetryBudget::SingleAttempt));
        assert_eq!(single.max_attempts, 1);
        let unbounded = resolve_retry_options_for_budget(&retry, Some(ModelRetryBudget::Unbounded));
        assert_eq!(unbounded.max_attempts, retry.max_attempts);
        assert!(retry_budget_allows(
            Some(ModelRetryBudget::Unbounded),
            999,
            11
        ));
        assert!(!retry_budget_allows(None, 11, 11));
        assert!(retry_attempt_loop_continues(
            Some(ModelRetryBudget::Unbounded),
            100,
            11
        ));
        assert_eq!(
            retry_budget_max_attempts(Some(ModelRetryBudget::Unbounded), 11),
            0
        );
        assert_eq!(retry_budget_max_attempts(None, 11), 11);
    }

    #[test]
    fn idle_timeout_defaults_and_increment() {
        assert_eq!(resolve_model_stream_idle_timeout_ms(None, None), 600_000);
        assert_eq!(resolve_model_stream_idle_timeout_ms(None, Some(2)), 660_000);
        assert_eq!(resolve_model_stream_idle_timeout_ms(Some(0), Some(2)), 0);
        assert_eq!(
            resolve_model_stream_idle_timeout_ms(Some(1_000), Some(1)),
            31_000
        );
    }

    #[test]
    fn admission_cooldown_extends_never_shortens() {
        assert_eq!(apply_admission_retry_cooldown(2_000, 0), 2_000);
        assert_eq!(apply_admission_retry_cooldown(2_000, 1_000), 2_000);
        assert_eq!(apply_admission_retry_cooldown(2_000, 20_000), 20_000);
        assert_eq!(
            retry_delay_with_admission_cooldown(2_000, true, 20_000, 1.0),
            24_000
        );
        assert_eq!(
            retry_delay_with_admission_cooldown(2_000, true, 0, 1.0),
            2_000
        );
    }
}
