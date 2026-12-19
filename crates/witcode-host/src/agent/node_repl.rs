//! Host adapter for the `js` tool's Node REPL runtime (`node_repl`).
//!
//! [`HostNodeReplPort`] bridges the `witcode-tools` [`NodeReplPort`] contract to
//! the session-scoped Node worker manager from `witcode-extension-supervisor`.
//! It also implements [`HostNodeReplLifecycle`] so the agent runtime can
//! dispose a session's Node worker when the session is released.
//!
//! One `ToolContext.session_id` maps to one persistent Node worker process;
//! `ToolContext.cancel` is bridged onto the manager's cooperative
//! [`NodeReplCancel`], and dropped futures (executor timeouts) rely on the
//! manager's internal kill guard.

use std::sync::Arc;

use async_trait::async_trait;
use serde_json::Value;

use witcode_extension_supervisor::repl::KERNEL_RESET_NOTE;
pub use witcode_extension_supervisor::{
    resolve_node_binary, NetworkSettings, NodeReplCancel, NodeReplConfig, NodeReplError,
    NodeReplManager, ReplErrorInfo, ReplImage, ReplOutput, ReplRequest,
};
use witcode_tools::{CoreError, CoreErrorType, NodeReplPort, NodeReplRequest, ToolContext};

/// User-facing cancellation message (shared by the executor, the handler and
/// the worker protocol).
pub const NODE_REPL_CANCELLED_MESSAGE: &str = "JavaScript execution was cancelled";

/// Session lifecycle hook for the Node REPL runtime.
///
/// Kept separate from `witcode_tools::NodeReplPort` so the public tool-port trait
/// does not grow host-only lifecycle methods. `WorkspaceAgentRuntime` stores
/// this alongside the tool port when [`attach_node_repl_port`] is called.
///
/// [`attach_node_repl_port`]: crate::agent::WorkspaceAgentRuntime::attach_node_repl_port
#[async_trait]
pub trait HostNodeReplLifecycle: Send + Sync {
    /// Disposes the worker (if any) bound to `session_id`. Idempotent.
    async fn dispose_session(&self, session_id: &str);

    /// Disposes every live worker. Idempotent.
    async fn dispose_all(&self);
}

/// Host implementation of `witcode_tools::NodeReplPort` backed by a
/// [`NodeReplManager`] (one lazily spawned Node worker per session).
pub struct HostNodeReplPort {
    manager: Arc<NodeReplManager>,
}

impl HostNodeReplPort {
    pub fn new(manager: Arc<NodeReplManager>) -> Self {
        Self { manager }
    }

    pub fn manager(&self) -> &Arc<NodeReplManager> {
        &self.manager
    }

    /// Resolves the Node executable without spawning a worker.
    pub fn node_available(&self) -> bool {
        self.manager.node_available()
    }

    /// PID of the live worker bound to `session_id`, if any.
    pub fn worker_pid(&self, session_id: &str) -> Option<u32> {
        self.manager.worker_pid(session_id)
    }

    /// Number of live worker processes.
    pub fn active_worker_count(&self) -> usize {
        self.manager.active_worker_count()
    }

    /// Number of tracked session entries.
    pub fn session_count(&self) -> usize {
        self.manager.session_count()
    }
}

impl std::fmt::Debug for HostNodeReplPort {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("HostNodeReplPort")
            .field("node_available", &self.node_available())
            .field("active_worker_count", &self.active_worker_count())
            .field("session_count", &self.session_count())
            .finish()
    }
}

/// Aborts the cancellation-bridge task when the port call finishes or its
/// future is dropped.
struct CancelBridge {
    task: tokio::task::JoinHandle<()>,
}

impl Drop for CancelBridge {
    fn drop(&mut self) {
        self.task.abort();
    }
}

fn bridge_cancel(
    source: witcode_tools::CancelToken,
    target: NodeReplCancel,
) -> Option<CancelBridge> {
    let handle = tokio::runtime::Handle::try_current().ok()?;
    let task = handle.spawn(async move {
        source.cancelled().await;
        target.cancel();
    });
    Some(CancelBridge { task })
}

fn map_node_repl_error(error: NodeReplError) -> CoreError {
    match error {
        NodeReplError::NodeNotFound(message) => CoreError::configuration(message),
        NodeReplError::Spawn(message) => CoreError::tool_execution(message),
        NodeReplError::Protocol(message) => CoreError::tool_execution(message),
        NodeReplError::Timeout { reset } => {
            let message = if reset {
                format!("JavaScript execution timed out; {KERNEL_RESET_NOTE}")
            } else {
                "JavaScript execution timed out".to_owned()
            };
            CoreError::new(CoreErrorType::ToolTimeout, message)
        }
        NodeReplError::Cancelled => CoreError::cancelled(NODE_REPL_CANCELLED_MESSAGE),
        NodeReplError::Busy => CoreError::tool_execution("node_repl session is busy"),
        NodeReplError::LimitExceeded => {
            CoreError::tool_execution("node_repl worker limit exceeded")
        }
        NodeReplError::InvalidInput(message) => {
            CoreError::new(CoreErrorType::InvalidInput, message)
        }
        NodeReplError::Internal(message) => CoreError::tool_execution(message),
    }
}

#[async_trait]
impl NodeReplPort for HostNodeReplPort {
    async fn execute(
        &self,
        request: NodeReplRequest,
        context: &ToolContext,
    ) -> Result<Value, CoreError> {
        if context.cancel.is_cancelled() {
            return Err(CoreError::cancelled(NODE_REPL_CANCELLED_MESSAGE));
        }
        let cancel = NodeReplCancel::new();
        let _cancel_bridge = bridge_cancel(context.cancel.clone(), cancel.clone());
        let repl_request = ReplRequest {
            code: request.code,
            timeout_ms: request.timeout_ms,
            title: request.title,
            working_directory: request.working_directory,
        };
        let output = self
            .manager
            .execute(&context.session_id, repl_request, cancel)
            .await
            .map_err(map_node_repl_error)?;
        serde_json::to_value(&output).map_err(|error| {
            CoreError::tool_execution(format!("failed to encode js tool output: {error}"))
        })
    }
}

#[async_trait]
impl HostNodeReplLifecycle for HostNodeReplPort {
    async fn dispose_session(&self, session_id: &str) {
        self.manager.dispose_session(session_id).await;
    }

    async fn dispose_all(&self) {
        self.manager.dispose_all().await;
    }
}
