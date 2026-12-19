//! Transport shells: handshake, subscribe params/acks, topic frame envelopes and core
//! read-only RPC params/results (`transport.ts`, `core.ts`).

use serde::{Deserialize, Serialize};

use crate::command::FileRewindPreviewResult;
use crate::constants::{ClientMode, DeliveryProfileName, StreamablePath, V4_WIRE_PROTOCOL_VERSION};
use crate::delta::ConversationDelta;
use crate::model::{
    is_non_empty, ConversationRowTarget, LocalTtftFacts, ValidationResult, WorkspaceRef,
};
use crate::rows::ToolCallRow;
use crate::sessions_index::{SessionsIndexDelta, SessionsIndexSnapshot};
use crate::snapshot::{ConversationSnapshot, ErrorPhase, ErrorSource};
use crate::workspace_config::{WorkspaceConfigDelta, WorkspaceConfigSnapshot};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HostCapabilities {
    pub native_dialogs: bool,
    pub local_terminal: bool,
    pub binary_frames: bool,
    pub compression: HostCompression,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workspace_hook_review: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub independent_plan_state: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gen_ui_context: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workflow_run_deltas: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub plugin_discovery: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub history_first: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub input_prediction: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resident_rows_range: Option<bool>,
}

impl Default for HostCapabilities {
    fn default() -> Self {
        Self {
            native_dialogs: true,
            local_terminal: true,
            binary_frames: false,
            compression: HostCompression::None,
            workspace_hook_review: None,
            independent_plan_state: None,
            gen_ui_context: None,
            workflow_run_deltas: None,
            plugin_discovery: None,
            history_first: None,
            input_prediction: None,
            resident_rows_range: None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum HostCompression {
    None,
    PermessageDeflate,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct HelloAuth {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub user_id: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct HelloMessage {
    pub kind: HelloKind,
    pub protocol_version: u32,
    pub connection_id: String,
    pub client_mode: ClientMode,
    pub delivery_profile: DeliveryProfileName,
    pub server_time: i64,
    pub capabilities: HostCapabilities,
    pub auth: HelloAuth,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum HelloKind {
    Hello,
}

impl HelloMessage {
    pub fn validate(&self) -> ValidationResult {
        if self.kind != HelloKind::Hello {
            return Err("kind must be hello".to_string());
        }
        if self.protocol_version != V4_WIRE_PROTOCOL_VERSION {
            return Err("hello protocolVersion must be 3".to_string());
        }
        let expected = self.client_mode.delivery_profile();
        if self.delivery_profile != expected {
            return Err("trusted clientMode and deliveryProfile must match".to_string());
        }
        if self.connection_id.is_empty() {
            return Err("connectionId must be non-empty".to_string());
        }
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ClientHelloCapabilities {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workspace_hook_review_ui: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workflow_run_deltas: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub plugin_discovery_ui: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub history_first: Option<bool>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ClientHello {
    pub kind: ClientHelloKind,
    pub protocol_version: u32,
    pub client_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub client_kind: Option<ClientKind>,
    pub app_version: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub capabilities: Option<ClientHelloCapabilities>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum ClientHelloKind {
    ClientHello,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum ClientKind {
    Desktop,
    Web,
    MobileRemote,
    MobileApp,
}

impl ClientHello {
    pub fn validate(&self) -> ValidationResult {
        if self.protocol_version != V4_WIRE_PROTOCOL_VERSION {
            return Err("clientHello protocolVersion must be 3".to_string());
        }
        if self.client_id.is_empty() {
            return Err("clientId must be non-empty".to_string());
        }
        Ok(())
    }

    pub fn supports_workspace_hook_review(&self) -> bool {
        self.capabilities
            .as_ref()
            .and_then(|caps| caps.workspace_hook_review_ui)
            == Some(true)
    }

    pub fn supports_workflow_run_deltas(&self) -> bool {
        self.capabilities
            .as_ref()
            .and_then(|caps| caps.workflow_run_deltas)
            == Some(true)
    }
}

impl HostCapabilities {
    pub fn supports_workspace_hook_review(&self) -> bool {
        self.workspace_hook_review == Some(true)
    }

    pub fn supports_workflow_run_deltas(&self) -> bool {
        self.workflow_run_deltas == Some(true)
    }
}

// ── subscribe / resync / unsubscribe ──

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SubscribeBase {
    pub log_epoch: String,
    pub seq: i64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SubscribeVisibility {
    Foreground,
    Background,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct SubscribeParams {
    pub topic: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub base: Option<SubscribeBase>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub retry_initialization: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub visibility: Option<SubscribeVisibility>,
}

impl SubscribeParams {
    pub fn validate(&self) -> ValidationResult {
        if self.topic.is_empty() {
            return Err("topic must be non-empty".to_string());
        }
        if let Some(base) = &self.base {
            if base.log_epoch.is_empty() {
                return Err("base.logEpoch must be non-empty".to_string());
            }
            if base.seq < 0 {
                return Err("base.seq must be non-negative".to_string());
            }
        }
        if let Some(retry) = &self.retry_initialization {
            if retry.is_empty() {
                return Err("retryInitialization must be non-empty".to_string());
            }
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SubscribeMode {
    Snapshot,
    Resume,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SubscribeAck {
    pub subscription_id: String,
    pub mode: SubscribeMode,
    pub log_epoch: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ConversationOpenTiming {
    pub version: u8,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub host_prepare_ms: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider_registry_sync_ms: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub task_meta_read_ms: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cli_request_ms: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cli_bootstrap_ms: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cli_session_restore_ms: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub history_ready_ms: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub initial_frame_encode_ms: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cli_process_state: Option<CliProcessState>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_runtime_state: Option<SessionRuntimeState>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub snapshot_row_count: Option<i64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum CliProcessState {
    Spawned,
    Reused,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SessionRuntimeState {
    Cold,
    Warm,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ConversationSubscribeAck {
    pub subscription_id: String,
    pub mode: SubscribeMode,
    pub log_epoch: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub open_timing: Option<ConversationOpenTiming>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ConversationSubscribeResult {
    pub ack: ConversationSubscribeAck,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SubscribeResult {
    pub ack: SubscribeAck,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ConversationResyncParams {
    pub subscription_id: String,
    pub base: Option<SubscribeBase>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub force_snapshot: Option<bool>,
}

impl ConversationResyncParams {
    pub fn validate(&self) -> ValidationResult {
        if self.subscription_id.trim().is_empty() || self.subscription_id.len() > 1024 {
            return Err("subscriptionId must be 1..=1024 chars".to_string());
        }
        if let Some(base) = &self.base {
            if base.log_epoch.trim().is_empty() || base.log_epoch.len() > 1024 {
                return Err("base.logEpoch must be 1..=1024 chars".to_string());
            }
            if base.seq < 0 {
                return Err("base.seq must be non-negative".to_string());
            }
        }
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ConversationUnsubscribeParams {
    pub topic: String,
    pub subscription_id: String,
    pub connection_id: String,
}

impl ConversationUnsubscribeParams {
    pub fn validate(&self) -> ValidationResult {
        if self.topic.trim().is_empty() || self.topic.len() > 2048 {
            return Err("topic must be 1..=2048 chars".to_string());
        }
        if self.subscription_id.trim().is_empty() || self.subscription_id.len() > 1024 {
            return Err("subscriptionId must be 1..=1024 chars".to_string());
        }
        if self.connection_id.trim().is_empty() || self.connection_id.len() > 1024 {
            return Err("connectionId must be 1..=1024 chars".to_string());
        }
        Ok(())
    }
}

/// `v4ConversationSubscribeParamsSchema`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct V4ConversationSubscribeParams {
    pub topic: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub base: Option<SubscribeBase>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub retry_initialization: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub visibility: Option<SubscribeVisibility>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub additional_directories: Option<Vec<String>>,
    pub connection_id: String,
    pub client_mode: ClientMode,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workspace: Option<WorkspaceRef>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub legacy_task_ids: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub worktree_session_ids: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resume_thought_level: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workflow_run_deltas: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub plugin_discovery_ui: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub history_first: Option<bool>,
}

impl V4ConversationSubscribeParams {
    pub fn validate(&self) -> ValidationResult {
        if self.topic.is_empty() {
            return Err("topic must be non-empty".to_string());
        }
        if self.connection_id.is_empty() {
            return Err("connectionId must be non-empty".to_string());
        }
        if let Some(base) = &self.base {
            if base.log_epoch.is_empty() {
                return Err("base.logEpoch must be non-empty".to_string());
            }
            if base.seq < 0 {
                return Err("base.seq must be non-negative".to_string());
            }
        }
        if let Some(dirs) = &self.additional_directories {
            if dirs.len() > 256 || dirs.iter().any(|dir| dir.trim().is_empty()) {
                return Err("additionalDirectories must be <= 256 non-empty strings".to_string());
            }
        }
        if let Some(ids) = &self.legacy_task_ids {
            if ids.len() > 200 || ids.iter().any(|id| id.is_empty()) {
                return Err("legacyTaskIds must be <= 200 non-empty strings".to_string());
            }
        }
        if let Some(ids) = &self.worktree_session_ids {
            if ids.len() > 200 || ids.iter().any(|id| id.is_empty()) {
                return Err("worktreeSessionIds must be <= 200 non-empty strings".to_string());
            }
        }
        if let Some(level) = &self.resume_thought_level {
            if level.trim().is_empty() {
                return Err("resumeThoughtLevel must be non-empty".to_string());
            }
        }
        if let Some(workspace) = &self.workspace {
            workspace.validate()?;
        }
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ConnectionFlowParams {
    pub connection_id: String,
    pub state: ConnectionFlowState,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ConnectionFlowState {
    Saturated,
    Drained,
    Closed,
}

impl ConnectionFlowParams {
    pub fn validate(&self) -> ValidationResult {
        if self.connection_id.is_empty() {
            return Err("connectionId must be non-empty".to_string());
        }
        Ok(())
    }
}

// ── topic frames ──

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(
    tag = "kind",
    rename_all = "lowercase",
    rename_all_fields = "camelCase"
)]
#[allow(clippy::large_enum_variant)]
pub enum ConversationFramePayload {
    Snapshot { snapshot: ConversationSnapshot },
    Deltas { deltas: Vec<ConversationDelta> },
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ConversationTopicFrame {
    pub topic: String,
    pub subscription_id: String,
    pub from_seq: i64,
    pub to_seq: i64,
    pub sent_at: i64,
    pub payload: ConversationFramePayload,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ttft: Option<LocalTtftFacts>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ttft_related: Option<Vec<LocalTtftFacts>>,
}

impl ConversationTopicFrame {
    pub fn validate(&self) -> ValidationResult {
        match crate::constants::parse_conversation_topic(&self.topic) {
            Some(session_id) if !session_id.is_empty() => {}
            _ => return Err("invalid conversation topic".to_string()),
        }
        if self.subscription_id.is_empty() {
            return Err("subscriptionId must be non-empty".to_string());
        }
        if let Some(related) = &self.ttft_related {
            if related.len() > 16 {
                return Err("ttftRelated max 16".to_string());
            }
        }
        match &self.payload {
            ConversationFramePayload::Snapshot { snapshot } => {
                if self.from_seq != 0 {
                    return Err("snapshot frame fromSeq must be 0".to_string());
                }
                snapshot.validate()
            }
            ConversationFramePayload::Deltas { deltas } => {
                for delta in deltas {
                    delta.validate()?;
                }
                Ok(())
            }
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(
    tag = "kind",
    rename_all = "lowercase",
    rename_all_fields = "camelCase"
)]
pub enum SessionsIndexFramePayload {
    Snapshot { snapshot: SessionsIndexSnapshot },
    Deltas { deltas: Vec<SessionsIndexDelta> },
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionsIndexTopicFrame {
    pub topic: String,
    pub subscription_id: String,
    pub from_seq: i64,
    pub to_seq: i64,
    pub sent_at: i64,
    pub payload: SessionsIndexFramePayload,
}

impl SessionsIndexTopicFrame {
    pub fn validate(&self) -> ValidationResult {
        match crate::constants::parse_sessions_index_topic(&self.topic) {
            Some(workspace_id) if !workspace_id.is_empty() => {}
            _ => return Err("invalid sessions-index topic".to_string()),
        }
        if self.subscription_id.is_empty() {
            return Err("subscriptionId must be non-empty".to_string());
        }
        if let SessionsIndexFramePayload::Snapshot { snapshot } = &self.payload {
            if self.from_seq != 0 {
                return Err("snapshot frame fromSeq must be 0".to_string());
            }
            if snapshot.protocol_version != 1 {
                return Err("sessionsIndex snapshot protocolVersion must be 1".to_string());
            }
        }
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(
    tag = "kind",
    rename_all = "lowercase",
    rename_all_fields = "camelCase"
)]
pub enum WorkspaceConfigFramePayload {
    Snapshot { snapshot: WorkspaceConfigSnapshot },
    Deltas { deltas: Vec<WorkspaceConfigDelta> },
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WorkspaceConfigTopicFrame {
    pub topic: String,
    pub subscription_id: String,
    pub from_seq: i64,
    pub to_seq: i64,
    pub sent_at: i64,
    pub payload: WorkspaceConfigFramePayload,
}

impl WorkspaceConfigTopicFrame {
    pub fn validate(&self) -> ValidationResult {
        match crate::constants::parse_workspace_config_topic(&self.topic) {
            Some(workspace_id) if !workspace_id.is_empty() => {}
            _ => return Err("invalid workspace-config topic".to_string()),
        }
        if self.subscription_id.is_empty() {
            return Err("subscriptionId must be non-empty".to_string());
        }
        if let WorkspaceConfigFramePayload::Snapshot { snapshot } = &self.payload {
            if self.from_seq != 0 {
                return Err("snapshot frame fromSeq must be 0".to_string());
            }
            if snapshot.protocol_version != 1 {
                return Err("workspaceConfig snapshot protocolVersion must be 1".to_string());
            }
        }
        Ok(())
    }
}

// ── read-only RPC params / results ──

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct BackgroundBashOutputParams {
    pub session_id: String,
    pub work_id: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RowsRangeParams {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workspace: Option<WorkspaceRef>,
    pub session_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub client_mode: Option<ClientMode>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub before_row_id: Option<i64>,
    pub limit: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub residency: Option<RowsRangeResidency>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum RowsRangeResidency {
    ResidentOnly,
}

impl RowsRangeParams {
    pub fn validate(&self) -> ValidationResult {
        if self.session_id.is_empty() {
            return Err("sessionId must be non-empty".to_string());
        }
        if self.limit < 1 || self.limit as usize > crate::constants::limits::ROWS_RANGE_MAX_LIMIT {
            return Err("limit out of range".to_string());
        }
        if let Some(before) = self.before_row_id {
            if before < 0 {
                return Err("beforeRowId must be non-negative".to_string());
            }
        }
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RowsRangeResult {
    pub rows: Vec<crate::rows::ConversationRowOrUnreadable>,
    pub at_seq: i64,
    pub at_revision: i64,
    pub at_log_epoch: String,
    pub has_more: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct PlansParams {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workspace: Option<WorkspaceRef>,
    pub session_id: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PlansResult {
    pub plans: Vec<ToolCallRow>,
    pub at_seq: i64,
    pub at_log_epoch: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct FileChangesParams {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workspace: Option<WorkspaceRef>,
    pub session_id: String,
    pub target: ConversationRowTarget,
    pub base_revision: i64,
    pub base_log_epoch: String,
}

impl FileChangesParams {
    pub fn validate(&self) -> ValidationResult {
        if self.session_id.is_empty() {
            return Err("sessionId must be non-empty".to_string());
        }
        self.target.validate()?;
        if self.base_revision < 0 {
            return Err("baseRevision must be non-negative".to_string());
        }
        if self.base_log_epoch.trim().is_empty() {
            return Err("baseLogEpoch must be non-empty".to_string());
        }
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ReadonlyDiffHunk {
    pub old_start: i64,
    pub old_lines: i64,
    pub new_start: i64,
    pub new_lines: i64,
    pub lines: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct FileChangesItem {
    pub path: String,
    pub additions: i64,
    pub deletions: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub discontinuous: Option<bool>,
    pub write_count: i64,
    pub tool_names: Vec<String>,
    pub patches: Vec<ReadonlyDiffHunk>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct FileChangesResult {
    pub files: i64,
    pub additions: i64,
    pub deletions: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub state: Option<crate::rows::FileChangesState>,
    pub items: Vec<FileChangesItem>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct FileRewindPreviewParams {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workspace: Option<WorkspaceRef>,
    pub session_id: String,
    pub target: ConversationRowTarget,
    pub base_revision: i64,
    pub base_log_epoch: String,
}

impl FileRewindPreviewParams {
    pub fn validate(&self) -> ValidationResult {
        if self.session_id.is_empty() {
            return Err("sessionId must be non-empty".to_string());
        }
        self.target.validate()?;
        if self.base_revision < 0 {
            return Err("baseRevision must be non-negative".to_string());
        }
        if self.base_log_epoch.trim().is_empty() {
            return Err("baseLogEpoch must be non-empty".to_string());
        }
        Ok(())
    }
}

pub type FileRewindPreviewResponse = FileRewindPreviewResult;

/// Validates that `streamablePath` matches the row type targeted by a delta.
pub fn streamable_path_matches_row(
    path: StreamablePath,
    row: &crate::rows::ConversationRow,
) -> bool {
    use crate::rows::ConversationRow;
    matches!(
        (path, row),
        (StreamablePath::Text, ConversationRow::AssistantText(_))
            | (StreamablePath::InputText, ConversationRow::ToolCall(_))
            | (StreamablePath::OutputText, ConversationRow::ToolCall(_))
            | (StreamablePath::SummaryText, ConversationRow::Subagent(_))
    )
}

#[allow(dead_code)]
fn _non_empty_anchor(value: &str) -> bool {
    is_non_empty(value)
}

#[allow(dead_code)]
fn _error_anchor(_: Option<(&ErrorSource, &ErrorPhase)>) {}
