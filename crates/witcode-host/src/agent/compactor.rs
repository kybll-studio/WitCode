//! Real `ContextCompactor` backed by the host model provider.
//!
//! Upstream (`core/src/compact`) runs compaction as a separate model request:
//! the current conversation history is replayed to a frozen provider/model
//! pair, followed by a final user message carrying [`build_compact_prompt`],
//! with no tools exposed. The returned text is normalized with
//! `selectCompactSummaryText` / `formatCompactSummary` and inserted as the
//! summary message; the context prefix (system / `<system-reminder>`
//! messages) and the most recent assistant round are preserved verbatim.
//!
//! Fail-closed: any provider error, cancellation or empty summary returns an
//! error and no replacement history / boundary is produced. The runtime then
//! reports `compact_failed` and keeps the old history.

use serde_json::json;

use witcode_agent::cancel::CancelToken;
use witcode_agent::compact::{
    build_compact_prompt, build_compact_summary_message, build_manual_compact_boundary,
    create_compact_boundary_id, estimate_message_tokens, format_compact_summary,
    get_messages_to_summarize, group_by_assistant_started_rounds, is_context_prefix_message,
    select_compact_summary_text, BuildCompactSummaryMessageOptions,
    BuildManualCompactBoundaryInput, CompactPhase, CompactReason, CompactTrigger,
};
use witcode_agent::error::{CoreError, CoreResult};
use witcode_agent::provider::{ModelProvider, ModelRequest, ModelStreamEvent, ProviderCallContext};
use witcode_agent::runtime::{CompactionOutcome, CompactionRequest, ContextCompactor};
use witcode_agent::types::{create_message_id, ModelInputMessage};
use witcode_agent::BoxFuture;

/// Output cap for the compaction summary request.
///
/// Upstream does not pin a separate value in the ported sources; this matches
/// the host's default per-request output cap (`ProviderAdapter` clamps provider
/// options to 4096) so the request is accepted by every configured model while
/// still allowing a long structured summary.
pub const COMPACT_SUMMARY_MAX_OUTPUT_TOKENS: u64 = 4_096;

/// Compaction summary executor bound to one frozen provider/model pair.
///
/// The provider/model are frozen by the caller (the V4 command's submitted
/// model selection for manual compaction, the turn's resolved model for
/// automatic compaction) so a mid-flight model switch cannot retarget the
/// summary request.
pub struct HostContextCompactor {
    provider: std::sync::Arc<dyn ModelProvider>,
    provider_id: String,
    model_id: String,
    max_output_tokens: u64,
}

impl HostContextCompactor {
    pub fn new(
        provider: std::sync::Arc<dyn ModelProvider>,
        provider_id: impl Into<String>,
        model_id: impl Into<String>,
    ) -> Self {
        Self {
            provider,
            provider_id: provider_id.into(),
            model_id: model_id.into(),
            max_output_tokens: COMPACT_SUMMARY_MAX_OUTPUT_TOKENS,
        }
    }

    pub fn with_max_output_tokens(mut self, max_output_tokens: u64) -> Self {
        self.max_output_tokens = max_output_tokens;
        self
    }

    pub fn provider_id(&self) -> &str {
        &self.provider_id
    }

    pub fn model_id(&self) -> &str {
        &self.model_id
    }
}

fn phase_and_reason(trigger: CompactTrigger) -> (CompactPhase, CompactReason) {
    match trigger {
        CompactTrigger::Manual | CompactTrigger::SessionMemory => {
            (CompactPhase::StandaloneTurn, CompactReason::UserRequested)
        }
        CompactTrigger::Auto => (CompactPhase::PreRequest, CompactReason::ContextLimit),
        CompactTrigger::Partial => (CompactPhase::MidTurn, CompactReason::ContextLimit),
        CompactTrigger::Reactive => (CompactPhase::Reactive, CompactReason::ProviderOverflow),
    }
}

impl ContextCompactor for HostContextCompactor {
    fn compact<'a>(
        &'a self,
        request: CompactionRequest,
        cancel: CancelToken,
    ) -> BoxFuture<'a, CoreResult<CompactionOutcome>> {
        Box::pin(async move {
            if cancel.is_cancelled() {
                return Err(CoreError::cancelled());
            }
            let messages_to_summarize = get_messages_to_summarize(&request.messages);
            if messages_to_summarize.is_empty() {
                return Err(CoreError::invalid_input(
                    "No conversation messages are available to summarize.",
                ));
            }

            // Compaction request: full history + the upstream summary prompt as
            // the final user message, no tools. Sampling stays at the provider
            // default (upstream compaction does not override temperature); the
            // output cap is the dedicated compaction constant above.
            let mut prompt_messages = request.messages.clone();
            prompt_messages.push(ModelInputMessage::user(build_compact_prompt(
                request.custom_instructions.as_deref(),
            )));
            let model_request = ModelRequest {
                provider_id: self.provider_id.clone(),
                model_id: self.model_id.clone(),
                messages: prompt_messages,
                tools: Vec::new(),
                temperature: None,
                max_tokens: Some(self.max_output_tokens),
                response_json_schema: None,
                metadata: Some(json!({
                    "purpose": "context_compaction",
                    "trigger": request.trigger.as_str(),
                })),
            };
            let on_event = |_event: ModelStreamEvent| {};
            let call_context = ProviderCallContext {
                session_id: &request.session_id,
                turn_id: &request.turn_id,
                trace_id: &request.trace_id,
                cancel: &cancel,
                on_event: &on_event,
            };
            let response = tokio::select! {
                biased;
                _ = cancel.cancelled() => return Err(CoreError::cancelled()),
                result = self.provider.stream_text(model_request, call_context) => result?,
            };
            if cancel.is_cancelled() {
                return Err(CoreError::cancelled());
            }

            let selected =
                select_compact_summary_text(&response.text, response.text_blocks.as_deref());
            let formatted = format_compact_summary(Some(&selected));
            if formatted.trim().is_empty() {
                return Err(CoreError::model_error(
                    "Compaction model returned an empty summary.",
                    false,
                ));
            }

            // Replacement history: context prefix (system / system-reminder)
            // + summary message + the last assistant round verbatim. The tail
            // keeps the user input that triggered an in-turn auto compaction.
            let context_prefix: Vec<ModelInputMessage> = request
                .messages
                .iter()
                .filter(|message| is_context_prefix_message(message))
                .cloned()
                .collect();
            let rounds = group_by_assistant_started_rounds(
                &messages_to_summarize,
                |message| Some(message.role.as_str()),
                Option::<fn(&ModelInputMessage) -> Option<String>>::None,
            );
            let preserved_tail: Vec<ModelInputMessage> = rounds.last().cloned().unwrap_or_default();
            let summarized_message_count = messages_to_summarize
                .len()
                .saturating_sub(preserved_tail.len())
                as u64;

            let summary_text = build_compact_summary_message(
                &formatted,
                BuildCompactSummaryMessageOptions {
                    preserved_messages_kept: !preserved_tail.is_empty(),
                    ..BuildCompactSummaryMessageOptions::default()
                },
            );
            let mut replacement = context_prefix;
            replacement.push(ModelInputMessage::user(summary_text));
            let kept_message_count = preserved_tail.len() as u64;
            replacement.extend(preserved_tail);

            let post_compact_token_count = estimate_message_tokens(&replacement);
            let (phase, compact_reason) = phase_and_reason(request.trigger);
            let boundary = build_manual_compact_boundary(BuildManualCompactBoundaryInput {
                pre_compact_discovered_tools: None,
                auto_compact_threshold: None,
                boundary_id: create_compact_boundary_id(),
                compact_reason: Some(compact_reason),
                custom_instructions: request.custom_instructions.clone(),
                kept_message_count: Some(kept_message_count),
                last_summarized_message_id: None,
                phase: Some(phase),
                post_compact_token_count: Some(post_compact_token_count),
                preserved_segment: None,
                pre_compact_token_count: request.pre_compact_token_count,
                summarized_message_count,
                summary_message_id: create_message_id(),
                trace_id: request.trace_id.clone(),
                turn_id: Some(request.turn_id.clone()),
                trigger: Some(request.trigger),
                true_post_compact_token_count: Some(post_compact_token_count),
                will_retrigger_next_turn: None,
            });

            Ok(CompactionOutcome {
                messages: replacement,
                summary: Some(formatted),
                boundary,
            })
        })
    }
}
