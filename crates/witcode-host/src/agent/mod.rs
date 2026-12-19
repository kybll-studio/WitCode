//! Productized agent execution pipeline for the native host.
//!
//! The modules adapt the `witcode-agent` runtime traits to the real native
//! implementations:
//!
//! - [`provider`]: `witcode-provider::ProviderClient` as `ModelProvider`, plus
//!   static and provider-runtime-backed provider resolvers.
//! - [`tools`] / [`tool_adapter`]: real built-in tools from `witcode-tools`.
//! - [`approval`]: real `PermissionService` + injectable, fail-closed
//!   `PermissionBroker` as the agent `ApprovalGate`.
//! - [`storage`]: SQLite message history through the migrated `witcode-storage`
//!   session database.
//! - [`v4`]: agent event -> `witcode-v4` projection event bridge.
//! - [`runtime`]: [`runtime::WorkspaceAgentRuntime`], which assembles a turn,
//!   streams agent events into V4, emits topic frames, and persists history.

pub mod app_tools;
pub mod approval;
pub mod channel_reply;
pub mod compactor;
pub mod elicitation;
pub mod node_repl;
pub mod off_peak;
pub mod ports;
pub mod preferences;
pub mod provider;
pub mod runtime;
pub mod session_mode;
pub mod session_store;
pub mod storage;
pub mod subagent;
pub mod subagent_interaction;
pub mod subagent_message;
pub mod subagent_output;
pub mod subagent_report;
pub mod subagent_store;
pub mod tool_adapter;
pub mod tools;
pub mod topic_resource;
pub mod v4;

pub use app_tools::{
    app_tool_contract, app_tool_spec, format_app_tool_model_output, HostAppToolsRuntime,
    SessionLivenessRegistry, APP_TOOL_EXTRA_TIMEOUT_MS,
};
pub use approval::ToolsApprovalGate;
pub use channel_reply::{HostChannelReplyPort, NO_ADMITTED_CHANNEL_AUTHORIZATION_MESSAGE};
pub use compactor::{HostContextCompactor, COMPACT_SUMMARY_MAX_OUTPUT_TOKENS};
pub use elicitation::{
    build_elicitation_answers, is_ask_user_question_tool, normalize_ask_user_question_input,
    normalize_ask_user_questions, ElicitationBroker, PendingElicitation,
    ASK_USER_QUESTION_TOOL_NAME, DEFAULT_ELICITATION_WAIT_TIMEOUT,
};
pub use node_repl::{HostNodeReplLifecycle, HostNodeReplPort, NODE_REPL_CANCELLED_MESSAGE};
pub use off_peak::{
    build_off_peak_create_payload, format_off_peak_create_failure, HostOffPeakPort,
    DEFAULT_OFF_PEAK_MODEL, DEFAULT_OFF_PEAK_PERMISSION_MODE, DEFAULT_OFF_PEAK_THOUGHT_LEVEL,
};
pub use ports::{HostBrowserRouteContext, HostModelCatalogPort, HostToolPortOverrides};
pub use preferences::{SessionPreferencesSource, SessionRuntimePreferences, ToolSearchMode};
pub use provider::{
    AgentProviderRequest, AgentProviderResolver, ProviderAdapter, ResolvedAgentProvider,
    RuntimeProviderResolver, StaticProviderResolver,
};
pub use runtime::{
    AgentCompactRequest, AgentCompactResult, AgentModelRef, AgentRuntimeUpdate,
    AgentRuntimeUpdateListener, AgentSessionInfo, AgentTurnRequest, AgentTurnResult,
    WorkspaceAgentRuntime, WorkspaceAgentRuntimeOptions,
};
pub use session_mode::HostSessionModeState;
pub use session_store::HostSessionStorePort;
pub use storage::SqliteContextStore;
pub use subagent::{
    ActiveTurnBudget, BackgroundTaskNotification, HostSubagentPort, ReservedSubagent,
    SubagentRecoveryReport, SubagentRegistry, SubagentRegistryError, SubagentReservation,
    SubagentReservationOptions, SubagentTaskInfo, SubagentTaskStatus,
    DEFAULT_BACKGROUND_NOTIFICATION_LIMIT, DEFAULT_SUBAGENT_HISTORY_CAPACITY,
    DEFAULT_SUBAGENT_MAX_DEPTH, DEFAULT_SUBAGENT_MAX_PER_SESSION, DEFAULT_SUBAGENT_MAX_TOKENS,
    SUBAGENT_STOPPED_SUMMARY_MAX_CHARS, SUBAGENT_TIMEOUT_GRACE_MS,
};
pub use subagent_interaction::{
    build_subagent_interaction_origin, is_mirrored_subagent_interaction_event,
    mirror_permission_denied_payload, mirror_permission_requested_payload,
    mirror_permission_resolved_payload, mirror_subagent_interaction_payload,
    namespaced_tool_call_id, SubagentElicitationPort, SubagentInteractionBroker,
    SubagentMirrorContext, SUBAGENT_INTERACTION_CLEANUP_REASON, SUBAGENT_TOOL_CALL_ID_PREFIX,
};
pub use subagent_message::{
    new_envelope, render_background_task_notification, AgentAddress, AgentMessageEnvelope,
    AgentPayload, AgentPayloadKind, DeadLetter, DeliveryClass, DeliveryPoint, MessageAck,
    MessageBrokerSnapshot, MessagePart, Participant, ParticipantState, QueuedMessage, RejectReason,
    SubagentMessageBroker, DEFAULT_INBOX_CAPACITY, DEFAULT_MESSAGE_TTL,
};
pub use subagent_output::{
    subagent_output_dir, subagent_output_file_text, write_subagent_output_artifacts,
    SubagentRunMetadata, SUBAGENT_CANCELLED_OUTPUT, SUBAGENT_COMPLETED_EMPTY_OUTPUT,
    SUBAGENT_OUTPUT_FILE_MAX_BYTES, SUBAGENT_OUTPUT_METADATA_SCHEMA_VERSION,
};
pub use subagent_report::{
    truncate_middle_for_model, SubagentReport, SUBAGENT_MODEL_OUTPUT_MAX_CHARS,
    SUBAGENT_PARTIAL_OUTPUT_NOTE,
};
pub use subagent_store::{
    subagent_tasks_file, SubagentStoreError, SubagentTaskStore, MAX_SUBAGENT_TASK_STORE_BYTES,
    SUBAGENT_INTERRUPTED_SUMMARY, SUBAGENT_TASKS_DIR_NAME, SUBAGENT_TASKS_FILE_NAME,
    SUBAGENT_TASK_STORE_SCHEMA_VERSION,
};
pub use tool_adapter::ToolsAdapter;
pub use tools::{ToolScope, ToolsBackend};
pub use topic_resource::{HostTopicResourcePort, TopicResourceBackend, TOPIC_ATTACHMENT_MAX_BYTES};
pub use v4::AgentEventBridge;
