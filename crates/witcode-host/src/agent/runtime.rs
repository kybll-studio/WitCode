//! Productized workspace/session agent runtime.
//!
//! [`WorkspaceAgentRuntime`] is the reusable, UI-agnostic turn runner:
//!
//! 1. Resolves a real provider/model through an injectable
//!    [`AgentProviderResolver`] (default: `RuntimeProviderResolver` over the
//!    host's `ProviderRuntime` snapshot).
//! 2. Ensures a V4 session exists for the workspace/session pair and subscribes
//!    to its conversation topic and the workspace sessions-index topic.
//! 3. Runs one `witcode-agent` turn with real built-in tools and an injectable
//!    permission broker (fail-closed `DenyPermissionBroker` by default).
//! 4. Bridges every agent event into `witcode-v4` with consecutive sequence
//!    numbers, flushes conversation / sessions-index topic frames to live
//!    listeners, and returns everything in [`AgentTurnResult`].
//! 5. Persists the conversation history into the real SQLite session database
//!    so a subsequent runtime instance / turn continues the same history.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, RwLock};
use std::time::Duration;

use chrono::Utc;
use serde_json::{json, Value};
use tokio::sync::mpsc;

use witcode_agent::cancel::CancelToken;
use witcode_agent::context::ContextBuilderConfig;
use witcode_agent::error::CoreError;
use witcode_agent::events::{SessionEvent as AgentSessionEvent, SessionEventType};
use witcode_agent::permission::{
    ApprovalGate, PermissionBehavior, PermissionCheck, PermissionRequest, PermissionResult,
};
use witcode_agent::provider::{ModelProvider, ModelRequest, ProviderCallContext};
use witcode_agent::runtime::{
    AgentConfig, AgentRuntime, AgentRuntimeDeps, CompactionOutcome, ContextCompactor, ContextStore,
    EventSink, ModelRetryPolicy, TurnOutcome, TurnRequest,
};
use witcode_agent::tool::{ToolCallContext, ToolExecutionOutput, ToolExecutor, ToolInvocation};
use witcode_agent::turn::TurnAttachment;
use witcode_agent::types::{
    CollaborationMode, ModelInputMessage, ModelRole, ModelTextResult, ModelToolContract, RiskLevel,
    ToolSideEffectScope,
};
use witcode_agent::BoxFuture;
use witcode_misc_services::off_peak::OffPeakTaskService;
use witcode_oauth::BotsService;
use witcode_session::{
    create_host_command_envelope, EnsureSessionRequest, HostCommandEnvelopeInput,
    WitCodeSessionService,
};
use witcode_storage::paths::WitcodePaths;
use witcode_tools::{
    AskUserQuestionPort, AutomationPort, BackgroundTaskManager, BrowserToolPort,
    CollaborationMode as ToolsCollaborationMode, ModelCatalogPort, NodeReplPort, PermissionBroker,
    RuntimeScope, SessionModePort, SessionStorePort, SubagentPort, ToolPorts,
    WebSearchAggregateConfig, WebSearchBackend,
};
use witcode_v4::command::CommandAckStatus;
use witcode_v4::constants::{
    conversation_topic, sessions_index_topic, ClientMode, DeliveryProfileName,
};
use witcode_v4::projection::SessionEvent as V4SessionEvent;
use witcode_v4::runtime::{
    ConversationSubscribeRequest, InMemoryRuntime, RuntimeFrame, RuntimeSubscribeResult,
};
use witcode_v4::sessions_index::SessionsIndexSnapshot;
use witcode_v4::snapshot::ConversationSnapshot;
use witcode_v4::transport::{
    ConversationTopicFrame, SessionsIndexTopicFrame, V4ConversationSubscribeParams,
};

use crate::agent::app_tools::{HostAppToolsRuntime, SessionLivenessRegistry};
use crate::agent::channel_reply::HostChannelReplyPort;
use crate::agent::compactor::HostContextCompactor;
use crate::agent::elicitation::{
    is_ask_user_question_tool, ElicitationBroker, DEFAULT_ELICITATION_WAIT_TIMEOUT,
};
use crate::agent::node_repl::{HostNodeReplLifecycle, HostNodeReplPort};
use crate::agent::off_peak::HostOffPeakPort;
use crate::agent::ports::{HostBrowserRouteContext, HostToolPortOverrides};
use crate::agent::preferences::{
    SessionPreferencesCache, SessionPreferencesSource, SessionRuntimePreferences,
};
use crate::agent::provider::{AgentProviderRequest, AgentProviderResolver};
use crate::agent::session_mode::HostSessionModeState;
use crate::agent::session_store::HostSessionStorePort;
use crate::agent::storage::SqliteContextStore;
use crate::agent::subagent::{
    wait_for_settlement, ActiveTurnBudget, SubagentRecoveryReport, SubagentRegistry,
    SubagentTaskInfo, DEFAULT_SUBAGENT_MAX_DEPTH, DEFAULT_SUBAGENT_MAX_PER_SESSION,
};
use crate::agent::subagent_interaction::{
    mirror_subagent_interaction_payload, mirrored_cleanup_denied_payload, namespaced_tool_call_id,
    SubagentElicitationPort, SubagentInteractionBroker, SubagentMirrorContext,
    SUBAGENT_INTERACTION_CLEANUP_REASON,
};
use crate::agent::subagent_message::{
    render_background_task_notification, render_incoming_message_for_model,
};
use crate::agent::subagent_output::subagent_output_dir;
use crate::agent::tools::{convert_mode, ToolScope, ToolsBackend};
use crate::agent::topic_resource::{cleanup_session_artifacts, HostTopicResourcePort};
use crate::agent::v4::{convert_with_sequence, AgentEventBridge};
use crate::error::HostError;
use crate::mcp::{HostMcpRuntime, HostMcpServerWaitPort, HostToolSearchPort};

/// Default step budget for a main (user-facing) agent turn.
///
/// The previous default of 8 silently ended ordinary multi-tool turns with
/// `error_max_turns` after ~8 model/tool rounds. 100 keeps a hard ceiling
/// against runaway loops while leaving ample room for real coding sessions.
pub const DEFAULT_MAIN_MAX_STEPS: u32 = 100;

/// Concrete provider/model pair for one turn.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AgentModelRef {
    pub provider_id: String,
    pub model_id: String,
}

/// Request to run one agent turn in a workspace session.
#[derive(Debug, Clone)]
pub struct AgentTurnRequest {
    pub workspace_path: PathBuf,
    /// Optional stable workspace identity (defaults to the workspace path).
    pub workspace_identity: Option<String>,
    pub session_id: String,
    pub input: String,
    pub attachments: Vec<TurnAttachment>,
    pub model: Option<AgentModelRef>,
    pub mode: CollaborationMode,
    pub max_steps: Option<u32>,
    pub cancel: Option<CancelToken>,
    /// Originating V4 command id (`sendText` / `createSession` envelope) used
    /// to anchor the projected user-input row via `intent.sourceCommandId`.
    pub source_command_id: Option<String>,
    /// Trusted bot-group input source (from `sendText` `payload.botGroupSource`
    /// or task-service `PendingInput.bot_group_source`). The host validates it
    /// against `witcode_v4::model::BotGroupInputSource` + `validate()` before
    /// granting any topic authorization; invalid/missing grants nothing.
    pub bot_group_source: Option<Value>,
    /// Runtime scope surfaced on every `ToolContext` (subagents use `Subagent`).
    pub runtime_scope: RuntimeScope,
    /// Scheduled automation id currently executing (`CronPauseSelf`).
    pub automation_id: Option<String>,
    /// True while running a scheduled automation turn.
    pub automation_turn: bool,
    /// True while running an idle-time (off-peak) task turn.
    ///
    /// Production off-peak executors MUST use
    /// [`WorkspaceAgentRuntime::run_off_peak_turn`] or
    /// [`AgentTurnRequest::new_off_peak`] so tools guarded by the off-peak
    /// source (for example `OffPeakCreate`) fail closed with
    /// `"… is not allowed while running an idle-time task."`. Constructing a
    /// plain [`AgentTurnRequest::new`] / [`WorkspaceAgentRuntime::run_turn`]
    /// leaves this `false` and is only safe for interactive turns.
    pub off_peak_turn: bool,
    /// Host-trusted remote session binding used for browser tool routing
    /// (`None` = local). Never populated from model input; the runtime passes
    /// the trimmed value to `ToolContext.browser_remote_session_id`.
    pub browser_remote_session_id: Option<String>,
    /// Optional per-turn trusted window label hint for browser tool routing.
    /// When unset/blank, falls back to
    /// [`WorkspaceAgentRuntime::set_browser_trusted_window_label`] (or `None`,
    /// leaving the port to bind its own trusted window / fail closed).
    pub browser_trusted_window_label: Option<String>,
    /// Parent session id when this turn runs inside a child subagent session.
    pub parent_session_id: Option<String>,
    /// Optional per-turn tool allowlist (`None` = unrestricted). Subagents
    /// receive the pre-intersected parent ∩ child scope here.
    pub allowed_tools: Option<Vec<String>>,
    /// Per-turn tool denylist (wins over `allowed_tools`).
    pub disallowed_tools: Vec<String>,
    /// Optional system prompt override (subagent definition prompt).
    pub system_prompt: Option<String>,
    /// Trusted host-side context when this turn runs inside a child subagent.
    /// Routes child approvals / elicitations to the root session and mirrors
    /// child permission events into the root V4 projection. Never populated
    /// from model input.
    pub subagent_mirror: Option<SubagentMirrorContext>,
    /// Optional explicit token budget for this turn (host-side only; never
    /// serialized). `None` leaves the turn unbounded at this layer; subagent
    /// launches always apply the explicit host default on top.
    pub max_total_tokens: Option<u64>,
    /// Optional explicit wall-clock timeout for this turn in milliseconds
    /// (host-side only; never serialized). Parents propagate the stricter of
    /// their timeout and a child definition's `timeoutMs`.
    pub timeout_ms: Option<u64>,
}

impl AgentTurnRequest {
    pub fn new(
        workspace_path: impl Into<PathBuf>,
        session_id: impl Into<String>,
        input: impl Into<String>,
    ) -> Self {
        Self {
            workspace_path: workspace_path.into(),
            workspace_identity: None,
            session_id: session_id.into(),
            input: input.into(),
            attachments: Vec::new(),
            model: None,
            mode: CollaborationMode::Build,
            max_steps: None,
            cancel: None,
            source_command_id: None,
            bot_group_source: None,
            runtime_scope: RuntimeScope::Main,
            automation_id: None,
            automation_turn: false,
            off_peak_turn: false,
            browser_remote_session_id: None,
            browser_trusted_window_label: None,
            parent_session_id: None,
            allowed_tools: None,
            disallowed_tools: Vec::new(),
            system_prompt: None,
            subagent_mirror: None,
            max_total_tokens: None,
            timeout_ms: None,
        }
    }

    /// Creates a request whose turn is marked as an idle-time (off-peak) task
    /// run (`off_peak_turn = true`). Prefer
    /// [`WorkspaceAgentRuntime::run_off_peak_turn`], which enforces the flag
    /// even if a caller built the request with [`AgentTurnRequest::new`].
    pub fn new_off_peak(
        workspace_path: impl Into<PathBuf>,
        session_id: impl Into<String>,
        input: impl Into<String>,
    ) -> Self {
        Self::new(workspace_path, session_id, input).with_off_peak_turn(true)
    }

    pub fn with_bot_group_source(mut self, source: Value) -> Self {
        self.bot_group_source = Some(source);
        self
    }

    pub fn with_runtime_scope(mut self, runtime_scope: RuntimeScope) -> Self {
        self.runtime_scope = runtime_scope;
        self
    }

    /// Marks the turn as a scheduled automation run with the given id.
    pub fn with_automation_id(mut self, automation_id: impl Into<String>) -> Self {
        self.automation_id = Some(automation_id.into());
        self.automation_turn = true;
        self
    }

    pub fn with_automation_turn(mut self, automation_turn: bool) -> Self {
        self.automation_turn = automation_turn;
        self
    }

    /// Marks/unmarks this turn as an idle-time (off-peak) task run. Production
    /// off-peak executors should prefer
    /// [`WorkspaceAgentRuntime::run_off_peak_turn`], which forces this flag.
    pub fn with_off_peak_turn(mut self, off_peak_turn: bool) -> Self {
        self.off_peak_turn = off_peak_turn;
        self
    }

    pub fn with_workspace_identity(mut self, identity: impl Into<String>) -> Self {
        self.workspace_identity = Some(identity.into());
        self
    }

    /// Sets the host-trusted remote session binding for browser tool routing.
    /// Blank/control-character values normalize to `None` (local) at turn
    /// start; model input can never populate this field.
    pub fn with_browser_remote_session_id(mut self, remote_session_id: impl Into<String>) -> Self {
        self.browser_remote_session_id = Some(remote_session_id.into());
        self
    }

    /// Sets a per-turn trusted window label hint for browser tool routing.
    /// When blank/unset, the runtime-level
    /// [`WorkspaceAgentRuntime::set_browser_trusted_window_label`] default (or
    /// `None`) is used instead.
    pub fn with_browser_trusted_window_label(mut self, label: impl Into<String>) -> Self {
        self.browser_trusted_window_label = Some(label.into());
        self
    }

    pub fn with_attachments(mut self, attachments: Vec<TurnAttachment>) -> Self {
        self.attachments = attachments;
        self
    }

    pub fn with_model(
        mut self,
        provider_id: impl Into<String>,
        model_id: impl Into<String>,
    ) -> Self {
        self.model = Some(AgentModelRef {
            provider_id: provider_id.into(),
            model_id: model_id.into(),
        });
        self
    }

    pub fn with_mode(mut self, mode: CollaborationMode) -> Self {
        self.mode = mode;
        self
    }

    pub fn with_max_steps(mut self, max_steps: u32) -> Self {
        self.max_steps = Some(max_steps);
        self
    }

    pub fn with_cancel(mut self, cancel: CancelToken) -> Self {
        self.cancel = Some(cancel);
        self
    }

    pub fn with_source_command_id(mut self, source_command_id: impl Into<String>) -> Self {
        let source_command_id = source_command_id.into();
        let trimmed = source_command_id.trim();
        self.source_command_id = (!trimmed.is_empty()).then(|| trimmed.to_string());
        self
    }

    /// Marks this turn as running inside a child subagent session created
    /// under `parent_session_id`.
    pub fn with_parent_session_id(mut self, parent_session_id: impl Into<String>) -> Self {
        let parent_session_id = parent_session_id.into();
        let trimmed = parent_session_id.trim();
        self.parent_session_id = (!trimmed.is_empty()).then(|| trimmed.to_string());
        self
    }

    /// Sets the per-turn tool allowlist. Accepts either `Option<Vec<String>>`
    /// or `Vec<String>` (which becomes `Some`).
    pub fn with_allowed_tools(mut self, allowed_tools: impl Into<Option<Vec<String>>>) -> Self {
        self.allowed_tools = allowed_tools.into();
        self
    }

    /// Sets tool names denied for this turn (wins over the allowlist).
    pub fn with_disallowed_tools(mut self, disallowed_tools: Vec<String>) -> Self {
        self.disallowed_tools = disallowed_tools;
        self
    }

    /// Sets the system prompt override (`ContextBuilderConfig.custom_system_prompt`).
    /// Blank prompts are ignored so the default identity prompt is kept.
    pub fn with_system_prompt(mut self, system_prompt: impl Into<String>) -> Self {
        let system_prompt = system_prompt.into();
        self.system_prompt = (!system_prompt.trim().is_empty()).then_some(system_prompt);
        self
    }

    /// Marks this turn as running inside a child subagent session whose
    /// interactive requests are routed and mirrored to the root session.
    pub fn with_subagent_mirror(mut self, context: SubagentMirrorContext) -> Self {
        self.subagent_mirror = Some(context);
        self
    }

    /// Sets an explicit token budget for this turn. Nested subagent launches
    /// inherit the stricter of this budget and their own definition/default.
    pub fn with_max_total_tokens(mut self, max_total_tokens: u64) -> Self {
        self.max_total_tokens = Some(max_total_tokens);
        self
    }

    /// Sets an explicit wall-clock timeout for this turn. Nested subagent
    /// launches inherit the stricter of this timeout and their definition.
    pub fn with_timeout_ms(mut self, timeout_ms: u64) -> Self {
        self.timeout_ms = Some(timeout_ms);
        self
    }
}

/// Live stream of updates emitted while a turn runs.
#[derive(Debug, Clone)]
pub enum AgentRuntimeUpdate {
    AgentEvent(AgentSessionEvent),
    ConversationFrame(Box<ConversationTopicFrame>),
    SessionsIndexFrame(Box<SessionsIndexTopicFrame>),
}

/// Callback invoked synchronously for every live update (keep it fast and
/// non-blocking; forward to a UI channel).
pub type AgentRuntimeUpdateListener = Arc<dyn Fn(&AgentRuntimeUpdate) + Send + Sync>;

/// Result of opening/preparing a V4 session subscription.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AgentSessionInfo {
    pub session_id: String,
    pub workspace_key: String,
    pub workspace_path: PathBuf,
    pub conversation_topic: String,
    pub conversation_subscription_id: String,
    pub sessions_index_topic: String,
    pub sessions_index_subscription_id: String,
    pub snapshot_seq: i64,
}

/// Complete output of one successful agent turn.
#[derive(Debug, Clone)]
pub struct AgentTurnResult {
    pub session_id: String,
    pub workspace_key: String,
    pub turn_id: String,
    pub trace_id: String,
    pub outcome: TurnOutcome,
    pub agent_events: Vec<AgentSessionEvent>,
    pub v4_events: Vec<V4SessionEvent>,
    pub conversation_frames: Vec<ConversationTopicFrame>,
    pub sessions_index_frames: Vec<SessionsIndexTopicFrame>,
    pub snapshot: Option<ConversationSnapshot>,
    pub sessions_index_snapshot: Option<SessionsIndexSnapshot>,
    pub persisted_messages: usize,
}

/// Request to run one standalone (manual `/compact`) compaction in a workspace
/// session. The session must be idle; V4 `compact` and the legacy
/// `compactSession` method both drive this entry point.
#[derive(Debug, Clone)]
pub struct AgentCompactRequest {
    pub workspace_path: PathBuf,
    /// Optional stable workspace identity (defaults to the workspace path).
    pub workspace_identity: Option<String>,
    pub session_id: String,
    /// Frozen provider/model selection of the submitting command. `None`
    /// resolves the session's current selection.
    pub model: Option<AgentModelRef>,
    pub mode: CollaborationMode,
    pub custom_instructions: Option<String>,
    pub cancel: Option<CancelToken>,
}

impl AgentCompactRequest {
    pub fn new(workspace_path: impl Into<PathBuf>, session_id: impl Into<String>) -> Self {
        Self {
            workspace_path: workspace_path.into(),
            workspace_identity: None,
            session_id: session_id.into(),
            model: None,
            mode: CollaborationMode::Build,
            custom_instructions: None,
            cancel: None,
        }
    }

    pub fn with_workspace_identity(mut self, identity: impl Into<String>) -> Self {
        self.workspace_identity = Some(identity.into());
        self
    }

    pub fn with_model(
        mut self,
        provider_id: impl Into<String>,
        model_id: impl Into<String>,
    ) -> Self {
        self.model = Some(AgentModelRef {
            provider_id: provider_id.into(),
            model_id: model_id.into(),
        });
        self
    }

    pub fn with_mode(mut self, mode: CollaborationMode) -> Self {
        self.mode = mode;
        self
    }

    pub fn with_custom_instructions(mut self, instructions: Option<String>) -> Self {
        self.custom_instructions = instructions;
        self
    }

    pub fn with_cancel(mut self, cancel: CancelToken) -> Self {
        self.cancel = Some(cancel);
        self
    }
}

/// Complete output of one successful manual compaction.
#[derive(Debug, Clone)]
pub struct AgentCompactResult {
    pub session_id: String,
    pub workspace_key: String,
    pub provider_id: String,
    pub model_id: String,
    pub outcome: CompactionOutcome,
    pub agent_events: Vec<AgentSessionEvent>,
    pub v4_events: Vec<V4SessionEvent>,
    pub conversation_frames: Vec<ConversationTopicFrame>,
    pub sessions_index_frames: Vec<SessionsIndexTopicFrame>,
    pub snapshot: Option<ConversationSnapshot>,
    pub sessions_index_snapshot: Option<SessionsIndexSnapshot>,
    pub persisted_messages: usize,
}

/// Construction options for [`WorkspaceAgentRuntime`].
pub struct WorkspaceAgentRuntimeOptions {
    pub paths: WitcodePaths,
    pub v4_runtime: Arc<InMemoryRuntime>,
    pub provider_resolver: Arc<dyn AgentProviderResolver>,
    pub permission_broker: Arc<dyn PermissionBroker>,
    pub permission_timeout_ms: Option<u64>,
    pub max_steps: u32,
    pub model_retry: ModelRetryPolicy,
    /// 会话创建权威（`WitCodeSessionService`）。`HostServices` 始终注入；直接构造
    /// runtime 的测试/嵌入方为 `None`，保留 legacy inline fallback。
    pub session_service: Option<Arc<WitCodeSessionService>>,
    pub preinstalled_environment: Option<Arc<witcode_shared::PreinstalledEnvironment>>,
    /// Settings service used to snapshot the session runtime preferences
    /// (`toolSearchMode`, `nativeSearchEnhancementsEnabled`,
    /// `totalTokensReminderEnabled`, `agentAlwaysBackgroundEnabled`) when a
    /// session is first activated in this process. A read failure only logs a
    /// warning and falls back to schema defaults.
    pub settings: Option<Arc<witcode_settings::SettingService>>,
    /// Optional countable/fake preferences source (tests/embedders). Takes
    /// precedence over [`Self::settings`].
    pub preferences_source: Option<Arc<dyn SessionPreferencesSource>>,
    /// Fixed preferences for every session (tests/embedders): when set, no
    /// settings read ever happens and every session uses these values.
    pub runtime_preferences: Option<SessionRuntimePreferences>,
}

impl WorkspaceAgentRuntimeOptions {
    pub fn new(
        paths: WitcodePaths,
        v4_runtime: Arc<InMemoryRuntime>,
        provider_resolver: Arc<dyn AgentProviderResolver>,
        permission_broker: Arc<dyn PermissionBroker>,
    ) -> Self {
        Self {
            paths,
            v4_runtime,
            provider_resolver,
            permission_broker,
            permission_timeout_ms: Some(30_000),
            max_steps: DEFAULT_MAIN_MAX_STEPS,
            model_retry: ModelRetryPolicy::default(),
            session_service: None,
            preinstalled_environment: None,
            settings: None,
            preferences_source: None,
            runtime_preferences: None,
        }
    }

    /// Snapshots session runtime preferences from `witcode_settings`.
    pub fn with_settings(mut self, settings: Arc<witcode_settings::SettingService>) -> Self {
        self.settings = Some(settings);
        self
    }

    /// Uses a countable/fake preferences source (tests / embedders).
    pub fn with_preferences_source(mut self, source: Arc<dyn SessionPreferencesSource>) -> Self {
        self.preferences_source = Some(source);
        self
    }

    /// Pins every session to fixed preferences without reading settings
    /// (tests / embedders).
    pub fn with_runtime_preferences(mut self, preferences: SessionRuntimePreferences) -> Self {
        self.runtime_preferences = Some(preferences);
        self
    }

    /// Injects the installer-backed environment snapshot used by child processes.
    pub fn with_preinstalled_environment(
        mut self,
        environment: Arc<witcode_shared::PreinstalledEnvironment>,
    ) -> Self {
        self.preinstalled_environment = Some(environment);
        self
    }
}

pub(crate) struct RuntimeEnvironment {
    pub preinstalled: Arc<witcode_shared::PreinstalledEnvironment>,
}

struct SessionDetails {
    workspace_key: String,
    workspace_path: PathBuf,
    workspace_identity: Option<String>,
    conversation_subscription_id: String,
    sessions_index_subscription_id: String,
    turns_completed: u32,
}

impl Clone for SessionDetails {
    fn clone(&self) -> Self {
        Self {
            workspace_key: self.workspace_key.clone(),
            workspace_path: self.workspace_path.clone(),
            workspace_identity: self.workspace_identity.clone(),
            conversation_subscription_id: self.conversation_subscription_id.clone(),
            sessions_index_subscription_id: self.sessions_index_subscription_id.clone(),
            turns_completed: self.turns_completed,
        }
    }
}

struct SessionState {
    turn_lock: Arc<tokio::sync::Mutex<()>>,
    details: Mutex<Option<SessionDetails>>,
    released: AtomicBool,
}

/// Clears elicitation state when a turn ends (success, failure, cancellation
/// or a dropped future) so no pending/cached answers outlive the only tool
/// call that could consume them.
struct ElicitationTurnGuard {
    broker: Arc<ElicitationBroker>,
    session_id: String,
}

impl Drop for ElicitationTurnGuard {
    fn drop(&mut self) {
        self.broker.cancel_session(&self.session_id);
    }
}

/// Clears mirrored subagent elicitation slots (`tool_subagent_<agentId>_*`)
/// from the root session when a child turn ends so unanswered interactions
/// cannot leak past the only tool call that could consume them.
struct SubagentElicitationGuard {
    broker: Arc<ElicitationBroker>,
    session_id: String,
    tool_call_id_prefix: String,
}

impl Drop for SubagentElicitationGuard {
    fn drop(&mut self) {
        self.broker
            .cancel_tool_call_prefix(&self.session_id, &self.tool_call_id_prefix);
    }
}

/// Clears the session's active subagent tool scope when a turn ends (success,
/// failure, cancellation or a dropped future).
struct ActiveToolScopeGuard {
    registry: Arc<SubagentRegistry>,
    session_id: String,
}

impl Drop for ActiveToolScopeGuard {
    fn drop(&mut self) {
        self.registry.clear_active_scope(&self.session_id);
    }
}

/// Clears the session's active turn budget when a turn ends (success,
/// failure, cancellation or a dropped future).
struct ActiveTurnBudgetGuard {
    registry: Arc<SubagentRegistry>,
    session_id: String,
}

impl Drop for ActiveTurnBudgetGuard {
    fn drop(&mut self) {
        self.registry.clear_active_budget(&self.session_id);
    }
}

/// Deactivates a session's message participant when its turn ends (success,
/// failure, cancellation or a dropped future).
struct ActiveTurnParticipantGuard {
    registry: Arc<SubagentRegistry>,
    session_id: String,
}

impl Drop for ActiveTurnParticipantGuard {
    fn drop(&mut self) {
        self.registry.end_turn_participant(&self.session_id);
    }
}

/// Wraps the resolved model provider for one turn and drains queued
/// `SendMessage` envelopes into the provider-visible message list before each
/// model call. Delivered messages stay pinned at the end of every later model
/// call of the same turn (including retries) so the running agent's dialog
/// loop really observes them. Drained messages are consumed from the broker
/// inbox exactly once; termination/inactivity is enforced before draining.
struct SubagentMessageDeliveryProvider {
    inner: Arc<dyn ModelProvider>,
    registry: Arc<SubagentRegistry>,
    store: Arc<SqliteContextStore>,
    delivered: Mutex<Vec<ModelInputMessage>>,
}

impl SubagentMessageDeliveryProvider {
    fn new(
        inner: Arc<dyn ModelProvider>,
        registry: Arc<SubagentRegistry>,
        store: Arc<SqliteContextStore>,
    ) -> Self {
        Self {
            inner,
            registry,
            store,
            delivered: Mutex::new(Vec::new()),
        }
    }
}

impl ModelProvider for SubagentMessageDeliveryProvider {
    fn stream_text<'a>(
        &'a self,
        mut request: ModelRequest,
        ctx: ProviderCallContext<'a>,
    ) -> BoxFuture<'a, Result<ModelTextResult, CoreError>> {
        Box::pin(async move {
            if ctx.cancel.is_cancelled() {
                return Err(CoreError::turn_cancelled());
            }
            let queued = self.registry.take_deliverable_messages(ctx.session_id);
            for envelope in queued {
                let message = ModelInputMessage::user(render_incoming_message_for_model(&envelope));
                // Persist the delivered message at the point the model sees it
                // so the child transcript stays coherent for later turns.
                if let Err(error) = self
                    .store
                    .append_message(ctx.session_id, message.clone())
                    .await
                {
                    tracing::warn!(
                        session_id = %ctx.session_id,
                        message_id = %envelope.message_id,
                        message = %error.message,
                        "failed to persist delivered subagent message"
                    );
                }
                let mut delivered = lock_unpoisoned(&self.delivered);
                delivered.push(message);
            }
            // Background completion notices are drained once per parent
            // session and pinned for later model calls of the same turn just
            // like delivered messages; each terminal background task enqueues
            // at most one notice.
            let notifications = self.registry.take_background_notifications(ctx.session_id);
            for notification in notifications {
                let message =
                    ModelInputMessage::user(render_background_task_notification(&notification));
                if let Err(error) = self
                    .store
                    .append_message(ctx.session_id, message.clone())
                    .await
                {
                    tracing::warn!(
                        session_id = %ctx.session_id,
                        agent_id = %notification.agent_id,
                        execution_id = %notification.execution_id,
                        message = %error.message,
                        "failed to persist background subagent notification"
                    );
                }
                let mut delivered = lock_unpoisoned(&self.delivered);
                delivered.push(message);
            }
            {
                let delivered = lock_unpoisoned(&self.delivered);
                for message in delivered.iter() {
                    request.messages.push(message.clone());
                }
            }
            self.inner.stream_text(request, ctx).await
        })
    }
}

struct ChannelEventSink {
    sender: mpsc::UnboundedSender<AgentSessionEvent>,
}

impl EventSink for ChannelEventSink {
    fn emit(&self, event: AgentSessionEvent) {
        let _ = self.sender.send(event);
    }
}

/// Compaction runs no tools; the executor exposes none and rejects any
/// invocation (defense in depth — the compaction path never schedules tools).
struct NoToolExecutor;

impl ToolExecutor for NoToolExecutor {
    fn tools(&self) -> Vec<ModelToolContract> {
        Vec::new()
    }

    fn execute<'a>(
        &'a self,
        invocation: ToolInvocation,
        _ctx: ToolCallContext,
    ) -> BoxFuture<'a, Result<ToolExecutionOutput, CoreError>> {
        Box::pin(async move { Err(CoreError::tool_not_found(&invocation.name)) })
    }
}

/// Compaction never asks for permissions; any request is denied without
/// prompting (fail-closed).
struct DenyAllApprovalGate;

impl ApprovalGate for DenyAllApprovalGate {
    fn check_permission(&self, request: &PermissionRequest) -> PermissionCheck {
        PermissionCheck {
            decision: PermissionBehavior::Deny,
            allowed: false,
            reason: Some("context compaction does not execute tools".to_string()),
            modified_input: None,
            escalated: false,
            mode: request.mode,
            rule_id: "compact.no-tools".to_string(),
            risk_level: RiskLevel::High,
            side_effect_scope: Some(ToolSideEffectScope::None),
            always_ask: None,
            approval_mode: None,
            options_policy: None,
        }
    }

    fn request_permission<'a>(
        &'a self,
        _request: PermissionRequest,
    ) -> BoxFuture<'a, Result<PermissionResult, CoreError>> {
        Box::pin(async move {
            Ok(PermissionResult::deny(
                "context compaction does not execute tools",
            ))
        })
    }
}

#[derive(Default)]
struct CollectedTurn {
    agent_events: Vec<AgentSessionEvent>,
    v4_events: Vec<V4SessionEvent>,
    conversation_frames: Vec<ConversationTopicFrame>,
    sessions_index_frames: Vec<SessionsIndexTopicFrame>,
}

/// One queued authoritative session-mode persistence job (serialized in FIFO
/// order by a single worker).
struct ModePersistenceJob {
    session_service: Option<Arc<WitCodeSessionService>>,
    v4: Arc<InMemoryRuntime>,
    session_id: String,
    workspace_path: String,
    workspace_identity: Option<String>,
    mode: ToolsCollaborationMode,
}

/// FIFO queue for mode persistence. Shared with the synchronous mode-change
/// callbacks (which only enqueue) and the runtime (which flushes at turn end).
struct ModePersistenceQueue {
    sender: Mutex<Option<mpsc::UnboundedSender<ModePersistenceJob>>>,
    pending: AtomicU64,
    notify: tokio::sync::Notify,
}

impl ModePersistenceQueue {
    fn new() -> Self {
        Self {
            sender: Mutex::new(None),
            pending: AtomicU64::new(0),
            notify: tokio::sync::Notify::new(),
        }
    }

    fn enqueue(self: &Arc<Self>, job: ModePersistenceJob) {
        let Ok(handle) = tokio::runtime::Handle::try_current() else {
            tracing::warn!(
                session_id = %job.session_id,
                mode = %job.mode.as_str(),
                "no Tokio runtime context to persist session mode change; authoritative session mode may be stale"
            );
            return;
        };
        let mut sender_guard = lock_unpoisoned(&self.sender);
        if sender_guard.is_none() {
            let (sender, mut receiver) = mpsc::unbounded_channel::<ModePersistenceJob>();
            *sender_guard = Some(sender);
            let queue = Arc::clone(self);
            handle.spawn(async move {
                while let Some(job) = receiver.recv().await {
                    run_mode_persistence_job(job).await;
                    queue.pending.fetch_sub(1, Ordering::SeqCst);
                    queue.notify.notify_waiters();
                }
            });
        }
        self.pending.fetch_add(1, Ordering::SeqCst);
        let send_result = sender_guard
            .as_ref()
            .expect("sender initialized above")
            .send(job);
        if send_result.is_err() {
            self.pending.fetch_sub(1, Ordering::SeqCst);
            *sender_guard = None;
            tracing::warn!("session mode persistence queue closed; mode change was not persisted");
        }
    }

    async fn flush(&self) {
        loop {
            if self.pending.load(Ordering::SeqCst) == 0 {
                return;
            }
            let notified = self.notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if self.pending.load(Ordering::SeqCst) == 0 {
                return;
            }
            notified.await;
        }
    }
}

/// Reusable agent turn runner bound to one workspace data root and V4 runtime.
pub struct WorkspaceAgentRuntime {
    pub(crate) environment: RuntimeEnvironment,
    paths: WitcodePaths,
    v4: Arc<InMemoryRuntime>,
    resolver: Arc<dyn AgentProviderResolver>,
    broker: Arc<dyn PermissionBroker>,
    permission_timeout_ms: Option<u64>,
    max_steps: u32,
    model_retry: ModelRetryPolicy,
    elicitation: Arc<ElicitationBroker>,
    /// Host 运行期唯一的后台任务注册表；跨 turn 复用，任务因此不会在
    /// 一次 turn 结束后丢失。
    background_tasks: Arc<BackgroundTaskManager>,
    /// 宿主可选挂载的真实模型目录端口（ListModels / 工作流子代理选型）。
    /// 未挂载时保持 fail-closed。
    model_catalog: OnceLock<Arc<dyn ModelCatalogPort>>,
    store: Arc<SqliteContextStore>,
    sessions: Mutex<HashMap<String, Arc<SessionState>>>,
    workspace_indices: Mutex<HashMap<String, String>>,
    workspace_subscribe_lock: tokio::sync::Mutex<()>,
    listeners: Mutex<HashMap<u64, AgentRuntimeUpdateListener>>,
    next_listener_id: AtomicU64,
    mcp: OnceLock<Arc<HostMcpRuntime>>,
    /// Host bots service (topic resource authorization/download).
    bots: OnceLock<Arc<BotsService>>,
    /// Exposed App-Provided Tools runtime (plugin-ui-app-tools).
    app_tools: OnceLock<Arc<HostAppToolsRuntime>>,
    /// Late-bound tool port overrides (`HostToolPortOverrides`): external
    /// crates (automation, subagent, workflow, ...) and tests attach here.
    tool_port_overrides: OnceLock<Arc<HostToolPortOverrides>>,
    /// Host-trusted window label hint injected into browser tool routes
    /// (`ToolContext.browser_trusted_window_label`). Unset keeps the route
    /// field `None` so the host browser port binds its own trusted window /
    /// fails closed; never derived from model input.
    browser_trusted_window_label: OnceLock<String>,
    /// Node REPL lifecycle handle (`js` tool). Set together with the
    /// `HostToolPortOverrides.node_repl` port by [`Self::attach_node_repl_port`]
    /// so [`Self::release_sessions_under`] can dispose the session's worker.
    node_repl_lifecycle: OnceLock<Arc<dyn HostNodeReplLifecycle>>,
    /// Host off-peak task service (per-turn `OffPeakPort`).
    off_peak_service: OnceLock<Arc<OffPeakTaskService>>,
    /// Configured WebSearch HTTP backend (absent => `WebSearch` fails closed).
    /// WebSearch backend. Swappable at runtime so saving the `webSearchEndpoint`
    /// setting takes effect on the next turn without restarting the host;
    /// `None` keeps `WebSearch` fail-closed.
    web_search_backend: RwLock<Option<Arc<dyn WebSearchBackend>>>,
    /// Settings service used to snapshot the `webSearchAggregate*` keys once
    /// per turn (kept alongside the preference source clone).
    settings_service: Option<Arc<witcode_settings::SettingService>>,
    /// Synchronous session liveness for `apply_tools` (default-alive, closed
    /// explicitly on release/close).
    session_liveness: Arc<SessionLivenessRegistry>,
    /// 会话创建权威（可选；无 authority 时保留 legacy fallback）。
    session_service: Option<Arc<WitCodeSessionService>>,
    /// Per-session shared `SessionModePort` (`EnterPlanMode` / `ExitPlanMode`
    /// state survives across turns of the same session).
    session_modes: Mutex<HashMap<String, Arc<HostSessionModeState>>>,
    /// Lazy FIFO queue persisting plan-mode transitions to the authoritative
    /// session state (`WitCodeSessionService::set_mode` or V4
    /// `switchCollaborationMode` in the legacy path).
    mode_persistence: Arc<ModePersistenceQueue>,
    /// Running subagent registry shared with `HostSubagentPort` (depth /
    /// concurrency limits, active tool scopes, cancellation tokens).
    subagent_registry: Arc<SubagentRegistry>,
    /// Per-session runtime preference snapshots (read once on first
    /// activation; children inherit their parent's snapshot).
    preferences: SessionPreferencesCache,
    /// Per-session cumulative model tokens consumed in this host process.
    /// Drives only that session's advisory `<total_tokens>` reminder. A
    /// subagent session accounts under its own id, so a child's usage never
    /// reduces the parent's remaining amount. Entries are dropped when the
    /// session is closed/released, and a new runtime starts from zero.
    session_tokens_used: Mutex<HashMap<String, u64>>,
}

impl WorkspaceAgentRuntime {
    /// Creates the runtime and opens the SQLite context store. Startup errors
    /// are returned structurally (never panicked).
    pub fn new(options: WorkspaceAgentRuntimeOptions) -> Result<Arc<Self>, HostError> {
        let store = Arc::new(
            SqliteContextStore::open_with_paths(&options.paths)
                .map_err(|error| HostError::AgentStorage(error.to_string()))?,
        );
        // Durable subagent task registry (SPEC §8.2): rebuilds terminal
        // history from `{appConfigDir}/subagents/tasks.json` and explicitly
        // settles records left running by a previous process as interrupted.
        // A corrupt/unreadable store fails host startup closed (no silent
        // overwrite, no empty in-memory fallback).
        let subagent_registry = SubagentRegistry::open_persistent(
            &options.paths,
            DEFAULT_SUBAGENT_MAX_DEPTH,
            DEFAULT_SUBAGENT_MAX_PER_SESSION,
        )
        .map_err(|error| HostError::AgentStorage(format!("subagent task registry: {error}")))?;
        // One broker per runtime, shared by the tool port, the host/session
        // bridges and (via `HostServices`) `resolveInteraction` /
        // `respondElicitation`. The wait timeout tracks the permission timeout:
        // an elicitation cannot outlive the approval that gates its tool.
        let elicitation = ElicitationBroker::new(
            options
                .permission_timeout_ms
                .map(Duration::from_millis)
                .unwrap_or(DEFAULT_ELICITATION_WAIT_TIMEOUT),
        );
        let settings_service = options.settings.clone();
        let preferences_source: Option<Arc<dyn SessionPreferencesSource>> =
            options.preferences_source.or_else(|| {
                options
                    .settings
                    .map(|settings| settings as Arc<dyn SessionPreferencesSource>)
            });
        let preferences =
            SessionPreferencesCache::new(options.runtime_preferences, preferences_source);
        Ok(Arc::new(Self {
            environment: RuntimeEnvironment {
                preinstalled: options.preinstalled_environment.unwrap_or_else(|| {
                    Arc::new(witcode_shared::PreinstalledEnvironment::default())
                }),
            },
            paths: options.paths,
            v4: options.v4_runtime,
            resolver: options.provider_resolver,
            broker: options.permission_broker,
            permission_timeout_ms: options.permission_timeout_ms,
            max_steps: options.max_steps.max(1),
            model_retry: options.model_retry,
            elicitation,
            background_tasks: Arc::new(BackgroundTaskManager::new()),
            model_catalog: OnceLock::new(),
            store,
            sessions: Mutex::new(HashMap::new()),
            workspace_indices: Mutex::new(HashMap::new()),
            workspace_subscribe_lock: tokio::sync::Mutex::new(()),
            listeners: Mutex::new(HashMap::new()),
            next_listener_id: AtomicU64::new(1),
            mcp: OnceLock::new(),
            bots: OnceLock::new(),
            app_tools: OnceLock::new(),
            tool_port_overrides: OnceLock::new(),
            browser_trusted_window_label: OnceLock::new(),
            node_repl_lifecycle: OnceLock::new(),
            off_peak_service: OnceLock::new(),
            web_search_backend: RwLock::new(None),
            settings_service,
            session_liveness: Arc::new(SessionLivenessRegistry::new()),
            session_service: options.session_service,
            session_modes: Mutex::new(HashMap::new()),
            mode_persistence: Arc::new(ModePersistenceQueue::new()),
            subagent_registry: Arc::new(subagent_registry),
            preferences,
            session_tokens_used: Mutex::new(HashMap::new()),
        }))
    }

    /// Attaches the host MCP runtime. The host calls this once right after
    /// construction; later calls are ignored. `None` (a runtime built directly
    /// by a test or embedder) keeps MCP tools and ports unset — MCP-dependent
    /// tools then fail closed with their configuration errors.
    pub fn attach_mcp_runtime(&self, mcp: Arc<HostMcpRuntime>) {
        let _ = self.mcp.set(mcp);
    }

    /// Attaches the host bots service used by `ReadTopicResource`
    /// (`validate_topic_resource` / `read_topic_resource`). First call wins;
    /// `None` keeps the port unset (fail-closed "Topic attachment retrieval is
    /// unavailable on this runtime").
    pub fn attach_bots_service(&self, bots: Arc<BotsService>) {
        let _ = self.bots.set(bots);
    }

    pub fn bots_service(&self) -> Option<&Arc<BotsService>> {
        self.bots.get()
    }

    /// Attaches the exposed App-Provided Tools runtime. First call wins; `None`
    /// keeps `app__*` tools absent (fail-closed: model never sees them).
    pub fn attach_app_tools(&self, runtime: Arc<HostAppToolsRuntime>) {
        let _ = self.app_tools.set(runtime);
    }

    pub fn app_tools(&self) -> Option<&Arc<HostAppToolsRuntime>> {
        self.app_tools.get()
    }

    /// Shared synchronous session liveness registry used by the
    /// `plugin-ui-app-tools` backend.
    pub fn session_liveness_registry(&self) -> &Arc<SessionLivenessRegistry> {
        &self.session_liveness
    }

    /// Attaches late-bound tool port overrides (external crates / tests).
    ///
    /// Ports are merged per slot: when a bundle is attached after typed
    /// helpers (`attach_automation_port`, ...) or after another bundle, slots
    /// already carrying a port keep the existing value and empty slots adopt
    /// the incoming port. Conflicts are logged as warnings instead of being
    /// silently dropped.
    pub fn attach_tool_ports(&self, overrides: Arc<HostToolPortOverrides>) {
        match self.tool_port_overrides.get() {
            Some(existing) => existing.merge_from(&overrides),
            None => {
                if let Err(rejected) = self.tool_port_overrides.set(overrides) {
                    match self.tool_port_overrides.get() {
                        Some(existing) => existing.merge_from(&rejected),
                        None => tracing::warn!(
                            "tool port override bundle could not be attached; ports were not registered"
                        ),
                    }
                }
            }
        }
    }

    pub fn tool_port_overrides(&self) -> Option<&Arc<HostToolPortOverrides>> {
        self.tool_port_overrides.get()
    }

    fn ensure_tool_port_overrides(&self) -> &Arc<HostToolPortOverrides> {
        self.tool_port_overrides
            .get_or_init(|| Arc::new(HostToolPortOverrides::default()))
    }

    /// Typed attach for `AutomationPort` (implemented outside `witcode-host`,
    /// e.g. `witcode-agent-service` / `src-tauri`). First set wins; a conflicting
    /// later attach is logged instead of being silently dropped.
    pub fn attach_automation_port(&self, port: Arc<dyn AutomationPort>) {
        if self
            .ensure_tool_port_overrides()
            .automation
            .set(port)
            .is_err()
        {
            tracing::warn!(
                slot = "automation",
                "tool port override already attached; keeping the existing port"
            );
        }
    }

    /// Typed attach for the `js` tool's Node REPL port. First set wins for
    /// both the tool-port slot and the lifecycle handle; a later attach is
    /// logged and ignored.
    ///
    /// When no port is attached (disabled or Node not resolvable), `js` keeps
    /// failing closed with the "no JS engine configured" configuration error.
    pub fn attach_node_repl_port(&self, port: Arc<HostNodeReplPort>) {
        let node_repl: Arc<dyn NodeReplPort> = Arc::clone(&port) as Arc<dyn NodeReplPort>;
        let lifecycle: Arc<dyn HostNodeReplLifecycle> = port as Arc<dyn HostNodeReplLifecycle>;
        if self
            .ensure_tool_port_overrides()
            .node_repl
            .set(node_repl)
            .is_err()
        {
            tracing::warn!(
                slot = "node_repl",
                "tool port override already attached; keeping the existing port"
            );
        }
        if self.node_repl_lifecycle.set(lifecycle).is_err() {
            tracing::warn!(
                slot = "node_repl_lifecycle",
                "Node REPL lifecycle already attached; keeping the existing handle"
            );
        }
    }

    /// Attached Node REPL lifecycle handle (diagnostics / tests).
    pub fn node_repl_lifecycle(&self) -> Option<&Arc<dyn HostNodeReplLifecycle>> {
        self.node_repl_lifecycle.get()
    }

    /// Disposes one session's Node REPL worker. Idempotent; no-op when no
    /// Node REPL port is attached.
    pub async fn dispose_node_repl_session(&self, session_id: &str) {
        if let Some(lifecycle) = self.node_repl_lifecycle.get() {
            lifecycle.dispose_session(session_id).await;
        }
    }

    /// Typed attach for the agent browser tool port (G8 Q5-1b, `browser_*`
    /// tools). The host (`src-tauri` `BrowserManager` adapter) injects one
    /// [`BrowserToolPort`] after construction; without it `ToolPorts.browser`
    /// stays `None` and every browser tool fails closed with
    /// `browser_not_available` before any action is attempted.
    ///
    /// First set wins; a conflicting later attach is logged and ignored (the
    /// same semantics as `attach_tool_ports` bundles).
    pub fn attach_browser_port(&self, port: Arc<dyn BrowserToolPort>) {
        if self.ensure_tool_port_overrides().browser.set(port).is_err() {
            tracing::warn!(
                slot = "browser",
                "tool port override already attached; keeping the existing port"
            );
        }
    }

    /// True when a browser tool port has been attached (injected).
    pub fn has_browser_port(&self) -> bool {
        self.tool_port_overrides
            .get()
            .and_then(|overrides| overrides.browser.get())
            .is_some()
    }

    /// Attached browser tool port, when injected (diagnostics / tests).
    pub fn browser_port(&self) -> Option<&Arc<dyn BrowserToolPort>> {
        self.tool_port_overrides
            .get()
            .and_then(|overrides| overrides.browser.get())
    }

    /// Typed attach for the production [`SubagentPort`] (`Agent` / `Task`
    /// tools). First set wins; a conflicting later attach is logged and
    /// ignored (same semantics as `attach_browser_port`).
    pub fn attach_subagent_port(&self, port: Arc<dyn SubagentPort>) {
        if self
            .ensure_tool_port_overrides()
            .subagent
            .set(port)
            .is_err()
        {
            tracing::warn!(
                slot = "subagent",
                "tool port override already attached; keeping the existing port"
            );
        }
    }

    /// True when a subagent tool port has been attached.
    pub fn has_subagent_port(&self) -> bool {
        self.tool_port_overrides
            .get()
            .and_then(|overrides| overrides.subagent.get())
            .is_some()
    }

    /// Attached subagent tool port, when injected (diagnostics / tests).
    pub fn subagent_port(&self) -> Option<&Arc<dyn SubagentPort>> {
        self.tool_port_overrides
            .get()
            .and_then(|overrides| overrides.subagent.get())
    }

    /// Shared running-subagent registry (depth / concurrency / cancellation).
    pub fn subagent_registry(&self) -> &Arc<SubagentRegistry> {
        &self.subagent_registry
    }

    /// What the durable subagent task registry loaded/settled/dropped when
    /// this runtime started (empty for in-memory registries).
    pub fn subagent_recovery_report(&self) -> &SubagentRecoveryReport {
        self.subagent_registry.recovery_report()
    }

    /// Sets the host-trusted window label hint injected into browser tool
    /// routes (`ToolContext.browser_trusted_window_label`).
    ///
    /// The host (`src-tauri`) calls this once with its trusted browser window
    /// label (for example `BrowserConfig.window_label`); per-turn
    /// [`AgentTurnRequest::with_browser_trusted_window_label`] overrides it.
    /// Blank or control-character values are ignored, leaving the route field
    /// `None` (the [`BrowserToolPort`] implementation must still bind its own
    /// trusted window and fail closed if none is available). First valid set
    /// wins; conflicts are logged.
    pub fn set_browser_trusted_window_label(&self, label: impl Into<String>) {
        let raw = label.into();
        let Some(label) = HostBrowserRouteContext::normalize_value(&raw) else {
            tracing::warn!(
                slot = "browser_trusted_window_label",
                "ignoring empty or invalid browser trusted window label"
            );
            return;
        };
        if self.browser_trusted_window_label.set(label).is_err() {
            tracing::warn!(
                slot = "browser_trusted_window_label",
                "browser trusted window label already set; keeping the existing value"
            );
        }
    }

    /// Attached trusted window label hint for browser tool routing, if any.
    pub fn browser_trusted_window_label(&self) -> Option<&str> {
        self.browser_trusted_window_label.get().map(String::as_str)
    }

    /// Attaches the real off-peak task service used by per-turn `OffPeakPort`.
    pub fn attach_off_peak_service(&self, service: Arc<OffPeakTaskService>) {
        let _ = self.off_peak_service.set(service);
    }

    /// Attaches (or replaces) the WebSearch backend (usually
    /// `HttpWebSearchBackend::new(configured_endpoint)`). Not attaching keeps
    /// `WebSearch` fail-closed.
    pub fn attach_web_search_backend(&self, backend: Arc<dyn WebSearchBackend>) {
        self.set_web_search_backend(Some(backend));
    }

    /// Replaces the WebSearch backend at runtime (`None` reverts to the
    /// fail-closed "not configured" error). Used when `webSearchEndpoint`
    /// settings change without restarting the host.
    pub fn set_web_search_backend(&self, backend: Option<Arc<dyn WebSearchBackend>>) {
        *self
            .web_search_backend
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = backend;
    }

    pub fn web_search_backend(&self) -> Option<Arc<dyn WebSearchBackend>> {
        self.web_search_backend
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }

    /// Snapshots the native search-aggregation settings for the next turn.
    /// Read failures only warn and fall back to schema defaults, so a settings
    /// hiccup never blocks a turn.
    async fn web_search_aggregate_config_snapshot(&self) -> WebSearchAggregateConfig {
        let Some(settings) = &self.settings_service else {
            return WebSearchAggregateConfig::default();
        };
        match settings.get().await {
            Ok(values) => WebSearchAggregateConfig::from_settings(&values),
            Err(error) => {
                tracing::warn!(
                    %error,
                    "failed to read webSearchAggregate settings; using defaults for this turn"
                );
                WebSearchAggregateConfig::default()
            }
        }
    }

    /// 挂载真实模型目录端口。宿主构造后调用一次；后到调用被忽略。
    ///
    /// `None`（测试或直接嵌入的 runtime）保持未挂载，`ListModels` 与
    /// 工作流子代理选型会返回明确的未配置错误。
    pub fn attach_model_catalog(&self, catalog: Arc<dyn ModelCatalogPort>) {
        let _ = self.model_catalog.set(catalog);
    }

    /// 已挂载的模型目录端口（诊断 / 测试用）。
    pub fn model_catalog(&self) -> Option<&Arc<dyn ModelCatalogPort>> {
        self.model_catalog.get()
    }

    /// Host 运行期唯一的后台任务注册表。`Bash(run_in_background)`、
    /// `TaskOutput` 与 `TaskStop` 都通过注入到 `ToolPorts` 的同一实例工作。
    pub fn background_tasks(&self) -> &Arc<BackgroundTaskManager> {
        &self.background_tasks
    }

    pub fn paths(&self) -> &WitcodePaths {
        &self.paths
    }

    /// Full path of the subagent's `output.txt` artifact
    /// (`{cli}/agents/{parent_session_id}/{agent_id}/output.txt`), or `None`
    /// when either path component fails safety validation or an existing path
    /// level is a symlink/reparse point. Does not create directories.
    pub(crate) fn subagent_output_file(
        &self,
        parent_session_id: &str,
        agent_id: &str,
    ) -> Option<PathBuf> {
        subagent_output_dir(&self.paths, parent_session_id, agent_id)
            .map(|dir| dir.join("output.txt"))
    }

    /// Whether the parent session's active turn can read background subagent
    /// output files (its tool scope allows `Read` or `Bash`). Fails closed
    /// (`false`) when the session has no active turn scope.
    pub(crate) fn can_parent_read_subagent_output(&self, parent_session_id: &str) -> bool {
        self.subagent_registry
            .active_scope(parent_session_id)
            .is_some_and(|scope| scope.allows("Read") || scope.allows("Bash"))
    }

    pub fn v4_runtime(&self) -> &Arc<InMemoryRuntime> {
        &self.v4
    }

    pub fn store(&self) -> &Arc<SqliteContextStore> {
        &self.store
    }

    /// Text of the most recent non-empty assistant message in `session_id`'s
    /// persisted transcript. Visible text only (`ModelInputMessage::text`
    /// omits reasoning blocks); used to recover a partial subagent report when
    /// a child turn ends without a final response. Any store error yields
    /// `None` (never panics).
    pub(crate) async fn last_assistant_text(&self, session_id: &str) -> Option<String> {
        let session_id = session_id.trim();
        if session_id.is_empty() {
            return None;
        }
        let messages = self.store.load_messages(session_id).await.ok()?;
        messages
            .iter()
            .rev()
            .filter(|message| message.role == ModelRole::Assistant)
            .map(ModelInputMessage::text)
            .find(|text| !text.trim().is_empty())
    }

    /// 会话创建权威（`HostServices` 装配时注入）。
    pub fn session_service(&self) -> Option<&Arc<WitCodeSessionService>> {
        self.session_service.as_ref()
    }

    /// Shared elicitation registry. `resolveInteraction` /
    /// `respondElicitation` use it to hand answers to the `AskUserQuestion`
    /// tool call.
    pub fn elicitation_broker(&self) -> &Arc<ElicitationBroker> {
        &self.elicitation
    }

    /// Subscribes to live agent events and V4 topic frames.
    pub fn subscribe_updates(&self, listener: AgentRuntimeUpdateListener) -> u64 {
        let id = self.next_listener_id.fetch_add(1, Ordering::SeqCst);
        lock_unpoisoned(&self.listeners).insert(id, listener);
        id
    }

    pub fn unsubscribe_updates(&self, id: u64) {
        lock_unpoisoned(&self.listeners).remove(&id);
    }

    pub async fn conversation_snapshot(&self, session_id: &str) -> Option<ConversationSnapshot> {
        self.v4.snapshot(session_id).await
    }

    pub async fn sessions_index_snapshot(
        &self,
        workspace_key: &str,
    ) -> Option<SessionsIndexSnapshot> {
        self.v4.sessions_index_snapshot(workspace_key).await
    }

    /// Injects a host-originated subagent lifecycle event (`subagent_spawned`,
    /// `subagent_stopped`, `subagent_message`) into the session's V4
    /// projection, notifies live listeners, and flushes the resident parent
    /// session's conversation / sessions-index subscriptions.
    pub(crate) async fn emit_subagent_event(
        &self,
        session_id: &str,
        turn_id: Option<&str>,
        trace_id: &str,
        event_type: SessionEventType,
        payload: &Value,
    ) -> Result<AgentSessionEvent, CoreError> {
        let session_id = session_id.trim();
        if session_id.is_empty() {
            return Err(CoreError::configuration(
                "subagent event requires a non-empty session id",
            ));
        }
        let sequence_number = self
            .v4
            .snapshot(session_id)
            .await
            .map(|snapshot| snapshot.seq.max(0).saturating_add(1))
            .unwrap_or(1);
        let turn_id = normalize_optional_identifier(turn_id);
        let trace_id = {
            let trimmed = trace_id.trim();
            if trimmed.is_empty() {
                "subagent".to_string()
            } else {
                trimmed.to_string()
            }
        };
        let agent_event = AgentSessionEvent::from_payload(
            session_id.to_string(),
            turn_id,
            event_type,
            trace_id,
            sequence_number as u64,
            Utc::now(),
            payload,
        );
        let v4_event = convert_with_sequence(&agent_event, sequence_number);
        self.v4
            .ingest_event_auto(v4_event)
            .await
            .map_err(|error| CoreError::unknown(format!("V4 projection ingest failed: {error}")))?;
        self.notify_update(AgentRuntimeUpdate::AgentEvent(agent_event.clone()));
        let details = {
            let sessions = lock_unpoisoned(&self.sessions);
            sessions
                .get(session_id)
                .and_then(|state| lock_unpoisoned(&state.details).clone())
        };
        if let Some(details) = details {
            if let Some(RuntimeFrame::Conversation(frame)) =
                self.v4.flush(&details.conversation_subscription_id)
            {
                frame.validate().map_err(|error| {
                    CoreError::unknown(format!("invalid V4 conversation frame: {error}"))
                })?;
                self.notify_update(AgentRuntimeUpdate::ConversationFrame(Box::new(frame)));
            }
            if let Some(RuntimeFrame::SessionsIndex(frame)) =
                self.v4.flush(&details.sessions_index_subscription_id)
            {
                frame.validate().map_err(|error| {
                    CoreError::unknown(format!("invalid V4 sessions-index frame: {error}"))
                })?;
                self.notify_update(AgentRuntimeUpdate::SessionsIndexFrame(Box::new(frame)));
            }
        }
        Ok(agent_event)
    }

    /// Requests cancellation of the running subagent (foreground or
    /// background) identified by both `task_id` and `execution_id`.
    ///
    /// Returns `false` when no matching running entry exists (unknown, already
    /// settled, or mismatched pair). When `true`, waits up to 5 seconds for
    /// the child's settlement task to emit `subagent_stopped` and release the
    /// registry entry before returning; the child may still be unwinding if
    /// the bound expires. Repeated calls are idempotent (`false` after
    /// settlement).
    pub async fn stop_subagent(&self, task_id: &str, execution_id: &str) -> bool {
        let Some(settled) = self
            .subagent_registry
            .cancel_and_watch(task_id, execution_id)
        else {
            return false;
        };
        wait_for_settlement(settled).await;
        true
    }

    /// Lists subagent tasks (running entries plus bounded terminal history),
    /// optionally restricted to the session tree rooted at `session_id`.
    /// `None` lists every known task in this runtime.
    pub fn list_subagents(&self, session_id: Option<&str>) -> Vec<SubagentTaskInfo> {
        self.subagent_registry.list_tasks(session_id)
    }

    /// Lists background subagent tasks for `session_id` (same session-tree
    /// filter and running + terminal history semantics as
    /// [`Self::list_subagents`]).
    pub fn list_background_tasks(&self, session_id: Option<&str>) -> Vec<SubagentTaskInfo> {
        self.subagent_registry.list_background_tasks(session_id)
    }

    /// Requests cancellation of every running subagent related to
    /// `session_id` (the session as a child subagent, its direct children and
    /// all nested descendants). Returns the number of cancelled entries.
    /// Settlement (`subagent_stopped`) is emitted asynchronously by each
    /// subagent's settlement task.
    pub fn cancel_subagents_for_session(&self, session_id: &str) -> usize {
        self.subagent_registry.request_cancel_by_session(session_id)
    }

    /// `agentAlwaysBackgroundEnabled` snapshot for `session_id`.
    ///
    /// `HostSubagentPort::launch` uses this to force child sessions into the
    /// background even when the model requested the foreground. Unknown
    /// sessions use the schema default (`true`); a session that never ran a
    /// turn yet therefore already follows the default.
    pub fn session_agent_always_background(&self, session_id: &str) -> bool {
        self.preferences.agent_always_background(session_id.trim())
    }

    /// Session runtime preference snapshot, when the session has been
    /// activated (`None` before its first turn).
    pub fn session_runtime_preferences(
        &self,
        session_id: &str,
    ) -> Option<SessionRuntimePreferences> {
        self.preferences.snapshot(session_id.trim())
    }

    /// Model tokens `session_id` has consumed across turns in this host
    /// process (advisory total-token reminder ledger). Zero for a session that
    /// has not completed a turn yet.
    pub fn session_total_tokens_used(&self, session_id: &str) -> u64 {
        lock_unpoisoned(&self.session_tokens_used)
            .get(session_id.trim())
            .copied()
            .unwrap_or(0)
    }

    fn record_session_tokens_used(&self, session_id: &str, tokens: u64) {
        if tokens == 0 {
            return;
        }
        let mut used = lock_unpoisoned(&self.session_tokens_used);
        let entry = used.entry(session_id.trim().to_string()).or_insert(0);
        *entry = entry.saturating_add(tokens);
    }

    /// Normalized workspace path and identity bound to a resident session
    /// (used by `HostSubagentPort` so child sessions share the parent's
    /// workspace key).
    pub(crate) fn session_workspace_binding(
        &self,
        session_id: &str,
    ) -> Option<(PathBuf, Option<String>)> {
        let session_id = session_id.trim();
        if session_id.is_empty() {
            return None;
        }
        let sessions = lock_unpoisoned(&self.sessions);
        let state = sessions.get(session_id)?;
        let details = lock_unpoisoned(&state.details);
        details.as_ref().map(|details| {
            (
                details.workspace_path.clone(),
                details.workspace_identity.clone(),
            )
        })
    }

    /// Releases resident host session bookkeeping for sessions whose workspace
    /// lies under `directory`.
    ///
    /// Idle sessions are removed and their conversation subscription is
    /// unsubscribed from the shared V4 runtime; sessions with an in-flight
    /// turn (turn lock held) are reported as busy and remain resident.
    /// Returns `(released, busy)` session ids in sorted order.
    pub fn release_sessions_under(&self, directory: &str) -> (Vec<String>, Vec<String>) {
        let directory_path = Path::new(directory);
        let mut released = Vec::new();
        let mut busy = Vec::new();
        let mut subscriptions = Vec::new();
        let mut released_workspaces = HashMap::new();
        {
            let mut sessions = lock_unpoisoned(&self.sessions);
            let mut remove_ids = Vec::new();
            for (session_id, state) in sessions.iter() {
                let Some(details) = lock_unpoisoned(&state.details).clone() else {
                    continue;
                };
                if !witcode_worktrees::is_path_inside(directory_path, &details.workspace_path) {
                    continue;
                }
                if let Ok(_turn_guard) = state.turn_lock.try_lock() {
                    state.released.store(true, Ordering::SeqCst);
                    released.push(session_id.clone());
                    remove_ids.push(session_id.clone());
                    released_workspaces.insert(session_id.clone(), details.workspace_key.clone());
                    subscriptions.push((
                        session_id.clone(),
                        details.conversation_subscription_id.clone(),
                    ));
                } else {
                    busy.push(session_id.clone());
                }
            }
            for session_id in &remove_ids {
                sessions.remove(session_id);
            }
        }
        for (session_id, subscription_id) in &subscriptions {
            self.v4
                .unsubscribe(&conversation_topic(session_id), subscription_id, None);
        }
        // Cancel and clean up subagents related to released sessions before
        // detaching their subscriptions (removed entries are settled so
        // `stop_subagent` waiters observe completion).
        for session_id in &released {
            self.subagent_registry.request_cancel_by_session(session_id);
        }
        if !released.is_empty() {
            self.subagent_registry.remove_for_sessions(&released);
        }
        for session_id in &released {
            self.elicitation.cancel_session(session_id);
            self.session_liveness.mark_closed(session_id);
            if let Some(app_tools) = self.app_tools.get() {
                app_tools.backend().clear_session(session_id);
            }
            lock_unpoisoned(&self.session_modes).remove(session_id);
            lock_unpoisoned(&self.session_tokens_used).remove(session_id);
            self.preferences.forget_session(session_id);
            cleanup_session_artifacts(
                &self.paths.data_root_dir(),
                released_workspaces.get(session_id).map(String::as_str),
                session_id,
            );
        }
        released.sort();
        self.dispose_node_repl_for_released_sessions(&released);
        busy.sort();
        (released, busy)
    }

    /// Synchronously cleans up one session's host bookkeeping (non-release
    /// close/delete paths): session state / V4 conversation subscription,
    /// elicitation, session liveness, exposed App-Provided Tools definitions,
    /// shared session-mode state, managed topic artifacts and Node REPL worker.
    ///
    /// Returns `true` when resident session bookkeeping existed. Idempotent; a
    /// session with an in-flight turn has its bookkeeping retired immediately
    /// (the running turn keeps its local handles and cannot resurrect it).
    ///
    /// Cross-crate gaps intentionally left to the session/plugin-ui services:
    /// pending App-Tool calls in `PluginUiAppToolsService` and session rows
    /// owned by `WitCodeSessionService` must be cleared through their own
    /// service APIs when a session is closed without `release_sessions_under`.
    pub fn close_session(&self, session_id: &str) -> bool {
        let session_id = session_id.trim();
        if session_id.is_empty() {
            return false;
        }
        let mut subscription_id: Option<String> = None;
        let mut workspace_key: Option<String> = None;
        let removed = {
            let mut sessions = lock_unpoisoned(&self.sessions);
            match sessions.remove(session_id) {
                Some(state) => {
                    state.released.store(true, Ordering::SeqCst);
                    if let Some(details) = lock_unpoisoned(&state.details).take() {
                        subscription_id = Some(details.conversation_subscription_id);
                        workspace_key = Some(details.workspace_key);
                    }
                    true
                }
                None => false,
            }
        };
        if let Some(subscription_id) = subscription_id {
            self.v4
                .unsubscribe(&conversation_topic(session_id), &subscription_id, None);
        }
        self.elicitation.cancel_session(session_id);
        self.session_liveness.mark_closed(session_id);
        if let Some(app_tools) = self.app_tools.get() {
            app_tools.backend().clear_session(session_id);
        }
        lock_unpoisoned(&self.session_modes).remove(session_id);
        lock_unpoisoned(&self.session_tokens_used).remove(session_id);
        self.preferences.forget_session(session_id);
        cleanup_session_artifacts(
            &self.paths.data_root_dir(),
            workspace_key.as_deref(),
            session_id,
        );
        // Cancel running subagents and drop their registry entries/scopes so
        // a closed session leaves no ghost `Running` subagents behind.
        self.subagent_registry.request_cancel_by_session(session_id);
        self.subagent_registry
            .remove_for_sessions(&[session_id.to_string()]);
        self.dispose_node_repl_for_released_sessions(&[session_id.to_string()]);
        removed
    }

    /// Disposes Node REPL workers for released sessions without blocking this
    /// synchronous release path. When no Tokio runtime is available (unusual
    /// for callers of `release_sessions_under`) the session idle timeout still
    /// reaps the worker later.
    fn dispose_node_repl_for_released_sessions(&self, released: &[String]) {
        let Some(lifecycle) = self.node_repl_lifecycle.get() else {
            return;
        };
        if released.is_empty() {
            return;
        }
        let Ok(handle) = tokio::runtime::Handle::try_current() else {
            tracing::warn!(
                sessions = released.len(),
                "no Tokio runtime context to dispose released node_repl workers; relying on idle reaping"
            );
            return;
        };
        let lifecycle = Arc::clone(lifecycle);
        let session_ids = released.to_vec();
        handle.spawn(async move {
            for session_id in session_ids {
                lifecycle.dispose_session(&session_id).await;
            }
        });
    }

    /// Waits until every queued mode-persistence job has finished, so the V4
    /// snapshot / session service state observed at the end of the turn
    /// reflects the latest `EnterPlanMode` / `ExitPlanMode` transition.
    async fn flush_mode_persistence(&self) {
        self.mode_persistence.flush().await;
    }

    /// Returns the per-session shared session-mode state, creating it (with
    /// the persistence callback) on first use.
    fn session_mode_state_for(
        &self,
        session_id: &str,
        workspace_path: &str,
        workspace_identity: Option<&str>,
        initial_mode: ToolsCollaborationMode,
    ) -> Arc<HostSessionModeState> {
        let mut modes = lock_unpoisoned(&self.session_modes);
        if let Some(state) = modes.get(session_id) {
            return Arc::clone(state);
        }
        let session_service = self.session_service.clone();
        let v4 = Arc::clone(&self.v4);
        let queue = Arc::clone(&self.mode_persistence);
        let session_id_owned = session_id.to_string();
        let workspace_path_owned = workspace_path.to_string();
        let workspace_identity_owned = workspace_identity.map(str::to_string);
        let state = Arc::new(HostSessionModeState::with_on_change(
            initial_mode,
            Arc::new(move |mode| {
                // The callback is invoked synchronously from inside a tool
                // handler while the runtime owns the turn; enqueue is
                // non-blocking and the FIFO worker persists asynchronously.
                queue.enqueue(ModePersistenceJob {
                    session_service: session_service.clone(),
                    v4: Arc::clone(&v4),
                    session_id: session_id_owned.clone(),
                    workspace_path: workspace_path_owned.clone(),
                    workspace_identity: workspace_identity_owned.clone(),
                    mode,
                });
            }),
        ));
        modes.insert(session_id.to_string(), Arc::clone(&state));
        state
    }

    /// Runs one idle-time (off-peak) task turn. Forces `off_peak_turn = true`
    /// regardless of how `request` was built, so tools that must not run from
    /// an off-peak source fail closed. Production off-peak executors must call
    /// this entry point instead of [`Self::run_turn`].
    pub async fn run_off_peak_turn(
        &self,
        mut request: AgentTurnRequest,
    ) -> Result<AgentTurnResult, CoreError> {
        request.off_peak_turn = true;
        self.run_turn(request).await
    }

    /// Returns the current session state together with its held turn guard.
    /// A session released concurrently by [`Self::release_sessions_under`] is
    /// replaced with a fresh state instead of running against unsubscribed
    /// bookkeeping.
    async fn locked_session_state(
        &self,
        session_id: &str,
    ) -> (Arc<SessionState>, tokio::sync::OwnedMutexGuard<()>) {
        loop {
            let state = self.session_state(session_id);
            let guard = state.turn_lock.clone().lock_owned().await;
            if !state.released.load(Ordering::SeqCst) {
                return (state, guard);
            }
        }
    }

    /// Prepares a V4 session + conversation/sessions-index subscriptions so a
    /// caller can observe live updates before running a turn.
    pub async fn open_session(
        &self,
        workspace_path: PathBuf,
        workspace_identity: Option<&str>,
        session_id: &str,
        mode: CollaborationMode,
    ) -> Result<AgentSessionInfo, CoreError> {
        let session_id = session_id.trim().to_string();
        let workspace_path = normalize_workspace_path(&workspace_path);
        let workspace_identity = normalize_workspace_identity(workspace_identity);
        let workspace_key = workspace_key_for(&workspace_path, workspace_identity);
        validate_session_inputs(&workspace_path, &session_id, &workspace_key)?;
        let (state, _guard) = self.locked_session_state(&session_id).await;
        let details = self
            .ensure_session_locked(
                &state,
                &session_id,
                &workspace_key,
                &workspace_path,
                workspace_identity,
                None,
                mode,
                None,
            )
            .await?;
        let snapshot = self.v4.snapshot(&session_id).await.ok_or_else(|| {
            CoreError::unknown(format!("V4 session `{session_id}` is missing after ensure"))
        })?;
        Ok(AgentSessionInfo {
            conversation_topic: conversation_topic(&session_id),
            conversation_subscription_id: details.conversation_subscription_id,
            sessions_index_topic: sessions_index_topic(&workspace_key),
            sessions_index_subscription_id: details.sessions_index_subscription_id,
            workspace_key: workspace_key.clone(),
            workspace_path,
            session_id,
            snapshot_seq: snapshot.seq,
        })
    }

    /// Runs one complete user turn and returns the agent outcome, V4 events,
    /// topic frames and persisted history count.
    pub async fn run_turn(&self, request: AgentTurnRequest) -> Result<AgentTurnResult, CoreError> {
        let session_id = request.session_id.trim().to_string();
        let subagent_mirror = request.subagent_mirror.clone();
        let workspace_path = normalize_workspace_path(&request.workspace_path);
        let workspace_identity =
            normalize_workspace_identity(request.workspace_identity.as_deref()).map(str::to_string);
        let workspace_key = workspace_key_for(&workspace_path, workspace_identity.as_deref());
        validate_session_inputs(&workspace_path, &session_id, &workspace_key)?;
        let request_tool_scope =
            ToolScope::from_lists(request.allowed_tools.as_deref(), &request.disallowed_tools);
        // Register/activate the session's message participant before the
        // provider wrapper can drain messages; the guard marks the turn
        // inactive on every exit path (including dropped turn futures).
        let _subagent_participant_guard = self
            .subagent_registry
            .begin_turn_participant(&session_id)
            .map(|_| ActiveTurnParticipantGuard {
                registry: Arc::clone(&self.subagent_registry),
                session_id: session_id.clone(),
            });
        // G8 Q5-1b: trusted browser route identity for this turn. The
        // workspace key is the same normalized key used for session/workspace
        // binding (W11 trim semantics); remote session and window label come
        // from host bindings, never from model tool input.
        let browser_trusted_window_label = request
            .browser_trusted_window_label
            .as_deref()
            .and_then(HostBrowserRouteContext::normalize_value)
            .or_else(|| self.browser_trusted_window_label.get().cloned());
        let browser_route = HostBrowserRouteContext::new(workspace_key.clone())
            .with_remote_session_id(request.browser_remote_session_id.as_deref())
            .with_trusted_window_label(browser_trusted_window_label.as_deref());

        let provider_request = AgentProviderRequest {
            session_id: session_id.clone(),
            workspace_path: workspace_path.clone(),
            provider_id: request
                .model
                .as_ref()
                .map(|model| model.provider_id.clone()),
            model_id: request.model.as_ref().map(|model| model.model_id.clone()),
        };
        let resolved = self.resolver.resolve(&provider_request).await?;
        let model_ref = AgentModelRef {
            provider_id: resolved.provider_id.clone(),
            model_id: resolved.model_id.clone(),
        };

        let (session_state, _guard) = self.locked_session_state(&session_id).await;
        // Declared after the turn lock so the cleanup runs while this turn
        // still owns the session (reverse drop order).
        let _elicitation_guard = ElicitationTurnGuard {
            broker: Arc::clone(&self.elicitation),
            session_id: session_id.clone(),
        };
        let _subagent_elicitation_guard =
            subagent_mirror
                .as_ref()
                .map(|context| SubagentElicitationGuard {
                    broker: Arc::clone(&self.elicitation),
                    session_id: context.root_session_id.clone(),
                    tool_call_id_prefix: context.tool_call_id_prefix(),
                });
        // Expose the turn's tool scope to nested subagent reservations while
        // the turn runs; the guard clears it on every exit path (including a
        // dropped turn future).
        self.subagent_registry
            .set_active_scope(&session_id, request_tool_scope.clone());
        let _subagent_scope_guard = ActiveToolScopeGuard {
            registry: Arc::clone(&self.subagent_registry),
            session_id: session_id.clone(),
        };
        // Expose the turn's explicit budget/timeout to nested subagent
        // reservations while the turn runs; the guard clears it on every exit
        // path (including a dropped turn future) so sessions never leak
        // budgets across turns.
        self.subagent_registry.set_active_budget(
            &session_id,
            ActiveTurnBudget {
                max_total_tokens: request.max_total_tokens,
                timeout_ms: request.timeout_ms,
            },
        );
        let _subagent_budget_guard = ActiveTurnBudgetGuard {
            registry: Arc::clone(&self.subagent_registry),
            session_id: session_id.clone(),
        };
        let details = self
            .ensure_session_locked(
                &session_state,
                &session_id,
                &workspace_key,
                &workspace_path,
                workspace_identity.as_deref(),
                request.parent_session_id.as_deref(),
                request.mode,
                Some(&model_ref),
            )
            .await?;

        // First activation in this process snapshots the Agent behaviour
        // settings; later turns of the same session keep that snapshot. Child
        // subagent sessions inherit their parent's snapshot. `replyLanguage`
        // is read fresh for every turn so changing the setting applies to
        // existing sessions on their next turn as well.
        let runtime_preferences = self
            .preferences
            .preferences_for(&session_id, request.parent_session_id.as_deref())
            .await;
        let reply_language = self
            .preferences
            .reply_language_for(&session_id, request.parent_session_id.as_deref())
            .await;

        let workspace_path_string = workspace_path.to_string_lossy().to_string();
        if self.session_service.is_none() {
            self.store
                .register_session(&session_id, &workspace_path_string)?;
        }
        let snapshot_before = self.v4.snapshot(&session_id).await.ok_or_else(|| {
            CoreError::unknown(format!("V4 session `{session_id}` is missing after ensure"))
        })?;
        let requested_tools_mode = convert_mode(request.mode);
        let snapshot_tools_mode = parse_tools_mode(&snapshot_before.config.mode);
        // A turn started by an explicit V4 submission (`sendText` /
        // `createSession.firstInput` carries the UI command id) must honor the
        // submitted mode even when the V4 snapshot still holds the stale mode
        // from draft prewarm: `sendText` does not mutate the snapshot before
        // the turn starts. Direct host turns (tools / legacy / automation)
        // keep the snapshot authoritative (W3-c stale-request protection).
        let explicit_tools_mode = request.source_command_id.is_some();
        let initial_tools_mode = if explicit_tools_mode {
            requested_tools_mode
        } else {
            snapshot_tools_mode.unwrap_or(requested_tools_mode)
        };
        let snapshot_plan_enabled = snapshot_before.config.plan_enabled;
        let effective_plan_enabled = if explicit_tools_mode {
            initial_tools_mode == ToolsCollaborationMode::Plan
        } else {
            snapshot_plan_enabled.unwrap_or(initial_tools_mode == ToolsCollaborationMode::Plan)
        };
        let snapshot_effective_plan = snapshot_plan_enabled
            .unwrap_or(snapshot_tools_mode == Some(ToolsCollaborationMode::Plan));

        // Real built-in tools + real permission engine + injected broker.
        // `AskUserQuestion` resolves its answers through the shared
        // elicitation broker; background tasks share the runtime-wide
        // registry; MCP tools (when a runtime is attached) are merged into the
        // same registry and keep `needs_approval = true`. Ports without a real
        // host backend stay unset (fail-closed).
        let turn_broker: Arc<dyn PermissionBroker> = match &subagent_mirror {
            Some(context) => Arc::new(SubagentInteractionBroker::new(
                Arc::clone(&self.broker),
                context.clone(),
            )),
            None => Arc::clone(&self.broker),
        };
        let mut backend =
            ToolsBackend::with_broker_and_timeout(turn_broker, self.permission_timeout_ms)
                .with_preinstalled_environment(Arc::clone(&self.environment.preinstalled));
        let ask_user_question: Arc<dyn AskUserQuestionPort> = match &subagent_mirror {
            Some(context) => Arc::new(SubagentElicitationPort::new(
                Arc::clone(&self.elicitation),
                context.clone(),
            )),
            None => self.elicitation.clone(),
        };
        let web_search_aggregate = self.web_search_aggregate_config_snapshot().await;
        let mut tool_ports = ToolPorts {
            web_search_aggregate: Some(web_search_aggregate),
            ask_user_question: Some(ask_user_question),
            background_tasks: Some(Arc::clone(&self.background_tasks)),
            ..ToolPorts::default()
        };
        if let Some(catalog) = self.model_catalog.get() {
            tool_ports.model_catalog = Some(Arc::clone(catalog));
        }
        let overrides = self.tool_port_overrides.get();
        // G6: per-turn trusted intent store (an attached `session_store`
        // override replaces it) + managed topic resource port / channel reply.
        let session_store: Arc<dyn SessionStorePort> =
            match overrides.and_then(|overrides| overrides.session_store.get()) {
                Some(store) => Arc::clone(store),
                None => Arc::new(HostSessionStorePort::for_turn(
                    session_id.clone(),
                    request.source_command_id.clone(),
                    request.bot_group_source.as_ref(),
                )),
            };
        backend = backend.with_session_store(Arc::clone(&session_store));
        if let Some(bots) = self.bots.get() {
            tool_ports.topic_resource = Some(Arc::new(HostTopicResourcePort::new(
                Arc::clone(bots),
                self.paths.data_root_dir(),
                workspace_path_string.clone(),
                workspace_identity.clone(),
            )));
            tool_ports.channel_reply = Some(Arc::new(HostChannelReplyPort::new(
                Arc::clone(bots),
                workspace_path_string.clone(),
                workspace_identity.clone(),
                Arc::clone(&session_store),
            )));
        }
        // G12 Tier 1 host-internal ports.
        if let Some(off_peak) = self.off_peak_service.get() {
            tool_ports.off_peak = Some(Arc::new(HostOffPeakPort::new(
                Arc::clone(off_peak),
                workspace_path_string.clone(),
                workspace_identity.clone(),
            )));
        }
        if let Some(web_search) = self.web_search_backend() {
            tool_ports.web_search = Some(web_search);
        }
        // G3: exposed App-Provided Tools for this session.
        if let Some(app_tools) = self.app_tools.get() {
            backend = backend.with_app_tools(Arc::clone(app_tools));
        }
        if let Some(mcp) = self.mcp.get() {
            match mcp
                .ensure_workspace_with_identity(&workspace_path, workspace_identity.as_deref())
                .await
            {
                Ok(handle) => {
                    backend = backend.with_mcp_bridge(&handle.bridge);
                    tool_ports.mcp_server_wait = Some(Arc::new(HostMcpServerWaitPort::new(
                        Arc::clone(mcp),
                        workspace_path.clone(),
                        workspace_identity.clone(),
                    )));
                    tool_ports.tool_search = Some(Arc::new(HostToolSearchPort::new(
                        Arc::clone(mcp),
                        workspace_path.clone(),
                        workspace_identity.clone(),
                    )));
                }
                Err(error) => {
                    tracing::warn!(
                        workspace = %workspace_path.display(),
                        %error,
                        "MCP runtime unavailable for this turn; MCP tools are not exposed"
                    );
                }
            }
        }
        if let Some(overrides) = overrides {
            overrides.apply_to(&mut tool_ports);
        }
        // G3/W3: per-session shared session-mode port. The V4 snapshot mode is
        // authoritative; successful EnterPlanMode/ExitPlanMode transitions
        // persist back to the session service / V4 and the outer approval gate
        // reads the live port mode (see ToolsApprovalGate).
        let overridden_session_mode = overrides
            .and_then(|overrides| overrides.session_mode.get())
            .cloned();
        // The submitted V4 mode also becomes the authoritative session mode:
        // persist it (session service + V4 snapshot / DB) when the snapshot
        // still carries a stale mode or plan flag. The FIFO job is flushed at
        // turn end so tool EnterPlanMode/ExitPlanMode transitions still win.
        if explicit_tools_mode && overridden_session_mode.is_none() {
            let stale_mode = snapshot_tools_mode != Some(initial_tools_mode);
            let stale_plan = snapshot_effective_plan != effective_plan_enabled;
            if stale_mode || stale_plan {
                self.mode_persistence.enqueue(ModePersistenceJob {
                    session_service: self.session_service.clone(),
                    v4: Arc::clone(&self.v4),
                    session_id: session_id.clone(),
                    workspace_path: workspace_path_string.clone(),
                    workspace_identity: workspace_identity.clone(),
                    mode: initial_tools_mode,
                });
            }
        }
        let (session_mode_port, tools_mode, effective_plan_enabled): (
            Arc<dyn SessionModePort>,
            ToolsCollaborationMode,
            bool,
        ) = match overridden_session_mode {
            Some(port) => {
                let mode = port.get_mode();
                let plan = port
                    .is_plan_enabled()
                    .unwrap_or(mode == ToolsCollaborationMode::Plan);
                (port, mode, plan)
            }
            None => {
                let state = self.session_mode_state_for(
                    &session_id,
                    &workspace_path_string,
                    workspace_identity.as_deref(),
                    initial_tools_mode,
                );
                state.sync_authoritative_mode(initial_tools_mode, Some(effective_plan_enabled));
                let mode = state.get_mode();
                let port: Arc<dyn SessionModePort> = state;
                (port, mode, effective_plan_enabled)
            }
        };
        backend = backend
            .with_session_mode_port(session_mode_port)
            .with_turn_runtime(
                request.runtime_scope,
                request.automation_id.clone(),
                request.automation_turn,
                request.off_peak_turn,
            )
            .with_tool_scope(request_tool_scope)
            .with_browser_route(browser_route)
            .with_defer_mcp_tools(runtime_preferences.tool_search_mode.defers_mcp_tools())
            .with_native_search_enhancements(runtime_preferences.native_search_enhancements);
        let backend = Arc::new(backend.with_tool_ports(tool_ports));
        let tools: Arc<dyn ToolExecutor> = Arc::new(backend.tool_adapter(
            workspace_path.clone(),
            workspace_path.clone(),
            session_id.clone(),
            tools_mode,
        ));
        let approval: Arc<dyn ApprovalGate> = Arc::new(backend.approval_gate(
            workspace_path.clone(),
            workspace_path.clone(),
            tools_mode,
        ));

        let (event_tx, mut event_rx) = mpsc::unbounded_channel::<AgentSessionEvent>();
        let event_sink: Arc<dyn EventSink> = Arc::new(ChannelEventSink { sender: event_tx });
        let context_store: Arc<dyn ContextStore> = self.store.clone();

        let config = AgentConfig {
            session_id: session_id.clone(),
            provider_id: resolved.provider_id.clone(),
            model_id: resolved.model_id.clone(),
            max_steps: request.max_steps.unwrap_or(self.max_steps),
            max_total_tokens: request.max_total_tokens,
            model_retry: self.model_retry.clone(),
            permission_mode: agent_mode_from_tools(tools_mode),
            plan_enabled: Some(effective_plan_enabled),
            context: ContextBuilderConfig {
                working_directory: workspace_path_string,
                custom_system_prompt: request.system_prompt.clone(),
                total_tokens_reminder: runtime_preferences.total_tokens_reminder,
                reply_language,
                ..ContextBuilderConfig::default()
            },
            announce_context: false,
            total_tokens_reminder: runtime_preferences.total_tokens_reminder,
            // Usage is accounted per session (child sessions included, never
            // rolled up into the parent): the reminder only subtracts what
            // this session consumed in this process. A restart starts over.
            total_tokens_used: Some(self.session_total_tokens_used(&session_id)),
            ..AgentConfig::default()
        };
        // Automatic (pre-request) compaction runs against the same frozen
        // provider/model as the turn.
        let compactor: Arc<dyn ContextCompactor> = Arc::new(HostContextCompactor::new(
            Arc::clone(&resolved.provider),
            resolved.provider_id.clone(),
            resolved.model_id.clone(),
        ));
        let provider: Arc<dyn ModelProvider> = Arc::new(SubagentMessageDeliveryProvider::new(
            Arc::clone(&resolved.provider),
            Arc::clone(&self.subagent_registry),
            Arc::clone(&self.store),
        ));
        let runtime = AgentRuntime::new(
            AgentRuntimeDeps {
                provider,
                tools,
                approval,
                event_sink,
                store: Some(context_store),
                compactor: Some(compactor),
            },
            config,
        );

        let cancel = request.cancel.clone().unwrap_or_default();
        let turn_request = TurnRequest::new(request.input.clone())
            .with_attachments(request.attachments.clone())
            .with_cancel(cancel);

        let selection_json = json!({
            "providerId": resolved.provider_id,
            "modelId": resolved.model_id,
        });
        // Only a validated bot-group source paired with a trusted
        // `sourceCommandId` is projected into `turn_started.intent` (the
        // per-turn session store rejects `(None, Some(source))` fail-closed,
        // so the projection must match).
        let validated_bot_group_source = request
            .source_command_id
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .and(request.bot_group_source.as_ref())
            .and_then(|raw| {
                let source: witcode_v4::model::BotGroupInputSource =
                    serde_json::from_value(raw.clone()).ok()?;
                source.validate().ok()?;
                Some(raw.clone())
            });
        let mut bridge = AgentEventBridge::for_turn_with_intent(
            snapshot_before.seq,
            tools_mode.as_str(),
            effective_plan_enabled,
            Some(selection_json),
            request.source_command_id.as_deref(),
            validated_bot_group_source,
        );
        let mut collected = CollectedTurn::default();
        let mut pump_error: Option<CoreError> = None;

        let turn_future = runtime.run_turn(turn_request);
        tokio::pin!(turn_future);
        let mut events_open = true;
        let turn_result: Result<TurnOutcome, CoreError> = loop {
            tokio::select! {
                biased;
                event = event_rx.recv(), if events_open => {
                    match event {
                        Some(event) => {
                            if pump_error.is_none() {
                                if let Err(error) = self
                                    .process_agent_event(
                                        event,
                                        &mut bridge,
                                        &details,
                                        &mut collected,
                                        subagent_mirror.as_ref(),
                                    )
                                    .await
                                {
                                    pump_error = Some(error);
                                }
                            }
                        }
                        None => {
                            events_open = false;
                        }
                    }
                }
                result = &mut turn_future => {
                    break result;
                }
            }
        };
        while let Ok(event) = event_rx.try_recv() {
            if pump_error.is_some() {
                break;
            }
            if let Err(error) = self
                .process_agent_event(
                    event,
                    &mut bridge,
                    &details,
                    &mut collected,
                    subagent_mirror.as_ref(),
                )
                .await
            {
                pump_error = Some(error);
            }
        }
        // Flush any EnterPlanMode/ExitPlanMode transition persistence before
        // returning (success or failure) so the authoritative session state,
        // V4 snapshot and UI always agree with the last transition.
        self.flush_mode_persistence().await;
        if let Some(error) = pump_error {
            return Err(error);
        }
        let outcome = turn_result?;

        // Accumulate this turn's consumption into the session's own ledger
        // (also for child subagent sessions, which carry a distinct id).
        self.record_session_tokens_used(&session_id, outcome.usage_total_tokens);

        let snapshot = self.v4.snapshot(&session_id).await;
        let sessions_index_snapshot = self.v4.sessions_index_snapshot(&workspace_key).await;
        let persisted_messages = self.store.message_count(&session_id)?;
        if let Some(details) = lock_unpoisoned(&session_state.details).as_mut() {
            details.turns_completed = details.turns_completed.saturating_add(1);
        }

        Ok(AgentTurnResult {
            session_id,
            workspace_key,
            turn_id: outcome.turn_id.clone(),
            trace_id: outcome.trace_id.clone(),
            outcome,
            agent_events: collected.agent_events,
            v4_events: collected.v4_events,
            conversation_frames: collected.conversation_frames,
            sessions_index_frames: collected.sessions_index_frames,
            snapshot,
            sessions_index_snapshot,
            persisted_messages,
        })
    }

    /// Resolves (and validates) the provider/model a manual compaction would
    /// use, without running it. Used to fail a V4 `compact` command with
    /// `modelUnavailable` before it is acknowledged.
    pub async fn resolve_model(
        &self,
        workspace_path: &Path,
        session_id: &str,
        model: Option<&AgentModelRef>,
    ) -> Result<AgentModelRef, CoreError> {
        let provider_request = AgentProviderRequest {
            session_id: session_id.trim().to_string(),
            workspace_path: workspace_path.to_path_buf(),
            provider_id: model.map(|model| model.provider_id.clone()),
            model_id: model.map(|model| model.model_id.clone()),
        };
        let resolved = self.resolver.resolve(&provider_request).await?;
        Ok(AgentModelRef {
            provider_id: resolved.provider_id,
            model_id: resolved.model_id,
        })
    }

    /// Runs one standalone (manual `/compact`) compaction against the real
    /// summary model and streams the `compact_*` lifecycle through the V4
    /// projection.
    ///
    /// The session turn lock serializes this against turns; callers that must
    /// reject a busy session (V4 `compact`, `compactSession`) check their own
    /// active-turn bookkeeping before awaiting this entry point.
    pub async fn run_compact(
        &self,
        request: AgentCompactRequest,
    ) -> Result<AgentCompactResult, CoreError> {
        let session_id = request.session_id.trim().to_string();
        let workspace_path = normalize_workspace_path(&request.workspace_path);
        let workspace_identity =
            normalize_workspace_identity(request.workspace_identity.as_deref()).map(str::to_string);
        let workspace_key = workspace_key_for(&workspace_path, workspace_identity.as_deref());
        validate_session_inputs(&workspace_path, &session_id, &workspace_key)?;

        let provider_request = AgentProviderRequest {
            session_id: session_id.clone(),
            workspace_path: workspace_path.clone(),
            provider_id: request
                .model
                .as_ref()
                .map(|model| model.provider_id.clone()),
            model_id: request.model.as_ref().map(|model| model.model_id.clone()),
        };
        let resolved = self.resolver.resolve(&provider_request).await?;
        let model_ref = AgentModelRef {
            provider_id: resolved.provider_id.clone(),
            model_id: resolved.model_id.clone(),
        };

        let (session_state, _guard) = self.locked_session_state(&session_id).await;
        let details = self
            .ensure_session_locked(
                &session_state,
                &session_id,
                &workspace_key,
                &workspace_path,
                workspace_identity.as_deref(),
                None,
                request.mode,
                Some(&model_ref),
            )
            .await?;

        let workspace_path_string = workspace_path.to_string_lossy().to_string();
        if self.session_service.is_none() {
            self.store
                .register_session(&session_id, &workspace_path_string)?;
        }
        let snapshot_before = self.v4.snapshot(&session_id).await.ok_or_else(|| {
            CoreError::unknown(format!("V4 session `{session_id}` is missing after ensure"))
        })?;

        let (event_tx, mut event_rx) = mpsc::unbounded_channel::<AgentSessionEvent>();
        let event_sink: Arc<dyn EventSink> = Arc::new(ChannelEventSink { sender: event_tx });
        let context_store: Arc<dyn ContextStore> = self.store.clone();
        let config = AgentConfig {
            session_id: session_id.clone(),
            provider_id: resolved.provider_id.clone(),
            model_id: resolved.model_id.clone(),
            max_steps: 1,
            model_retry: self.model_retry.clone(),
            permission_mode: request.mode,
            plan_enabled: Some(request.mode == CollaborationMode::Plan),
            context: ContextBuilderConfig {
                working_directory: workspace_path_string,
                ..ContextBuilderConfig::default()
            },
            announce_context: false,
            ..AgentConfig::default()
        };
        let compactor: Arc<dyn ContextCompactor> = Arc::new(HostContextCompactor::new(
            Arc::clone(&resolved.provider),
            resolved.provider_id.clone(),
            resolved.model_id.clone(),
        ));
        let runtime = AgentRuntime::new(
            AgentRuntimeDeps {
                provider: resolved.provider,
                tools: Arc::new(NoToolExecutor),
                approval: Arc::new(DenyAllApprovalGate),
                event_sink,
                store: Some(context_store),
                compactor: Some(compactor),
            },
            config,
        );

        let cancel = request.cancel.clone().unwrap_or_default();
        let mut bridge = AgentEventBridge::after_snapshot(snapshot_before.seq);
        let mut collected = CollectedTurn::default();
        let mut pump_error: Option<CoreError> = None;

        let compact_future = runtime.compact_now(request.custom_instructions.clone(), cancel);
        tokio::pin!(compact_future);
        let mut events_open = true;
        let compact_result: Result<CompactionOutcome, CoreError> = loop {
            tokio::select! {
                biased;
                event = event_rx.recv(), if events_open => {
                    match event {
                        Some(event) => {
                            if pump_error.is_none() {
                                if let Err(error) = self
                                    .process_agent_event(
                                        event,
                                        &mut bridge,
                                        &details,
                                        &mut collected,
                                        None,
                                    )
                                    .await
                                {
                                    pump_error = Some(error);
                                }
                            }
                        }
                        None => {
                            events_open = false;
                        }
                    }
                }
                result = &mut compact_future => {
                    break result;
                }
            }
        };
        while let Ok(event) = event_rx.try_recv() {
            if pump_error.is_some() {
                break;
            }
            if let Err(error) = self
                .process_agent_event(event, &mut bridge, &details, &mut collected, None)
                .await
            {
                pump_error = Some(error);
            }
        }
        if let Some(error) = pump_error {
            return Err(error);
        }
        let outcome = compact_result?;

        let snapshot = self.v4.snapshot(&session_id).await;
        let sessions_index_snapshot = self.v4.sessions_index_snapshot(&workspace_key).await;
        let persisted_messages = self.store.message_count(&session_id)?;

        Ok(AgentCompactResult {
            session_id,
            workspace_key,
            provider_id: model_ref.provider_id,
            model_id: model_ref.model_id,
            outcome,
            agent_events: collected.agent_events,
            v4_events: collected.v4_events,
            conversation_frames: collected.conversation_frames,
            sessions_index_frames: collected.sessions_index_frames,
            snapshot,
            sessions_index_snapshot,
            persisted_messages,
        })
    }

    fn session_state(&self, session_id: &str) -> Arc<SessionState> {
        let mut sessions = lock_unpoisoned(&self.sessions);
        if let Some(state) = sessions.get(session_id) {
            return Arc::clone(state);
        }
        let state = Arc::new(SessionState {
            turn_lock: Arc::new(tokio::sync::Mutex::new(())),
            details: Mutex::new(None),
            released: AtomicBool::new(false),
        });
        sessions.insert(session_id.to_string(), Arc::clone(&state));
        state
    }

    #[allow(clippy::too_many_arguments)]
    async fn ensure_session_locked(
        &self,
        state: &SessionState,
        session_id: &str,
        workspace_key: &str,
        workspace_path: &Path,
        workspace_identity: Option<&str>,
        parent_session_id: Option<&str>,
        mode: CollaborationMode,
        model: Option<&AgentModelRef>,
    ) -> Result<SessionDetails, CoreError> {
        {
            let guard = lock_unpoisoned(&state.details);
            if let Some(details) = guard.as_ref() {
                if details.workspace_key == workspace_key
                    && details.workspace_path == workspace_path
                {
                    return Ok(details.clone());
                }
                return Err(CoreError::invalid_input(format!(
                    "session `{session_id}` is already bound to workspace `{}` (requested `{workspace_key}`)",
                    details.workspace_key
                )));
            }
        }

        if let Some(session_service) = &self.session_service {
            // 唯一创建权威：完整 SQLite 行 / entries / runtime meta / session.created
            // 事件由 `WitCodeSessionService::ensure_session_for_turn` 负责，调用方跳过
            // legacy `register_session` 残缺行写入。
            let model_selection = model.map(|model| {
                json!({
                    "providerId": model.provider_id,
                    "modelId": model.model_id,
                })
            });
            let ensured = session_service
                .ensure_session_for_turn(EnsureSessionRequest {
                    workspace_path: normalize_workspace_path(workspace_path)
                        .to_string_lossy()
                        .to_string(),
                    workspace_identity: normalize_workspace_identity(workspace_identity)
                        .map(str::to_string),
                    session_id: session_id.to_string(),
                    mode: mode.as_str().to_string(),
                    model: model_selection,
                    parent_session_id: normalize_optional_identifier(parent_session_id),
                    trace_id: None,
                })
                .await
                .map_err(map_session_service_error)?;
            if ensured.session_id != session_id {
                return Err(CoreError::unknown(format!(
                    "session ensure returned `{}` for requested `{session_id}`",
                    ensured.session_id
                )));
            }
            self.v4.ensure_workspace(workspace_key);
        } else {
            // Legacy fallback（无 session authority 的直接构造/测试路径）。
            self.v4.ensure_workspace(workspace_key);
            if self.v4.snapshot(session_id).await.is_none() {
                let mut config = serde_json::Map::new();
                config.insert("mode".to_string(), Value::String(mode.as_str().to_string()));
                config.insert(
                    "planEnabled".to_string(),
                    Value::Bool(mode == CollaborationMode::Plan),
                );
                if let Some(model) = model {
                    config.insert(
                        "modelSelection".to_string(),
                        json!({
                            "providerId": model.provider_id,
                            "modelId": model.model_id,
                        }),
                    );
                }
                let payload = json!({
                    "sessionId": session_id,
                    "workspaceId": workspace_key,
                    "cwd": normalize_workspace_path(workspace_path).to_string_lossy().to_string(),
                    "config": Value::Object(config),
                });
                let envelope = create_host_command_envelope(HostCommandEnvelopeInput::new(
                    "createSession",
                    payload,
                    None,
                ))
                .map_err(|error| {
                    CoreError::configuration(format!(
                        "failed to build V4 createSession command: {}",
                        error.message()
                    ))
                })?;
                let ack = self.v4.dispatch_command(envelope).await;
                if !matches!(
                    ack.status,
                    CommandAckStatus::Accepted
                        | CommandAckStatus::Duplicate
                        | CommandAckStatus::Noop
                ) {
                    return Err(CoreError::configuration(format!(
                        "V4 createSession for `{session_id}` was rejected: status={:?} reason={:?} message={:?}",
                        ack.status, ack.reason_code, ack.message
                    )));
                }
                if self.v4.snapshot(session_id).await.is_none() {
                    return Err(CoreError::unknown(format!(
                        "V4 session `{session_id}` was not created"
                    )));
                }
            }
        }

        let subscribed = self
            .v4
            .subscribe_conversation(
                ConversationSubscribeRequest::new(
                    session_id,
                    format!("witcode-host-agent:{session_id}"),
                )
                .with_profile(DeliveryProfileName::Continuous),
            )
            .await
            .map_err(|error| {
                CoreError::unknown(format!(
                    "V4 conversation subscription failed for `{session_id}`: {error}"
                ))
            })?;
        let conversation_subscription_id = subscribed.ack.subscription_id;
        let sessions_index_subscription_id = self.ensure_workspace_index(workspace_key).await?;

        let details = SessionDetails {
            workspace_key: workspace_key.to_string(),
            workspace_path: normalize_workspace_path(workspace_path),
            workspace_identity: normalize_workspace_identity(workspace_identity)
                .map(str::to_string),
            conversation_subscription_id,
            sessions_index_subscription_id,
            turns_completed: 0,
        };
        *lock_unpoisoned(&state.details) = Some(details.clone());
        self.session_liveness.mark_alive(session_id);
        Ok(details)
    }

    async fn ensure_workspace_index(&self, workspace_key: &str) -> Result<String, CoreError> {
        if let Some(id) = lock_unpoisoned(&self.workspace_indices)
            .get(workspace_key)
            .cloned()
        {
            return Ok(id);
        }
        let _guard = self.workspace_subscribe_lock.lock().await;
        if let Some(id) = lock_unpoisoned(&self.workspace_indices)
            .get(workspace_key)
            .cloned()
        {
            return Ok(id);
        }
        self.v4.ensure_workspace(workspace_key);
        let params = V4ConversationSubscribeParams {
            topic: sessions_index_topic(workspace_key),
            base: None,
            retry_initialization: None,
            visibility: None,
            additional_directories: None,
            connection_id: format!("witcode-host-agent-index:{workspace_key}"),
            client_mode: ClientMode::DesktopContinuous,
            workspace: None,
            legacy_task_ids: None,
            worktree_session_ids: None,
            resume_thought_level: None,
            workflow_run_deltas: None,
            plugin_discovery_ui: None,
            history_first: None,
        };
        let subscribed = self.v4.subscribe_topic(&params).await.map_err(|error| {
            CoreError::unknown(format!(
                "V4 sessions-index subscription failed for `{workspace_key}`: {error}"
            ))
        })?;
        let RuntimeSubscribeResult::SessionsIndex(index) = subscribed else {
            return Err(CoreError::unknown(format!(
                "V4 subscribe for sessions-index topic returned an unexpected result for `{workspace_key}`"
            )));
        };
        let subscription_id = index.ack.subscription_id;
        lock_unpoisoned(&self.workspace_indices)
            .insert(workspace_key.to_string(), subscription_id.clone());
        Ok(subscription_id)
    }

    /// Mirrors `AskUserQuestion` permission requests into the elicitation
    /// broker before the event is projected, so the renderer interaction and
    /// the task snapshot can never observe a request the broker has not
    /// registered yet.
    fn register_elicitation_pending(
        &self,
        event: &AgentSessionEvent,
        subagent_mirror: Option<&SubagentMirrorContext>,
    ) {
        if event.event_type != SessionEventType::PermissionRequested {
            return;
        }
        let payload = &event.payload;
        let Some(tool_name) = payload.get("toolName").and_then(Value::as_str) else {
            return;
        };
        if !is_ask_user_question_tool(tool_name) {
            return;
        }
        let tool_call_id = payload
            .get("toolCallId")
            .and_then(Value::as_str)
            .unwrap_or_default();
        if tool_call_id.trim().is_empty() {
            return;
        }
        let request_id = payload
            .get("requestId")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let questions = payload
            .get("input")
            .and_then(|input| input.get("questions"))
            .cloned()
            .unwrap_or(Value::Null);
        match subagent_mirror {
            Some(context) => {
                // Child AskUserQuestion slots live on the root session under
                // the namespaced tool call id so the mirrored parent
                // interaction and the child tool wait on the exact same key.
                let namespaced = namespaced_tool_call_id(&context.agent_id, tool_call_id.trim());
                self.elicitation.register_pending(
                    &context.root_session_id,
                    request_id,
                    &namespaced,
                    &questions,
                );
            }
            None => {
                self.elicitation.register_pending(
                    &event.session_id,
                    request_id,
                    tool_call_id,
                    &questions,
                );
            }
        }
    }

    async fn mirror_subagent_interaction_event(
        &self,
        context: &SubagentMirrorContext,
        agent_event: &AgentSessionEvent,
        converted_payload: &Value,
    ) -> Result<(), CoreError> {
        let payload = mirror_subagent_interaction_payload(
            context,
            agent_event.event_type,
            converted_payload,
            agent_event.turn_id.as_deref(),
        )
        .ok_or_else(|| {
            CoreError::unknown(format!(
                "failed to build mirrored subagent interaction payload for {}",
                agent_event.event_type.as_str()
            ))
        })?;
        self.emit_subagent_event(
            &context.root_session_id,
            context.parent_turn_id.as_deref(),
            &agent_event.trace_id,
            agent_event.event_type,
            &payload,
        )
        .await?;
        Ok(())
    }

    /// Emits mirrored `permission_denied` events for any pending interaction
    /// still attributed to `context.agent_id` in the root V4 projection, so a
    /// subagent that ends (or is stopped/cancelled) never leaves a ghost
    /// pending dialog in the parent UI. Idempotent.
    pub(crate) async fn cleanup_mirrored_interactions(
        &self,
        context: &SubagentMirrorContext,
        trace_id: &str,
    ) {
        let Some(snapshot) = self.v4.snapshot(&context.root_session_id).await else {
            return;
        };
        let prefix = context.tool_call_id_prefix();
        let pending: Vec<(String, String)> = snapshot
            .pending_interactions
            .iter()
            .filter_map(|interaction| {
                let (tool_call_id, tool_name, origin) = match &interaction.payload {
                    witcode_v4::snapshot::InteractionPayload::Permission(payload) => (
                        Some(payload.tool_call_id.clone()),
                        payload.tool_name.clone(),
                        payload.origin.as_ref(),
                    ),
                    witcode_v4::snapshot::InteractionPayload::UserInput(payload) => (
                        payload.tool_call_id.clone(),
                        payload.tool_name.clone().unwrap_or_default(),
                        payload.origin.as_ref(),
                    ),
                    _ => return None,
                };
                let origin = origin?;
                if origin.kind != witcode_v4::model::InteractionOriginKind::Subagent
                    || origin.agent_id != context.agent_id
                {
                    return None;
                }
                let tool_call_id = tool_call_id?;
                if !tool_call_id.starts_with(&prefix) {
                    return None;
                }
                let tool_name = if tool_name.trim().is_empty() {
                    "AskUserQuestion".to_string()
                } else {
                    tool_name
                };
                Some((tool_call_id, tool_name))
            })
            .collect();
        for (tool_call_id, tool_name) in pending {
            let payload = mirrored_cleanup_denied_payload(
                context,
                &tool_call_id,
                &tool_name,
                SUBAGENT_INTERACTION_CLEANUP_REASON,
            );
            if let Err(error) = self
                .emit_subagent_event(
                    &context.root_session_id,
                    context.parent_turn_id.as_deref(),
                    trace_id,
                    SessionEventType::PermissionDenied,
                    &payload,
                )
                .await
            {
                tracing::warn!(
                    agent_id = %context.agent_id,
                    tool_call_id = %tool_call_id,
                    message = %error.message,
                    "failed to settle leftover mirrored subagent interaction"
                );
            }
        }
    }

    async fn process_agent_event(
        &self,
        agent_event: AgentSessionEvent,
        bridge: &mut AgentEventBridge,
        details: &SessionDetails,
        collected: &mut CollectedTurn,
        subagent_mirror: Option<&SubagentMirrorContext>,
    ) -> Result<(), CoreError> {
        self.register_elicitation_pending(&agent_event, subagent_mirror);
        let v4_event = bridge.convert(&agent_event);
        self.v4
            .ingest_event(v4_event.clone())
            .await
            .map_err(|error| CoreError::unknown(format!("V4 projection ingest failed: {error}")))?;
        if let Some(context) = subagent_mirror {
            if matches!(
                agent_event.event_type,
                SessionEventType::PermissionRequested
                    | SessionEventType::PermissionResolved
                    | SessionEventType::PermissionDenied
            ) {
                self.mirror_subagent_interaction_event(context, &agent_event, &v4_event.payload)
                    .await?;
            }
        }
        collected.agent_events.push(agent_event.clone());
        collected.v4_events.push(v4_event);
        self.notify_update(AgentRuntimeUpdate::AgentEvent(agent_event));

        if let Some(RuntimeFrame::Conversation(frame)) =
            self.v4.flush(&details.conversation_subscription_id)
        {
            frame.validate().map_err(|error| {
                CoreError::unknown(format!("invalid V4 conversation frame: {error}"))
            })?;
            collected.conversation_frames.push(frame.clone());
            self.notify_update(AgentRuntimeUpdate::ConversationFrame(Box::new(frame)));
        }
        if let Some(RuntimeFrame::SessionsIndex(frame)) =
            self.v4.flush(&details.sessions_index_subscription_id)
        {
            frame.validate().map_err(|error| {
                CoreError::unknown(format!("invalid V4 sessions-index frame: {error}"))
            })?;
            collected.sessions_index_frames.push(frame.clone());
            self.notify_update(AgentRuntimeUpdate::SessionsIndexFrame(Box::new(frame)));
        }
        Ok(())
    }

    fn notify_update(&self, update: AgentRuntimeUpdate) {
        let listeners: Vec<AgentRuntimeUpdateListener> =
            lock_unpoisoned(&self.listeners).values().cloned().collect();
        for listener in listeners {
            listener(&update);
        }
    }
}

async fn run_mode_persistence_job(job: ModePersistenceJob) {
    if let Some(service) = &job.session_service {
        let mut params = json!({
            "workspacePath": job.workspace_path,
            "sessionId": job.session_id,
            "mode": job.mode.as_str(),
        });
        if let Some(identity) = &job.workspace_identity {
            params["workspaceIdentity"] = Value::String(identity.clone());
        }
        if let Err(error) = service.set_mode(&params).await {
            let message = error.message();
            tracing::warn!(
                session_id = %job.session_id,
                mode = %job.mode.as_str(),
                %message,
                "failed to persist session mode change through the WitCode session service"
            );
        }
    } else if let Err(error) =
        persist_v4_mode_legacy(&job.v4, &job.session_id, job.mode.as_str()).await
    {
        tracing::warn!(
            session_id = %job.session_id,
            mode = %job.mode.as_str(),
            %error,
            "failed to persist session mode change to V4"
        );
    }
}

/// Legacy path (no `WitCodeSessionService` authority): CAS-retries V4
/// `switchCollaborationMode` so the snapshot config mode and
/// `session_mode_changed` stream event stay in sync with the host state.
async fn persist_v4_mode_legacy(
    v4: &InMemoryRuntime,
    session_id: &str,
    mode: &str,
) -> Result<(), String> {
    let mut base_revision = v4
        .snapshot(session_id)
        .await
        .map(|snapshot| snapshot.revision)
        .unwrap_or(0);
    for _ in 0..4 {
        let envelope = create_host_command_envelope(
            HostCommandEnvelopeInput::new(
                "switchCollaborationMode",
                json!({ "mode": mode }),
                Some(session_id.to_string()),
            )
            .with_base_revision(base_revision)
            .with_command_id(format!(
                "host-session-mode-{}",
                uuid::Uuid::new_v4().simple()
            )),
        )
        .map_err(|error| error.message().to_string())?;
        let ack = v4.dispatch_command(envelope).await;
        match ack.status {
            CommandAckStatus::Accepted | CommandAckStatus::Duplicate | CommandAckStatus::Noop => {
                return Ok(())
            }
            CommandAckStatus::Stale => {
                base_revision = ack.revision_at_decision;
            }
            _ => {
                return Err(format!(
                    "switchCollaborationMode rejected: status={:?} reason={:?} message={:?}",
                    ack.status, ack.reason_code, ack.message
                ))
            }
        }
    }
    Err("switchCollaborationMode remained stale after retries".to_string())
}

pub(crate) fn parse_tools_mode(mode: &str) -> Option<ToolsCollaborationMode> {
    let normalized = mode.trim().to_ascii_lowercase();
    match normalized.as_str() {
        "plan" | "read-only" | "read_only" => Some(ToolsCollaborationMode::Plan),
        "build" | "default" | "acceptedits" | "accept_edits" | "accept-edits" | "autoedit"
        | "auto_edit" | "auto-edit" => Some(ToolsCollaborationMode::Build),
        "edit" => Some(ToolsCollaborationMode::Edit),
        // Full-access aliases used by the desktop / legacy / protocol adapters
        // must never silently degrade to Build (which asks before writes).
        "yolo" | "full-access" | "full_access" | "fullaccess" | "agent-full-access"
        | "agent_full_access" | "agentfullaccess" | "bypasspermissions" | "bypass_permissions"
        | "bypass-permissions" | "dontask" | "dont_ask" | "dont-ask" | "full-auto"
        | "full_auto" | "fullauto" => Some(ToolsCollaborationMode::Yolo),
        "guarded" => Some(ToolsCollaborationMode::Guarded),
        "auto" => Some(ToolsCollaborationMode::Auto),
        _ => None,
    }
}

pub(crate) fn agent_mode_from_tools(mode: ToolsCollaborationMode) -> CollaborationMode {
    match mode {
        ToolsCollaborationMode::Plan => CollaborationMode::Plan,
        ToolsCollaborationMode::Build => CollaborationMode::Build,
        ToolsCollaborationMode::Edit => CollaborationMode::Edit,
        ToolsCollaborationMode::Yolo => CollaborationMode::Yolo,
        ToolsCollaborationMode::Guarded => CollaborationMode::Guarded,
        ToolsCollaborationMode::Auto => CollaborationMode::Auto,
    }
}

fn normalize_workspace_path(path: &Path) -> PathBuf {
    let text = path.to_string_lossy();
    let trimmed = text.trim();
    if trimmed == text {
        path.to_path_buf()
    } else {
        PathBuf::from(trimmed)
    }
}

fn normalize_workspace_identity(identity: Option<&str>) -> Option<&str> {
    identity.map(str::trim).filter(|value| !value.is_empty())
}

fn normalize_optional_identifier(value: Option<&str>) -> Option<String> {
    value
        .map(str::trim)
        .filter(|trimmed| !trimmed.is_empty())
        .map(str::to_string)
}

/// Maps a `WitCodeSessionService` / `witcode_rpc` error into the agent runtime's
/// `CoreError`, preserving invalid-argument (`-32602`) and not-found (`-32004`)
/// classification.
fn map_session_service_error(error: witcode_rpc::Error) -> CoreError {
    let message = error.message();
    let code = error
        .as_rpc()
        .and_then(|rpc| rpc.code.as_ref())
        .and_then(|code| match code {
            witcode_rpc::serialization::Value::Int(value) => Some(*value),
            witcode_rpc::serialization::Value::Float(value) if value.fract() == 0.0 => {
                Some(*value as i32)
            }
            witcode_rpc::serialization::Value::String(text) => text.parse::<i32>().ok(),
            _ => None,
        });
    match code {
        Some(-32602) => CoreError::invalid_input(message),
        Some(-32004) => CoreError::new(
            witcode_agent::error::CoreErrorType::SessionNotFound,
            message,
        ),
        _ => CoreError::configuration(message),
    }
}

fn workspace_key_for(workspace_path: &Path, identity: Option<&str>) -> String {
    match normalize_workspace_identity(identity) {
        Some(identity) => identity.to_string(),
        None => normalize_workspace_path(workspace_path)
            .to_string_lossy()
            .to_string(),
    }
}

fn validate_session_inputs(
    workspace_path: &Path,
    session_id: &str,
    workspace_key: &str,
) -> Result<(), CoreError> {
    if session_id.trim().is_empty() {
        return Err(CoreError::invalid_input(
            "session_id must be a non-empty string",
        ));
    }
    if workspace_path.to_string_lossy().trim().is_empty() {
        return Err(CoreError::invalid_input("workspace_path must be non-empty"));
    }
    if workspace_key.trim().is_empty() {
        return Err(CoreError::invalid_input(
            "workspace identity/path must be non-empty",
        ));
    }
    Ok(())
}

fn lock_unpoisoned<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_tools_mode_normalizes_full_access_and_legacy_aliases() {
        for alias in [
            "yolo",
            "full-access",
            "full_access",
            "fullAccess",
            "agent-full-access",
            "agent_full_access",
            "bypassPermissions",
            "dontAsk",
            "full-auto",
            " FULL-ACCESS ",
        ] {
            assert_eq!(
                parse_tools_mode(alias),
                Some(ToolsCollaborationMode::Yolo),
                "alias {alias}"
            );
        }
        for alias in ["build", "default", "acceptEdits", "autoEdit"] {
            assert_eq!(
                parse_tools_mode(alias),
                Some(ToolsCollaborationMode::Build),
                "alias {alias}"
            );
        }
        for alias in ["plan", "read-only", "read_only"] {
            assert_eq!(
                parse_tools_mode(alias),
                Some(ToolsCollaborationMode::Plan),
                "alias {alias}"
            );
        }
        assert_eq!(parse_tools_mode("edit"), Some(ToolsCollaborationMode::Edit));
        assert_eq!(
            parse_tools_mode("guarded"),
            Some(ToolsCollaborationMode::Guarded)
        );
        assert_eq!(parse_tools_mode("auto"), Some(ToolsCollaborationMode::Auto));
        assert_eq!(parse_tools_mode("unknown-mode"), None);
    }
}
