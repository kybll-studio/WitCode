//! Permission brokers - port of `core/src/permission/broker.ts`.
//!
//! `DenyPermissionBroker` is the default fail-closed client. `ManualPermissionBroker`
//! coordinates async approval requests and supports timeout/cancellation cleanup.

use crate::error::{CoreError, CoreErrorType};
use crate::types::*;
use async_trait::async_trait;
use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::{oneshot, Mutex};

#[async_trait]
pub trait PermissionBroker: Send + Sync {
    async fn request_permission(
        &self,
        request: PermissionBrokerRequest,
        options: PermissionBrokerRequestOptions,
    ) -> Result<PermissionBrokerResult, CoreError>;
}

// -----------------------------------------------
// Deny broker
// -----------------------------------------------

#[derive(Debug, Default, Clone)]
pub struct DenyPermissionBroker;

const FILE_WRITE_TOOL_NAMES: [&str; 2] = ["Write", "Edit"];

fn not_granted_message(request: &PermissionBrokerRequest) -> String {
    let action = if FILE_WRITE_TOOL_NAMES.contains(&request.tool_name.as_str()) {
        request
            .input
            .get("file_path")
            .and_then(|v| v.as_str())
            .map(|path| format!("write to {path}"))
            .unwrap_or_else(|| format!("use {}", request.tool_name))
    } else {
        format!("use {}", request.tool_name)
    };
    format!("WitCode requested permissions to {action}, but you haven't granted it yet.")
}

#[async_trait]
impl PermissionBroker for DenyPermissionBroker {
    async fn request_permission(
        &self,
        request: PermissionBrokerRequest,
        _options: PermissionBrokerRequestOptions,
    ) -> Result<PermissionBrokerResult, CoreError> {
        if request.mode == CollaborationMode::Guarded {
            return Err(CoreError::new(
                CoreErrorType::ConfigurationError,
                format!("No permission client configured for {}", request.tool_name),
            )
            .recoverable(true));
        }
        Ok(PermissionBrokerResult::deny(not_granted_message(&request)))
    }
}

// -----------------------------------------------
// Manual broker
// -----------------------------------------------

pub type OnPermissionRequest = Arc<dyn Fn(&PermissionBrokerRequest) + Send + Sync>;

#[derive(Default)]
pub struct ManualPermissionBrokerOptions {
    pub on_request: Option<OnPermissionRequest>,
}

struct PendingBrokerRecord {
    request: PermissionBrokerRequest,
    responder: Option<oneshot::Sender<Result<PermissionBrokerResult, CoreError>>>,
}

type PendingRequests = HashMap<String, PendingBrokerRecord>;
type SharedPendingRequests = Arc<Mutex<PendingRequests>>;

/// Removes the pending entry even if the waiting future is dropped before its
/// normal cleanup path runs (for example when a caller cancels by dropping the
/// request future instead of signalling the token).
struct PendingRequestGuard {
    pending: SharedPendingRequests,
    key: String,
    armed: bool,
}

impl PendingRequestGuard {
    fn new(pending: SharedPendingRequests, key: String) -> Self {
        Self {
            pending,
            key,
            armed: true,
        }
    }

    fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for PendingRequestGuard {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        if let Ok(mut pending) = self.pending.try_lock() {
            pending.remove(&self.key);
            return;
        }
        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            let pending = self.pending.clone();
            let key = std::mem::take(&mut self.key);
            handle.spawn(async move {
                pending.lock().await.remove(&key);
            });
        }
    }
}

pub struct ManualPermissionBroker {
    options: ManualPermissionBrokerOptions,
    pending: SharedPendingRequests,
}

impl ManualPermissionBroker {
    pub fn new(options: ManualPermissionBrokerOptions) -> Self {
        Self {
            options,
            pending: Arc::new(Mutex::new(HashMap::new())),
        }
    }

    pub fn with_on_request(on_request: OnPermissionRequest) -> Self {
        Self::new(ManualPermissionBrokerOptions {
            on_request: Some(on_request),
        })
    }

    fn cancelled_error(request: &PermissionBrokerRequest) -> CoreError {
        CoreError::new(CoreErrorType::ToolCancelled, "Permission request cancelled")
            .recoverable(true)
            .context(serde_json::json!({
                "requestId": request.request_id,
                "toolCallId": request.tool_call_id,
                "toolName": request.tool_name,
            }))
    }

    fn pending_key_for(
        &self,
        pending: &HashMap<String, PendingBrokerRecord>,
        id_or_tool_call_id: &str,
    ) -> Option<String> {
        if pending.contains_key(id_or_tool_call_id) {
            return Some(id_or_tool_call_id.to_string());
        }
        pending
            .iter()
            .find(|(_, record)| record.request.tool_call_id == id_or_tool_call_id)
            .map(|(key, _)| key.clone())
    }

    pub async fn resolve_permission(
        &self,
        request_id_or_tool_call_id: &str,
        result: PermissionBrokerResult,
    ) -> bool {
        let mut pending = self.pending.lock().await;
        let Some(key) = self.pending_key_for(&pending, request_id_or_tool_call_id) else {
            return false;
        };
        let Some(mut record) = pending.remove(&key) else {
            return false;
        };
        let mut result = result;
        if result.resolved_at.is_none() {
            result.resolved_at = Some(chrono::Utc::now());
        }
        if let Some(responder) = record.responder.take() {
            responder.send(Ok(result)).is_ok()
        } else {
            false
        }
    }

    pub async fn reject_permission(
        &self,
        request_id_or_tool_call_id: &str,
        error: CoreError,
    ) -> bool {
        let mut pending = self.pending.lock().await;
        let Some(key) = self.pending_key_for(&pending, request_id_or_tool_call_id) else {
            return false;
        };
        let Some(mut record) = pending.remove(&key) else {
            return false;
        };
        if let Some(responder) = record.responder.take() {
            responder.send(Err(error)).is_ok()
        } else {
            false
        }
    }

    pub async fn get_pending_request(
        &self,
        request_id_or_tool_call_id: &str,
    ) -> Option<PermissionBrokerRequest> {
        let pending = self.pending.lock().await;
        let key = self.pending_key_for(&pending, request_id_or_tool_call_id)?;
        pending.get(&key).map(|record| record.request.clone())
    }

    pub async fn list_pending_requests(&self) -> Vec<PermissionBrokerRequest> {
        let pending = self.pending.lock().await;
        let mut requests: Vec<PermissionBrokerRequest> = pending
            .values()
            .map(|record| record.request.clone())
            .collect();
        requests.sort_by(|a, b| {
            a.requested_at
                .cmp(&b.requested_at)
                .then_with(|| a.request_id.cmp(&b.request_id))
        });
        requests
    }
}

#[async_trait]
impl PermissionBroker for ManualPermissionBroker {
    async fn request_permission(
        &self,
        request: PermissionBrokerRequest,
        options: PermissionBrokerRequestOptions,
    ) -> Result<PermissionBrokerResult, CoreError> {
        let key = request.request_id.clone();
        let (sender, receiver) = oneshot::channel();
        {
            let mut pending = self.pending.lock().await;
            if pending.contains_key(&key) {
                return Err(CoreError::new(
                    CoreErrorType::InvalidStateTransition,
                    format!("Permission request already pending: {key}"),
                )
                .recoverable(true)
                .context(serde_json::json!({
                    "requestId": key,
                    "toolCallId": request.tool_call_id,
                })));
            }
            pending.insert(
                key.clone(),
                PendingBrokerRecord {
                    request: request.clone(),
                    responder: Some(sender),
                },
            );
        }
        let mut cleanup_guard = PendingRequestGuard::new(self.pending.clone(), key.clone());

        if let Some(on_request) = &self.options.on_request {
            on_request(&request);
        }

        enum WaitError {
            Timeout,
            Cancelled,
        }

        let wait_result = async {
            let timeout_fut = async {
                match options.timeout_ms {
                    Some(ms) => {
                        tokio::time::sleep(Duration::from_millis(ms)).await;
                        WaitError::Timeout
                    }
                    None => std::future::pending::<WaitError>().await,
                }
            };
            let cancel_fut = async {
                match &options.signal {
                    Some(token) => {
                        token.cancelled().await;
                        WaitError::Cancelled
                    }
                    None => std::future::pending::<WaitError>().await,
                }
            };
            tokio::select! {
                biased;
                response = receiver => match response {
                    Ok(inner) => Ok(inner),
                    Err(_) => Err(WaitError::Cancelled),
                },
                reason = cancel_fut => Err(reason),
                reason = timeout_fut => Err(reason),
            }
        }
        .await;

        // Always clean up, regardless of how the request settled.
        {
            let mut pending = self.pending.lock().await;
            pending.remove(&key);
        }
        cleanup_guard.disarm();

        match wait_result {
            Ok(inner) => inner,
            Err(WaitError::Cancelled) => Err(Self::cancelled_error(&request)),
            Err(WaitError::Timeout) => {
                let timeout_ms = options.timeout_ms.unwrap_or_default();
                Err(CoreError::new(
                    CoreErrorType::PermissionTimeout,
                    format!("Permission request timed out after {timeout_ms}ms"),
                )
                .recoverable(true)
                .context(serde_json::json!({
                    "requestId": request.request_id,
                    "timeoutMs": timeout_ms,
                    "toolCallId": request.tool_call_id,
                    "toolName": request.tool_name,
                })))
            }
        }
    }
}

/// Validate broker result against the request (approval binding).
/// A response tied to different canonical args is rejected fail-closed.
pub fn validate_broker_result(
    request: &PermissionBrokerRequest,
    result: &mut PermissionBrokerResult,
) -> Result<(), CoreError> {
    if let Some(response_hash) = result.args_hash.as_deref() {
        if response_hash != request.args_hash {
            result.decision = PermissionDecision::Deny;
            result.reason = Some(
                "Approval response does not match the requested arguments (args_hash mismatch)"
                    .to_string(),
            );
            result.permission_updates.clear();
            result.session_permission_updates.clear();
        }
    }
    if request.approval_mode == Some(ApprovalMode::UserOnce)
        && result.decision != PermissionDecision::Deny
    {
        // Single-use approvals must never persist or widen grants.
        result.permission_updates.clear();
        result.session_permission_updates.clear();
        result.input_adjustments = None;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tool::cancel::CancelToken;
    use serde_json::json;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::Duration;

    fn request(id: &str, tool: &str, mode: CollaborationMode) -> PermissionBrokerRequest {
        PermissionBrokerRequest {
            approval_mode: None,
            approval_scope: Some(ApprovalScope::Project),
            args_hash: "hash".into(),
            request_id: id.into(),
            session_id: "session".into(),
            turn_id: None,
            trace_id: "trace".into(),
            tool_call_id: format!("call-{id}"),
            tool_name: tool.into(),
            input: json!({"file_path": "/tmp/x"}),
            mode,
            rule_id: "mode.build.sideEffect".into(),
            reason: "needs approval".into(),
            risk_level: RiskLevel::Medium,
            side_effect_scope: Some(SideEffectScope::Workspace),
            suggested_permission_updates: vec![],
            options_policy: None,
            requested_at: chrono::Utc::now(),
            origin: None,
        }
    }

    #[tokio::test]
    async fn manual_broker_publishes_and_resolves() {
        let broker = Arc::new(ManualPermissionBroker::with_on_request(Arc::new(
            |request| {
                let broker = request.request_id.clone();
                let _ = broker;
            },
        )));
        let broker_task = broker.clone();
        let handle = tokio::spawn(async move {
            broker_task
                .request_permission(
                    request("perm_1", "Write", CollaborationMode::Build),
                    PermissionBrokerRequestOptions::default(),
                )
                .await
        });
        tokio::time::sleep(Duration::from_millis(20)).await;
        assert_eq!(broker.list_pending_requests().await.len(), 1);
        assert!(broker.get_pending_request("call-perm_1").await.is_some());
        let resolved = broker
            .resolve_permission("perm_1", PermissionBrokerResult::allow())
            .await;
        assert!(resolved);
        let result = handle.await.unwrap().unwrap();
        assert_eq!(result.decision, PermissionDecision::Allow);
        assert!(result.resolved_at.is_some());
        assert!(broker.list_pending_requests().await.is_empty());
    }

    #[tokio::test]
    async fn manual_broker_rejects_duplicate_pending_request() {
        let broker = Arc::new(ManualPermissionBroker::new(Default::default()));
        let broker_task = broker.clone();
        let handle = tokio::spawn(async move {
            broker_task
                .request_permission(
                    request("perm_1", "Write", CollaborationMode::Build),
                    PermissionBrokerRequestOptions {
                        timeout_ms: Some(5_000),
                        ..Default::default()
                    },
                )
                .await
        });
        tokio::time::sleep(Duration::from_millis(20)).await;
        let duplicate = broker
            .request_permission(
                request("perm_1", "Write", CollaborationMode::Build),
                PermissionBrokerRequestOptions::default(),
            )
            .await
            .unwrap_err();
        assert_eq!(duplicate.error_type, CoreErrorType::InvalidStateTransition);
        broker
            .resolve_permission("perm_1", PermissionBrokerResult::allow())
            .await;
        handle.await.unwrap().unwrap();
    }

    #[tokio::test]
    async fn manual_broker_times_out_and_cleans_pending() {
        let broker = ManualPermissionBroker::new(Default::default());
        let error = broker
            .request_permission(
                request("perm_timeout", "Write", CollaborationMode::Build),
                PermissionBrokerRequestOptions {
                    timeout_ms: Some(20),
                    ..Default::default()
                },
            )
            .await
            .unwrap_err();
        assert_eq!(error.error_type, CoreErrorType::PermissionTimeout);
        assert!(error.message.contains("timed out after 20ms"));
        assert!(broker.list_pending_requests().await.is_empty());
    }

    #[tokio::test]
    async fn manual_broker_cancels_and_cleans_pending() {
        let broker = ManualPermissionBroker::new(Default::default());
        let token = CancelToken::new();
        let cancel = token.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(15)).await;
            cancel.cancel();
        });
        let error = broker
            .request_permission(
                request("perm_cancel", "Write", CollaborationMode::Build),
                PermissionBrokerRequestOptions {
                    signal: Some(token),
                    timeout_ms: Some(5_000),
                    ..Default::default()
                },
            )
            .await
            .unwrap_err();
        assert_eq!(error.error_type, CoreErrorType::ToolCancelled);
        assert!(broker.list_pending_requests().await.is_empty());
    }

    #[tokio::test]
    async fn deny_broker_names_path_for_writes_and_fails_guarded() {
        let broker = DenyPermissionBroker;
        let result = broker
            .request_permission(
                request("perm_2", "Write", CollaborationMode::Build),
                PermissionBrokerRequestOptions::default(),
            )
            .await
            .unwrap();
        assert_eq!(result.decision, PermissionDecision::Deny);
        assert_eq!(
            result.reason.as_deref(),
            Some(
                "WitCode requested permissions to write to /tmp/x, but you haven't granted it yet."
            )
        );

        let read_req = {
            let mut req = request("perm_3", "Bash", CollaborationMode::Yolo);
            req.input = json!({"command": "ls"});
            req
        };
        let result = broker
            .request_permission(read_req, Default::default())
            .await
            .unwrap();
        assert_eq!(
            result.reason.as_deref(),
            Some("WitCode requested permissions to use Bash, but you haven't granted it yet.")
        );

        let error = broker
            .request_permission(
                request("perm_4", "Bash", CollaborationMode::Guarded),
                Default::default(),
            )
            .await
            .unwrap_err();
        assert_eq!(error.error_type, CoreErrorType::ConfigurationError);
        assert_eq!(error.message, "No permission client configured for Bash");
    }

    #[tokio::test]
    async fn on_request_called_once() {
        let count = Arc::new(AtomicUsize::new(0));
        let count_clone = count.clone();
        let broker = Arc::new(ManualPermissionBroker::with_on_request(Arc::new(
            move |_| {
                count_clone.fetch_add(1, Ordering::SeqCst);
            },
        )));
        let broker_task = broker.clone();
        let handle = tokio::spawn(async move {
            broker_task
                .request_permission(
                    request("perm_5", "Write", CollaborationMode::Build),
                    PermissionBrokerRequestOptions {
                        timeout_ms: Some(100),
                        ..Default::default()
                    },
                )
                .await
        });
        tokio::time::sleep(Duration::from_millis(10)).await;
        assert_eq!(count.load(Ordering::SeqCst), 1);
        broker
            .resolve_permission("perm_5", PermissionBrokerResult::allow())
            .await;
        handle.await.unwrap().unwrap();
    }

    #[test]
    fn broker_result_header_hash_mismatch_becomes_deny() {
        let req = request("perm_6", "Write", CollaborationMode::Build);
        let mut result = PermissionBrokerResult::allow();
        result.args_hash = Some("different".into());
        result.permission_updates.push(PermissionUpdate::add_rules(
            PermissionRuleBehavior::Allow,
            vec![PermissionRuleValue::tool("Write")],
        ));
        validate_broker_result(&req, &mut result).unwrap();
        assert_eq!(result.decision, PermissionDecision::Deny);
        assert!(result.permission_updates.is_empty());
    }

    #[test]
    fn user_once_approval_never_persists_updates() {
        let mut req = request("perm_7", "Bash", CollaborationMode::Guarded);
        req.approval_mode = Some(ApprovalMode::UserOnce);
        let mut result = PermissionBrokerResult::allow();
        result.permission_updates.push(PermissionUpdate::add_rules(
            PermissionRuleBehavior::Allow,
            vec![PermissionRuleValue::tool("Bash")],
        ));
        validate_broker_result(&req, &mut result).unwrap();
        assert!(result.permission_updates.is_empty());
        assert_eq!(result.decision, PermissionDecision::Allow);
    }
}
