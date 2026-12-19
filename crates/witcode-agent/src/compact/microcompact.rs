//! Local microcompaction ported from `core/src/compact/microcompact.ts`:
//! clears old compactable tool results while keeping the most recent ones.

use chrono::Utc;
use serde::{Deserialize, Serialize};

use crate::compact::manual::estimate_message_tokens;
use crate::compact::{MicrocompactBoundaryPayload, MicrocompactStrategy, MicrocompactTrigger};
use crate::types::{
    model_message_content_to_text, MessageContent, ModelInputMessage, ModelRole, TraceId, TurnId,
};

pub const MICROCOMPACT_CLEARED_TOOL_RESULT_PREFIX: &str = "[Old tool result content cleared]";
pub const MICROCOMPACT_CLEARED_TOOL_RESULT_MESSAGE: &str = "[Old tool result content cleared]";
pub const DEFAULT_MICROCOMPACT_KEEP_RECENT_TOOL_RESULTS: u64 = 5;
pub const DEFAULT_MICROCOMPACT_IDLE_THRESHOLD_MINUTES: u64 = 60;
pub const DEFAULT_MICROCOMPACT_MIN_TOKEN_SAVINGS: u64 = 256;
pub const DEFAULT_MICROCOMPACT_THRESHOLD_RATIO: f64 = 0.9;
pub const DEFAULT_MICROCOMPACT_THRESHOLD_BUFFER_TOKENS: u64 = 2_000;
pub const DEFAULT_MICROCOMPACT_COMPACTABLE_TOOLS: [&str; 9] = [
    "Read",
    "Bash",
    "Grep",
    "Glob",
    "WebFetch",
    "WebSearch",
    "Edit",
    "Write",
    "ApplyPatch",
];

/// Upstream `LocalMicrocompactPolicyConfig`.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LocalMicrocompactPolicyConfig {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub enabled: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub threshold_tokens: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub idle_threshold_minutes: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub keep_recent_tool_results: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub compactable_tool_names: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub clear_error_results: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub min_token_savings: Option<u64>,
}

/// Upstream `LocalMicrocompactBoundaryPayload` (omits traceId / turnId).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LocalMicrocompactBoundaryPayload {
    pub trigger: MicrocompactTrigger,
    pub strategy: MicrocompactStrategy,
    pub pre_microcompact_token_count: u64,
    pub post_microcompact_token_count: u64,
    pub tokens_saved: u64,
    pub cleared_tool_call_ids: Vec<String>,
    pub kept_tool_call_ids: Vec<String>,
    pub cleared_message_count: u64,
}

impl LocalMicrocompactBoundaryPayload {
    pub fn with_trace(
        self,
        trace_id: TraceId,
        turn_id: Option<TurnId>,
    ) -> MicrocompactBoundaryPayload {
        MicrocompactBoundaryPayload {
            trigger: self.trigger,
            strategy: self.strategy,
            pre_microcompact_token_count: self.pre_microcompact_token_count,
            post_microcompact_token_count: self.post_microcompact_token_count,
            tokens_saved: self.tokens_saved,
            cleared_tool_call_ids: self.cleared_tool_call_ids,
            kept_tool_call_ids: self.kept_tool_call_ids,
            cleared_message_count: self.cleared_message_count,
            trace_id,
            turn_id,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LocalMicrocompactDecisionReason {
    Disabled,
    NotTriggered,
    NoCandidates,
    NothingToClear,
    BelowMinSavings,
    Applied,
}

/// Upstream `LocalMicrocompactDecision`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LocalMicrocompactDecision {
    pub estimated_token_count: u64,
    pub reason: LocalMicrocompactDecisionReason,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub threshold_tokens: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub trigger: Option<MicrocompactTrigger>,
}

/// Upstream `LocalMicrocompactResult<T>`.
#[derive(Debug, Clone, PartialEq)]
pub struct LocalMicrocompactResult {
    pub decision: LocalMicrocompactDecision,
    pub messages: Vec<ModelInputMessage>,
    pub payload: Option<LocalMicrocompactBoundaryPayload>,
}

/// Resolves the originating tool name for a tool-result message/index pair.
pub type ToolResultNameResolver<'a> = &'a dyn Fn(&ModelInputMessage, usize) -> Option<String>;

pub struct LocalMicrocompactInput<'a> {
    pub config: &'a LocalMicrocompactPolicyConfig,
    pub last_assistant_completed_at_ms: Option<i64>,
    pub messages: &'a [ModelInputMessage],
    pub resolve_tool_result_name: Option<ToolResultNameResolver<'a>>,
    pub now_ms: Option<i64>,
}

impl<'a> LocalMicrocompactInput<'a> {
    pub fn new(
        config: &'a LocalMicrocompactPolicyConfig,
        messages: &'a [ModelInputMessage],
    ) -> Self {
        Self {
            config,
            last_assistant_completed_at_ms: None,
            messages,
            resolve_tool_result_name: None,
            now_ms: None,
        }
    }
}

/// Upstream `buildDefaultMicrocompactThreshold`.
pub fn build_default_microcompact_threshold(auto_compact_threshold: u64) -> u64 {
    let ratio_threshold =
        ((auto_compact_threshold as f64) * DEFAULT_MICROCOMPACT_THRESHOLD_RATIO).floor() as i64;
    let buffer_threshold =
        auto_compact_threshold as i64 - DEFAULT_MICROCOMPACT_THRESHOLD_BUFFER_TOKENS as i64;
    ratio_threshold.min(buffer_threshold).max(0) as u64
}

struct ToolResultCandidate {
    index: usize,
    tool_call_id: String,
}

/// Upstream `maybeLocalMicrocompactMessages`.
pub fn maybe_local_microcompact_messages(
    input: LocalMicrocompactInput<'_>,
) -> LocalMicrocompactResult {
    let config = input.config;
    let messages: Vec<ModelInputMessage> = input.messages.to_vec();
    let estimated_token_count = estimate_message_tokens(&messages);
    let threshold_tokens = config.threshold_tokens;

    if config.enabled == Some(false) {
        return LocalMicrocompactResult {
            decision: LocalMicrocompactDecision {
                estimated_token_count,
                reason: LocalMicrocompactDecisionReason::Disabled,
                threshold_tokens,
                trigger: None,
            },
            messages,
            payload: None,
        };
    }

    let trigger = resolve_microcompact_trigger(
        config,
        estimated_token_count,
        input.last_assistant_completed_at_ms,
        input.now_ms,
        threshold_tokens,
    );
    let Some(trigger) = trigger else {
        return LocalMicrocompactResult {
            decision: LocalMicrocompactDecision {
                estimated_token_count,
                reason: LocalMicrocompactDecisionReason::NotTriggered,
                threshold_tokens,
                trigger: None,
            },
            messages,
            payload: None,
        };
    };

    let candidate_groups =
        collect_compactable_tool_result_groups(&messages, config, input.resolve_tool_result_name);
    if candidate_groups.is_empty() {
        return LocalMicrocompactResult {
            decision: LocalMicrocompactDecision {
                estimated_token_count,
                reason: LocalMicrocompactDecisionReason::NoCandidates,
                threshold_tokens,
                trigger: Some(trigger),
            },
            messages,
            payload: None,
        };
    }

    let keep_count = config
        .keep_recent_tool_results
        .unwrap_or(DEFAULT_MICROCOMPACT_KEEP_RECENT_TOOL_RESULTS);
    let bounded_keep_count = keep_count.max(1) as usize;
    let clear_group_count = candidate_groups.len().saturating_sub(bounded_keep_count);
    if clear_group_count == 0 {
        return LocalMicrocompactResult {
            decision: LocalMicrocompactDecision {
                estimated_token_count,
                reason: LocalMicrocompactDecisionReason::NothingToClear,
                threshold_tokens,
                trigger: Some(trigger),
            },
            messages,
            payload: None,
        };
    }

    let to_clear: Vec<&ToolResultCandidate> = candidate_groups[..clear_group_count]
        .iter()
        .flatten()
        .collect();
    let to_keep: Vec<&ToolResultCandidate> = candidate_groups[clear_group_count..]
        .iter()
        .flatten()
        .collect();

    let mut updated_messages = messages.clone();
    for candidate in &to_clear {
        if let Some(message) = updated_messages.get_mut(candidate.index) {
            message.content =
                MessageContent::Text(MICROCOMPACT_CLEARED_TOOL_RESULT_MESSAGE.to_string());
        }
    }

    let post_token_count = estimate_message_tokens(&updated_messages);
    let tokens_saved = estimated_token_count.saturating_sub(post_token_count);
    let min_savings = config
        .min_token_savings
        .unwrap_or(DEFAULT_MICROCOMPACT_MIN_TOKEN_SAVINGS);
    if tokens_saved < min_savings {
        return LocalMicrocompactResult {
            decision: LocalMicrocompactDecision {
                estimated_token_count,
                reason: LocalMicrocompactDecisionReason::BelowMinSavings,
                threshold_tokens,
                trigger: Some(trigger),
            },
            messages,
            payload: None,
        };
    }

    let cleared_tool_call_ids = to_clear
        .iter()
        .map(|candidate| candidate.tool_call_id.clone())
        .collect();
    let kept_tool_call_ids = to_keep
        .iter()
        .map(|candidate| candidate.tool_call_id.clone())
        .collect();
    let payload = LocalMicrocompactBoundaryPayload {
        trigger,
        strategy: MicrocompactStrategy::LocalToolResultClear,
        pre_microcompact_token_count: estimated_token_count,
        post_microcompact_token_count: post_token_count,
        tokens_saved,
        cleared_tool_call_ids,
        kept_tool_call_ids,
        cleared_message_count: to_clear.len() as u64,
    };

    LocalMicrocompactResult {
        decision: LocalMicrocompactDecision {
            estimated_token_count,
            reason: LocalMicrocompactDecisionReason::Applied,
            threshold_tokens,
            trigger: Some(trigger),
        },
        messages: updated_messages,
        payload: Some(payload),
    }
}

fn resolve_microcompact_trigger(
    config: &LocalMicrocompactPolicyConfig,
    estimated_token_count: u64,
    last_assistant_completed_at_ms: Option<i64>,
    now_ms: Option<i64>,
    threshold_tokens: Option<u64>,
) -> Option<MicrocompactTrigger> {
    let idle_threshold_minutes = config
        .idle_threshold_minutes
        .unwrap_or(DEFAULT_MICROCOMPACT_IDLE_THRESHOLD_MINUTES);
    if let Some(last_completed) = last_assistant_completed_at_ms {
        let now = now_ms.unwrap_or_else(|| Utc::now().timestamp_millis());
        let elapsed_ms = now - last_completed;
        if elapsed_ms > (idle_threshold_minutes as i64) * 60_000 {
            return Some(MicrocompactTrigger::TimeBased);
        }
    }
    if let Some(threshold) = threshold_tokens {
        if estimated_token_count >= threshold {
            return Some(MicrocompactTrigger::TokenPressure);
        }
    }
    None
}

fn collect_compactable_tool_result_groups(
    messages: &[ModelInputMessage],
    config: &LocalMicrocompactPolicyConfig,
    resolve_tool_result_name: Option<ToolResultNameResolver<'_>>,
) -> Vec<Vec<ToolResultCandidate>> {
    let compactable_tools: Vec<&str> = config
        .compactable_tool_names
        .as_ref()
        .map(|names| names.iter().map(String::as_str).collect())
        .unwrap_or_else(|| DEFAULT_MICROCOMPACT_COMPACTABLE_TOOLS.to_vec());
    let clear_error_results = config.clear_error_results == Some(true);
    let mut groups: Vec<Vec<ToolResultCandidate>> = Vec::new();
    let mut current_group: Option<Vec<ToolResultCandidate>> = None;

    let flush_current_group =
        |groups: &mut Vec<Vec<ToolResultCandidate>>,
         current_group: &mut Option<Vec<ToolResultCandidate>>| {
            if let Some(group) = current_group.take() {
                if !group.is_empty() {
                    groups.push(group);
                }
            }
        };

    for (index, message) in messages.iter().enumerate() {
        if message.role == ModelRole::Assistant
            && message
                .tool_calls
                .as_ref()
                .is_some_and(|calls| !calls.is_empty())
        {
            flush_current_group(&mut groups, &mut current_group);
            current_group = Some(Vec::new());
            continue;
        }

        if message.role != ModelRole::Tool {
            continue;
        }
        let tool_name = match resolve_tool_result_name {
            Some(resolve) => resolve(message, index),
            None => message.tool_name.clone(),
        };
        let Some(tool_call_id) = message.tool_call_id.clone().filter(|id| !id.is_empty()) else {
            continue;
        };
        let Some(tool_name) = tool_name.filter(|name| !name.is_empty()) else {
            continue;
        };
        if !compactable_tools.contains(&tool_name.as_str()) {
            continue;
        }
        if message.is_error == Some(true) && !clear_error_results {
            continue;
        }
        if is_microcompact_cleared_content(&message.content) {
            continue;
        }
        if message.content.has_media_blocks() {
            continue;
        }

        let candidate = ToolResultCandidate {
            index,
            tool_call_id,
        };
        match current_group.as_mut() {
            Some(group) => group.push(candidate),
            None => groups.push(vec![candidate]),
        }
    }

    flush_current_group(&mut groups, &mut current_group);
    groups
}

fn is_microcompact_cleared_content(content: &MessageContent) -> bool {
    model_message_content_to_text(content) == MICROCOMPACT_CLEARED_TOOL_RESULT_MESSAGE
}
