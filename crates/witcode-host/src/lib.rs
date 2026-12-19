//! WitCode v4.2.0 native Rust Host runtime.
//!
//! This crate wires the already implemented native service crates into one
//! runnable host ([`HostServices`]) and registers all implemented service
//! channels on a [`witcode_rpc::ChannelServer`] via [`register_all`].
//!
//! It also provides the productized agent execution pipeline
//! ([`WorkspaceAgentRuntime`]): provider resolution through `witcode-provider` /
//! `witcode-provider-services`, real built-in tools through `witcode-tools`, the
//! real permission service + injectable, fail-closed approval broker, SQLite
//! history persistence through `witcode-storage`, and V4 projection through
//! `witcode-v4`.

#![allow(clippy::result_large_err)]

pub mod adapters;
pub mod agent;
pub mod channels;
pub mod error;
pub mod extensions;
pub mod mcp;
pub mod services;

pub use agent::{
    build_elicitation_answers, build_off_peak_create_payload, build_subagent_interaction_origin,
    format_app_tool_model_output, format_off_peak_create_failure, is_ask_user_question_tool,
    is_mirrored_subagent_interaction_event, mirror_permission_denied_payload,
    mirror_permission_requested_payload, mirror_permission_resolved_payload,
    mirror_subagent_interaction_payload, namespaced_tool_call_id,
    normalize_ask_user_question_input, normalize_ask_user_questions,
    render_background_task_notification, subagent_output_dir, subagent_output_file_text,
    truncate_middle_for_model, write_subagent_output_artifacts, ActiveTurnBudget,
    AgentCompactRequest, AgentCompactResult, AgentEventBridge, AgentModelRef, AgentProviderRequest,
    AgentProviderResolver, AgentRuntimeUpdate, AgentRuntimeUpdateListener, AgentSessionInfo,
    AgentTurnRequest, AgentTurnResult, BackgroundTaskNotification, ElicitationBroker,
    HostAppToolsRuntime, HostChannelReplyPort, HostContextCompactor, HostModelCatalogPort,
    HostNodeReplLifecycle, HostNodeReplPort, HostOffPeakPort, HostSessionModeState,
    HostSessionStorePort, HostSubagentPort, HostToolPortOverrides, HostTopicResourcePort,
    PendingElicitation, ProviderAdapter, ReservedSubagent, ResolvedAgentProvider,
    RuntimeProviderResolver, SessionLivenessRegistry, SessionPreferencesSource,
    SessionRuntimePreferences, SqliteContextStore, StaticProviderResolver, SubagentElicitationPort,
    SubagentInteractionBroker, SubagentMirrorContext, SubagentRecoveryReport, SubagentRegistry,
    SubagentRegistryError, SubagentReport, SubagentReservation, SubagentReservationOptions,
    SubagentRunMetadata, SubagentStoreError, SubagentTaskInfo, SubagentTaskStatus,
    SubagentTaskStore, ToolScope, ToolSearchMode, ToolsAdapter, ToolsApprovalGate, ToolsBackend,
    TopicResourceBackend, WorkspaceAgentRuntime, WorkspaceAgentRuntimeOptions,
    ASK_USER_QUESTION_TOOL_NAME, COMPACT_SUMMARY_MAX_OUTPUT_TOKENS,
    DEFAULT_BACKGROUND_NOTIFICATION_LIMIT, DEFAULT_ELICITATION_WAIT_TIMEOUT,
    DEFAULT_OFF_PEAK_MODEL, DEFAULT_OFF_PEAK_PERMISSION_MODE, DEFAULT_OFF_PEAK_THOUGHT_LEVEL,
    DEFAULT_SUBAGENT_HISTORY_CAPACITY, DEFAULT_SUBAGENT_MAX_DEPTH,
    DEFAULT_SUBAGENT_MAX_PER_SESSION, DEFAULT_SUBAGENT_MAX_TOKENS, NODE_REPL_CANCELLED_MESSAGE,
    NO_ADMITTED_CHANNEL_AUTHORIZATION_MESSAGE, SUBAGENT_CANCELLED_OUTPUT,
    SUBAGENT_COMPLETED_EMPTY_OUTPUT, SUBAGENT_INTERACTION_CLEANUP_REASON,
    SUBAGENT_INTERRUPTED_SUMMARY, SUBAGENT_MODEL_OUTPUT_MAX_CHARS, SUBAGENT_OUTPUT_FILE_MAX_BYTES,
    SUBAGENT_OUTPUT_METADATA_SCHEMA_VERSION, SUBAGENT_PARTIAL_OUTPUT_NOTE,
    SUBAGENT_STOPPED_SUMMARY_MAX_CHARS, SUBAGENT_TIMEOUT_GRACE_MS, SUBAGENT_TOOL_CALL_ID_PREFIX,
    TOPIC_ATTACHMENT_MAX_BYTES,
};
pub use channels::{
    builtin_channel_names, implemented_channel_names, is_channel_registered, is_known_channel_name,
    missing_channel_names, register_all, DESCRIPTOR_ONLY_CHANNELS, EXTENSION_CHANNELS,
    IMPLEMENTED_CHANNELS, TOTAL_SERVICE_CHANNELS,
};
pub use error::{HostError, HostResult};
pub use extensions::backend::{
    build_app_tool_call_payload, is_valid_app_tool_definition, AppToolCallPublisher,
    ExtensionHostBridge, ExtensionHostBridgeConfig, HostPluginUiAppToolsBackend,
    SessionReservedToolNamesFn, V4AppToolCallPublisher,
};
pub use extensions::{
    ContextFreeChannel, HostChannel, HostChannelEntry, HostChannelExtension, HostRuntime,
};
pub use mcp::{
    HostMcpEvent, HostMcpPluginUiBackend, HostMcpRuntime, HostMcpServerWaitPort,
    HostMcpWorkspaceHandle, HostToolSearchPort,
};
pub use services::{ExtensionHostStartOptions, HostOptions, HostServices, NodeReplOptions};
pub use witcode_extension_supervisor::NetworkSettings;
pub use witcode_mcp;
pub use witcode_storage::paths::{WitcodeEnv, WitcodePaths, DATA_ROOT_DIR_NAME};
pub use witcode_tools;
pub use witcode_tools::ManualPermissionBroker;
pub use witcode_tools::{
    BrowserCloseResult, BrowserNavigationResult, BrowserNavigationStatus, BrowserPageState,
    BrowserRect, BrowserScreenshotClip, BrowserScreenshotResult, BrowserSnapshotElement,
    BrowserSnapshotResult, BrowserTabSummary, BrowserTabsAction, BrowserTabsResult,
    BrowserToolAction, BrowserToolError, BrowserToolPort, BrowserToolRequest, BrowserToolResponse,
    BrowserToolRoute, CancelToken, ToolContext,
};
