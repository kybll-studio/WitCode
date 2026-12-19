//! Small tool framework value types.

use serde::{Deserialize, Serialize};
use serde_json::Value;

/// Tool-declared final word on an `ask` decision (upstream `ToolApprovalGate`).
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "gate", rename_all = "lowercase")]
pub enum ToolApprovalGate {
    Proceed,
    Ask {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        display: Option<Value>,
    },
}

impl Default for ToolApprovalGate {
    fn default() -> Self {
        Self::Ask { display: None }
    }
}

/// Result produced by a handler. Tools may return structured outputs that carry
/// `isError`/`is_error` like upstream; the executor treats them as tool output.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ToolOutcome {
    pub output: Value,
}
