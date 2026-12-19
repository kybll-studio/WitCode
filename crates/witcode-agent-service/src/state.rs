//! Mutable in-memory state owned by [`crate::service::WitCodeAgentService`].
#![allow(dead_code)]

use std::collections::{BTreeMap, HashMap, HashSet};

use serde_json::{json, Value as Json};
use witcode_agent::cancel::CancelToken;

/// A model request that has been announced by `model_request` and has not
/// completed yet. Used to pair completion/error telemetry with its request.
#[derive(Debug, Clone)]
pub(crate) struct PendingModelRequest {
    pub event_key: String,
    pub request_id: String,
    pub request_index: u64,
    pub started_at_ms: i64,
    pub provider_id: Option<String>,
    pub model_id: Option<String>,
    pub query_source: Option<String>,
}

/// Per-session model telemetry aggregated from real runtime events
/// (`model_request` / `model_streaming` / `model_complete` / `model_error`).
#[derive(Debug, Clone, Default)]
pub(crate) struct SessionModelTracker {
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub total_tokens: u64,
    pub reasoning_tokens: u64,
    pub cache_creation_tokens: u64,
    pub cache_read_tokens: u64,
    pub input_baseline_by_source: BTreeMap<String, u64>,
    pub rounds: Vec<Json>,
    pub network_entries: Vec<Json>,
    pub next_request_index: u64,
    pub active_request: Option<PendingModelRequest>,
    pub first_output_at_ms: Option<i64>,
    pub cache_hit_rate_request_count: u64,
    pub cache_total_input_tokens: u64,
    pub cache_total_cache_read_tokens: u64,
    /// Latest `contextComposition` payload emitted with `model_request`.
    pub composition: Option<Json>,
    pub composition_measured_at: Option<i64>,
    pub composition_revision: i64,
    pub last_provider_id: Option<String>,
    pub last_model_id: Option<String>,
    pub provider_input_tokens: Option<u64>,
    pub provider_context_tokens: Option<u64>,
    pub context_window: Option<u64>,
}

/// Failed attempts observed for one logical model request, keyed by
/// `(session_id, logical_request_id)`.
///
/// The retry loop re-issues the same `model_request` and emits one
/// `model_error` per failed attempt, but the events carry no attempt index.
/// The service counts the distinct failed-event ids here so one logical
/// request settles as a single `model_usage` row with the right
/// `retry_count`, and replaying an event cannot inflate the count.
#[derive(Debug, Clone, Default)]
pub(crate) struct ModelAttemptTracker {
    pub failed_event_ids: HashSet<String>,
}

/// Topic family of a tracked V4 subscription.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum TopicKind {
    Conversation,
    SessionsIndex,
    WorkspaceConfig,
}

impl TopicKind {
    pub fn frame_event(self) -> &'static str {
        match self {
            Self::Conversation => "onDynamicConversationFrame",
            Self::SessionsIndex => "onDynamicSessionsIndexFrame",
            Self::WorkspaceConfig => "onDynamicWorkspaceConfigFrame",
        }
    }
}

/// Bookkeeping for a V4 subscription created by this service.
#[derive(Debug, Clone)]
pub(crate) struct SubscriptionRoute {
    pub topic: String,
    pub subscription_id: String,
    pub kind: TopicKind,
    pub workspace_key: String,
    pub connection_id: String,
    /// Next logical frame ordinal (strictly increasing per subscription).
    pub next_ordinal: i64,
}

/// A running agent turn (used for stop / lifecycle accounting).
#[derive(Debug, Clone)]
pub(crate) struct ActiveTurn {
    pub turn_id: String,
    pub cancel: CancelToken,
    #[allow(dead_code)]
    pub command_id: Option<String>,
    #[allow(dead_code)]
    pub input_id: Option<String>,
}

/// A running manual (`/compact`) context compaction. The runtime has no
/// operation queue, so at most one compaction may be in flight per session;
/// duplicates are rejected with the upstream `compactOperationLock` reason.
#[derive(Debug, Clone)]
pub(crate) struct CompactOperation {
    pub operation_id: String,
    #[allow(dead_code)]
    pub input_id: Option<String>,
    pub cancel: CancelToken,
}

/// A running automation turn (manual or scheduled), registered so lifecycle
/// RPCs can cancel it when the automation is paused, disabled, restarted or
/// deleted. Keyed by `automation_id`, with `run_id` identifying the specific
/// run so stale runs cannot unregister/cancel a newer one.
#[derive(Debug, Clone)]
pub(crate) struct AutomationTurnHandle {
    pub run_id: String,
    pub cancel: CancelToken,
}

/// Session lifecycle snapshot record.
#[derive(Debug, Clone)]
pub(crate) struct SessionLifecycle {
    pub session_id: String,
    pub workspace_key: String,
    pub state: String,
    pub generation: u64,
    pub revision: i64,
    pub last_error: Option<Json>,
}

impl SessionLifecycle {
    pub fn to_json(&self) -> Json {
        json!({
            "sessionId": self.session_id,
            "state": self.state,
            "generation": self.generation,
            "revision": self.revision,
            "lastError": self.last_error,
        })
    }
}

/// Pending provider runtime headers request addressed to one session.
#[derive(Debug, Clone)]
pub(crate) struct PendingSessionHeaders {
    #[allow(dead_code)]
    pub request_id: String,
    pub session_id: String,
    pub workspace_key: String,
    pub payload: Json,
}

/// Pending provider runtime headers request addressed to a workspace.
#[derive(Debug, Clone)]
pub(crate) struct PendingWorkspaceHeaders {
    #[allow(dead_code)]
    pub request_id: String,
    pub workspace_key: String,
    pub payload: Json,
}

/// Storage startup state tracked per workspace key.
#[derive(Debug, Clone)]
pub(crate) struct StorageEntry {
    pub generation: u64,
    pub state: Option<Json>,
}

/// Attachment upload staging entry (`attachmentBeginV4` → `attachmentCommitV4`).
#[derive(Debug, Clone)]
pub(crate) struct UploadState {
    pub upload_id: String,
    pub session_id: String,
    pub workspace_key: String,
    pub file_name: String,
    pub mime: String,
    pub total_bytes: u64,
    pub total_chunks: u64,
    pub checksum: String,
    pub connection_id: String,
    pub chunks: Vec<Option<Vec<u8>>>,
    pub committed: bool,
    pub committed_ref: Option<String>,
    pub committed_bytes: Option<u64>,
}

impl UploadState {
    pub fn received_bytes(&self) -> u64 {
        self.chunks
            .iter()
            .flatten()
            .map(|chunk| chunk.len() as u64)
            .sum()
    }
}

/// All mutable service state behind one mutex.
#[derive(Debug, Default)]
pub(crate) struct InnerState {
    /// Monotonic runtime generation (incremented on restart/dispose).
    pub generation: u64,
    /// V4 subscriptions created by this service, keyed by subscription id.
    pub subscriptions: HashMap<String, SubscriptionRoute>,
    /// Session → workspace key mapping (for workspace-scoped event filters).
    pub session_workspaces: HashMap<String, String>,
    /// Session lifecycle records, keyed by session id.
    pub session_lifecycles: HashMap<String, SessionLifecycle>,
    /// Currently running turns, keyed by session id.
    pub active_turns: HashMap<String, ActiveTurn>,
    /// Currently running automation turns, keyed by automation id.
    pub automation_turns: HashMap<String, Vec<AutomationTurnHandle>>,
    /// Running manual compaction operations, keyed by session id.
    pub compact_operations: HashMap<String, CompactOperation>,
    /// Turn counters per session.
    pub turn_numbers: HashMap<String, u32>,
    /// Model request/error counters per session.
    pub model_request_counts: HashMap<String, (u64, u64)>,
    /// Per-session model telemetry (usage, debug rounds/network, composition).
    pub model_trackers: HashMap<String, SessionModelTracker>,
    /// `(session_id, turn_id)` → `turn_started` timestamp, consumed when the
    /// terminal event settles `turn_usage`.
    pub turn_started_at_ms: HashMap<(String, String), i64>,
    /// `(session_id, logical_request_id)` → failed retry attempts, cleared when
    /// the turn settles.
    pub model_attempts: HashMap<(String, String), ModelAttemptTracker>,
    /// Last session event sequence allocated by this service per session.
    pub session_event_seq: HashMap<String, i64>,
    /// Pending provider runtime headers requests, keyed by request id.
    pub pending_session_headers: HashMap<String, PendingSessionHeaders>,
    /// Pending workspace provider runtime headers requests, keyed by request id.
    pub pending_workspace_headers: HashMap<String, PendingWorkspaceHeaders>,
    /// Pending session runtime preferences requests, keyed by request id.
    pub pending_preferences: HashMap<String, Json>,
    /// Storage startup entries keyed by workspace key.
    pub storage_states: HashMap<String, StorageEntry>,
    /// Monotonic storage startup generation.
    pub storage_generation: u64,
    /// Connection flow state keyed by connection id.
    pub connection_flows: HashMap<String, String>,
    /// Last clientHello received by `initializeConversationV4`.
    pub client_hello: Option<Json>,
    /// Attachment upload staging entries keyed by upload id.
    pub uploads: HashMap<String, UploadState>,
    /// Goal records keyed by session id.
    pub goals: HashMap<String, Json>,
    /// Latest app runtime preferences pushed by `syncAppRuntimePreferences`.
    pub app_preferences: Option<Json>,
    /// Latest dynamic workflow user mode pushed by `syncDynamicWorkflowUserMode`.
    pub dynamic_workflow_mode: Option<String>,
    /// Workspace keys initialized by `initialize`.
    pub initialized_workspaces: HashSet<String>,
    /// Recorded workspace targets: key -> (workspacePath, workspaceIdentity).
    pub workspace_targets: HashMap<String, (String, Option<String>)>,
    /// Counter for V4 route ownership changes (reserved for diagnostics).
    pub layout_revision: u64,
}

impl InnerState {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn workspace_for_session(&self, session_id: &str) -> Option<&str> {
        self.session_workspaces.get(session_id).map(String::as_str)
    }

    /// Cancels every in-flight automation turn registered for `automation_id`.
    pub(crate) fn cancel_automation_turns(&mut self, automation_id: &str) -> usize {
        let automation_id = automation_id.trim();
        if automation_id.is_empty() {
            return 0;
        }
        let Some(handles) = self.automation_turns.remove(automation_id) else {
            return 0;
        };
        let count = handles.len();
        for handle in handles {
            handle.cancel.cancel();
        }
        count
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use witcode_agent::cancel::CancelToken;

    #[test]
    fn cancel_automation_turns_signals_only_matching_automation() {
        let mut state = InnerState::new();
        let first = CancelToken::new();
        let second = CancelToken::new();
        let other = CancelToken::new();
        state.automation_turns.insert(
            "auto-a".to_string(),
            vec![
                AutomationTurnHandle {
                    run_id: "run-1".to_string(),
                    cancel: first.clone(),
                },
                AutomationTurnHandle {
                    run_id: "run-2".to_string(),
                    cancel: second.clone(),
                },
            ],
        );
        state.automation_turns.insert(
            "auto-b".to_string(),
            vec![AutomationTurnHandle {
                run_id: "run-3".to_string(),
                cancel: other.clone(),
            }],
        );

        assert_eq!(state.cancel_automation_turns("  auto-a "), 2);
        assert!(first.is_cancelled());
        assert!(second.is_cancelled());
        assert!(!other.is_cancelled());
        assert!(!state.automation_turns.contains_key("auto-a"));
        assert!(state.automation_turns.contains_key("auto-b"));
        assert_eq!(state.cancel_automation_turns("auto-a"), 0);
        assert_eq!(state.cancel_automation_turns("   "), 0);
        assert!(!other.is_cancelled());
    }
}
