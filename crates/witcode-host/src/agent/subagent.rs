//! Production `SubagentPort` implementation for the native host.
//!
//! [`HostSubagentPort`] wires the `Agent` / `Task` tools to real child sessions
//! of [`WorkspaceAgentRuntime`]:
//!
//! - Foreground launch awaits the child turn and returns the final report as
//!   the Agent tool result.
//! - Background launch (`run_in_background = true`) reserves the child,
//!   registers its message participant and returns an `async_launched` tool
//!   value with `agentId` / `taskId` / `executionId` / `childSessionId`
//!   immediately; the child turn then runs in a detached Tokio task. Each
//!   background settlement emits exactly one `subagent_stopped` event (status
//!   and bounded summary) and queues one parent-session `<task-notification>`
//!   model notice for the parent's next model call.
//! - Definitions come from the real [`SubagentsService`] (built-in / user /
//!   workspace / plugin agents), resolved by case-insensitive name and then id.
//! - Child tool scope = parent scope ∩ definition scope, with `Agent`/`Task`
//!   removed at the nesting-depth limit. Out-of-scope tools are blocked as
//!   `tool_not_found` before approval.
//! - Child turns run in a real child session (`parent_session_id` persisted
//!   through `WitCodeSessionService`) with `RuntimeScope::Subagent`.
//! - `subagent_spawned` / `subagent_stopped` events are ingested into the V4
//!   projection of the parent session; a spawned settlement task guarantees
//!   exactly one `subagent_stopped` event on success, failure, cancellation or
//!   dropped caller futures.
//! - `SendMessage` is wired to the in-process [`SubagentMessageBroker`]:
//!   running parent/child participants are registered with generation and
//!   task/execution identities, `send_message` validates addressing/session/
//!   authorization, deduplicates by a stable message id and atomically assigns
//!   sequence numbers. Queued envelopes are drained into the receiver's real
//!   model context before its next provider call (see runtime provider
//!   wrapper); termination settles participant state so later sends fail
//!   closed.
//! - [`SubagentRegistry`] tracks running and terminal background task state
//!   per session for host-side list/stop control. Background children are
//!   independent of the parent turn's cancellation token (parent turn ending
//!   or being dropped does not cancel them); explicit stop, session cancel and
//!   session close/release cancel them through the registry token.
//! - The production registry is durable (`subagent_store`): reservations are
//!   written to `{appConfigDir}/subagents/tasks.json` before a child starts and
//!   terminal outcomes update the same record. On host startup the registry
//!   loads prior history and explicitly settles records left `running` by a
//!   previous process as `interrupted` (never `running`, never fabricated as
//!   `completed`, no automatic resume); stale undelivered notifications are
//!   dropped. Corrupt or unreadable stores fail closed on startup.
//!
//! - Child approvals and `AskUserQuestion` interactions are routed to the
//!   root session and mirrored into its V4 projection via the
//!   [`crate::agent::subagent_interaction`] module, with strict payload
//!   whitelisting and settlement cleanup.
//!
//! Remaining advanced SPEC §8.2 items (budgets, ...) are NOT implemented here.

use std::collections::{HashMap, HashSet, VecDeque};
use std::path::PathBuf;
use std::sync::{Arc, Mutex, MutexGuard, Weak};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use tokio::sync::{oneshot, watch};

use witcode_agent::cancel::CancelToken as AgentCancelToken;
use witcode_agent::events::SessionEventType;
use witcode_agent::turn::TurnResultType;
use witcode_agent::types::CollaborationMode;
use witcode_assets::{AgentSummary, AgentsListResult, SubagentsListParams, SubagentsService};
use witcode_tools::{
    CancelToken as ToolsCancelToken, CoreError, RuntimeScope, SubagentLaunchRequest, SubagentPort,
    ToolContext,
};
use witcode_v4::snapshot::ConversationSnapshot;

use crate::agent::runtime::{
    agent_mode_from_tools, parse_tools_mode, AgentModelRef, AgentTurnRequest, WorkspaceAgentRuntime,
};
use crate::agent::subagent_interaction::SubagentMirrorContext;
use crate::agent::subagent_message::{
    new_envelope, AgentAddress, AgentMessageEnvelope, AgentPayload, AgentPayloadKind,
    DeliveryClass, DeliveryPoint, MessageAck, MessagePart, Participant, ParticipantState,
    RejectReason, SubagentMessageBroker,
};
use crate::agent::subagent_output::{
    subagent_output_file_text, write_subagent_output_artifacts, SubagentRunMetadata,
    SUBAGENT_OUTPUT_METADATA_SCHEMA_VERSION,
};
use crate::agent::subagent_report::{
    truncate_middle_for_model, SubagentReport, SUBAGENT_MODEL_OUTPUT_MAX_CHARS,
    SUBAGENT_PARTIAL_OUTPUT_NOTE,
};
use crate::agent::subagent_store::{SubagentStoreError, SubagentTaskStore};
use crate::agent::tools::ToolScope;

/// Default maximum subagent nesting depth (root = depth 0, first child = 1).
pub const DEFAULT_SUBAGENT_MAX_DEPTH: u32 = 3;
/// Default maximum concurrently running subagents per root session.
pub const DEFAULT_SUBAGENT_MAX_PER_SESSION: usize = 20;
/// Maximum character length of the `summary` carried by `subagent_stopped`.
pub const SUBAGENT_STOPPED_SUMMARY_MAX_CHARS: usize = 500;
/// Stable error code for generic subagent failures (foreground tool error and
/// `subagent_stopped.payload.errorCode`).
pub const SUBAGENT_FAILED_ERROR_CODE: &str = "subagent_failed";
/// Maximum number of terminal subagent task records retained for host-side
/// list queries (oldest records roll off).
pub const DEFAULT_SUBAGENT_HISTORY_CAPACITY: usize = 200;
/// Maximum number of undelivered background completion notifications retained
/// per parent session (oldest notices roll off and are logged).
pub const DEFAULT_BACKGROUND_NOTIFICATION_LIMIT: usize = 128;
/// Explicit host-level token budget applied to every subagent when neither
/// the definition nor the parent turn declares a stricter one. Never infinite.
pub const DEFAULT_SUBAGENT_MAX_TOKENS: u64 = 200_000;
/// Upper bound a timed-out subagent turn is allowed to unwind after its
/// cancellation token is triggered, before the turn future is dropped.
pub const SUBAGENT_TIMEOUT_GRACE_MS: u64 = 2_000;
/// Upper bound [`WorkspaceAgentRuntime::stop_subagent`] waits for the child's
/// settlement task to emit `subagent_stopped` and release the registry entry.
const STOP_SETTLE_WAIT_TIMEOUT: Duration = Duration::from_secs(5);

/// Explicit budget/timeout declared by a running turn for nested subagent
/// launches. Missing fields mean the turn declared no extra constraint; the
/// host default (`DEFAULT_SUBAGENT_MAX_TOKENS`) still bounds every child.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ActiveTurnBudget {
    pub max_total_tokens: Option<u64>,
    pub timeout_ms: Option<u64>,
}

/// Structured initial context injected into a subagent's first user message
/// (SPEC §10.5).
///
/// The brief carries only the launching call's declared fields and the
/// effective budget. It never contains parent conversation history, tool
/// output, environment data or credentials.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SubagentBrief {
    /// The original task text (the launching call's `prompt`).
    pub objective: String,
    pub deliverables: Vec<String>,
    pub constraints: Vec<String>,
    pub side_effect_declaration: Option<String>,
    pub artifact_refs: Vec<String>,
    pub definition_of_done: Option<String>,
    pub report_format: Option<String>,
}

impl SubagentBrief {
    /// Builds the brief from the launch request (structured fields only).
    pub fn from_launch_request(request: &SubagentLaunchRequest) -> Self {
        Self {
            objective: request.prompt.clone(),
            deliverables: request.deliverables.clone(),
            constraints: request.constraints.clone(),
            side_effect_declaration: request.side_effect_declaration.clone(),
            artifact_refs: request.artifact_refs.clone(),
            definition_of_done: request.definition_of_done.clone(),
            report_format: request.report_format.clone(),
        }
    }
}

fn push_brief_list(out: &mut String, heading: &str, items: &[String]) {
    out.push_str(heading);
    out.push('\n');
    let mut wrote = false;
    for item in items.iter().filter(|item| !item.trim().is_empty()) {
        out.push_str("- ");
        out.push_str(item);
        out.push('\n');
        wrote = true;
    }
    if !wrote {
        out.push_str("none declared\n");
    }
}

fn push_brief_text(out: &mut String, heading: &str, value: Option<&str>) {
    out.push_str(heading);
    out.push('\n');
    match value.filter(|value| !value.trim().is_empty()) {
        Some(value) => {
            out.push_str(value);
            out.push('\n');
        }
        None => out.push_str("none declared\n"),
    }
}

/// Renders the deterministic `SubagentBrief` block in the fixed SPEC §10.5
/// field order: objective, deliverables, constraints, side_effect_declaration,
/// artifact_refs, definition_of_done, report_format, budget.
///
/// Absent fields are rendered as `none declared`; the budget mirrors the
/// `subagent_spawned.payload.budget` map (`maxTokens` always, `maxTurns` /
/// `timeoutMs` only when effective). The output contains no generated ids,
/// timestamps or other mutable state, so identical inputs render identical
/// bytes.
pub fn render_subagent_brief(
    brief: &SubagentBrief,
    budget: &serde_json::Map<String, Value>,
) -> String {
    let mut out = String::new();
    out.push_str("## Subagent Brief\n");
    out.push_str("### Objective\n");
    if brief.objective.is_empty() {
        out.push_str("none declared\n");
    } else {
        out.push_str(&brief.objective);
        out.push('\n');
    }
    push_brief_list(&mut out, "### Deliverables", &brief.deliverables);
    push_brief_list(&mut out, "### Constraints", &brief.constraints);
    push_brief_text(
        &mut out,
        "### Side Effect Declaration",
        brief.side_effect_declaration.as_deref(),
    );
    push_brief_list(&mut out, "### Artifact Refs", &brief.artifact_refs);
    push_brief_text(
        &mut out,
        "### Definition of Done",
        brief.definition_of_done.as_deref(),
    );
    push_brief_text(
        &mut out,
        "### Report Format",
        brief.report_format.as_deref(),
    );
    out.push_str("### Budget\n");
    let mut budget_lines = 0usize;
    for key in ["maxTokens", "maxTurns", "timeoutMs"] {
        if let Some(value) = budget.get(key) {
            out.push_str(key);
            out.push_str(": ");
            out.push_str(&value.to_string());
            out.push('\n');
            budget_lines += 1;
        }
    }
    if budget_lines == 0 {
        out.push_str("none declared\n");
    }
    out
}

/// Full child-turn prompt: the structured brief first, then the untouched
/// original task text under an explicit `## Task` separator.
pub fn subagent_turn_prompt(
    brief: &SubagentBrief,
    budget: &serde_json::Map<String, Value>,
) -> String {
    let mut prompt = render_subagent_brief(brief, budget);
    prompt.push_str("\n## Task\n\n");
    prompt.push_str(&brief.objective);
    prompt
}

/// Lifecycle status of a subagent task recorded by [`SubagentRegistry`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SubagentTaskStatus {
    Running,
    Completed,
    Cancelled,
    Failed,
    /// A task that was still `running` when the host process stopped. It is
    /// settled explicitly on restart and never resumed automatically.
    Interrupted,
}

impl SubagentTaskStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Running => "running",
            Self::Completed => "completed",
            Self::Cancelled => "cancelled",
            Self::Failed => "failed",
            Self::Interrupted => "interrupted",
        }
    }

    pub fn is_running(self) -> bool {
        self == Self::Running
    }
}

/// Outcome of loading the durable task registry at host startup.
///
/// Exposed through [`SubagentRegistry::recovery_report`] so callers can log
/// or assert exactly what survived a restart and what was settled/dropped.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SubagentRecoveryReport {
    /// Terminal task records loaded from durable storage (including tasks
    /// that were interrupted by this restart).
    pub loaded_tasks: usize,
    /// Previously-running tasks explicitly settled as `interrupted`.
    pub interrupted_tasks: Vec<SubagentTaskInfo>,
    /// Oldest terminal records dropped because history exceeded capacity.
    pub dropped_overflow: usize,
    /// Stale undelivered background notifications discarded on restart.
    /// Notifications are never persisted, so a restarted host can never
    /// replay a prior process's notices into a new turn.
    pub cleared_notifications: usize,
}

/// Host-side snapshot of one running or recently settled subagent task.
///
/// Returned by [`SubagentRegistry::list_tasks`] and
/// [`WorkspaceAgentRuntime::list_subagents`]; plain serializable data for
/// diagnostics, host control planes and tests.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SubagentTaskInfo {
    pub agent_id: String,
    pub task_id: String,
    pub execution_id: String,
    pub parent_session_id: String,
    pub child_session_id: String,
    pub root_session_id: String,
    pub agent_type: String,
    pub description: String,
    pub status: SubagentTaskStatus,
    pub background: bool,
    pub depth: u32,
    pub started_at_ms: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ended_at_ms: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_tool_call_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub summary: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub total_duration_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub total_tokens: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub total_tool_use_count: Option<u32>,
    /// Spawn generation assigned when the child participant was registered
    /// (SPEC §8.3). `None` only for records reserved before the generation was
    /// known (and for legacy on-disk records written by older builds).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub generation: Option<u64>,
}

/// Terminal notification queued for a parent session when a background
/// subagent completes, fails or is stopped. Drained into the parent's next
/// model call by the runtime provider wrapper.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BackgroundTaskNotification {
    pub agent_id: String,
    pub task_id: String,
    pub execution_id: String,
    pub child_session_id: String,
    pub parent_session_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_tool_call_id: Option<String>,
    pub agent_type: String,
    pub description: String,
    pub status: SubagentTaskStatus,
    pub summary: String,
    /// Raw/partial subagent report text (unscanned); the renderer scans and
    /// escapes it for `<result>`. `None` falls back to `summary`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub report: Option<String>,
    /// Path of the background child's output file, when known (rendered as
    /// `<output-file>`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output_file: Option<String>,
    /// Optional diagnostic error code (not rendered in the notification).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error_code: Option<String>,
    pub total_duration_ms: u64,
    pub total_tokens: u64,
    pub total_tool_use_count: u32,
    pub depth: u32,
}

/// Optional metadata used when reserving a subagent entry. `try_reserve`
/// keeps the default (foreground, no parent tool call binding) so existing
/// callers are source compatible.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SubagentReservationOptions {
    /// Whether the reserved child runs in the background.
    pub background: bool,
    /// Tool call id that launched the child (parent session), when known.
    pub parent_tool_call_id: Option<String>,
}

/// Reservation input for [`SubagentRegistry::try_reserve`].
#[derive(Debug, Clone)]
pub struct SubagentReservation {
    pub agent_id: String,
    pub task_id: String,
    pub execution_id: String,
    pub parent_session_id: String,
    pub child_session_id: String,
    pub agent_type: String,
    pub description: String,
    /// Definition tool allowlist (`None` or containing `*` = all tools).
    pub tools: Option<Vec<String>>,
    /// Definition tool denylist.
    pub disallowed_tools: Vec<String>,
    /// Cancellation token shared with the child turn's cancel bridge.
    pub cancel: ToolsCancelToken,
}

/// Result of a successful [`SubagentRegistry::try_reserve`].
#[derive(Debug, Clone)]
pub struct ReservedSubagent {
    /// Nesting depth of the reserved child (root/main session = 0).
    pub depth: u32,
    /// Root (main) session id used for per-session concurrency accounting.
    pub root_session_id: String,
    /// Effective child tool scope (parent ∩ definition, minus depth guard).
    pub tool_scope: ToolScope,
}

/// Fail-closed rejection reasons for [`SubagentRegistry::try_reserve`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SubagentRegistryError {
    DepthLimit {
        depth: u32,
        max_depth: u32,
    },
    ConcurrencyLimit {
        running: usize,
        max_per_session: usize,
    },
    /// Persisting the reservation to the durable task registry failed; the
    /// launch is rejected fail-closed (no running entry is created).
    Storage {
        message: String,
    },
}

impl SubagentRegistryError {
    /// Stable machine-readable code surfaced on the tool error.
    pub fn code(&self) -> &'static str {
        match self {
            Self::DepthLimit { .. } => "subagent_depth_limit",
            Self::ConcurrencyLimit { .. } => "subagent_concurrency_limit",
            Self::Storage { .. } => "subagent_storage_error",
        }
    }

    /// Human-readable message prefixed with the stable code.
    pub fn message(&self) -> String {
        match self {
            Self::DepthLimit { depth, max_depth } => format!(
                "subagent_depth_limit: subagent nesting depth {depth} exceeds the maximum depth {max_depth}"
            ),
            Self::ConcurrencyLimit {
                running,
                max_per_session,
            } => format!(
                "subagent_concurrency_limit: {running} running subagents reached the per-session limit of {max_per_session}"
            ),
            Self::Storage { message } => format!(
                "subagent_storage_error: could not persist subagent task record: {message}"
            ),
        }
    }
}

impl std::fmt::Display for SubagentRegistryError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&self.message())
    }
}

impl std::error::Error for SubagentRegistryError {}

struct SubagentEntry {
    agent_id: String,
    task_id: String,
    parent_session_id: String,
    child_session_id: String,
    root_session_id: String,
    agent_type: String,
    description: String,
    depth: u32,
    tool_scope: ToolScope,
    cancel: ToolsCancelToken,
    settled: watch::Sender<bool>,
    background: bool,
    parent_tool_call_id: Option<String>,
    /// Full path of this subagent's `output.txt` artifact when the computed
    /// path passed safety validation. In-memory only (not part of the durable
    /// task store schema).
    output_file: Option<String>,
    started_at_ms: i64,
    /// Spawn generation assigned by participant registration.
    generation: Option<u64>,
}

impl SubagentEntry {
    fn info(&self, execution_id: &str, status: SubagentTaskStatus) -> SubagentTaskInfo {
        SubagentTaskInfo {
            agent_id: self.agent_id.clone(),
            task_id: self.task_id.clone(),
            execution_id: execution_id.to_string(),
            parent_session_id: self.parent_session_id.clone(),
            child_session_id: self.child_session_id.clone(),
            root_session_id: self.root_session_id.clone(),
            agent_type: self.agent_type.clone(),
            description: self.description.clone(),
            status,
            background: self.background,
            depth: self.depth,
            started_at_ms: self.started_at_ms,
            ended_at_ms: None,
            parent_tool_call_id: self.parent_tool_call_id.clone(),
            summary: None,
            total_duration_ms: None,
            total_tokens: None,
            total_tool_use_count: None,
            generation: self.generation,
        }
    }
}

/// Terminal metrics used by [`SubagentRegistry::settle_task`].
#[derive(Debug, Clone)]
pub(crate) struct SubagentTaskCompletion {
    pub status: SubagentTaskStatus,
    pub summary: String,
    pub report: Option<String>,
    pub error_code: Option<String>,
    pub duration_ms: u64,
    pub total_tokens: u64,
    pub tool_call_count: u32,
}

#[derive(Debug, Clone)]
struct SessionParticipantIdentity {
    /// Real session id of this participant (root/main session or child
    /// subagent session).
    session_id: String,
    /// Conversation-tree root session id used as `AgentAddress.session_id`
    /// (parent and child participants in one subagent tree share it).
    root_session_id: String,
    agent_id: String,
    generation: u32,
    task_id: String,
    execution_id: String,
    parent_session_id: Option<String>,
    parent_tool_call_id: Option<String>,
    is_root: bool,
    child_session_id: Option<String>,
}

impl SessionParticipantIdentity {
    fn address(&self) -> AgentAddress {
        AgentAddress::new(
            self.root_session_id.clone(),
            self.agent_id.clone(),
            self.generation,
        )
    }
}

#[derive(Default)]
struct RegistryState {
    /// Running entries keyed by `execution_id`.
    entries: HashMap<String, SubagentEntry>,
    /// Current turn tool scope per running session id.
    active_scopes: HashMap<String, ToolScope>,
    /// Explicit budget/timeout per running turn's session id, inherited by
    /// nested subagent launches (stricter wins).
    active_budgets: HashMap<String, ActiveTurnBudget>,
    /// Participant identity per real session id (main session or child
    /// subagent session). Retained after child termination so late sends get
    /// deterministic fail-closed reasons until the session is closed.
    participant_identities: HashMap<String, SessionParticipantIdentity>,
    agent_to_session: HashMap<String, String>,
    /// Highest generation ever handed out per identity key. Root identities key
    /// by their session id; child spawns key by root session id so every spawn
    /// in one tree strictly increases (incremented on spawn / re-registration /
    /// resume).
    agent_generations: HashMap<String, u32>,
    /// Bounded terminal task history (newest at the back).
    task_history: VecDeque<SubagentTaskInfo>,
    /// Parent session id -> bounded FIFO of undelivered background completion
    /// notifications.
    background_notifications: HashMap<String, VecDeque<BackgroundTaskNotification>>,
    /// Most recent durable-store failure (diagnostics; cleared by the next
    /// successful store mutation). In-memory settlement still proceeds when a
    /// terminal write fails, but the failure is never silent.
    last_store_error: Option<String>,
}

/// Registry of running subagents shared by the host runtime and the
/// `HostSubagentPort`. All depth/concurrency checks and reservation happen
/// atomically under one mutex; the same registry owns the in-process
/// `SendMessage` broker and participant identities.
///
/// In production (`WorkspaceAgentRuntime`) the registry is backed by a durable
/// [`SubagentTaskStore`]: reservations and terminal outcomes are written to
/// disk synchronously and history is rebuilt from disk on startup.
pub struct SubagentRegistry {
    max_depth: u32,
    max_per_session: usize,
    state: Mutex<RegistryState>,
    messages: SubagentMessageBroker,
    store: Option<SubagentTaskStore>,
    recovery_report: SubagentRecoveryReport,
}

impl std::fmt::Debug for SubagentRegistry {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let state = lock_unpoisoned(&self.state);
        formatter
            .debug_struct("SubagentRegistry")
            .field("max_depth", &self.max_depth)
            .field("max_per_session", &self.max_per_session)
            .field("running", &state.entries.len())
            .field("active_scopes", &state.active_scopes.len())
            .field("store", &self.store.as_ref().map(SubagentTaskStore::path))
            .finish()
    }
}

impl Default for SubagentRegistry {
    fn default() -> Self {
        Self::new(DEFAULT_SUBAGENT_MAX_DEPTH, DEFAULT_SUBAGENT_MAX_PER_SESSION)
    }
}

impl SubagentRegistry {
    /// In-memory-only registry (unit tests / embedders without a data root).
    /// The production host always uses [`Self::open_persistent`].
    pub fn new(max_depth: u32, max_per_session: usize) -> Self {
        Self {
            max_depth,
            max_per_session,
            state: Mutex::new(RegistryState::default()),
            messages: SubagentMessageBroker::default(),
            store: None,
            recovery_report: SubagentRecoveryReport::default(),
        }
    }

    /// Opens the durable task registry under the host data root
    /// (`{appConfigDir}/subagents/tasks.json`) and performs startup recovery:
    /// terminal history is rebuilt, records left `running` by a previous
    /// process are explicitly settled as `interrupted`, and stale undelivered
    /// notifications are discarded. Corrupt/unsupported stores return a
    /// structured error (fail-closed) without touching the file.
    pub fn open_persistent(
        paths: &witcode_storage::paths::WitcodePaths,
        max_depth: u32,
        max_per_session: usize,
    ) -> Result<Self, SubagentStoreError> {
        Self::open_with_store(
            SubagentTaskStore::for_paths(paths),
            max_depth,
            max_per_session,
        )
    }

    /// Same as [`Self::open_persistent`] over an explicit store.
    pub fn open_with_store(
        store: SubagentTaskStore,
        max_depth: u32,
        max_per_session: usize,
    ) -> Result<Self, SubagentStoreError> {
        let recovered =
            store.recover_interrupted(now_unix_ms(), DEFAULT_SUBAGENT_HISTORY_CAPACITY)?;
        let report = SubagentRecoveryReport {
            loaded_tasks: recovered.history.len(),
            interrupted_tasks: recovered.interrupted.clone(),
            dropped_overflow: recovered.dropped_overflow,
            // Undelivered background notifications are intentionally not
            // persisted, so none can survive a restart.
            cleared_notifications: 0,
        };
        if !report.interrupted_tasks.is_empty() {
            tracing::warn!(
                store = %store.path().display(),
                interrupted = report.interrupted_tasks.len(),
                "settled running subagent tasks as interrupted after host restart"
            );
        }
        // Stale undelivered background notifications are intentionally not
        // persisted: the fresh state starts with an empty notification queue.
        let state = RegistryState {
            task_history: recovered.history.into_iter().collect(),
            ..RegistryState::default()
        };
        Ok(Self {
            max_depth,
            max_per_session,
            state: Mutex::new(state),
            messages: SubagentMessageBroker::default(),
            store: Some(store),
            recovery_report: report,
        })
    }

    /// Path of the durable task store, when this registry is persistent.
    pub fn store_path(&self) -> Option<&std::path::Path> {
        self.store.as_ref().map(SubagentTaskStore::path)
    }

    /// Snapshot of what startup recovery loaded/settled/dropped.
    pub fn recovery_report(&self) -> &SubagentRecoveryReport {
        &self.recovery_report
    }

    /// Most recent durable-store write failure, if any (diagnostics).
    pub fn last_store_error(&self) -> Option<String> {
        lock_unpoisoned(&self.state).last_store_error.clone()
    }

    /// Shared in-process subagent message broker (`SendMessage`).
    pub fn messages(&self) -> &SubagentMessageBroker {
        &self.messages
    }

    pub fn max_depth(&self) -> u32 {
        self.max_depth
    }

    pub fn max_per_session(&self) -> usize {
        self.max_per_session
    }

    /// Atomically checks depth and per-root concurrency, computes the child
    /// tool scope, and reserves a running entry.
    pub fn try_reserve(
        &self,
        reservation: SubagentReservation,
    ) -> Result<ReservedSubagent, SubagentRegistryError> {
        self.try_reserve_with_options(reservation, SubagentReservationOptions::default())
    }

    /// Same as [`Self::try_reserve`] with extra reservation metadata
    /// (background flag and parent tool call binding).
    pub fn try_reserve_with_options(
        &self,
        reservation: SubagentReservation,
        options: SubagentReservationOptions,
    ) -> Result<ReservedSubagent, SubagentRegistryError> {
        let mut state = lock_unpoisoned(&self.state);
        let parent_entry = state
            .entries
            .values()
            .find(|entry| entry.child_session_id == reservation.parent_session_id);
        let (depth, root_session_id, parent_scope) = match parent_entry {
            Some(parent) => (
                parent.depth.saturating_add(1),
                parent.root_session_id.clone(),
                state
                    .active_scopes
                    .get(&reservation.parent_session_id)
                    .cloned()
                    .unwrap_or_else(|| parent.tool_scope.clone()),
            ),
            None => (
                1,
                reservation.parent_session_id.clone(),
                state
                    .active_scopes
                    .get(&reservation.parent_session_id)
                    .cloned()
                    .unwrap_or_default(),
            ),
        };
        if depth > self.max_depth {
            return Err(SubagentRegistryError::DepthLimit {
                depth,
                max_depth: self.max_depth,
            });
        }
        let running = state
            .entries
            .values()
            .filter(|entry| entry.root_session_id == root_session_id)
            .count();
        if running >= self.max_per_session {
            return Err(SubagentRegistryError::ConcurrencyLimit {
                running,
                max_per_session: self.max_per_session,
            });
        }
        let tool_scope = ToolScope::for_subagent(
            reservation.tools.as_deref(),
            &reservation.disallowed_tools,
            &parent_scope,
            depth,
            self.max_depth,
        );
        let (settled, _) = watch::channel(false);
        let execution_id = reservation.execution_id.clone();
        let parent_tool_call_id = options
            .parent_tool_call_id
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(str::to_string);
        let entry = SubagentEntry {
            agent_id: reservation.agent_id,
            task_id: reservation.task_id,
            parent_session_id: reservation.parent_session_id,
            child_session_id: reservation.child_session_id,
            root_session_id: root_session_id.clone(),
            agent_type: reservation.agent_type,
            description: reservation.description,
            depth,
            tool_scope: tool_scope.clone(),
            cancel: reservation.cancel,
            settled,
            background: options.background,
            parent_tool_call_id,
            output_file: None,
            started_at_ms: now_unix_ms(),
            generation: None,
        };
        // Durable task registry (SPEC §8.2): a reservation must be on disk
        // before the child can start. Storage failure rejects the launch
        // fail-closed (no running entry is exposed in memory).
        if let Some(store) = &self.store {
            let record = entry.info(&execution_id, SubagentTaskStatus::Running);
            if let Err(error) = store.insert_running(&record, DEFAULT_SUBAGENT_HISTORY_CAPACITY) {
                let message = error.to_string();
                state.last_store_error = Some(message.clone());
                tracing::error!(
                    execution_id = %execution_id,
                    error = %message,
                    "failed to persist subagent reservation; rejecting launch"
                );
                return Err(SubagentRegistryError::Storage { message });
            }
            state.last_store_error = None;
        }
        state.entries.insert(execution_id, entry);
        Ok(ReservedSubagent {
            depth,
            root_session_id,
            tool_scope,
        })
    }

    /// Settles one running entry (idempotent). Returns `true` when the entry
    /// existed and was removed; later calls return `false`.
    pub fn finish(&self, task_id: &str, execution_id: &str) -> bool {
        self.finish_with_state(task_id, execution_id, ParticipantState::Finished)
    }

    /// Settles one running entry and terminates its message participant with
    /// the final state (`finished`, `killed` or `failed`). Idempotent.
    pub fn finish_with_state(
        &self,
        task_id: &str,
        execution_id: &str,
        participant_state: ParticipantState,
    ) -> bool {
        let task_id = task_id.trim();
        let execution_id = execution_id.trim();
        if task_id.is_empty() || execution_id.is_empty() {
            return false;
        }
        let state = if participant_state.is_running() {
            ParticipantState::Finished
        } else {
            participant_state
        };
        let store = self.store.clone();
        let removed = {
            let mut registry = lock_unpoisoned(&self.state);
            let matches = registry
                .entries
                .get(execution_id)
                .is_some_and(|entry| entry.task_id == task_id);
            if !matches {
                return false;
            }
            let Some(entry) = registry.entries.remove(execution_id) else {
                return false;
            };
            // Early termination/rollback never becomes task history; drop the
            // durable reservation so a restart does not resurrect it.
            if let Some(store) = &store {
                match store.remove_tasks(&[execution_id.to_string()]) {
                    Ok(_) => registry.last_store_error = None,
                    Err(error) => {
                        let message = error.to_string();
                        tracing::error!(
                            execution_id = %execution_id,
                            error = %message,
                            "failed to remove abandoned subagent reservation from task store"
                        );
                        registry.last_store_error = Some(message);
                    }
                }
            }
            Some((entry.agent_id, entry.settled, execution_id.to_string()))
        };
        let Some((agent_id, settled, execution_id)) = removed else {
            return false;
        };
        let _ = self
            .messages
            .terminate_participant(&agent_id, &execution_id, state);
        let _ = settled.send_replace(true);
        true
    }

    /// Atomically settles a running entry with its terminal outcome: removes
    /// the entry, appends a bounded task-history record, terminates the message
    /// participant (`finished` / `killed` / `failed`), queues one parent
    /// `<task-notification>` for background entries, and signals settlement
    /// waiters. Idempotent: returns `false` when the entry was already removed
    /// (for example by session close/release cleanup, in which case no history
    /// or stale notification is recorded).
    pub(crate) fn settle_task(
        &self,
        task_id: &str,
        execution_id: &str,
        completion: SubagentTaskCompletion,
    ) -> bool {
        let task_id = task_id.trim();
        let execution_id = execution_id.trim();
        if task_id.is_empty() || execution_id.is_empty() {
            return false;
        }
        let status = if completion.status.is_running() {
            SubagentTaskStatus::Failed
        } else {
            completion.status
        };
        let participant_state = match status {
            SubagentTaskStatus::Completed => ParticipantState::Finished,
            SubagentTaskStatus::Cancelled => ParticipantState::Killed,
            SubagentTaskStatus::Failed
            | SubagentTaskStatus::Interrupted
            | SubagentTaskStatus::Running => ParticipantState::Failed,
        };
        let removed = {
            let mut registry = lock_unpoisoned(&self.state);
            let matches = registry
                .entries
                .get(execution_id)
                .is_some_and(|entry| entry.task_id == task_id);
            if !matches {
                return false;
            }
            let Some(entry) = registry.entries.remove(execution_id) else {
                return false;
            };
            let ended_at_ms = now_unix_ms();
            let summary = truncate_summary(&completion.summary, SUBAGENT_STOPPED_SUMMARY_MAX_CHARS);
            let settled_info = SubagentTaskInfo {
                agent_id: entry.agent_id.clone(),
                task_id: entry.task_id.clone(),
                execution_id: execution_id.to_string(),
                parent_session_id: entry.parent_session_id.clone(),
                child_session_id: entry.child_session_id.clone(),
                root_session_id: entry.root_session_id.clone(),
                agent_type: entry.agent_type.clone(),
                description: entry.description.clone(),
                status,
                background: entry.background,
                depth: entry.depth,
                started_at_ms: entry.started_at_ms,
                ended_at_ms: Some(ended_at_ms),
                parent_tool_call_id: entry.parent_tool_call_id.clone(),
                summary: Some(summary.clone()),
                total_duration_ms: Some(completion.duration_ms),
                total_tokens: Some(completion.total_tokens),
                total_tool_use_count: Some(completion.tool_call_count),
                generation: entry.generation,
            };
            // Persist the terminal outcome before exposing it to list/task
            // consumers. A durable-store write failure is reported loudly and
            // recorded for diagnostics; the in-memory settlement/event still
            // proceeds (a later restart will settle the leftover reservation
            // as interrupted instead of fabricating success).
            if let Some(store) = &self.store {
                match store.settle_task(&settled_info, DEFAULT_SUBAGENT_HISTORY_CAPACITY) {
                    Ok(()) => registry.last_store_error = None,
                    Err(error) => {
                        let message = error.to_string();
                        tracing::error!(
                            execution_id = %execution_id,
                            error = %message,
                            "failed to persist settled subagent task; in-memory settlement continues"
                        );
                        registry.last_store_error = Some(message);
                    }
                }
            }
            registry.task_history.push_back(settled_info);
            while registry.task_history.len() > DEFAULT_SUBAGENT_HISTORY_CAPACITY {
                registry.task_history.pop_front();
            }
            if entry.background {
                let queue = registry
                    .background_notifications
                    .entry(entry.parent_session_id.clone())
                    .or_default();
                queue.push_back(BackgroundTaskNotification {
                    agent_id: entry.agent_id.clone(),
                    task_id: entry.task_id.clone(),
                    execution_id: execution_id.to_string(),
                    child_session_id: entry.child_session_id.clone(),
                    parent_session_id: entry.parent_session_id.clone(),
                    parent_tool_call_id: entry.parent_tool_call_id.clone(),
                    agent_type: entry.agent_type.clone(),
                    description: entry.description.clone(),
                    status,
                    summary,
                    report: completion.report,
                    output_file: entry.output_file.clone(),
                    error_code: completion.error_code,
                    total_duration_ms: completion.duration_ms,
                    total_tokens: completion.total_tokens,
                    total_tool_use_count: completion.tool_call_count,
                    depth: entry.depth,
                });
                while queue.len() > DEFAULT_BACKGROUND_NOTIFICATION_LIMIT {
                    queue.pop_front();
                    tracing::warn!(
                        parent_session_id = %entry.parent_session_id,
                        "background notification queue reached its limit; dropping oldest notice"
                    );
                }
            }
            Some((entry.agent_id, entry.settled, execution_id.to_string()))
        };
        let Some((agent_id, settled, execution_id)) = removed else {
            return false;
        };
        let _ = self
            .messages
            .terminate_participant(&agent_id, &execution_id, participant_state);
        let _ = settled.send_replace(true);
        true
    }

    /// Registers a reserved child subagent and its parent/root participants
    /// with the message broker. The child is registered as running with an
    /// active turn (its initial prompt starts immediately); queued messages
    /// are drained into its first/next model call.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn register_child_participant(
        &self,
        agent_id: &str,
        task_id: &str,
        execution_id: &str,
        parent_session_id: &str,
        child_session_id: &str,
        root_session_id: &str,
        parent_tool_call_id: Option<&str>,
    ) -> Result<AgentAddress, RejectReason> {
        let agent_id = agent_id.trim();
        let task_id = task_id.trim();
        let execution_id = execution_id.trim();
        let parent_session_id = parent_session_id.trim();
        let child_session_id = child_session_id.trim();
        let root_session_id = root_session_id.trim();
        if agent_id.is_empty()
            || task_id.is_empty()
            || execution_id.is_empty()
            || parent_session_id.is_empty()
            || child_session_id.is_empty()
            || root_session_id.is_empty()
        {
            return Err(RejectReason::InvalidEnvelope);
        }
        let parent_tool_call_id = parent_tool_call_id
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(str::to_string);

        let (parent_identity, child_identity) = {
            let mut state = lock_unpoisoned(&self.state);
            if state.participant_identities.contains_key(child_session_id) {
                return Err(RejectReason::InvalidEnvelope);
            }
            let parent_identity = match state.participant_identities.get(parent_session_id).cloned()
            {
                Some(existing) => {
                    if existing.root_session_id != root_session_id {
                        return Err(RejectReason::CrossSession);
                    }
                    existing
                }
                None if parent_session_id == root_session_id => {
                    ensure_root_identity(&mut state, parent_session_id)
                }
                None => return Err(RejectReason::NotAllowed),
            };
            // Generation is allocated per root session tree so every spawn
            // (SPEC §8.3: "generation 每次 spawn/resume 递增") gets a strictly
            // larger value, including nested launches. The root identity itself
            // consumed generation 1 when it was first registered.
            let generation = next_generation(&mut state, root_session_id);
            if let Some(entry) = state.entries.get_mut(execution_id) {
                if entry.task_id == task_id {
                    entry.generation = Some(u64::from(generation));
                }
            }
            let child_identity = SessionParticipantIdentity {
                session_id: child_session_id.to_string(),
                root_session_id: root_session_id.to_string(),
                agent_id: agent_id.to_string(),
                generation,
                task_id: task_id.to_string(),
                execution_id: execution_id.to_string(),
                parent_session_id: Some(parent_session_id.to_string()),
                parent_tool_call_id,
                is_root: false,
                child_session_id: Some(child_session_id.to_string()),
            };
            state
                .participant_identities
                .insert(child_session_id.to_string(), child_identity.clone());
            state
                .agent_to_session
                .insert(agent_id.to_string(), child_session_id.to_string());
            (parent_identity, child_identity)
        };

        // Ensure the parent participant exists and is active (it is inside
        // its own active turn while launching the child).
        let parent_address = parent_identity.address();
        if parent_identity.is_root {
            let parent_participant = Participant {
                address: parent_address.clone(),
                task_id: parent_identity.task_id.clone(),
                execution_id: parent_identity.execution_id.clone(),
                state: ParticipantState::Running,
                has_active_turn: true,
            };
            if let Err(reason) = self.messages.register_participant(parent_participant) {
                self.unregister_child_identity(child_session_id, agent_id);
                return Err(reason);
            }
        } else {
            let _ = self
                .messages
                .set_active_turn(&parent_identity.agent_id, true);
        }

        let child_address = child_identity.address();
        let child_participant = Participant {
            address: child_address.clone(),
            task_id: child_identity.task_id.clone(),
            execution_id: child_identity.execution_id.clone(),
            state: ParticipantState::Running,
            has_active_turn: true,
        };
        if let Err(reason) = self.messages.register_participant(child_participant) {
            self.unregister_child_identity(child_session_id, agent_id);
            return Err(reason);
        }
        Ok(child_address)
    }

    fn unregister_child_identity(&self, child_session_id: &str, agent_id: &str) {
        let mut state = lock_unpoisoned(&self.state);
        state.participant_identities.remove(child_session_id);
        if state.agent_to_session.get(agent_id).map(String::as_str) == Some(child_session_id) {
            state.agent_to_session.remove(agent_id);
        }
    }

    /// Registers/activates the participant for a turn's session. Main
    /// (root) sessions get a stable participant (`agent_id = session_id`);
    /// child sessions reuse the identity registered at subagent launch. The
    /// caller must pair this with [`Self::end_turn_participant`].
    pub(crate) fn begin_turn_participant(&self, session_id: &str) -> Option<AgentAddress> {
        let session_id = session_id.trim();
        if session_id.is_empty() {
            return None;
        }
        let identity = {
            let mut state = lock_unpoisoned(&self.state);
            match state.participant_identities.get(session_id).cloned() {
                Some(existing) => existing,
                None => ensure_root_identity(&mut state, session_id),
            }
        };
        let address = identity.address();
        if identity.is_root {
            let participant = Participant {
                address: address.clone(),
                task_id: identity.task_id.clone(),
                execution_id: identity.execution_id.clone(),
                state: ParticipantState::Running,
                has_active_turn: true,
            };
            let _ = self.messages.register_participant(participant);
        } else {
            let _ = self.messages.set_active_turn(&identity.agent_id, true);
        }
        Some(address)
    }

    /// Marks the session's active turn as finished so sends to a turn that
    /// can no longer drain are rejected with `no_active_turn` / `not_allowed`.
    pub(crate) fn end_turn_participant(&self, session_id: &str) {
        let session_id = session_id.trim();
        let Some(identity) = self.identity_for_session(session_id) else {
            return;
        };
        let _ = self.messages.set_active_turn(&identity.agent_id, false);
    }

    /// Drains queued envelopes for a session's participant only while that
    /// participant is running and its turn is active. Returns empty when the
    /// session has no deliverable participant (fail-closed; never drains a
    /// terminated or inactive inbox).
    pub(crate) fn take_deliverable_messages(&self, session_id: &str) -> Vec<AgentMessageEnvelope> {
        let session_id = session_id.trim();
        let Some(identity) = self.identity_for_session(session_id) else {
            return Vec::new();
        };
        let Some(participant) = self.messages.participant(&identity.agent_id) else {
            return Vec::new();
        };
        if participant.address != identity.address()
            || participant.execution_id != identity.execution_id
            || !participant.state.is_running()
            || !participant.has_active_turn
        {
            return Vec::new();
        }
        self.messages.drain(&identity.agent_id)
    }

    fn identity_for_session(&self, session_id: &str) -> Option<SessionParticipantIdentity> {
        let session_id = session_id.trim();
        if session_id.is_empty() {
            return None;
        }
        lock_unpoisoned(&self.state)
            .participant_identities
            .get(session_id)
            .cloned()
    }

    fn identity_for_agent(&self, agent_id: &str) -> Option<SessionParticipantIdentity> {
        let agent_id = agent_id.trim();
        if agent_id.is_empty() {
            return None;
        }
        let state = lock_unpoisoned(&self.state);
        let session_id = state.agent_to_session.get(agent_id)?;
        state.participant_identities.get(session_id).cloned()
    }

    /// Records the output artifact path on a running entry (in-memory only).
    pub(crate) fn set_output_file(
        &self,
        task_id: &str,
        execution_id: &str,
        output_file: Option<String>,
    ) {
        let task_id = task_id.trim();
        let execution_id = execution_id.trim();
        if task_id.is_empty() || execution_id.is_empty() {
            return;
        }
        let mut state = lock_unpoisoned(&self.state);
        if let Some(entry) = state.entries.get_mut(execution_id) {
            if entry.task_id == task_id {
                entry.output_file = output_file;
            }
        }
    }

    /// Requests cancellation of the running entry matching both `task_id` and
    /// `execution_id`. The entry stays registered until its settlement task
    /// emits `subagent_stopped` and calls [`Self::finish`].
    pub fn request_cancel_by_task(&self, task_id: &str, execution_id: &str) -> bool {
        let task_id = task_id.trim();
        let execution_id = execution_id.trim();
        if task_id.is_empty() || execution_id.is_empty() {
            return false;
        }
        let state = lock_unpoisoned(&self.state);
        match state.entries.get(execution_id) {
            Some(entry) if entry.task_id == task_id => {
                entry.cancel.cancel();
                true
            }
            _ => false,
        }
    }

    /// Requests cancellation of the entry matching both `task_id` and
    /// `execution_id` and returns a watch receiver that resolves to `true`
    /// once the entry settles (or is removed).
    pub fn cancel_and_watch(
        &self,
        task_id: &str,
        execution_id: &str,
    ) -> Option<watch::Receiver<bool>> {
        let task_id = task_id.trim();
        let execution_id = execution_id.trim();
        if task_id.is_empty() || execution_id.is_empty() {
            return None;
        }
        let state = lock_unpoisoned(&self.state);
        let entry = state.entries.get(execution_id)?;
        if entry.task_id != task_id {
            return None;
        }
        entry.cancel.cancel();
        Some(entry.settled.subscribe())
    }

    /// Requests cancellation of every running subagent related to
    /// `session_id` (the session itself as a child, its direct children and
    /// all nested descendants). Returns the number of cancelled entries.
    pub fn request_cancel_by_session(&self, session_id: &str) -> usize {
        let seeds = seed_sessions([session_id]);
        if seeds.is_empty() {
            return 0;
        }
        let state = lock_unpoisoned(&self.state);
        let (matched_keys, _) = collect_related_entries(&state.entries, &seeds);
        let mut cancelled = 0usize;
        for key in &matched_keys {
            if let Some(entry) = state.entries.get(key) {
                entry.cancel.cancel();
                cancelled += 1;
            }
        }
        cancelled
    }

    /// Removes running entries and active scopes related to `session_ids`
    /// (used by session close/release cleanup). Removed entries are marked
    /// settled so `stop_subagent` waiters observe completion and their
    /// participants are terminated (`killed`); root participants of closed
    /// sessions are terminated (`finished`) and identities removed.
    pub fn remove_for_sessions(&self, session_ids: &[String]) -> usize {
        let seeds = seed_sessions(session_ids.iter().map(String::as_str));
        if seeds.is_empty() {
            return 0;
        }
        let (removed, child_terminations, root_terminations) = {
            let mut state = lock_unpoisoned(&self.state);
            let (matched_keys, related_sessions) = collect_related_entries(&state.entries, &seeds);
            // Pending background notifications for closed/released sessions
            // can never be delivered to a live turn; drop them so a re-created
            // session id never receives stale terminal notices.
            for session_id in &related_sessions {
                state.background_notifications.remove(session_id);
            }
            for session_id in &seeds {
                state.background_notifications.remove(session_id);
            }
            let mut removed = 0usize;
            let mut child_terminations = Vec::new();
            for key in &matched_keys {
                if let Some(entry) = state.entries.remove(key) {
                    entry.cancel.cancel();
                    let _ = entry.settled.send_replace(true);
                    child_terminations.push((entry.agent_id, key.clone()));
                    removed += 1;
                }
            }
            // Force-removed entries are not recorded as normal terminal
            // history; remove their durable reservations too so a restart
            // cannot resurrect them as interrupted ghosts.
            if let Some(store) = &self.store {
                let execution_ids: Vec<String> = child_terminations
                    .iter()
                    .map(|(_, execution_id)| execution_id.clone())
                    .collect();
                if !execution_ids.is_empty() {
                    match store.remove_tasks(&execution_ids) {
                        Ok(_) => state.last_store_error = None,
                        Err(error) => {
                            let message = error.to_string();
                            tracing::error!(
                                error = %message,
                                "failed to remove forced-closed subagent reservations from task store"
                            );
                            state.last_store_error = Some(message);
                        }
                    }
                }
            }
            let mut root_terminations = Vec::new();
            for session_id in &related_sessions {
                state.active_scopes.remove(session_id);
                state.active_budgets.remove(session_id);
                if let Some(identity) = state.participant_identities.remove(session_id) {
                    if state
                        .agent_to_session
                        .get(&identity.agent_id)
                        .map(String::as_str)
                        == Some(identity.session_id.as_str())
                    {
                        state.agent_to_session.remove(&identity.agent_id);
                    }
                    if identity.is_root {
                        root_terminations.push((identity.agent_id, identity.execution_id));
                    }
                }
            }
            (removed, child_terminations, root_terminations)
        };
        for (agent_id, execution_id) in child_terminations {
            let _ = self.messages.terminate_participant(
                &agent_id,
                &execution_id,
                ParticipantState::Killed,
            );
        }
        for (agent_id, execution_id) in root_terminations {
            let _ = self.messages.terminate_participant(
                &agent_id,
                &execution_id,
                ParticipantState::Finished,
            );
        }
        removed
    }

    /// Tool scope for a session's active turn, falling back to the scope
    /// recorded by its subagent reservation.
    pub fn tool_scope_for_session(&self, session_id: &str) -> Option<ToolScope> {
        let session_id = session_id.trim();
        if session_id.is_empty() {
            return None;
        }
        let state = lock_unpoisoned(&self.state);
        if let Some(scope) = state.active_scopes.get(session_id) {
            return Some(scope.clone());
        }
        state
            .entries
            .values()
            .find(|entry| entry.child_session_id == session_id)
            .map(|entry| entry.tool_scope.clone())
    }

    /// Nesting depth of `session_id` (root/main session = 0).
    pub fn depth_of_session(&self, session_id: &str) -> u32 {
        let session_id = session_id.trim();
        if session_id.is_empty() {
            return 0;
        }
        let state = lock_unpoisoned(&self.state);
        state
            .entries
            .values()
            .find(|entry| entry.child_session_id == session_id)
            .map(|entry| entry.depth)
            .unwrap_or(0)
    }

    /// Root session id for `session_id` (the session itself when it is not a
    /// registered subagent).
    pub fn root_of_self(&self, session_id: &str) -> String {
        let session_id = session_id.trim();
        let state = lock_unpoisoned(&self.state);
        state
            .entries
            .values()
            .find(|entry| entry.child_session_id == session_id)
            .map(|entry| entry.root_session_id.clone())
            .unwrap_or_else(|| session_id.to_string())
    }

    /// Records the active tool scope of a running turn for `session_id`.
    pub fn set_active_scope(&self, session_id: &str, scope: ToolScope) {
        let session_id = session_id.trim();
        if session_id.is_empty() {
            return;
        }
        lock_unpoisoned(&self.state)
            .active_scopes
            .insert(session_id.to_string(), scope);
    }

    /// Clears the active tool scope of `session_id` (turn finished/dropped).
    pub fn clear_active_scope(&self, session_id: &str) {
        let session_id = session_id.trim();
        if session_id.is_empty() {
            return;
        }
        lock_unpoisoned(&self.state)
            .active_scopes
            .remove(session_id);
    }

    /// Tool scope currently active for `session_id`'s running turn. Unlike
    /// [`Self::tool_scope_for_session`] this does not fall back to a
    /// reservation-derived scope, so callers that must fail closed outside an
    /// active turn (for example `canReadOutputFile`) get `None`.
    pub fn active_scope(&self, session_id: &str) -> Option<ToolScope> {
        let session_id = session_id.trim();
        if session_id.is_empty() {
            return None;
        }
        lock_unpoisoned(&self.state)
            .active_scopes
            .get(session_id)
            .cloned()
    }

    /// Records the explicit budget/timeout of a running turn for `session_id`.
    pub fn set_active_budget(&self, session_id: &str, budget: ActiveTurnBudget) {
        let session_id = session_id.trim();
        if session_id.is_empty() {
            return;
        }
        lock_unpoisoned(&self.state)
            .active_budgets
            .insert(session_id.to_string(), budget);
    }

    /// Clears the active turn budget of `session_id` (turn finished/dropped).
    pub fn clear_active_budget(&self, session_id: &str) {
        let session_id = session_id.trim();
        if session_id.is_empty() {
            return;
        }
        lock_unpoisoned(&self.state)
            .active_budgets
            .remove(session_id);
    }

    /// Active budget/timeout of `session_id`'s running turn, when one was
    /// recorded.
    pub fn active_budget(&self, session_id: &str) -> Option<ActiveTurnBudget> {
        let session_id = session_id.trim();
        if session_id.is_empty() {
            return None;
        }
        lock_unpoisoned(&self.state)
            .active_budgets
            .get(session_id)
            .copied()
    }

    /// Number of registered running entries.
    pub fn len(&self) -> usize {
        lock_unpoisoned(&self.state).entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Number of running entries under `root_session_id`.
    pub fn active_count_for_root(&self, root_session_id: &str) -> usize {
        let root_session_id = root_session_id.trim();
        lock_unpoisoned(&self.state)
            .entries
            .values()
            .filter(|entry| entry.root_session_id == root_session_id)
            .count()
    }

    /// Lists running subagent tasks plus bounded terminal task history,
    /// optionally filtered to a session's subagent tree (the session itself,
    /// its nested descendants, and when the session is a root, every task in
    /// its tree). `None` or a blank id returns every tracked task.
    pub fn list_tasks(&self, session_id: Option<&str>) -> Vec<SubagentTaskInfo> {
        let state = lock_unpoisoned(&self.state);
        let filter = session_id.map(str::trim).filter(|value| !value.is_empty());
        let related = filter.map(|seed| related_task_sessions(&state, seed));
        let mut tasks: Vec<SubagentTaskInfo> = state
            .entries
            .iter()
            .map(|(execution_id, entry)| entry.info(execution_id, SubagentTaskStatus::Running))
            .collect();
        tasks.extend(state.task_history.iter().cloned());
        if let Some(related) = related {
            tasks.retain(|task| {
                related.contains(&task.child_session_id)
                    || related.contains(&task.parent_session_id)
                    || related.contains(&task.root_session_id)
            });
        }
        tasks.sort_by(|left, right| {
            left.started_at_ms
                .cmp(&right.started_at_ms)
                .then_with(|| left.task_id.cmp(&right.task_id))
        });
        tasks
    }

    /// Same as [`Self::list_tasks`] restricted to background tasks (running
    /// and terminal history).
    pub fn list_background_tasks(&self, session_id: Option<&str>) -> Vec<SubagentTaskInfo> {
        self.list_tasks(session_id)
            .into_iter()
            .filter(|task| task.background)
            .collect()
    }

    /// Number of undelivered background completion notifications queued for
    /// `session_id`.
    pub fn pending_background_notifications(&self, session_id: &str) -> usize {
        let session_id = session_id.trim();
        if session_id.is_empty() {
            return 0;
        }
        lock_unpoisoned(&self.state)
            .background_notifications
            .get(session_id)
            .map_or(0, VecDeque::len)
    }

    /// Drains queued background completion notifications for `session_id` in
    /// completion order. Called by the runtime provider wrapper before model
    /// calls so the parent observes terminal notices on its next legal step.
    pub(crate) fn take_background_notifications(
        &self,
        session_id: &str,
    ) -> Vec<BackgroundTaskNotification> {
        let session_id = session_id.trim();
        if session_id.is_empty() {
            return Vec::new();
        }
        let mut state = lock_unpoisoned(&self.state);
        state
            .background_notifications
            .remove(session_id)
            .map(|queue| queue.into_iter().collect())
            .unwrap_or_default()
    }
}

fn now_unix_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_millis() as i64)
        .unwrap_or(0)
}

/// Sessions belonging to `seed`'s subagent tree for list filtering. Starts
/// with the seed and expands through parent/child links of running entries and
/// task history (never pulls in siblings through `root_session_id`).
fn related_task_sessions(state: &RegistryState, seed: &str) -> HashSet<String> {
    let mut related: HashSet<String> = HashSet::from([seed.to_string()]);
    loop {
        let mut changed = false;
        for entry in state.entries.values() {
            let linked = related.contains(&entry.parent_session_id)
                || related.contains(&entry.child_session_id)
                || related.contains(&entry.root_session_id);
            if linked && related.insert(entry.child_session_id.clone()) {
                changed = true;
            }
        }
        for task in &state.task_history {
            let linked = related.contains(&task.parent_session_id)
                || related.contains(&task.child_session_id)
                || related.contains(&task.root_session_id);
            if linked && related.insert(task.child_session_id.clone()) {
                changed = true;
            }
        }
        if !changed {
            break;
        }
    }
    related
}

fn next_generation(state: &mut RegistryState, agent_id: &str) -> u32 {
    let next = state
        .agent_generations
        .get(agent_id)
        .copied()
        .unwrap_or(0)
        .saturating_add(1);
    state.agent_generations.insert(agent_id.to_string(), next);
    next
}

fn ensure_root_identity(state: &mut RegistryState, session_id: &str) -> SessionParticipantIdentity {
    if let Some(existing) = state.participant_identities.get(session_id) {
        return existing.clone();
    }
    let generation = next_generation(state, session_id);
    let identity = SessionParticipantIdentity {
        session_id: session_id.to_string(),
        root_session_id: session_id.to_string(),
        agent_id: session_id.to_string(),
        generation,
        task_id: format!("main:{session_id}"),
        execution_id: format!("main:{session_id}"),
        parent_session_id: None,
        parent_tool_call_id: None,
        is_root: true,
        child_session_id: None,
    };
    state
        .participant_identities
        .insert(session_id.to_string(), identity.clone());
    state
        .agent_to_session
        .insert(identity.agent_id.clone(), session_id.to_string());
    identity
}

fn seed_sessions<'a>(seeds: impl IntoIterator<Item = &'a str>) -> HashSet<String> {
    seeds
        .into_iter()
        .map(str::trim)
        .filter(|seed| !seed.is_empty())
        .map(str::to_string)
        .collect()
}

/// Finds entries related to `seeds`: the subagent of a seeded child session,
/// direct children of a seeded parent session, all descendants of seeded
/// sessions, and every descendant of a seeded root session.
///
/// Returns `(matched execution ids, sessions touched)` where the session set
/// is the seeds plus the child session ids of matched entries.
fn collect_related_entries(
    entries: &HashMap<String, SubagentEntry>,
    seeds: &HashSet<String>,
) -> (Vec<String>, HashSet<String>) {
    let mut related_sessions = seeds.clone();
    let mut matched_keys: Vec<String> = Vec::new();
    loop {
        let mut changed = false;
        for (key, entry) in entries {
            if matched_keys.iter().any(|existing| existing == key) {
                continue;
            }
            let related = related_sessions.contains(&entry.parent_session_id)
                || related_sessions.contains(&entry.child_session_id)
                || related_sessions.contains(&entry.root_session_id);
            if related {
                matched_keys.push(key.clone());
                related_sessions.insert(entry.child_session_id.clone());
                changed = true;
            }
        }
        if !changed {
            break;
        }
    }
    (matched_keys, related_sessions)
}

fn lock_unpoisoned<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// Production [`SubagentPort`] backed by the host's [`WorkspaceAgentRuntime`]
/// and [`SubagentsService`].
///
/// Holds a `Weak` runtime reference so the host → tool port → runtime graph
/// cannot form an `Arc` cycle.
pub struct HostSubagentPort {
    runtime: Weak<WorkspaceAgentRuntime>,
    subagents: Arc<SubagentsService>,
    registry: Arc<SubagentRegistry>,
}

impl HostSubagentPort {
    pub fn new(
        runtime: Weak<WorkspaceAgentRuntime>,
        subagents: Arc<SubagentsService>,
        registry: Arc<SubagentRegistry>,
    ) -> Self {
        Self {
            runtime,
            subagents,
            registry,
        }
    }

    /// Shared subagent registry (diagnostics / tests).
    pub fn registry(&self) -> &Arc<SubagentRegistry> {
        &self.registry
    }

    pub fn subagents_service(&self) -> &Arc<SubagentsService> {
        &self.subagents
    }

    /// Host-side task listing (running entries + bounded terminal history),
    /// optionally filtered to one session's subagent tree.
    pub fn list_tasks(&self, session_id: Option<&str>) -> Vec<SubagentTaskInfo> {
        self.registry.list_tasks(session_id)
    }

    /// Host-side background task listing (running + terminal history).
    pub fn list_background_tasks(&self, session_id: Option<&str>) -> Vec<SubagentTaskInfo> {
        self.registry.list_background_tasks(session_id)
    }

    /// Stops a running foreground or background subagent by exact
    /// `(task_id, execution_id)` and waits (bounded) for its settlement event.
    /// Returns `false` when no matching running task exists.
    pub async fn stop_task(&self, task_id: &str, execution_id: &str) -> bool {
        let Some(settled) = self.registry.cancel_and_watch(task_id, execution_id) else {
            return false;
        };
        wait_for_settlement(settled).await;
        true
    }

    fn resolve_definition(
        &self,
        workspace_path: &str,
        workspace_identity: Option<&str>,
        requested: &str,
    ) -> Result<AgentSummary, CoreError> {
        let listed = self
            .subagents
            .list(SubagentsListParams {
                workspace_path: workspace_path.to_string(),
                workspace_identity: workspace_identity.map(str::to_string),
                provider: None,
                mode: Some("allRuntimeScopes".to_string()),
            })
            .map_err(|error| {
                CoreError::configuration(format!(
                    "failed to list subagent types: {}",
                    error.message()
                ))
            })?;
        let definition = select_definition(&listed, requested).ok_or_else(|| {
            CoreError::configuration(format!(
                "subagent_type_not_found: unknown subagent type `{requested}`"
            ))
            .code("subagent_type_not_found")
        })?;
        if !definition.enabled {
            return Err(CoreError::configuration(format!(
                "subagent_type_disabled: subagent type `{}` is disabled",
                definition.name
            ))
            .code("subagent_type_disabled"));
        }
        Ok(definition)
    }
}

fn select_definition(listed: &AgentsListResult, requested: &str) -> Option<AgentSummary> {
    listed
        .agents
        .iter()
        .find(|agent| agent.name.eq_ignore_ascii_case(requested))
        .or_else(|| listed.agents.iter().find(|agent| agent.id == requested))
        .cloned()
}

#[async_trait]
impl SubagentPort for HostSubagentPort {
    async fn launch(
        &self,
        request: SubagentLaunchRequest,
        context: &ToolContext,
    ) -> Result<Value, CoreError> {
        let runtime = self
            .runtime
            .upgrade()
            .ok_or_else(|| CoreError::configuration("subagent runtime is no longer available"))?;
        let parent_session_id = context.session_id.trim().to_string();
        if parent_session_id.is_empty() {
            return Err(CoreError::configuration(
                "subagent launch requires a parent session id",
            ));
        }
        // `agentAlwaysBackgroundEnabled` (session snapshot): subagents always
        // run in the background, even when the model asked for the foreground.
        // When the setting is off, the model's `run_in_background` is honored
        // unchanged.
        let background = request.run_in_background
            || runtime.session_agent_always_background(&parent_session_id);
        if context.cancel.is_cancelled() {
            return Err(CoreError::cancelled("Subagent launch was cancelled."));
        }
        let (workspace_path, workspace_identity) =
            match runtime.session_workspace_binding(&parent_session_id) {
                Some(binding) => binding,
                None => {
                    let fallback = if !context.workspace_root.as_os_str().is_empty() {
                        context.workspace_root.clone()
                    } else {
                        context.working_directory.clone()
                    };
                    (fallback, None)
                }
            };
        if workspace_path.as_os_str().is_empty()
            || workspace_path.to_string_lossy().trim().is_empty()
        {
            return Err(CoreError::configuration(
                "subagent launch requires a workspace path",
            ));
        }
        let workspace_path_text = workspace_path.to_string_lossy().to_string();
        let requested = request
            .subagent_type
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .unwrap_or("general-purpose");
        let definition = self.resolve_definition(
            &workspace_path_text,
            workspace_identity.as_deref(),
            requested,
        )?;

        let parent_snapshot = runtime.conversation_snapshot(&parent_session_id).await;
        let parent_mode = parent_snapshot
            .as_ref()
            .and_then(|snapshot| parse_tools_mode(&snapshot.config.mode))
            .map(agent_mode_from_tools)
            .unwrap_or_else(|| agent_mode_from_tools(context.mode));
        let parent_plan_enabled = parent_snapshot
            .as_ref()
            .and_then(|snapshot| snapshot.config.plan_enabled)
            .unwrap_or(parent_mode == CollaborationMode::Plan);
        // Mode may only be tightened toward Plan; other definition permission
        // modes are ignored (never widen).
        let mut child_mode = parent_mode;
        let definition_requests_plan = definition
            .permission_mode
            .as_deref()
            .is_some_and(|mode| mode.trim().eq_ignore_ascii_case("plan"));
        if child_mode != CollaborationMode::Plan
            && (parent_plan_enabled || definition_requests_plan)
        {
            child_mode = CollaborationMode::Plan;
        }

        let resolved_model = resolve_child_model(&definition, parent_snapshot.as_ref());
        let agent_id = format!("agent_{}", uuid::Uuid::new_v4().simple());
        let task_id = agent_id.clone();
        let execution_id = format!("exec_{}", uuid::Uuid::new_v4().simple());
        let child_session_id = format!("subagent_{}", uuid::Uuid::new_v4().simple());
        let child_cancel = ToolsCancelToken::new();
        // Output artifact path is computed (validated, not created) at launch
        // so the async receipt, stopped event, task registry entry and queued
        // notification all share the same path. Unsafe paths yield `None` and
        // skip writing without failing the launch.
        let output_file = runtime
            .subagent_output_file(&parent_session_id, &agent_id)
            .map(|path| path.to_string_lossy().to_string())
            .filter(|path| !path.trim().is_empty());
        let can_read_output_file =
            runtime.can_parent_read_subagent_output(&parent_session_id) && output_file.is_some();
        let started_at_ms = now_unix_ms();

        let reservation = SubagentReservation {
            agent_id: agent_id.clone(),
            task_id: task_id.clone(),
            execution_id: execution_id.clone(),
            parent_session_id: parent_session_id.clone(),
            child_session_id: child_session_id.clone(),
            agent_type: definition.name.clone(),
            description: request.description.clone(),
            tools: definition.tools.clone(),
            disallowed_tools: definition.disallowed_tools.clone().unwrap_or_default(),
            cancel: child_cancel.clone(),
        };
        let reserved = self
            .registry
            .try_reserve_with_options(
                reservation,
                SubagentReservationOptions {
                    background,
                    parent_tool_call_id: Some(context.tool_call_id.clone()),
                },
            )
            .map_err(|error| CoreError::configuration(error.message()).code(error.code()))?;
        let tool_scope = reserved.tool_scope;
        let depth = reserved.depth;
        let root_session_id = reserved.root_session_id;
        // Explicit budget/timeout guard: the stricter of the child definition,
        // the launching turn's own declared budget (for nested launches) and
        // the host default token cap. The token cap is always `Some`, so a
        // subagent can never run without an explicit upper bound.
        let parent_budget = self
            .registry
            .active_budget(&parent_session_id)
            .unwrap_or_default();
        let effective_max_tokens = min_some_u64([
            definition.max_tokens,
            parent_budget.max_total_tokens,
            Some(DEFAULT_SUBAGENT_MAX_TOKENS),
        ])
        .unwrap_or(DEFAULT_SUBAGENT_MAX_TOKENS);
        let effective_timeout_ms = min_some_u64([definition.timeout_ms, parent_budget.timeout_ms]);
        // Bind participant registration to the running reservation before any
        // session/event side effect. Failure rolls the reservation back.
        let child_address = match self.registry.register_child_participant(
            &agent_id,
            &task_id,
            &execution_id,
            &parent_session_id,
            &child_session_id,
            &root_session_id,
            Some(context.tool_call_id.as_str()),
        ) {
            Ok(address) => address,
            Err(reason) => {
                self.registry.finish(&task_id, &execution_id);
                return Err(CoreError::configuration(format!(
                    "failed to register subagent participant: {}",
                    reason.as_str()
                ))
                .code("subagent_participant_registration_failed")
                .context(json!({
                    "reason": reason.as_str(),
                    "agentId": agent_id,
                    "taskId": task_id,
                    "executionId": execution_id,
                })));
            }
        };
        // Real generation assigned by participant registration; never
        // synthesized for the tool result.
        let generation = u64::from(child_address.generation);
        self.registry
            .set_output_file(&task_id, &execution_id, output_file.clone());

        let turn_id = context
            .turn_id
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(str::to_string);
        let trace_id = {
            let trimmed = context.trace_id.trim();
            if trimmed.is_empty() {
                "subagent".to_string()
            } else {
                trimmed.to_string()
            }
        };
        let mut budget_payload = serde_json::Map::new();
        budget_payload.insert("maxTokens".to_string(), json!(effective_max_tokens));
        if let Some(max_turns) = definition.max_turns {
            budget_payload.insert("maxTurns".to_string(), json!(max_turns));
        }
        if let Some(timeout_ms) = effective_timeout_ms {
            budget_payload.insert("timeoutMs".to_string(), json!(timeout_ms));
        }
        // SPEC §10.5: the child's first user message starts with a
        // harness-generated structured brief. It contains only the declared
        // fields plus the same budget map exposed in the spawned payload; the
        // original task text follows under `## Task`.
        let brief = SubagentBrief::from_launch_request(&request);
        let child_prompt = subagent_turn_prompt(&brief, &budget_payload);
        let spawned_payload = json!({
            "agentId": agent_id,
            "taskId": task_id,
            "executionId": execution_id,
            "childSessionId": child_session_id,
            "parentSessionId": parent_session_id,
            "parentToolCallId": context.tool_call_id,
            "agentType": definition.name,
            "description": request.description,
            "background": background,
            "depth": depth,
            "rootSessionId": root_session_id,
            "generation": generation,
            "budget": Value::Object(budget_payload),
        });
        let system_prompt = {
            let trimmed = definition.system_prompt.trim();
            if trimmed.is_empty() {
                None
            } else {
                Some(definition.system_prompt.clone())
            }
        };
        let mirror = SubagentMirrorContext {
            agent_id: agent_id.clone(),
            agent_type: definition.name.clone(),
            child_session_id: child_session_id.clone(),
            root_session_id: root_session_id.clone(),
            parent_session_id: parent_session_id.clone(),
            parent_tool_call_id: context.tool_call_id.clone(),
            parent_turn_id: turn_id.clone(),
            description: request.description.clone(),
            background,
        };
        let spec = ChildTurnSpec {
            runtime: Arc::clone(&runtime),
            workspace_path,
            workspace_identity,
            parent_session_id: parent_session_id.clone(),
            child_session_id: child_session_id.clone(),
            prompt: child_prompt,
            system_prompt,
            mode: child_mode,
            model: resolved_model,
            max_turns: definition.max_turns,
            max_total_tokens: Some(effective_max_tokens),
            timeout_ms: effective_timeout_ms,
            scope: tool_scope,
            agent_cancel: AgentCancelToken::new(),
            // Background children are independent of the launching tool call's
            // cancellation token (which is cancelled as soon as the Agent tool
            // call returns); explicit stop / session cleanup cancels them via
            // the registry-owned `child_cancel` token.
            parent_cancel: if background {
                None
            } else {
                Some(context.cancel.clone())
            },
            child_cancel,
            mirror: mirror.clone(),
        };
        let settlement = SettlementContext {
            runtime: Arc::clone(&runtime),
            registry: Arc::clone(&self.registry),
            parent_session_id,
            turn_id,
            trace_id,
            parent_tool_call_id: context.tool_call_id.clone(),
            agent_id: agent_id.clone(),
            task_id: task_id.clone(),
            execution_id: execution_id.clone(),
            child_session_id: child_session_id.clone(),
            agent_type: definition.name.clone(),
            description: request.description.clone(),
            depth,
            root_session_id,
            background,
            spawned_payload,
            mirror,
            output_file: output_file.clone(),
            started_at_ms,
        };
        if background {
            // Detached background settlement: emits `subagent_spawned`, runs
            // the real child turn in its own Tokio task, emits exactly one
            // `subagent_stopped`, records terminal state and queues the parent
            // completion notice. The launch path returns `async_launched`
            // synchronously after spawning and never awaits the child.
            tokio::spawn(settle_background_subagent(settlement, spec));
            return Ok(async_launched_tool_value(
                &agent_id,
                &task_id,
                &execution_id,
                generation,
                &definition.name,
                &request.description,
                &request.prompt,
                &child_session_id,
                &task_id,
                output_file.as_deref(),
                can_read_output_file,
            ));
        }
        let (result_tx, result_rx) = oneshot::channel::<Result<SubagentOutcome, String>>();
        // The settlement wrapper is spawned before the caller awaits the
        // result: even if the caller's future is dropped mid-flight, the child
        // turn is cancelled through the parent cancel token and exactly one
        // `subagent_stopped` event is emitted.
        tokio::spawn(settle_subagent(settlement, spec, result_tx));

        let outcome = match result_rx.await {
            Ok(Ok(outcome)) => outcome,
            Ok(Err(message)) => return Err(CoreError::configuration(message)),
            Err(_) => {
                return Err(CoreError::tool_execution(
                    "Subagent settlement task ended without a result",
                ))
            }
        };
        match outcome.status {
            SubagentRunStatus::Completed => Ok(completed_tool_value(
                &agent_id,
                generation,
                &definition.name,
                &child_session_id,
                &outcome,
            )),
            SubagentRunStatus::Cancelled => Err(CoreError::cancelled(outcome.summary)),
            SubagentRunStatus::Failed => {
                let mut message = format!("Subagent failed: {}", outcome.summary);
                if let Some(report) = outcome
                    .report
                    .as_deref()
                    .filter(|report| outcome.partial && !report.trim().is_empty())
                {
                    // Reuse the synchronous hand-back formatter (scan +
                    // indent + frame + agentId + usage) for the recovered
                    // partial output; the PARTIAL note precedes it so the
                    // parent model never treats it as a completed result.
                    let handback =
                        witcode_tools::tool::handlers::agent_bridge::format_agent_model_content(
                            &json!({
                                "status": "completed",
                                "agentId": agent_id,
                                "content": [{ "type": "text", "text": report }],
                                "totalDurationMs": outcome.duration_ms,
                                "totalTokens": outcome.total_tokens,
                                "totalToolUseCount": outcome.tool_call_count,
                            }),
                        );
                    message = format!("{message}\n\n{SUBAGENT_PARTIAL_OUTPUT_NOTE}\n{handback}");
                }
                let message = truncate_middle_for_model(&message, SUBAGENT_MODEL_OUTPUT_MAX_CHARS);
                let code = outcome
                    .error_code
                    .as_deref()
                    .map(str::trim)
                    .filter(|code| !code.is_empty())
                    .unwrap_or(SUBAGENT_FAILED_ERROR_CODE);
                Err(CoreError::tool_execution(message).code(code))
            }
        }
    }

    async fn send_message(
        &self,
        to: &str,
        message: &str,
        summary: Option<&str>,
        context: &ToolContext,
    ) -> Result<Value, CoreError> {
        let to = to.trim();
        if to.is_empty() || to.chars().count() > 200 {
            return Err(send_rejection(
                RejectReason::InvalidEnvelope,
                None,
                "`to` must contain between 1 and 200 characters",
            ));
        }
        if message.trim().is_empty() || message.chars().count() > SEND_MESSAGE_MAX_CONTENT_CHARS {
            return Err(send_rejection(
                RejectReason::InvalidEnvelope,
                None,
                format!(
                    "`message` must contain between 1 and {SEND_MESSAGE_MAX_CONTENT_CHARS} characters"
                ),
            ));
        }
        let summary = summary
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(|value| truncate_summary(value, SEND_MESSAGE_SUMMARY_MAX_CHARS));
        if context.cancel.is_cancelled() {
            return Err(CoreError::cancelled("SendMessage was cancelled."));
        }
        let runtime = self
            .runtime
            .upgrade()
            .ok_or_else(|| CoreError::configuration("subagent runtime is no longer available"))?;
        let broker = self.registry.messages();
        let Some(target_participant) = broker.participant(to) else {
            return Err(send_rejection(
                RejectReason::UnknownRecipient,
                None,
                format!("recipient `{to}` is not a registered local agent"),
            ));
        };
        let Some(sender) = self.registry.identity_for_session(&context.session_id) else {
            return Err(send_rejection(
                RejectReason::NotAllowed,
                None,
                "sender session is not a registered local agent participant",
            ));
        };
        if sender.root_session_id != target_participant.address.session_id {
            return Err(send_rejection(
                RejectReason::CrossSession,
                None,
                format!("recipient `{to}` belongs to another session"),
            ));
        }
        let target_identity = self
            .registry
            .identity_for_agent(&target_participant.address.agent_id);
        let message_id = stable_send_message_id(
            context,
            &sender,
            &target_participant.address.agent_id,
            message,
            summary.as_deref(),
        );
        let mut envelope = new_envelope(
            message_id.clone(),
            0,
            sender.address(),
            target_participant.address.clone(),
            DeliveryClass::Inform,
            DeliveryPoint::AfterToolBatch,
            AgentPayload {
                kind: AgentPayloadKind::Info,
                parts: vec![MessagePart::Text {
                    text: message.to_string(),
                }],
                artifact_refs: Vec::new(),
            },
            target_participant.task_id.clone(),
            target_participant.execution_id.clone(),
        );
        envelope.summary = summary.clone();
        let ack = broker.send_next_seq(envelope);
        let (seq, point, delivery) = match &ack {
            MessageAck::Queued { seq, point, .. } => (*seq, *point, "queued"),
            MessageAck::Delivered { seq, .. } => (*seq, DeliveryPoint::AfterToolBatch, "delivered"),
            MessageAck::Rejected { reason, .. } => {
                return Err(send_ack_rejection(&ack, *reason, to))
            }
        };

        // Visible lifecycle event on the owning session's subagent row:
        // parent→child attaches to the target child, child→parent attaches to
        // the sending child; root→root messages have no subagent row.
        let event_target = match &target_identity {
            Some(identity) if identity.parent_session_id.is_some() => Some((
                identity.parent_session_id.clone().unwrap_or_default(),
                identity.agent_id.clone(),
                identity.child_session_id.clone(),
                identity.parent_tool_call_id.clone(),
            )),
            _ if !sender.is_root && sender.parent_session_id.is_some() => Some((
                sender.parent_session_id.clone().unwrap_or_default(),
                sender.agent_id.clone(),
                sender.child_session_id.clone(),
                sender.parent_tool_call_id.clone(),
            )),
            _ => None,
        };
        if let Some((event_session, row_agent_id, child_session_id, parent_tool_call_id)) =
            event_target
        {
            let summary_text = summary
                .clone()
                .unwrap_or_else(|| truncate_summary(message, SEND_MESSAGE_SUMMARY_MAX_CHARS));
            let payload = json!({
                "messageId": message_id,
                "seq": seq,
                "agentId": row_agent_id,
                "taskId": target_participant.task_id,
                "executionId": target_participant.execution_id,
                "childSessionId": child_session_id,
                "parentSessionId": event_session,
                "parentToolCallId": parent_tool_call_id,
                "fromAgentId": sender.agent_id,
                "fromSessionId": sender.root_session_id,
                "toAgentId": target_participant.address.agent_id,
                "toSessionId": target_participant.address.session_id,
                "summaryText": summary_text,
                "text": message,
                "message": message,
                "deliveryClass": DeliveryClass::Inform.as_str(),
                "deliveryPoint": point.as_str(),
                "status": delivery,
            });
            if let Err(error) = runtime
                .emit_subagent_event(
                    &event_session,
                    context.turn_id.as_deref(),
                    &context.trace_id,
                    SessionEventType::SubagentMessage,
                    &payload,
                )
                .await
            {
                tracing::warn!(
                    message_id = %message_id,
                    agent_id = %target_participant.address.agent_id,
                    message = %error.message,
                    "failed to emit subagent_message event for accepted SendMessage"
                );
            }
        }

        let ack_value = serde_json::to_value(&ack).unwrap_or(Value::Null);
        Ok(json!({
            "status": "success",
            "messageId": message_id,
            "seq": seq,
            "delivery": delivery,
            "deliveryPoint": point.as_str(),
            "agentId": target_participant.address.agent_id,
            "taskId": target_participant.task_id,
            "executionId": target_participant.execution_id,
            "sessionId": target_participant.address.session_id,
            "fromAgentId": sender.agent_id,
            "fromSessionId": sender.root_session_id,
            "ack": ack_value,
        }))
    }
}

const SEND_MESSAGE_MAX_CONTENT_CHARS: usize = 20_000;
const SEND_MESSAGE_SUMMARY_MAX_CHARS: usize = 200;

fn stable_send_message_id(
    context: &ToolContext,
    sender: &SessionParticipantIdentity,
    target_agent_id: &str,
    message: &str,
    summary: Option<&str>,
) -> String {
    let tool_call_id = context.tool_call_id.trim();
    if tool_call_id.is_empty() {
        return format!("msg_{}", uuid::Uuid::new_v4().simple());
    }
    // FNV-1a over the stable send identity so a retried tool call (same
    // tool_call_id + payload) deduplicates while distinct calls stay distinct.
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    let fields = [
        context.session_id.trim(),
        context.turn_id.as_deref().map(str::trim).unwrap_or(""),
        tool_call_id,
        sender.agent_id.as_str(),
        target_agent_id,
        message,
        summary.unwrap_or(""),
    ];
    for value in fields {
        for byte in value.as_bytes() {
            hash ^= u64::from(*byte);
            hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
        }
        hash ^= 0xff;
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    format!("msg_{hash:016x}")
}

fn send_rejection(
    reason: RejectReason,
    message_id: Option<&str>,
    detail: impl Into<String>,
) -> CoreError {
    let ack = MessageAck::Rejected {
        message_id: message_id.map(str::to_string),
        reason,
        retry_after_ms: (reason == RejectReason::InboxFull).then_some(1_000),
    };
    let ack_value = serde_json::to_value(&ack).unwrap_or(Value::Null);
    CoreError::configuration(format!(
        "SendMessage rejected ({}): {}",
        reason.as_str(),
        detail.into()
    ))
    .code(reason.as_str())
    .context(json!({
        "reason": reason.as_str(),
        "ack": ack_value,
    }))
}

fn send_ack_rejection(ack: &MessageAck, reason: RejectReason, target: &str) -> CoreError {
    let ack_value = serde_json::to_value(ack).unwrap_or(Value::Null);
    let detail = match reason {
        RejectReason::UnknownRecipient => {
            format!("recipient `{target}` is not a registered local agent")
        }
        RejectReason::StaleGeneration => "recipient generation is stale".to_string(),
        RejectReason::NoActiveTurn => {
            "recipient has no active turn to receive messages".to_string()
        }
        RejectReason::AgentStopped => {
            "recipient has already finished, been cancelled or failed".to_string()
        }
        RejectReason::NotAllowed => {
            "sender is not authorized to deliver to this recipient".to_string()
        }
        RejectReason::CrossSession => "cross-session delivery is not allowed".to_string(),
        RejectReason::Expired => "message expired before delivery".to_string(),
        RejectReason::Duplicate => {
            "duplicate message id for this sender/recipient pair".to_string()
        }
        RejectReason::InboxFull => "recipient inbox is full".to_string(),
        RejectReason::InvalidEnvelope => "invalid message envelope".to_string(),
        RejectReason::OutOfOrder => "message sequence is out of order".to_string(),
    };
    CoreError::configuration(format!(
        "SendMessage rejected ({}): {detail}",
        reason.as_str()
    ))
    .code(reason.as_str())
    .context(json!({
        "reason": reason.as_str(),
        "ack": ack_value,
    }))
}

fn resolve_child_model(
    definition: &AgentSummary,
    parent_snapshot: Option<&ConversationSnapshot>,
) -> Option<AgentModelRef> {
    if definition.inherit_parent_model != Some(true) {
        if let Some(selection) = definition
            .model_selection_override
            .as_ref()
            .or(definition.model_selection.as_ref())
        {
            let provider_id = selection.provider_id.trim();
            let model_id = selection.model_id.trim();
            if !provider_id.is_empty() && !model_id.is_empty() {
                return Some(AgentModelRef {
                    provider_id: provider_id.to_string(),
                    model_id: model_id.to_string(),
                });
            }
        }
    }
    let snapshot = parent_snapshot?;
    if let Some(selection) = snapshot.config.model_selection.as_ref() {
        let provider_id = selection.provider_id.trim();
        let model_id = selection.model_id.trim();
        if !provider_id.is_empty() && !model_id.is_empty() {
            return Some(AgentModelRef {
                provider_id: provider_id.to_string(),
                model_id: model_id.to_string(),
            });
        }
    }
    let provider_id = snapshot.config.provider.trim();
    let model_id = snapshot.config.model.trim();
    if !provider_id.is_empty() && !model_id.is_empty() {
        return Some(AgentModelRef {
            provider_id: provider_id.to_string(),
            model_id: model_id.to_string(),
        });
    }
    None
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SubagentRunStatus {
    Completed,
    Cancelled,
    Failed,
}

impl SubagentRunStatus {
    fn as_str(self) -> &'static str {
        match self {
            Self::Completed => "completed",
            Self::Cancelled => "cancelled",
            Self::Failed => "failed",
        }
    }

    fn task_status(self) -> SubagentTaskStatus {
        match self {
            Self::Completed => SubagentTaskStatus::Completed,
            Self::Cancelled => SubagentTaskStatus::Cancelled,
            Self::Failed => SubagentTaskStatus::Failed,
        }
    }
}

struct SubagentOutcome {
    status: SubagentRunStatus,
    summary: String,
    /// Raw/partial report text recovered from the child (unscanned,
    /// untruncated). `None` when no output was produced or the run was
    /// cancelled.
    report: Option<String>,
    /// True when `report` is partial output recovered before the child was
    /// cut off (failed runs only).
    partial: bool,
    /// Stable diagnostic error code (`subagent_failed`, ...); `None` for
    /// completed/cancelled outcomes.
    error_code: Option<String>,
    duration_ms: u64,
    total_tokens: u64,
    tool_call_count: u32,
}

impl SubagentOutcome {
    fn failed(summary: impl Into<String>) -> Self {
        Self {
            status: SubagentRunStatus::Failed,
            summary: summary.into(),
            report: None,
            partial: false,
            error_code: Some(SUBAGENT_FAILED_ERROR_CODE.to_string()),
            duration_ms: 0,
            total_tokens: 0,
            tool_call_count: 0,
        }
    }
}

struct ChildTurnSpec {
    runtime: Arc<WorkspaceAgentRuntime>,
    workspace_path: PathBuf,
    workspace_identity: Option<String>,
    parent_session_id: String,
    child_session_id: String,
    prompt: String,
    system_prompt: Option<String>,
    mode: CollaborationMode,
    model: Option<AgentModelRef>,
    max_turns: Option<u32>,
    max_total_tokens: Option<u64>,
    timeout_ms: Option<u64>,
    scope: ToolScope,
    agent_cancel: AgentCancelToken,
    /// Parent tool-call cancel token (foreground only; background children
    /// are independent of the parent turn/tool call).
    parent_cancel: Option<ToolsCancelToken>,
    child_cancel: ToolsCancelToken,
    mirror: SubagentMirrorContext,
}

struct SettlementContext {
    runtime: Arc<WorkspaceAgentRuntime>,
    registry: Arc<SubagentRegistry>,
    parent_session_id: String,
    turn_id: Option<String>,
    trace_id: String,
    parent_tool_call_id: String,
    agent_id: String,
    task_id: String,
    execution_id: String,
    child_session_id: String,
    agent_type: String,
    description: String,
    depth: u32,
    root_session_id: String,
    background: bool,
    spawned_payload: Value,
    mirror: SubagentMirrorContext,
    output_file: Option<String>,
    started_at_ms: i64,
}

async fn settle_subagent(
    context: SettlementContext,
    spec: ChildTurnSpec,
    result_tx: oneshot::Sender<Result<SubagentOutcome, String>>,
) {
    if let Err(error) = context
        .runtime
        .emit_subagent_event(
            &context.parent_session_id,
            context.turn_id.as_deref(),
            &context.trace_id,
            SessionEventType::SubagentSpawned,
            &context.spawned_payload,
        )
        .await
    {
        tracing::warn!(
            agent_id = %context.agent_id,
            message = %error.message,
            "failed to emit subagent_spawned; cancelling subagent launch"
        );
        context.registry.finish_with_state(
            &context.task_id,
            &context.execution_id,
            ParticipantState::Failed,
        );
        let _ = result_tx.send(Err(format!(
            "failed to emit subagent_spawned: {}",
            error.message
        )));
        return;
    }

    let outcome = run_child_outcome(spec).await;
    finalize_subagent_outcome(&context, outcome, Some(result_tx)).await;
}

/// Runs a detached background subagent settlement: emits `subagent_spawned`,
/// runs the child turn, emits exactly one `subagent_stopped`, records terminal
/// task state and queues the parent completion notification.
async fn settle_background_subagent(context: SettlementContext, spec: ChildTurnSpec) {
    if let Err(error) = context
        .runtime
        .emit_subagent_event(
            &context.parent_session_id,
            context.turn_id.as_deref(),
            &context.trace_id,
            SessionEventType::SubagentSpawned,
            &context.spawned_payload,
        )
        .await
    {
        tracing::warn!(
            agent_id = %context.agent_id,
            message = %error.message,
            "failed to emit subagent_spawned for background subagent"
        );
        let outcome = SubagentOutcome::failed(format!(
            "failed to emit subagent_spawned: {}",
            error.message
        ));
        finalize_subagent_outcome(&context, outcome, None).await;
        return;
    }

    let outcome = run_child_outcome(spec).await;
    finalize_subagent_outcome(&context, outcome, None).await;
}

/// Runs the child turn in its own task so a panic still settles into a failed
/// outcome and a single `subagent_stopped` event.
async fn run_child_outcome(spec: ChildTurnSpec) -> SubagentOutcome {
    match tokio::spawn(run_child_turn(spec)).await {
        Ok(outcome) => outcome,
        Err(join_error) => SubagentOutcome::failed(format!("subagent task failed: {join_error}")),
    }
}

async fn finalize_subagent_outcome(
    context: &SettlementContext,
    outcome: SubagentOutcome,
    result_tx: Option<oneshot::Sender<Result<SubagentOutcome, String>>>,
) {
    // Safety net: a subagent that ends (completed/failed/cancelled/stopped)
    // while one of its mirrored interactions is still pending must not leave
    // a ghost dialog in the root session projection.
    context
        .runtime
        .cleanup_mirrored_interactions(&context.mirror, &context.trace_id)
        .await;
    let summary = truncate_summary(&outcome.summary, SUBAGENT_STOPPED_SUMMARY_MAX_CHARS);
    let report = outcome_report(&outcome);
    // Persist the raw report/partial output and metadata before announcing the
    // terminal event so consumers that observe `subagent_stopped` can read
    // the files. A write failure is warned and never blocks settlement.
    if let Some(output_file) = context.output_file.as_deref() {
        let metadata = SubagentRunMetadata {
            schema_version: SUBAGENT_OUTPUT_METADATA_SCHEMA_VERSION,
            agent_id: context.agent_id.clone(),
            task_id: context.task_id.clone(),
            execution_id: context.execution_id.clone(),
            child_session_id: context.child_session_id.clone(),
            parent_session_id: context.parent_session_id.clone(),
            parent_tool_call_id: context.parent_tool_call_id.clone(),
            agent_type: context.agent_type.clone(),
            description: context.description.clone(),
            status: outcome.status.as_str().to_string(),
            output_file: output_file.to_string(),
            started_at_ms: context.started_at_ms,
            ended_at_ms: now_unix_ms(),
            total_duration_ms: outcome.duration_ms,
            total_tokens: outcome.total_tokens,
            total_tool_use_count: outcome.tool_call_count,
        };
        let output_text = subagent_output_file_text(
            outcome.status.as_str(),
            outcome.report.as_deref(),
            outcome.partial,
            &outcome.summary,
        );
        let paths = context.runtime.paths().clone();
        let parent_session_id = context.parent_session_id.clone();
        let agent_id = context.agent_id.clone();
        match tokio::task::spawn_blocking(move || {
            write_subagent_output_artifacts(
                &paths,
                &parent_session_id,
                &agent_id,
                &metadata,
                &output_text,
            )
        })
        .await
        {
            Ok(Ok(_)) => {}
            Ok(Err(error)) => tracing::warn!(
                agent_id = %context.agent_id,
                error = %error,
                "failed to write subagent output artifacts"
            ),
            Err(error) => tracing::warn!(
                agent_id = %context.agent_id,
                error = %error,
                "subagent output artifact task failed"
            ),
        }
    }
    let mut stopped_payload = json!({
        "agentId": context.agent_id,
        "taskId": context.task_id,
        "executionId": context.execution_id,
        "childSessionId": context.child_session_id,
        "parentSessionId": context.parent_session_id,
        "parentToolCallId": context.parent_tool_call_id,
        "agentType": context.agent_type,
        "description": context.description,
        "status": outcome.status.as_str(),
        "summary": summary,
        "background": context.background,
        "depth": context.depth,
        "rootSessionId": context.root_session_id,
        "totalDurationMs": outcome.duration_ms,
        "totalTokens": outcome.total_tokens,
        "totalToolUseCount": outcome.tool_call_count,
        "report": report,
    });
    if let Some(error_code) = outcome
        .error_code
        .as_deref()
        .map(str::trim)
        .filter(|code| !code.is_empty())
    {
        if let Some(object) = stopped_payload.as_object_mut() {
            object.insert(
                "errorCode".to_string(),
                Value::String(error_code.to_string()),
            );
        }
    }
    if let Some(output_file) = context
        .output_file
        .as_deref()
        .map(str::trim)
        .filter(|path| !path.is_empty())
    {
        if let Some(object) = stopped_payload.as_object_mut() {
            object.insert(
                "outputFile".to_string(),
                Value::String(output_file.to_string()),
            );
        }
    }
    if let Err(error) = context
        .runtime
        .emit_subagent_event(
            &context.parent_session_id,
            context.turn_id.as_deref(),
            &context.trace_id,
            SessionEventType::SubagentStopped,
            &stopped_payload,
        )
        .await
    {
        tracing::warn!(
            agent_id = %context.agent_id,
            message = %error.message,
            "failed to emit subagent_stopped"
        );
    }
    context.registry.settle_task(
        &context.task_id,
        &context.execution_id,
        SubagentTaskCompletion {
            status: outcome.status.task_status(),
            summary: summary.clone(),
            report: outcome.report.clone(),
            error_code: outcome.error_code.clone(),
            duration_ms: outcome.duration_ms,
            total_tokens: outcome.total_tokens,
            tool_call_count: outcome.tool_call_count,
        },
    );
    if let Some(result_tx) = result_tx {
        let _ = result_tx.send(Ok(outcome));
    }
}

async fn run_child_turn(spec: ChildTurnSpec) -> SubagentOutcome {
    let ChildTurnSpec {
        runtime,
        workspace_path,
        workspace_identity,
        parent_session_id,
        child_session_id,
        prompt,
        system_prompt,
        mode,
        model,
        max_turns,
        max_total_tokens,
        timeout_ms,
        scope,
        agent_cancel,
        parent_cancel,
        child_cancel,
        mirror,
    } = spec;
    // Cancellation bridge owns the child agent token: parent-turn cancel
    // (foreground only) or registry cancel (stop_subagent /
    // cancel_subagents_for_session / close) cancels the running child turn;
    // dropping this guard (turn end or task abort/unwind) also cancels the
    // child token. The tokens are cloned for the timeout race check below.
    let _bridge = SubagentCancelBridge::link(
        parent_cancel.clone(),
        child_cancel.clone(),
        agent_cancel.clone(),
    );
    let started = Instant::now();
    // A background child stopped/cancelled before its turn could start (for
    // example an immediate stop or session close) settles as cancelled
    // without creating a child session or issuing a provider request.
    if agent_cancel.is_cancelled() {
        return SubagentOutcome {
            status: SubagentRunStatus::Cancelled,
            summary: "Subagent was cancelled.".to_string(),
            report: None,
            partial: false,
            error_code: None,
            duration_ms: started.elapsed().as_millis() as u64,
            total_tokens: 0,
            tool_call_count: 0,
        };
    }
    let mut request = AgentTurnRequest::new(workspace_path, child_session_id.clone(), prompt)
        .with_parent_session_id(parent_session_id)
        .with_runtime_scope(RuntimeScope::Subagent)
        .with_mode(mode)
        .with_cancel(agent_cancel.clone())
        .with_allowed_tools(scope.allowed_tools.clone())
        .with_disallowed_tools(scope.disallowed_tools.clone())
        .with_subagent_mirror(mirror);
    if let Some(identity) = workspace_identity {
        request = request.with_workspace_identity(identity);
    }
    if let Some(model) = model {
        request = request.with_model(model.provider_id, model.model_id);
    }
    if let Some(system_prompt) = system_prompt {
        if !system_prompt.trim().is_empty() {
            request = request.with_system_prompt(system_prompt);
        }
    }
    if let Some(max_turns) = max_turns {
        request = request.with_max_steps(max_turns);
    }
    if let Some(max_total_tokens) = max_total_tokens {
        request = request.with_max_total_tokens(max_total_tokens);
    }
    // Explicit wall-clock timeout: race the child turn against a sleep. On
    // timeout the child cancel token fires, the turn gets a bounded grace
    // window to unwind, descendants are cancelled, and the future is dropped
    // so no work continues past settlement. An external stop that raced ahead
    // of (or coincided with) the timeout stays `cancelled`, never overridden.
    let turn_result = match timeout_ms {
        None => runtime.run_turn(request).await,
        Some(timeout_ms) => {
            let mut fut = Box::pin(runtime.run_turn(request));
            let selected = tokio::select! {
                biased;
                result = &mut fut => Some(result),
                _ = tokio::time::sleep(Duration::from_millis(timeout_ms)) => None,
            };
            match selected {
                Some(result) => result,
                None => {
                    let externally_stopped = child_cancel.is_cancelled()
                        || parent_cancel
                            .as_ref()
                            .is_some_and(|cancel| cancel.is_cancelled());
                    agent_cancel.cancel();
                    let tail = tokio::time::timeout(
                        Duration::from_millis(SUBAGENT_TIMEOUT_GRACE_MS),
                        &mut fut,
                    )
                    .await;
                    let (total_tokens, tool_call_count) = match &tail {
                        Ok(Ok(turn)) => (
                            turn.outcome.usage_total_tokens,
                            turn.outcome.tool_call_count,
                        ),
                        _ => (0, 0),
                    };
                    drop(tail);
                    drop(fut);
                    runtime.cancel_subagents_for_session(&child_session_id);
                    let duration_ms = started.elapsed().as_millis() as u64;
                    if externally_stopped {
                        return SubagentOutcome {
                            status: SubagentRunStatus::Cancelled,
                            summary: "Subagent was cancelled.".to_string(),
                            report: None,
                            partial: false,
                            error_code: None,
                            duration_ms,
                            total_tokens,
                            tool_call_count,
                        };
                    }
                    let report = runtime
                        .last_assistant_text(&child_session_id)
                        .await
                        .filter(|text| !text.trim().is_empty());
                    let partial = report.is_some();
                    return SubagentOutcome {
                        status: SubagentRunStatus::Failed,
                        summary: format!(
                            "subagent_timeout: subagent exceeded timeout of {timeout_ms}ms"
                        ),
                        report,
                        partial,
                        error_code: Some("subagent_timeout".to_string()),
                        duration_ms,
                        total_tokens,
                        tool_call_count,
                    };
                }
            }
        }
    };
    match turn_result {
        Ok(turn) => {
            let outcome = turn.outcome;
            let duration_ms = outcome.duration_ms;
            let total_tokens = outcome.usage_total_tokens;
            let tool_call_count = outcome.tool_call_count;
            match outcome.result_type {
                TurnResultType::Success => {
                    // Final response when non-empty; otherwise fall back to
                    // the last non-empty visible assistant text in the child
                    // transcript (for example an empty closing step).
                    let report = match non_empty_report_text(outcome.response) {
                        Some(report) => Some(report),
                        None => runtime
                            .last_assistant_text(&child_session_id)
                            .await
                            .filter(|text| !text.trim().is_empty()),
                    };
                    let summary = report
                        .clone()
                        .unwrap_or_else(|| "Subagent completed with no output.".to_string());
                    SubagentOutcome {
                        status: SubagentRunStatus::Completed,
                        summary,
                        report,
                        partial: false,
                        error_code: None,
                        duration_ms,
                        total_tokens,
                        tool_call_count,
                    }
                }
                TurnResultType::Cancelled => SubagentOutcome {
                    status: SubagentRunStatus::Cancelled,
                    summary: "Subagent was cancelled.".to_string(),
                    report: None,
                    partial: false,
                    error_code: None,
                    duration_ms,
                    total_tokens,
                    tool_call_count,
                },
                TurnResultType::ErrorMaxBudget => {
                    let used = outcome.usage_total_tokens;
                    let report = match non_empty_report_text(outcome.response) {
                        Some(report) => Some(report),
                        None => runtime
                            .last_assistant_text(&child_session_id)
                            .await
                            .filter(|text| !text.trim().is_empty()),
                    };
                    let partial = report.is_some();
                    let max_tokens = max_total_tokens.unwrap_or(DEFAULT_SUBAGENT_MAX_TOKENS);
                    // The child loop already stopped on its own; still cancel
                    // any nested descendants it may have launched so nothing
                    // keeps running past the terminal outcome.
                    runtime.cancel_subagents_for_session(&child_session_id);
                    SubagentOutcome {
                        status: SubagentRunStatus::Failed,
                        summary: format!(
                            "subagent_budget_exceeded: subagent exceeded its token budget (max {max_tokens}, used {used})"
                        ),
                        report,
                        partial,
                        error_code: Some("subagent_budget_exceeded".to_string()),
                        duration_ms,
                        total_tokens,
                        tool_call_count,
                    }
                }
                other => {
                    let report = match non_empty_report_text(outcome.response) {
                        Some(report) => Some(report),
                        None => runtime
                            .last_assistant_text(&child_session_id)
                            .await
                            .filter(|text| !text.trim().is_empty()),
                    };
                    let partial = report.is_some();
                    let message = outcome
                        .error
                        .as_ref()
                        .map(|error| error.message.trim().to_string())
                        .filter(|message| !message.is_empty())
                        .unwrap_or_else(|| format!("Subagent turn failed ({})", other.as_str()));
                    SubagentOutcome {
                        status: SubagentRunStatus::Failed,
                        summary: message,
                        report,
                        partial,
                        error_code: Some(SUBAGENT_FAILED_ERROR_CODE.to_string()),
                        duration_ms,
                        total_tokens,
                        tool_call_count,
                    }
                }
            }
        }
        Err(error) => {
            let cancelled = error.is_cancellation() || agent_cancel.is_cancelled();
            let duration_ms = started.elapsed().as_millis() as u64;
            if cancelled {
                SubagentOutcome {
                    status: SubagentRunStatus::Cancelled,
                    summary: "Subagent was cancelled.".to_string(),
                    report: None,
                    partial: false,
                    error_code: None,
                    duration_ms,
                    total_tokens: 0,
                    tool_call_count: 0,
                }
            } else {
                // Provider/store failure after earlier steps: recover the
                // last visible assistant text as a partial report.
                let report = runtime
                    .last_assistant_text(&child_session_id)
                    .await
                    .filter(|text| !text.trim().is_empty());
                let partial = report.is_some();
                let summary = if error.message.trim().is_empty() {
                    "Subagent turn failed.".to_string()
                } else {
                    error.message
                };
                SubagentOutcome {
                    status: SubagentRunStatus::Failed,
                    summary,
                    report,
                    partial,
                    error_code: Some(SUBAGENT_FAILED_ERROR_CODE.to_string()),
                    duration_ms,
                    total_tokens: 0,
                    tool_call_count: 0,
                }
            }
        }
    }
}

fn non_empty_report_text(text: String) -> Option<String> {
    if text.trim().is_empty() {
        None
    } else {
        Some(text)
    }
}

/// Minimum over the declared `Some` values (stricter wins); `None` when no
/// constraint was declared.
fn min_some_u64<const N: usize>(values: [Option<u64>; N]) -> Option<u64> {
    values.into_iter().flatten().min()
}

fn outcome_report(outcome: &SubagentOutcome) -> SubagentReport {
    let summary = truncate_summary(&outcome.summary, SUBAGENT_STOPPED_SUMMARY_MAX_CHARS);
    SubagentReport::from_outcome(outcome.status.as_str(), &summary, outcome.total_tokens)
}

fn completed_tool_value(
    agent_id: &str,
    generation: u64,
    agent_type: &str,
    child_session_id: &str,
    outcome: &SubagentOutcome,
) -> Value {
    let report = outcome_report(outcome);
    json!({
        "status": "completed",
        "agentId": agent_id,
        "generation": generation,
        "agentType": agent_type,
        "childSessionId": child_session_id,
        "content": [{ "type": "text", "text": outcome.summary }],
        "report": report,
        "totalDurationMs": outcome.duration_ms,
        "totalTokens": outcome.total_tokens,
        "totalToolUseCount": outcome.tool_call_count,
    })
}

#[allow(clippy::too_many_arguments)]
fn async_launched_tool_value(
    agent_id: &str,
    task_id: &str,
    execution_id: &str,
    generation: u64,
    agent_type: &str,
    description: &str,
    prompt: &str,
    child_session_id: &str,
    background_task_id: &str,
    output_file: Option<&str>,
    can_read_output_file: bool,
) -> Value {
    let mut value = json!({
        "status": "async_launched",
        "isAsync": true,
        "background": true,
        "agentId": agent_id,
        "taskId": task_id,
        "executionId": execution_id,
        "generation": generation,
        "agentType": agent_type,
        "description": description,
        "prompt": prompt,
        "childSessionId": child_session_id,
        "backgroundTaskId": background_task_id,
        "canReadOutputFile": can_read_output_file,
    });
    if let Some(output_file) = output_file.map(str::trim).filter(|path| !path.is_empty()) {
        if let Some(object) = value.as_object_mut() {
            object.insert(
                "outputFile".to_string(),
                Value::String(output_file.to_string()),
            );
        }
    }
    value
}

fn truncate_summary(text: &str, max_chars: usize) -> String {
    if text.chars().count() <= max_chars {
        text.to_string()
    } else {
        text.chars().take(max_chars).collect()
    }
}

/// Bridges the parent turn's `witcode-tools` cancellation token and the
/// registry-owned child cancellation token into the child's `witcode-agent`
/// cancellation token. Dropping the guard aborts the bridge task and cancels
/// the child token.
struct SubagentCancelBridge {
    handle: Option<tokio::task::JoinHandle<()>>,
    target: AgentCancelToken,
}

impl SubagentCancelBridge {
    fn link(
        parent_cancel: Option<ToolsCancelToken>,
        child_cancel: ToolsCancelToken,
        target: AgentCancelToken,
    ) -> Self {
        if parent_cancel
            .as_ref()
            .is_some_and(ToolsCancelToken::is_cancelled)
            || child_cancel.is_cancelled()
        {
            target.cancel();
            return Self {
                handle: None,
                target,
            };
        }
        let bridge_target = target.clone();
        let handle = tokio::spawn(async move {
            match parent_cancel {
                Some(parent_cancel) => {
                    tokio::select! {
                        _ = parent_cancel.cancelled() => {}
                        _ = child_cancel.cancelled() => {}
                    }
                }
                None => child_cancel.cancelled().await,
            }
            bridge_target.cancel();
        });
        Self {
            handle: Some(handle),
            target,
        }
    }
}

impl Drop for SubagentCancelBridge {
    fn drop(&mut self) {
        if let Some(handle) = self.handle.take() {
            handle.abort();
        }
        self.target.cancel();
    }
}

/// Waits (bounded) until the token's entry settles.
pub(crate) async fn wait_for_settlement(mut settled: watch::Receiver<bool>) {
    let _ = tokio::time::timeout(STOP_SETTLE_WAIT_TIMEOUT, async {
        loop {
            let done = *settled.borrow();
            if done {
                break;
            }
            if settled.changed().await.is_err() {
                break;
            }
        }
    })
    .await;
}

#[cfg(test)]
mod durable_registry_tests {
    use super::*;
    use crate::agent::subagent_store::SubagentTaskStore;

    fn reservation() -> SubagentReservation {
        SubagentReservation {
            agent_id: "agent_1".to_string(),
            task_id: "task_1".to_string(),
            execution_id: "exec_1".to_string(),
            parent_session_id: "ses_parent".to_string(),
            child_session_id: "subagent_1".to_string(),
            agent_type: "general-purpose".to_string(),
            description: "durable test".to_string(),
            tools: None,
            disallowed_tools: Vec::new(),
            cancel: ToolsCancelToken::new(),
        }
    }

    #[test]
    fn finish_rolls_back_durable_reservation_without_history() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("subagents").join("tasks.json");
        let registry =
            SubagentRegistry::open_with_store(SubagentTaskStore::at(&path), 3, 20).expect("open");
        registry
            .try_reserve_with_options(
                reservation(),
                SubagentReservationOptions {
                    background: true,
                    parent_tool_call_id: Some("tc_1".to_string()),
                },
            )
            .expect("reserve");
        assert!(path.exists());
        assert!(registry.finish("task_1", "exec_1"));
        assert!(registry.is_empty());
        assert!(registry.last_store_error().is_none());

        let reopened =
            SubagentRegistry::open_with_store(SubagentTaskStore::at(&path), 3, 20).expect("reopen");
        assert!(reopened.list_tasks(None).is_empty());
        assert!(reopened.recovery_report().interrupted_tasks.is_empty());
        assert_eq!(reopened.recovery_report().loaded_tasks, 0);
    }

    #[test]
    fn settle_store_failure_is_diagnosed_and_keeps_in_memory_settlement() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("subagents").join("tasks.json");
        let registry =
            SubagentRegistry::open_with_store(SubagentTaskStore::at(&path), 3, 20).expect("open");
        registry
            .try_reserve_with_options(
                reservation(),
                SubagentReservationOptions {
                    background: true,
                    parent_tool_call_id: None,
                },
            )
            .expect("reserve");

        // Sabotage the store after the reservation was written: replace the
        // store directory with a regular file so the terminal write fails.
        std::fs::remove_dir_all(path.parent().expect("store parent")).unwrap();
        std::fs::write(path.parent().expect("store parent"), b"blocked").unwrap();

        assert!(registry.settle_task(
            "task_1",
            "exec_1",
            SubagentTaskCompletion {
                status: SubagentTaskStatus::Completed,
                summary: "finished".to_string(),
                report: None,
                error_code: None,
                duration_ms: 5,
                total_tokens: 3,
                tool_call_count: 1,
            },
        ));
        assert!(registry.is_empty());
        let error = registry
            .last_store_error()
            .expect("store failure must be recorded for diagnostics");
        assert!(
            error.contains("subagent task store"),
            "diagnostic must name the task store: {error}"
        );
        let history = registry.list_tasks(Some("ses_parent"));
        assert_eq!(history.len(), 1);
        assert_eq!(history[0].status, SubagentTaskStatus::Completed);
        assert_eq!(history[0].summary.as_deref(), Some("finished"));
        assert_eq!(
            registry.pending_background_notifications("ses_parent"),
            1,
            "in-memory completion notice still queues; only durability failed"
        );
    }
}
