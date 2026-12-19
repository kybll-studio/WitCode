//! Compaction pure logic ported from WitCode v4.2.0 `core/src/compact` and the
//! compaction contracts in `contracts/src/compact/index.ts`.
//!
//! This module contains:
//! * auto-compaction threshold / reserve / circuit-breaker policy;
//! * manual compaction helpers (message selection, token estimation, boundary
//!   payload construction);
//! * the compact prompt and summary formatting contracts;
//! * local microcompaction (old tool-result clearing) with token/time triggers;
//! * assistant-started round grouping used by compaction selection.

pub mod manual;
pub mod microcompact;
pub mod policy;
pub mod prompt;
pub mod rounds;

use serde::{Deserialize, Serialize};

pub use manual::{
    build_manual_compact_boundary, create_compact_boundary_id, estimate_message_tokens,
    get_messages_to_summarize, get_usage_total_tokens, has_enough_messages_to_compact,
    is_context_prefix_message, BuildManualCompactBoundaryInput,
    COMPACT_PROMPT_TOO_LONG_RETRY_MARKER, COMPACT_PROMPT_TOO_LONG_USER_MESSAGE,
    MAX_COMPACT_PROMPT_TOO_LONG_RETRIES,
};
pub use microcompact::{
    build_default_microcompact_threshold, maybe_local_microcompact_messages,
    LocalMicrocompactBoundaryPayload, LocalMicrocompactDecision, LocalMicrocompactDecisionReason,
    LocalMicrocompactInput, LocalMicrocompactPolicyConfig, LocalMicrocompactResult,
    DEFAULT_MICROCOMPACT_COMPACTABLE_TOOLS, DEFAULT_MICROCOMPACT_IDLE_THRESHOLD_MINUTES,
    DEFAULT_MICROCOMPACT_KEEP_RECENT_TOOL_RESULTS, DEFAULT_MICROCOMPACT_MIN_TOKEN_SAVINGS,
    DEFAULT_MICROCOMPACT_THRESHOLD_BUFFER_TOKENS, DEFAULT_MICROCOMPACT_THRESHOLD_RATIO,
    MICROCOMPACT_CLEARED_TOOL_RESULT_MESSAGE, MICROCOMPACT_CLEARED_TOOL_RESULT_PREFIX,
};
pub use policy::{
    get_auto_compact_output_reserve_tokens, get_auto_compact_threshold,
    get_effective_context_window_size, should_auto_compact, AutoCompactDecision, AutoCompactInput,
    AutoCompactPolicyConfig, AutoCompactReason, AutoCompactTokenOverride, AutoCompactTokenSource,
    ModelContextBudgetStrategy, AUTOCOMPACT_BUFFER_TOKENS,
    AUTOCOMPACT_OUTPUT_RESERVE_CONTEXT_WINDOW_RATIO, DEFAULT_AUTOCOMPACT_OUTPUT_RESERVE_TOKENS,
    DEFAULT_AUTOCOMPACT_THRESHOLD_PERCENT, DEFAULT_COMPACT_CONTEXT_WINDOW,
    DEFAULT_WITCODE_MODEL_CONTEXT_BUDGET_STRATEGY, MAX_CONSECUTIVE_AUTOCOMPACT_FAILURES,
    PREFLIGHT_AUTOCOMPACT_OUTPUT_RESERVE_TOKENS,
};
pub use prompt::{
    build_compact_prompt, build_compact_summary_message, format_compact_summary,
    has_compact_summary_block, select_compact_summary_text, BuildCompactSummaryMessageOptions,
};
pub use rounds::group_by_assistant_started_rounds;

use crate::types::{MessageId, TextContentBlock, ToolCallId, TraceId, TurnId};

/// Upstream `CompactTrigger`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CompactTrigger {
    Manual,
    Auto,
    Partial,
    Reactive,
    SessionMemory,
}

impl CompactTrigger {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Manual => "manual",
            Self::Auto => "auto",
            Self::Partial => "partial",
            Self::Reactive => "reactive",
            Self::SessionMemory => "session_memory",
        }
    }
}

/// Upstream `MicrocompactTrigger`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MicrocompactTrigger {
    TimeBased,
    TokenPressure,
}

/// Upstream `MicrocompactStrategy`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MicrocompactStrategy {
    LocalToolResultClear,
}

/// Upstream `CompactPhase`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CompactPhase {
    StandaloneTurn,
    PreRequest,
    MidTurn,
    Reactive,
}

/// Upstream `CompactReason`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CompactReason {
    UserRequested,
    ContextLimit,
    ModelDownshift,
    ProviderOverflow,
}

/// Upstream `CompactStatus`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CompactStatus {
    Started,
    BoundaryCreated,
    SummaryCreated,
    Completed,
    Failed,
}

/// Upstream `CompactTimelineStatus`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CompactTimelineStatus {
    Started,
    Retrying,
    Skipped,
    Completed,
    Failed,
    Interrupted,
}

/// Upstream `CompactTimelineDisplay`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CompactTimelineDisplay {
    Separator,
}

/// Upstream `CompactBoundaryPayload.summarySource`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CompactSummarySource {
    Model,
    SessionMemory,
}

/// Upstream `CompactPreservedSegment`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CompactPreservedSegment {
    pub head_message_id: MessageId,
    pub anchor_message_id: MessageId,
    pub tail_message_id: MessageId,
}

/// Upstream `CompactBoundaryPayload` (camelCase wire shape).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CompactBoundaryPayload {
    pub boundary_id: String,
    pub trigger: CompactTrigger,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub phase: Option<CompactPhase>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub compact_reason: Option<CompactReason>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub summary_source: Option<CompactSummarySource>,
    pub pre_compact_token_count: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub post_compact_token_count: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub true_post_compact_token_count: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub auto_compact_threshold: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub will_retrigger_next_turn: Option<bool>,
    pub summarized_message_count: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub kept_message_count: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_summarized_message_id: Option<MessageId>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub preserved_segment: Option<CompactPreservedSegment>,
    #[serde(default)]
    pub summary_message_ids: Vec<MessageId>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub attachment_message_ids: Option<Vec<MessageId>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub hook_result_message_ids: Option<Vec<MessageId>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pre_compact_discovered_tools: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub custom_instructions: Option<bool>,
    pub trace_id: TraceId,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub turn_id: Option<TurnId>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub span_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub parent_span_id: Option<String>,
}

/// Upstream `MicrocompactBoundaryPayload`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MicrocompactBoundaryPayload {
    pub trigger: MicrocompactTrigger,
    pub strategy: MicrocompactStrategy,
    pub pre_microcompact_token_count: u64,
    pub post_microcompact_token_count: u64,
    pub tokens_saved: u64,
    pub cleared_tool_call_ids: Vec<ToolCallId>,
    pub kept_tool_call_ids: Vec<ToolCallId>,
    pub cleared_message_count: u64,
    pub trace_id: TraceId,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub turn_id: Option<TurnId>,
}

/// Upstream `CompactTimelinePayload` (camelCase wire shape). Legacy `text` is
/// stripped by the contract transform and therefore not modelled.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CompactTimelinePayload {
    pub operation_id: String,
    pub message_id: MessageId,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub part_id: Option<String>,
    pub status: CompactTimelineStatus,
    pub trigger: CompactTrigger,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub phase: Option<CompactPhase>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub compact_reason: Option<CompactReason>,
    pub display: CompactTimelineDisplay,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub replace: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub boundary_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub summary_message_id: Option<MessageId>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tail_start_message_id: Option<MessageId>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source_command_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pre_compact_token_count: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub post_compact_token_count: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub true_post_compact_token_count: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub attempt: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_attempts: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub started_at: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ended_at: Option<i64>,
}

/// Upstream `CompactSummaryPayload`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CompactSummaryPayload {
    pub boundary_id: String,
    pub summary: String,
    pub summary_message_id: MessageId,
    pub source: CompactSummarySource,
}

/// Select the summary text block per upstream `selectCompactSummaryText`
/// using typed blocks instead of `{ text }` objects.
pub(crate) fn select_summary_from_blocks(
    text: &str,
    blocks: Option<&[TextContentBlock]>,
) -> String {
    let Some(blocks) = blocks else {
        return text.to_string();
    };
    if blocks.is_empty() {
        return text.to_string();
    }
    blocks
        .iter()
        .rev()
        .find(|block| block.text.contains("<summary>"))
        .or_else(|| blocks.last())
        .map(|block| block.text.clone())
        .unwrap_or_else(|| text.to_string())
}
