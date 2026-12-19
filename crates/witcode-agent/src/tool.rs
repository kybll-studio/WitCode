//! Tool executor abstraction and tool schedule planning ported from the
//! upstream tool contract.

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::cancel::CancelToken;
use crate::error::{CoreError, ErrorPayload};
use crate::permission::PermissionHandoff;
use crate::turn::{ToolScheduleItem, ToolScheduleState};
use crate::types::{MessageContent, ModelToolCall, ModelToolContract};
use crate::BoxFuture;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ToolInvocation {
    pub tool_call_id: String,
    pub name: String,
    pub input: Value,
}

#[derive(Debug, Clone)]
pub struct ToolCallContext {
    pub session_id: String,
    pub turn_id: String,
    pub trace_id: String,
    pub cancel: CancelToken,
}

/// Normalized tool execution result (maps to upstream `ToolResultPayload`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ToolExecutionOutput {
    pub success: bool,
    pub content: MessageContent,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<ErrorPayload>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub metadata: Option<Value>,
}

impl ToolExecutionOutput {
    pub fn success(content: impl Into<MessageContent>) -> Self {
        Self {
            success: true,
            content: content.into(),
            error: None,
            metadata: None,
        }
    }

    pub fn failure(content: impl Into<MessageContent>) -> Self {
        Self {
            success: false,
            content: content.into(),
            error: None,
            metadata: None,
        }
    }
}

/// Tool execution injection point. Later this is implemented by `witcode-tools`
/// registry/executor; the runtime owns scheduling and approval orchestration.
pub trait ToolExecutor: Send + Sync {
    fn tools(&self) -> Vec<ModelToolContract>;

    fn execute<'a>(
        &'a self,
        invocation: ToolInvocation,
        ctx: ToolCallContext,
    ) -> BoxFuture<'a, Result<ToolExecutionOutput, CoreError>>;

    /// Execute with an optional approval already resolved by the runtime's
    /// approval gate. Executors that understand handoffs can reuse the
    /// decision for the exact same tool call/input without re-asking the
    /// broker, while still enforcing their own rules. The default
    /// implementation ignores the handoff.
    fn execute_with_permission<'a>(
        &'a self,
        invocation: ToolInvocation,
        ctx: ToolCallContext,
        _permission_handoff: Option<PermissionHandoff>,
    ) -> BoxFuture<'a, Result<ToolExecutionOutput, CoreError>> {
        self.execute(invocation, ctx)
    }
}

/// Look up a tool contract by name.
pub fn find_tool_contract<'a>(
    contracts: &'a [ModelToolContract],
    name: &str,
) -> Option<&'a ModelToolContract> {
    contracts.iter().find(|contract| contract.name == name)
}

/// Build a tool schedule for one model response.
///
/// Consecutive `concurrentSafe` tool calls share a parallel group; any other
/// call runs alone. `executionOrder` preserves the model's call order and
/// matches upstream `ToolSchedulePayload`.
pub fn build_tool_schedule(
    tool_calls: &[ModelToolCall],
    contracts: &[ModelToolContract],
) -> ToolScheduleState {
    let mut items = Vec::with_capacity(tool_calls.len());
    let mut parallel_groups: Vec<Vec<String>> = Vec::new();
    let mut execution_order = Vec::with_capacity(tool_calls.len());
    let mut current_parallel_group: Vec<String> = Vec::new();

    let flush_parallel = |groups: &mut Vec<Vec<String>>, group: &mut Vec<String>| {
        if !group.is_empty() {
            groups.push(std::mem::take(group));
        }
    };

    for tool_call in tool_calls {
        let can_run_parallel = find_tool_contract(contracts, &tool_call.name)
            .and_then(|contract| contract.concurrent_safe)
            .unwrap_or(false);
        items.push(ToolScheduleItem {
            tool_call_id: tool_call.id.clone(),
            dependencies: Vec::new(),
            can_run_parallel,
        });
        execution_order.push(tool_call.id.clone());
        if can_run_parallel {
            current_parallel_group.push(tool_call.id.clone());
        } else {
            flush_parallel(&mut parallel_groups, &mut current_parallel_group);
            parallel_groups.push(vec![tool_call.id.clone()]);
        }
    }
    flush_parallel(&mut parallel_groups, &mut current_parallel_group);

    ToolScheduleState {
        items,
        parallel_groups,
        execution_order,
    }
}
