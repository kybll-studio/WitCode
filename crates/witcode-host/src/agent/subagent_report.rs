//! Structured subagent report and model-visible output truncation helpers
//! (SPEC §8.2 / §10.5).
//!
//! - [`SubagentReport`] is the minimal structured hand-back contract attached
//!   to `subagent_stopped` payloads and the foreground `completed` tool value.
//! - [`truncate_middle_for_model`] bounds model-visible subagent text (partial
//!   failure reports) by characters while preserving both head and tail so the
//!   start and conclusion of an interrupted report both survive.

use serde::{Deserialize, Serialize};

/// Maximum character length of a subagent model-visible output block
/// (aligned with the upstream 120_000-character task-notification / model
/// output limit). Counted in characters so UTF-8 boundaries are never split.
pub const SUBAGENT_MODEL_OUTPUT_MAX_CHARS: usize = 120_000;

/// Note prepended to a partial (cut-off) report delivered on a synchronous
/// subagent failure (upstream `SUBAGENT_PARTIAL_OUTPUT_NOTE`): the parent
/// model must not treat the recovered text as a completed result.
pub const SUBAGENT_PARTIAL_OUTPUT_NOTE: &str = "Everything below is PARTIAL output recovered from the agent before it was cut off. The agent did NOT finish its task — treat these results as incomplete.";

/// Structured subagent report returned to the parent (SPEC §10.5).
///
/// Minimal contract: `artifacts`, `decisions` and `open_questions` stay empty
/// arrays until a child report extraction protocol exists; `errors` carries
/// the truncated short summary only when the subagent failed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SubagentReport {
    /// Terminal run status: `completed` | `failed` | `cancelled`.
    pub status: String,
    /// Bounded short summary (same ≤500-character summary used by
    /// `subagent_stopped` / task history); never the full report body.
    pub summary: String,
    pub artifacts: Vec<String>,
    pub decisions: Vec<String>,
    /// On failure: `[summary]` (the truncated short summary); otherwise empty.
    pub errors: Vec<String>,
    pub open_questions: Vec<String>,
    pub tokens_used: u64,
}

impl SubagentReport {
    /// Builds a report with the minimal contract (empty `artifacts`,
    /// `decisions`, `open_questions`).
    pub fn new(
        status: impl Into<String>,
        summary: impl Into<String>,
        errors: Vec<String>,
        tokens_used: u64,
    ) -> Self {
        Self {
            status: status.into(),
            summary: summary.into(),
            artifacts: Vec::new(),
            decisions: Vec::new(),
            errors,
            open_questions: Vec::new(),
            tokens_used,
        }
    }

    /// Builds a report for a terminal outcome. `errors` mirrors `summary`
    /// when `status == "failed"`.
    pub fn from_outcome(status: &str, summary: &str, tokens_used: u64) -> Self {
        let errors = if status == "failed" {
            vec![summary.to_string()]
        } else {
            Vec::new()
        };
        Self::new(status, summary, errors, tokens_used)
    }
}

/// Truncates `text` from the middle to at most `max_chars` characters,
/// keeping the head and tail and inserting the upstream-style marker
/// `\n\n... [N characters truncated] ...\n\n`. Character-based so multi-byte
/// UTF-8 code points are never split; text already within the limit is
/// returned unchanged.
pub fn truncate_middle_for_model(text: &str, max_chars: usize) -> String {
    let total_chars = text.chars().count();
    if total_chars <= max_chars {
        return text.to_string();
    }
    let head_chars = max_chars / 2;
    let tail_chars = max_chars - head_chars;
    let head: String = text.chars().take(head_chars).collect();
    let tail: String = text.chars().skip(total_chars - tail_chars).collect();
    let truncated_chars = total_chars - head_chars - tail_chars;
    format!("{head}\n\n... [{truncated_chars} characters truncated] ...\n\n{tail}")
}
