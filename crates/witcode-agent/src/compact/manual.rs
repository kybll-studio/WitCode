//! Manual compaction helpers ported from `core/src/compact/manual.ts`.

use crate::compact::rounds::group_by_assistant_started_rounds;
use crate::compact::{
    CompactBoundaryPayload, CompactPreservedSegment, CompactReason, CompactSummarySource,
    CompactTrigger,
};
use crate::types::{
    model_message_content_to_text, model_message_content_to_token_estimate_text, MessageId,
    ModelInputMessage, ModelRole, ModelUsage, TraceId, TurnId,
};
use uuid::Uuid;

const EMPTY_TOOL_CALL_INPUT_JSON: &str = "{}";
/// Upstream `ESTIMATED_TOKEN_CHAR_DIVISOR = 3` (`packages/shared`).
pub const ESTIMATED_TOKEN_CHAR_DIVISOR: usize = 3;

pub const MAX_COMPACT_PROMPT_TOO_LONG_RETRIES: u32 = 3;
pub const COMPACT_PROMPT_TOO_LONG_RETRY_MARKER: &str =
    "[earlier conversation truncated for compaction retry]";
pub const COMPACT_PROMPT_TOO_LONG_USER_MESSAGE: &str =
    "Conversation too long to compact automatically. Try /compact again after narrowing the active context.";

/// Upstream `BuildManualCompactBoundaryInput`.
#[derive(Debug, Clone)]
pub struct BuildManualCompactBoundaryInput {
    pub pre_compact_discovered_tools: Option<Vec<String>>,
    pub auto_compact_threshold: Option<u64>,
    pub boundary_id: String,
    pub compact_reason: Option<CompactReason>,
    pub custom_instructions: Option<String>,
    pub kept_message_count: Option<u64>,
    pub last_summarized_message_id: Option<MessageId>,
    pub phase: Option<crate::compact::CompactPhase>,
    pub post_compact_token_count: Option<u64>,
    pub preserved_segment: Option<CompactPreservedSegment>,
    pub pre_compact_token_count: u64,
    pub summarized_message_count: u64,
    pub summary_message_id: MessageId,
    pub trace_id: TraceId,
    pub turn_id: Option<TurnId>,
    pub trigger: Option<CompactTrigger>,
    pub true_post_compact_token_count: Option<u64>,
    pub will_retrigger_next_turn: Option<bool>,
}

/// Upstream `getMessagesToSummarize`: drop system messages and synthetic
/// `<system-reminder>` user entries, returning cloned messages.
pub fn get_messages_to_summarize(messages: &[ModelInputMessage]) -> Vec<ModelInputMessage> {
    messages
        .iter()
        .filter(|message| !is_context_prefix_message(message))
        .cloned()
        .collect()
}

/// Upstream `isContextPrefixMessage`.
pub fn is_context_prefix_message(message: &ModelInputMessage) -> bool {
    message.role == ModelRole::System
        || (message.role == ModelRole::User
            && model_message_content_to_text(&message.content)
                .trim_start()
                .starts_with("<system-reminder>"))
}

fn group_messages_by_compact_round(messages: &[ModelInputMessage]) -> Vec<Vec<ModelInputMessage>> {
    group_by_assistant_started_rounds(
        messages,
        |message| Some(message.role.as_str()),
        Option::<fn(&ModelInputMessage) -> Option<String>>::None,
    )
}

/// Upstream `hasEnoughMessagesToCompact`.
pub fn has_enough_messages_to_compact(messages: &[ModelInputMessage]) -> bool {
    let to_summarize = get_messages_to_summarize(messages);
    group_messages_by_compact_round(&to_summarize).len() >= 2
        && to_summarize
            .iter()
            .any(|message| message.role == ModelRole::Assistant)
}

/// Upstream `estimateMessageTokens`.
pub fn estimate_message_tokens(messages: &[ModelInputMessage]) -> u64 {
    messages
        .iter()
        .map(|message| {
            let mut estimated_chars =
                model_message_content_to_token_estimate_text(&message.content)
                    .chars()
                    .count();
            for tool_call in message.tool_calls.iter().flatten() {
                estimated_chars += tool_call.name.chars().count()
                    + stringify_tool_call_input_for_token_estimate(&tool_call.input)
                        .chars()
                        .count();
            }
            // Upstream Math.ceil(chars / divisor); divisor is 3 here.
            estimated_chars.div_ceil(ESTIMATED_TOKEN_CHAR_DIVISOR) as u64
        })
        .sum()
}

fn stringify_tool_call_input_for_token_estimate(input: &serde_json::Value) -> String {
    if input.is_null() {
        return EMPTY_TOOL_CALL_INPUT_JSON.to_string();
    }
    serde_json::to_string(input).unwrap_or_else(|_| EMPTY_TOOL_CALL_INPUT_JSON.to_string())
}

/// Upstream `getUsageTotalTokens`.
pub fn get_usage_total_tokens(usage: Option<&ModelUsage>) -> u64 {
    let Some(usage) = usage else {
        return 0;
    };
    let input_tokens = usage
        .input_tokens
        .unwrap_or(usage.cache_read_tokens.unwrap_or(0) + usage.cache_write_tokens.unwrap_or(0));
    usage
        .total_tokens
        .unwrap_or(input_tokens + usage.output_tokens.unwrap_or(0))
}

/// Upstream `createCompactBoundaryId`.
pub fn create_compact_boundary_id() -> String {
    format!("compact_{}", Uuid::new_v4())
}

/// Upstream `buildManualCompactBoundary`.
pub fn build_manual_compact_boundary(
    input: BuildManualCompactBoundaryInput,
) -> CompactBoundaryPayload {
    CompactBoundaryPayload {
        boundary_id: input.boundary_id,
        trigger: input.trigger.unwrap_or(CompactTrigger::Manual),
        phase: input.phase,
        compact_reason: input.compact_reason,
        summary_source: Some(CompactSummarySource::Model),
        pre_compact_token_count: input.pre_compact_token_count,
        post_compact_token_count: input.post_compact_token_count,
        true_post_compact_token_count: input.true_post_compact_token_count,
        auto_compact_threshold: input.auto_compact_threshold,
        will_retrigger_next_turn: input.will_retrigger_next_turn,
        summarized_message_count: input.summarized_message_count,
        kept_message_count: Some(input.kept_message_count.unwrap_or(0)),
        last_summarized_message_id: input.last_summarized_message_id,
        preserved_segment: input.preserved_segment,
        summary_message_ids: vec![input.summary_message_id],
        attachment_message_ids: None,
        hook_result_message_ids: None,
        pre_compact_discovered_tools: input.pre_compact_discovered_tools,
        custom_instructions: Some(input.custom_instructions.is_some()),
        trace_id: input.trace_id,
        turn_id: input.turn_id,
        span_id: None,
        parent_span_id: None,
    }
}
