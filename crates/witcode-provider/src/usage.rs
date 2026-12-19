//! Provider usage normalization helpers.
//!
//! Field names and derivation rules mirror the upstream `ModelUsage` contract
//! (`apps/witcode-cli/packages/contracts/src/model/index.ts`). The upstream
//! contract exposes token counts and cache breakdowns only - there are no
//! pricing/cost fields on the wire, so none are invented here.

use serde::{Deserialize, Serialize};

/// Upstream `ModelServerToolUsage`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ModelServerToolUsage {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub web_search_requests: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub web_fetch_requests: Option<u64>,
}

/// Upstream `ModelUsage` (camelCase wire shape).
///
/// `input_tokens` is the provider-normalized total input: for providers with
/// prompt caching the Anthropic/OpenAI mappings include cache read/write
/// tokens in this total so callers must not add cache tokens again.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ModelUsage {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub input_tokens: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub output_tokens: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub total_tokens: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cache_read_tokens: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cache_write_tokens: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reasoning_tokens: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub server_tool_use: Option<ModelServerToolUsage>,
}

impl ModelUsage {
    pub fn is_empty(&self) -> bool {
        !has_model_usage(Some(self))
    }

    pub fn total(&self) -> u64 {
        get_model_usage_total_tokens(Some(self))
    }

    /// Merge partial streaming usage updates: later `Some` fields replace
    /// earlier values while `None` keeps what was already recorded.
    pub fn merge_from(&mut self, update: &ModelUsage) {
        if update.input_tokens.is_some() {
            self.input_tokens = update.input_tokens;
        }
        if update.output_tokens.is_some() {
            self.output_tokens = update.output_tokens;
        }
        if update.total_tokens.is_some() {
            self.total_tokens = update.total_tokens;
        }
        if update.cache_read_tokens.is_some() {
            self.cache_read_tokens = update.cache_read_tokens;
        }
        if update.cache_write_tokens.is_some() {
            self.cache_write_tokens = update.cache_write_tokens;
        }
        if update.reasoning_tokens.is_some() {
            self.reasoning_tokens = update.reasoning_tokens;
        }
        if let Some(server) = &update.server_tool_use {
            let target = self.server_tool_use.get_or_insert_with(Default::default);
            if server.web_search_requests.is_some() {
                target.web_search_requests = server.web_search_requests;
            }
            if server.web_fetch_requests.is_some() {
                target.web_fetch_requests = server.web_fetch_requests;
            }
        }
    }
}

/// Upstream `ModelUsageSummary`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ModelUsageSummary {
    pub source: String,
    pub model_request_count: u64,
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub total_tokens: u64,
    pub cache_read_tokens: u64,
    pub cache_write_tokens: u64,
    pub reasoning_tokens: u64,
    pub web_search_requests: u64,
    pub web_fetch_requests: u64,
}

pub fn get_model_usage_total_tokens(usage: Option<&ModelUsage>) -> u64 {
    let Some(usage) = usage else {
        return 0;
    };
    let input_tokens = usage.input_tokens.unwrap_or_else(|| {
        usage.cache_read_tokens.unwrap_or(0) + usage.cache_write_tokens.unwrap_or(0)
    });
    usage
        .total_tokens
        .unwrap_or_else(|| input_tokens.saturating_add(usage.output_tokens.unwrap_or(0)))
}

pub fn get_model_usage_input_window_tokens(usage: Option<&ModelUsage>) -> Option<u64> {
    let usage = usage?;
    if let Some(input_tokens) = positive_integer(usage.input_tokens) {
        return Some(input_tokens);
    }
    if let Some(total_tokens) = positive_integer(usage.total_tokens) {
        let output_tokens = non_negative_integer(usage.output_tokens).unwrap_or(0);
        return Some(total_tokens.saturating_sub(output_tokens));
    }
    let cache_tokens = non_negative_integer(usage.cache_read_tokens).unwrap_or(0)
        + non_negative_integer(usage.cache_write_tokens).unwrap_or(0);
    if cache_tokens > 0 {
        Some(cache_tokens)
    } else {
        None
    }
}

pub fn get_model_usage_context_tokens(usage: Option<&ModelUsage>) -> Option<u64> {
    let usage = usage?;
    let input_tokens = get_model_usage_input_window_tokens(Some(usage));
    let output_tokens = non_negative_integer(usage.output_tokens).unwrap_or(0);
    let context_tokens = input_tokens.unwrap_or(0) + output_tokens;
    if context_tokens > 0 {
        return Some(context_tokens);
    }
    positive_integer(usage.total_tokens)
}

pub fn has_model_usage(usage: Option<&ModelUsage>) -> bool {
    let Some(usage) = usage else {
        return false;
    };
    usage.input_tokens.is_some()
        || usage.output_tokens.is_some()
        || usage.total_tokens.is_some()
        || usage.cache_read_tokens.is_some()
        || usage.cache_write_tokens.is_some()
        || usage.reasoning_tokens.is_some()
        || usage
            .server_tool_use
            .as_ref()
            .map(|server| {
                server.web_search_requests.is_some() || server.web_fetch_requests.is_some()
            })
            .unwrap_or(false)
}

pub fn create_model_usage_summary(usages: &[ModelUsage]) -> Option<ModelUsageSummary> {
    let real_usages: Vec<&ModelUsage> = usages
        .iter()
        .filter(|usage| has_model_usage(Some(usage)))
        .collect();
    if real_usages.is_empty() {
        return None;
    }
    let mut summary = ModelUsageSummary {
        source: "provider".to_string(),
        model_request_count: 0,
        input_tokens: 0,
        output_tokens: 0,
        total_tokens: 0,
        cache_read_tokens: 0,
        cache_write_tokens: 0,
        reasoning_tokens: 0,
        web_search_requests: 0,
        web_fetch_requests: 0,
    };
    for usage in real_usages {
        summary.model_request_count += 1;
        summary.input_tokens += usage.input_tokens.unwrap_or(0);
        summary.output_tokens += usage.output_tokens.unwrap_or(0);
        summary.total_tokens += get_model_usage_total_tokens(Some(usage));
        summary.cache_read_tokens += usage.cache_read_tokens.unwrap_or(0);
        summary.cache_write_tokens += usage.cache_write_tokens.unwrap_or(0);
        summary.reasoning_tokens += usage.reasoning_tokens.unwrap_or(0);
        if let Some(server) = &usage.server_tool_use {
            summary.web_search_requests += server.web_search_requests.unwrap_or(0);
            summary.web_fetch_requests += server.web_fetch_requests.unwrap_or(0);
        }
    }
    Some(summary)
}

fn positive_integer(value: Option<u64>) -> Option<u64> {
    value.filter(|value| *value > 0)
}

fn non_negative_integer(value: Option<u64>) -> Option<u64> {
    value
}
