//! Protocol constants, limits, delivery profiles, RPC method names and topic keys.
//!
//! Mirrors the shared protocol-v4 `core.ts` and `transport.ts` modules.

use serde::{Deserialize, Serialize};

/// V4 physical wire protocol version. Projection snapshots keep `protocolVersion = 1`.
pub const V4_WIRE_PROTOCOL_VERSION: u32 = 3;

/// `PROTOCOL_V4_LIMITS` (core.ts).
pub mod limits {
    pub const MAX_FRAME_BYTES: usize = 1024 * 1024;
    pub const LOGICAL_FRAME_ASSEMBLY_MAX_BYTES: usize = 16 * 1024 * 1024;
    pub const LOGICAL_FRAME_ASSEMBLY_MAX_FRAGMENTS: usize = 1024;
    pub const LOGICAL_FRAME_ASSEMBLY_MAX_CONCURRENT: usize = 32;
    pub const LOGICAL_FRAME_ASSEMBLY_MAX_STAGED_BYTES: usize = 32 * 1024 * 1024;
    pub const LOGICAL_FRAME_ASSEMBLY_TIMEOUT_MS: u64 = 30_000;
    pub const TRANSPORT_ENVELOPE_ID_MAX_CHARS: usize = 256;
    pub const SUBSCRIBER_BUFFER_MAX_OPS: usize = 500;
    pub const SUBSCRIBER_BUFFER_MAX_BYTES: usize = 1024 * 1024;
    pub const EVENT_RETENTION_PER_SESSION: usize = 2000;
    pub const SNAPSHOT_TAIL_WINDOW_ROWS: usize = 60;
    pub const ROWS_RANGE_MAX_LIMIT: usize = 200;
    pub const TOOL_OUTPUT_FINAL_HEAD_BYTES: usize = 32 * 1024;
    pub const TOOL_OUTPUT_FINAL_TAIL_BYTES: usize = 32 * 1024;
    pub const GOAL_VERIFICATIONS_RETAINED: usize = 20;
    pub const PENDING_COMMANDS_DISPLAY_MAX: usize = 32;
    pub const COMMAND_PENDING_TTL_MS: u64 = 24 * 60 * 60 * 1000;
    pub const IDEMPOTENCY_TABLE_PER_SESSION: usize = 512;
    pub const CONVERSATION_QUERY_TIMEOUT_MS: u64 = 10_000;
    pub const ATTACHMENT_MAX_BYTES: usize = 20 * 1024 * 1024;
    pub const ATTACHMENT_CHUNK_MAX_BYTES: usize = 512 * 1024;
    pub const ATTACHMENT_PREVIEW_MAX_BYTES: usize = 30 * 1024 * 1024;
    pub const ATTACHMENT_STAT_MAX_BYTES: usize = 2 * 1024 * 1024 * 1024;
    pub const WORKFLOW_RUN_EVENTS_MAX_EVENTS: usize = 500;
}

/// `V4_METHODS` (transport.ts) — 40 RPC methods.
pub mod methods {
    pub const CONNECTION_FLOW: &str = "v4/connection/flow";
    pub const CONTROLLER_SUBSCRIBE: &str = "v4/controller/subscribe";
    pub const CONTROLLER_RESYNC: &str = "v4/controller/resync";
    pub const CONTROLLER_UNSUBSCRIBE: &str = "v4/controller/unsubscribe";
    pub const CONVERSATION_SUBSCRIBE: &str = "v4/conversation/subscribe";
    pub const SESSIONS_INDEX_RECONCILE: &str = "v4/sessionsIndex/reconcile";
    pub const CONVERSATION_RESYNC: &str = "v4/conversation/resync";
    pub const CONVERSATION_UNSUBSCRIBE: &str = "v4/conversation/unsubscribe";
    pub const CONVERSATION_ROWS_RANGE: &str = "v4/conversation/rowsRange";
    pub const CONVERSATION_INPUT_PREDICTION: &str = "v4/conversation/inputPrediction";
    pub const CONVERSATION_PLANS: &str = "v4/conversation/plans";
    pub const CONVERSATION_FILE_CHANGES: &str = "v4/conversation/fileChanges";
    pub const BACKGROUND_BASH_OUTPUT: &str = "v4/conversation/backgroundBashOutput";
    pub const OFF_PEAK_CONTROL: &str = "v4/conversation/offPeakControl";
    pub const CONVERSATION_FILE_REWIND_PREVIEW: &str = "v4/conversation/fileRewindPreview";
    pub const CONVERSATION_WORKFLOW_RUN_EVENTS: &str = "v4/conversation/workflowRunEvents";
    pub const CONVERSATION_WORKFLOW_RUNS: &str = "v4/conversation/workflowRuns";
    pub const CONVERSATION_WORKFLOW_RUN_ARTIFACTS: &str = "v4/conversation/workflowRunArtifacts";
    pub const CONVERSATION_WORKFLOW_RUN_ARTIFACT_DATA: &str =
        "v4/conversation/workflowRunArtifactData";
    pub const CONVERSATION_WORKFLOW_RUN_ARTIFACT_READ: &str =
        "v4/conversation/workflowRunArtifactRead";
    pub const CONVERSATION_WORKFLOW_RUN_WORKSPACE: &str = "v4/conversation/workflowRunWorkspace";
    pub const CONVERSATION_WORKFLOW_RUN_NODE_RESULT: &str = "v4/conversation/workflowRunNodeResult";
    pub const USAGE_STATS: &str = "v4/usage/stats";
    pub const CONVERSATION_USAGE: &str = "v4/conversation/usage";
    pub const CONVERSATION_CONTEXT_COMPOSITION: &str = "v4/conversation/contextComposition";
    pub const SESSION_DATA_MEASURE: &str = "v4/storage/sessionData/measure";
    pub const SESSION_DATA_PURGE: &str = "v4/storage/sessionData/purge";
    pub const SESSION_DELETION_PREVIEW: &str = "v4/storage/sessionData/deletionPreview";
    pub const SESSION_DELETION_PREVIEW_BATCH: &str = "v4/storage/sessionData/deletionPreviewBatch";
    pub const SESSION_DELETION_EXECUTE: &str = "v4/storage/sessionData/deletionExecute";
    pub const ATTACHMENT_BEGIN: &str = "v4/attachment/begin";
    pub const ATTACHMENT_CHUNK: &str = "v4/attachment/chunk";
    pub const ATTACHMENT_COMMIT: &str = "v4/attachment/commit";
    pub const ATTACHMENT_ABORT: &str = "v4/attachment/abort";
    pub const ATTACHMENT_READ: &str = "v4/attachment/read";
    pub const CONVERSATION_ATTACHMENT_READ: &str = "v4/conversation/attachmentRead";
    pub const CONVERSATION_ATTACHMENT_STAT: &str = "v4/conversation/attachmentStat";
    pub const ATTACHMENT_PREVIEW_SOURCE: &str = "v4/attachment/previewSource";
    pub const COMMANDS_QUERY: &str = "v4/commands/query";
    pub const COMMAND: &str = "v4/command";

    /// Full ordered list (40 methods; transport.ts).
    pub const ALL: [&str; 40] = [
        CONNECTION_FLOW,
        CONTROLLER_SUBSCRIBE,
        CONTROLLER_RESYNC,
        CONTROLLER_UNSUBSCRIBE,
        CONVERSATION_SUBSCRIBE,
        SESSIONS_INDEX_RECONCILE,
        CONVERSATION_RESYNC,
        CONVERSATION_UNSUBSCRIBE,
        CONVERSATION_ROWS_RANGE,
        CONVERSATION_INPUT_PREDICTION,
        CONVERSATION_PLANS,
        CONVERSATION_FILE_CHANGES,
        BACKGROUND_BASH_OUTPUT,
        OFF_PEAK_CONTROL,
        CONVERSATION_FILE_REWIND_PREVIEW,
        CONVERSATION_WORKFLOW_RUN_EVENTS,
        CONVERSATION_WORKFLOW_RUNS,
        CONVERSATION_WORKFLOW_RUN_ARTIFACTS,
        CONVERSATION_WORKFLOW_RUN_ARTIFACT_DATA,
        CONVERSATION_WORKFLOW_RUN_ARTIFACT_READ,
        CONVERSATION_WORKFLOW_RUN_WORKSPACE,
        CONVERSATION_WORKFLOW_RUN_NODE_RESULT,
        USAGE_STATS,
        CONVERSATION_USAGE,
        CONVERSATION_CONTEXT_COMPOSITION,
        SESSION_DATA_MEASURE,
        SESSION_DATA_PURGE,
        SESSION_DELETION_PREVIEW,
        SESSION_DELETION_PREVIEW_BATCH,
        SESSION_DELETION_EXECUTE,
        ATTACHMENT_BEGIN,
        ATTACHMENT_CHUNK,
        ATTACHMENT_COMMIT,
        ATTACHMENT_ABORT,
        ATTACHMENT_READ,
        CONVERSATION_ATTACHMENT_READ,
        CONVERSATION_ATTACHMENT_STAT,
        ATTACHMENT_PREVIEW_SOURCE,
        COMMANDS_QUERY,
        COMMAND,
    ];
}

/// `V4_NOTIFICATIONS` (transport.ts).
pub mod notifications {
    pub const OFF_PEAK_LIFECYCLE: &str = "v4/offPeak/lifecycle";
    pub const CONVERSATION_FRAME: &str = "v4/conversation/frame";
    pub const CONVERSATION_TELEMETRY_FACT: &str = "v4/telemetry/event";
    pub const LOCAL_TTFT_FACTS: &str = "v4/telemetry/local-ttft";
    pub const CUA_PERMISSION_OBSERVATION: &str = "v4/cua/permission-observation";
    pub const PLUGIN_UI_TOOL_RESULT: &str = "v4/plugin-ui/tool-result";
    pub const CONVERSATION_CONTEXT_COMPOSITION_CHANGED: &str =
        "v4/conversation/contextCompositionChanged";
    pub const MODEL_REQUEST_METRICS: &str = "v4/telemetry/model-request-metrics";
    pub const TURN_ADMISSION_TELEMETRY: &str = "v4/telemetry/turn-admission";
    pub const TURN_FAILURE_TELEMETRY: &str = "v4/telemetry/turn-failure";
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum StreamablePath {
    Text,
    InputText,
    #[serde(rename = "output.text")]
    OutputText,
    SummaryText,
}

impl StreamablePath {
    pub const ALL: [StreamablePath; 4] = [
        StreamablePath::Text,
        StreamablePath::InputText,
        StreamablePath::OutputText,
        StreamablePath::SummaryText,
    ];
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DeliveryProfile {
    pub desktop_only_rows: bool,
    pub flush_window_ms: u64,
    pub stream_text: bool,
    pub stream_input_text: bool,
    pub stream_output_text: bool,
    pub stream_summary_text: bool,
    pub stream_output_cap_bytes: usize,
    pub tool_progress: bool,
}

impl DeliveryProfile {
    pub fn streams_path(&self, path: StreamablePath) -> bool {
        match path {
            StreamablePath::Text => self.stream_text,
            StreamablePath::InputText => self.stream_input_text,
            StreamablePath::OutputText => self.stream_output_text,
            StreamablePath::SummaryText => self.stream_summary_text,
        }
    }
}

pub const DELIVERY_PROFILE_CONTINUOUS: DeliveryProfile = DeliveryProfile {
    desktop_only_rows: true,
    flush_window_ms: 30,
    stream_text: true,
    stream_input_text: true,
    stream_output_text: true,
    stream_summary_text: true,
    stream_output_cap_bytes: 262144,
    tool_progress: false,
};

pub const DELIVERY_PROFILE_REPLAYABLE: DeliveryProfile = DeliveryProfile {
    desktop_only_rows: false,
    flush_window_ms: 150,
    stream_text: true,
    stream_input_text: false,
    stream_output_text: false,
    stream_summary_text: false,
    stream_output_cap_bytes: 0,
    tool_progress: true,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum DeliveryProfileName {
    Continuous,
    Replayable,
}

impl DeliveryProfileName {
    pub fn profile(self) -> DeliveryProfile {
        match self {
            DeliveryProfileName::Continuous => DELIVERY_PROFILE_CONTINUOUS,
            DeliveryProfileName::Replayable => DELIVERY_PROFILE_REPLAYABLE,
        }
    }
}

/// Connection mode from `helloMessageSchema`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum ClientMode {
    #[serde(rename = "desktop-continuous")]
    DesktopContinuous,
    #[serde(rename = "web-remote-replayable")]
    WebRemoteReplayable,
}

impl ClientMode {
    pub fn delivery_profile(self) -> DeliveryProfileName {
        match self {
            ClientMode::DesktopContinuous => DeliveryProfileName::Continuous,
            ClientMode::WebRemoteReplayable => DeliveryProfileName::Replayable,
        }
    }
}

pub fn conversation_topic(session_id: &str) -> String {
    format!("conversation/{session_id}")
}

pub fn parse_conversation_topic(topic: &str) -> Option<&str> {
    topic
        .strip_prefix("conversation/")
        .filter(|rest| !rest.is_empty())
}

pub fn sessions_index_topic(workspace_id: &str) -> String {
    format!("sessions-index/{workspace_id}")
}

pub fn parse_sessions_index_topic(topic: &str) -> Option<&str> {
    topic
        .strip_prefix("sessions-index/")
        .filter(|rest| !rest.is_empty())
}

pub fn workspace_config_topic(workspace_id: &str) -> String {
    format!("workspace-config/{workspace_id}")
}

pub fn parse_workspace_config_topic(topic: &str) -> Option<&str> {
    topic
        .strip_prefix("workspace-config/")
        .filter(|rest| !rest.is_empty())
}

/// `v4AttachmentUploadIdSchema`.
pub fn is_valid_attachment_upload_id(value: &str) -> bool {
    let bytes = value.as_bytes();
    if bytes.is_empty() || bytes.len() > 128 {
        return false;
    }
    let first = bytes[0];
    if !(first.is_ascii_alphanumeric()) {
        return false;
    }
    bytes
        .iter()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b':' | b'-'))
}

/// `BOT_REPLY` unrelated: state constants shared across modules.
pub const PERMISSION_FULL_ACCESS_OPTION_ID: &str = "fullAccess";
pub const PERMISSION_GUARDED_OPTION_ID: &str = "allowAndSwitchGuarded";

pub fn permission_grant_mode(option_id: Option<&str>) -> Option<&'static str> {
    match option_id {
        Some(PERMISSION_GUARDED_OPTION_ID) => Some("guarded"),
        Some(PERMISSION_FULL_ACCESS_OPTION_ID) => Some("yolo"),
        _ => None,
    }
}

/// Normalizes canonical and legacy collaboration-mode aliases to the canonical
/// wire value. Full-access aliases (`full-access` / `bypassPermissions` /
/// `dontAsk` / `agent-full-access` / …) always map to `yolo`, never `build`.
pub fn normalize_collaboration_mode_alias(mode: &str) -> Option<&'static str> {
    let normalized = mode.trim().to_ascii_lowercase();
    match normalized.as_str() {
        "plan" | "read-only" | "read_only" => Some("plan"),
        "build" | "default" | "acceptedits" | "accept_edits" | "accept-edits" | "autoedit"
        | "auto_edit" | "auto-edit" => Some("build"),
        "edit" => Some("edit"),
        "yolo" | "full-access" | "full_access" | "fullaccess" | "agent-full-access"
        | "agent_full_access" | "agentfullaccess" | "bypasspermissions" | "bypass_permissions"
        | "bypass-permissions" | "dontask" | "dont_ask" | "dont-ask" | "full-auto"
        | "full_auto" | "fullauto" => Some("yolo"),
        "guarded" => Some("guarded"),
        "auto" => Some("auto"),
        _ => None,
    }
}

pub const PERMISSION_GRANT_COMMITTED_GUARDED: &str = "fault.permissionGrant.committed.guarded";
pub const PERMISSION_GRANT_COMMITTED_YOLO: &str = "fault.permissionGrant.committed.yolo";
pub const COMMAND_QUERY_UNAVAILABLE_REASON: &str = "fault.command.queryUnavailable";
pub const BACKGROUND_WORK_CANCEL_REJECTED_FAULT_PREFIX: &str =
    "fault.command.backgroundWorkCancelRejected.";
pub const WORKFLOW_RUN_SETTINGS_REJECTED_FAULT_PREFIX: &str =
    "fault.command.workflowRunSettingsRejected.";
pub const MAX_PERMISSION_FEEDBACK_CHARS: usize = 4096;
pub const MAX_LEGACY_TASK_IDS_PER_SUBSCRIBE: usize = 200;
pub const SESSION_WORKFLOW_ACTIVITY_MAX_RUNS: usize = 4;
