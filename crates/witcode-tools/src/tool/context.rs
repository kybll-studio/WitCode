//! Tool execution context and session ports.

use crate::error::{CoreError, CoreErrorType};
use crate::tool::cancel::CancelToken;
use crate::tool::handlers::bash_cmd_readonly::CmdReadonlyHost;
use crate::tool::ports::ToolPorts;
use crate::tool::read_state::ReadFileStateMap;
use crate::types::{CollaborationMode, RiskLevel};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::Mutex;
use witcode_shared::PreinstalledEnvironment;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ShellDialect {
    Posix,
    GitBash,
    Cmd,
    LegacyShell,
    #[serde(rename = "powershell")]
    PowerShell,
}

impl ShellDialect {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Posix => "posix",
            Self::GitBash => "git-bash",
            Self::Cmd => "cmd",
            Self::LegacyShell => "legacy-shell",
            Self::PowerShell => "powershell",
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ShellSelection {
    pub dialect: ShellDialect,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path: Option<PathBuf>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<String>,
}

impl Default for ShellSelection {
    fn default() -> Self {
        Self {
            dialect: ShellDialect::Posix,
            path: None,
            source: None,
        }
    }
}

impl ShellSelection {
    pub fn posix() -> Self {
        Self::default()
    }

    pub fn cmd(path: impl Into<PathBuf>) -> Self {
        Self {
            dialect: ShellDialect::Cmd,
            path: Some(path.into()),
            source: Some("user-config".into()),
        }
    }

    pub fn legacy_shell() -> Self {
        Self {
            dialect: ShellDialect::LegacyShell,
            path: None,
            source: Some("legacy-fallback".into()),
        }
    }
}

/// Detect the default shell selection for the current platform and environment.
///
/// Non-Windows keeps the historical POSIX `/bin/sh` behavior. Windows prefers an
/// explicitly located Git Bash and falls back to PowerShell so Bash tool calls
/// never depend on a bare `bash` executable being present on PATH.
pub fn detect_shell_selection_from_env() -> ShellSelection {
    detect_shell_selection(cfg!(windows), &|key| std::env::var(key).ok(), &|path| {
        path.is_file()
    })
}

/// Pure, testable shell detection. `is_windows` selects Windows discovery;
/// `get_env` and `is_file` inject environment and filesystem probes.
pub fn detect_shell_selection(
    is_windows: bool,
    get_env: &dyn Fn(&str) -> Option<String>,
    is_file: &dyn Fn(&std::path::Path) -> bool,
) -> ShellSelection {
    if !is_windows {
        return ShellSelection::posix();
    }
    if let Some(path) = find_git_bash(get_env, is_file) {
        return ShellSelection {
            dialect: ShellDialect::GitBash,
            path: Some(path),
            source: Some("discovered".to_string()),
        };
    }
    ShellSelection {
        dialect: ShellDialect::PowerShell,
        path: Some(find_powershell(get_env, is_file)),
        source: Some("fallback".to_string()),
    }
}

fn nonempty_env(get_env: &dyn Fn(&str) -> Option<String>, key: &str) -> Option<String> {
    get_env(key).and_then(|value| {
        let trimmed = value.trim().trim_matches('"').trim();
        if trimmed.is_empty() {
            None
        } else {
            Some(trimmed.to_string())
        }
    })
}

/// Join a Windows-style path string and relative components lexically so the
/// candidate is clean on any host OS (tests simulate Windows on any platform).
fn windows_join(base: &str, relative: &[&str]) -> String {
    let normalized = base.replace('/', "\\");
    let unc = normalized.starts_with("\\\\");
    let mut segments: Vec<String> = normalized
        .split('\\')
        .filter(|segment| !segment.is_empty())
        .map(|segment| segment.to_string())
        .collect();
    let min_len = if unc { 2 } else { 1 };
    for part in relative {
        if *part == ".." {
            if segments.len() > min_len {
                segments.pop();
            }
        } else if *part != "." && !part.is_empty() {
            segments.push((*part).replace('/', "\\"));
        }
    }
    let joined = segments.join("\\");
    if unc && !joined.is_empty() {
        format!("\\\\{joined}")
    } else {
        joined
    }
}

fn git_bash_from_path(
    get_env: &dyn Fn(&str) -> Option<String>,
    is_file: &dyn Fn(&std::path::Path) -> bool,
) -> Option<PathBuf> {
    let path_value = nonempty_env(get_env, "PATH")?;
    let dirs: Vec<String> = path_value
        .split(';')
        .map(|entry| entry.trim().trim_matches('"').trim())
        .filter(|entry| !entry.is_empty())
        .map(|entry| entry.to_string())
        .collect();
    for dir in &dirs {
        let candidate = PathBuf::from(windows_join(dir, &["bash.exe"]));
        if is_file(&candidate) {
            return Some(candidate);
        }
    }
    for dir in &dirs {
        let git = PathBuf::from(windows_join(dir, &["git.exe"]));
        if !is_file(&git) {
            continue;
        }
        for candidate in [
            windows_join(dir, &["..", "bin", "bash.exe"]),
            windows_join(dir, &["..", "..", "bin", "bash.exe"]),
        ] {
            let candidate = PathBuf::from(candidate);
            if is_file(&candidate) {
                return Some(candidate);
            }
        }
    }
    None
}

fn find_git_bash(
    get_env: &dyn Fn(&str) -> Option<String>,
    is_file: &dyn Fn(&std::path::Path) -> bool,
) -> Option<PathBuf> {
    for key in ["WITCODE_GIT_BASH_PATH", "CLAUDE_CODE_GIT_BASH_PATH"] {
        if let Some(value) = nonempty_env(get_env, key) {
            let candidate = PathBuf::from(value);
            if is_file(&candidate) {
                return Some(candidate);
            }
        }
    }
    if let Some(path) = git_bash_from_path(get_env, is_file) {
        return Some(path);
    }
    for fixed in [
        r"C:\Program Files\Git\bin\bash.exe",
        r"C:\Program Files (x86)\Git\bin\bash.exe",
    ] {
        let candidate = PathBuf::from(fixed);
        if is_file(&candidate) {
            return Some(candidate);
        }
    }
    for (env_key, relative) in [
        ("ProgramFiles", &["Git", "bin", "bash.exe"][..]),
        ("ProgramFiles(x86)", &["Git", "bin", "bash.exe"][..]),
        ("LOCALAPPDATA", &["Programs", "Git", "bin", "bash.exe"][..]),
        ("GIT_INSTALL_ROOT", &["bin", "bash.exe"][..]),
    ] {
        if let Some(base) = nonempty_env(get_env, env_key) {
            let candidate = PathBuf::from(windows_join(&base, relative));
            if is_file(&candidate) {
                return Some(candidate);
            }
        }
    }
    None
}

fn find_powershell(
    get_env: &dyn Fn(&str) -> Option<String>,
    is_file: &dyn Fn(&std::path::Path) -> bool,
) -> PathBuf {
    if let Some(system_root) = nonempty_env(get_env, "SystemRoot") {
        let candidate = PathBuf::from(windows_join(
            &system_root,
            &["System32", "WindowsPowerShell", "v1.0", "powershell.exe"],
        ));
        if is_file(&candidate) {
            return candidate;
        }
    }
    PathBuf::from("powershell.exe")
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum RuntimeScope {
    #[default]
    Main,
    Subagent,
}

/// Runtime permission capability resolution context (upstream
/// `ToolRuntimePermissionCapabilityContext`).
#[derive(Clone)]
pub struct ToolRuntimeContext {
    pub mode: CollaborationMode,
    pub bash_shell_selection: Option<ShellSelection>,
    pub runtime_scope: RuntimeScope,
    pub working_directory: Option<PathBuf>,
    pub workspace_root: Option<PathBuf>,
    pub cmd_host: CmdReadonlyHost,
}

impl std::fmt::Debug for ToolRuntimeContext {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ToolRuntimeContext")
            .field("mode", &self.mode)
            .field("bash_shell_selection", &self.bash_shell_selection)
            .field("runtime_scope", &self.runtime_scope)
            .field("working_directory", &self.working_directory)
            .field("workspace_root", &self.workspace_root)
            .finish()
    }
}

impl Default for ToolRuntimeContext {
    fn default() -> Self {
        Self {
            mode: CollaborationMode::Build,
            bash_shell_selection: None,
            runtime_scope: RuntimeScope::Main,
            working_directory: None,
            workspace_root: None,
            cmd_host: CmdReadonlyHost::from_env(),
        }
    }
}

/// Validation hook context (upstream `ToolInputValidationContext`).
#[derive(Debug, Clone, Default)]
pub struct ToolValidationContext {
    pub bash_shell_selection: Option<ShellSelection>,
    pub working_directory: Option<PathBuf>,
    /// Set by the executor when a background task registry is attached to the
    /// context; keeps the default `run_in_background` rejection fail-closed.
    pub allow_background_bash: bool,
}

/// Input resolution hook context (upstream `ToolInputResolutionContext`).
#[derive(Debug, Clone, Default)]
pub struct ToolResolutionContext {
    pub working_directory: Option<PathBuf>,
    pub session_id: Option<String>,
}

// -----------------------------------------------
// Todo state
// -----------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TodoStatus {
    Pending,
    InProgress,
    Completed,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TodoPriority {
    High,
    Medium,
    Low,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TodoItem {
    pub content: String,
    pub status: TodoStatus,
    pub priority: TodoPriority,
}

/// Minimal trusted view of a `botGroupSource` attached to an admitted user
/// input intent (`metadata.conversationInputIntent`).
///
/// The host maps the full `BotGroupInputSource` JSON into this projection so
/// the tools crate can validate the authorization fields and the selected
/// history snapshot index without carrying the whole opaque `topicContext`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TopicInputBotGroupSource {
    pub bot_id: String,
    pub chat_id: String,
    #[serde(default)]
    pub thread_id: Option<String>,
    #[serde(default)]
    pub authorization_id: Option<String>,
    /// Minimal view of `topicHistory.resourceMessages`: `(messageId, count)`.
    /// `Some` means the intent carried a topicHistory snapshot (`None` means
    /// any snapshot is a topicContext snapshot).
    #[serde(default)]
    pub resource_messages: Option<Vec<TopicResourceMessageCount>>,
    /// Minimal view of `topicContext.messages`: `(id, attachment_count)`.
    #[serde(default)]
    pub topic_context_messages: Option<Vec<TopicContextMessage>>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TopicResourceMessageCount {
    pub message_id: String,
    pub count: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TopicContextMessage {
    pub id: String,
    #[serde(default)]
    pub attachment_count: usize,
}

/// Trusted intent of the latest non-synthetic user input for a session,
/// deserialized from persisted/projected `conversationInputIntent`.
///
/// `bot_group_source` is `None` when the input was not an admitted bot-group
/// input; handlers must treat that as no topic authorization (fail-closed).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TopicInputIntent {
    pub source_command_id: String,
    pub bot_group_source: Option<TopicInputBotGroupSource>,
}

/// Validate the structural invariants of a projected trusted bot-group
/// source against upstream `identitySchema` (`reader.ts:11-33`).
///
/// Upstream fails the whole authorization parse when
/// `topicHistory.resourceMessages[].count` is not a positive integer, or when
/// required authorization ids are missing/empty (and therefore returns
/// `NO_ADMITTED_TOPIC_AUTHORIZATION_MESSAGE` even when the tool input has no
/// `inputId`). `Some(vec![])` remains valid: it represents a topicHistory
/// snapshot with an empty resource index. Like the handler, this validator is
/// stricter than upstream `min(1)` by rejecting whitespace-only ids.
///
/// The error message is fixed and bounded so callers can log or surface it
/// without echoing untrusted values. Hosts may reuse this when mapping a full
/// `BotGroupInputSource` into [`TopicInputBotGroupSource`].
pub fn validate_topic_input_source(source: &TopicInputBotGroupSource) -> Result<(), &'static str> {
    if source.bot_id.trim().is_empty() {
        return Err("topic botGroupSource.botId must be a non-blank string");
    }
    if source.chat_id.trim().is_empty() {
        return Err("topic botGroupSource.chatId must be a non-blank string");
    }
    if !matches!(source.thread_id.as_deref(), Some(value) if !value.trim().is_empty()) {
        return Err("topic botGroupSource.threadId must be a non-blank string");
    }
    if !matches!(source.authorization_id.as_deref(), Some(value) if !value.trim().is_empty()) {
        return Err("topic botGroupSource.authorizationId must be a non-blank string");
    }
    if let Some(records) = &source.resource_messages {
        if records.iter().any(|record| record.count <= 0) {
            return Err(
                "topic botGroupSource.topicHistory.resourceMessages[].count must be a positive integer",
            );
        }
    }
    Ok(())
}

pub trait SessionStorePort: Send + Sync {
    fn read_todos(&self, session_id: &str) -> Result<Vec<TodoItem>, CoreError>;
    fn update_todos(&self, session_id: &str, todos: Vec<TodoItem>) -> Result<(), CoreError>;
    /// Read the persisted session goal (`GoalRead`). Optional so existing
    /// session stores keep compiling and simply report "no goal".
    fn read_goal(&self, _session_id: &str) -> Result<Option<serde_json::Value>, CoreError> {
        Ok(None)
    }
    /// Read the trusted input intent of the latest admitted user input for
    /// `session_id`. When `input_id` is provided, the store must only return
    /// an intent whose `source_command_id` matches it (scanning older inputs
    /// newest-first like upstream `reader.ts`).
    ///
    /// Defaults to `None` so existing stores fail closed (no topic
    /// authorization).
    fn read_topic_input_intent(
        &self,
        _session_id: &str,
        _input_id: Option<&str>,
    ) -> Result<Option<TopicInputIntent>, CoreError> {
        Ok(None)
    }
}

#[derive(Debug, Clone, Default)]
pub struct SessionModeTransitionInput {
    pub tool_call_id: Option<String>,
    pub trace_id: Option<String>,
    pub turn_id: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct EnterPlanModeTransition {
    pub mode: CollaborationMode,
    pub previous_mode: CollaborationMode,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub plan_enabled: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub previous_plan_enabled: Option<bool>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ExitPlanModeTransition {
    pub mode: CollaborationMode,
    pub previous_mode: CollaborationMode,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub plan_enabled: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub previous_plan_enabled: Option<bool>,
}

pub fn ensure_non_plan_mode(mode: CollaborationMode) -> CollaborationMode {
    match mode {
        CollaborationMode::Plan | CollaborationMode::Auto => CollaborationMode::Build,
        other => other,
    }
}

pub trait SessionModePort: Send + Sync {
    fn supports_permission_full_access(&self) -> Option<bool> {
        None
    }
    fn is_plan_enabled(&self) -> Option<bool>;
    fn get_mode(&self) -> CollaborationMode;
    fn get_pre_plan_mode(&self) -> Option<CollaborationMode>;
    fn enter_plan_mode(
        &self,
        input: Option<&SessionModeTransitionInput>,
    ) -> Result<EnterPlanModeTransition, CoreError>;
    fn exit_plan_mode(
        &self,
        input: Option<&SessionModeTransitionInput>,
    ) -> Result<ExitPlanModeTransition, CoreError>;
}

// -----------------------------------------------
// In-memory session state (reference implementation of both ports)
// -----------------------------------------------

#[derive(Debug)]
struct InMemoryState {
    todos: HashMap<String, Vec<TodoItem>>,
    mode: CollaborationMode,
    plan_enabled: Option<bool>,
    pre_plan_mode: Option<CollaborationMode>,
}

pub struct InMemorySessionState {
    inner: Mutex<InMemoryState>,
}

impl InMemorySessionState {
    pub fn new(mode: CollaborationMode) -> Self {
        Self {
            inner: Mutex::new(InMemoryState {
                todos: HashMap::new(),
                mode,
                plan_enabled: None,
                pre_plan_mode: None,
            }),
        }
    }

    pub fn set_mode(&self, mode: CollaborationMode, plan_enabled: Option<bool>) {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        inner.mode = mode;
        inner.plan_enabled = plan_enabled;
        if mode == CollaborationMode::Plan {
            inner.plan_enabled = Some(true);
        }
    }
}

impl Default for InMemorySessionState {
    fn default() -> Self {
        Self::new(CollaborationMode::Build)
    }
}

impl SessionStorePort for InMemorySessionState {
    fn read_todos(&self, session_id: &str) -> Result<Vec<TodoItem>, CoreError> {
        let inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        Ok(inner.todos.get(session_id).cloned().unwrap_or_default())
    }

    fn update_todos(&self, session_id: &str, todos: Vec<TodoItem>) -> Result<(), CoreError> {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        inner.todos.insert(session_id.to_string(), todos);
        Ok(())
    }
}

impl SessionModePort for InMemorySessionState {
    fn is_plan_enabled(&self) -> Option<bool> {
        let inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        inner
            .plan_enabled
            .or_else(|| Some(inner.mode == CollaborationMode::Plan))
    }

    fn get_mode(&self) -> CollaborationMode {
        self.inner.lock().unwrap_or_else(|e| e.into_inner()).mode
    }

    fn get_pre_plan_mode(&self) -> Option<CollaborationMode> {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .pre_plan_mode
    }

    fn enter_plan_mode(
        &self,
        _input: Option<&SessionModeTransitionInput>,
    ) -> Result<EnterPlanModeTransition, CoreError> {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let previous_mode = inner.mode;
        let previous_plan_enabled = inner
            .plan_enabled
            .or_else(|| Some(previous_mode == CollaborationMode::Plan));
        if previous_mode != CollaborationMode::Plan {
            inner.pre_plan_mode = Some(previous_mode);
        }
        inner.mode = CollaborationMode::Plan;
        inner.plan_enabled = Some(true);
        Ok(EnterPlanModeTransition {
            mode: CollaborationMode::Plan,
            previous_mode,
            plan_enabled: Some(true),
            previous_plan_enabled,
        })
    }

    fn exit_plan_mode(
        &self,
        _input: Option<&SessionModeTransitionInput>,
    ) -> Result<ExitPlanModeTransition, CoreError> {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let active = inner
            .plan_enabled
            .unwrap_or(inner.mode == CollaborationMode::Plan)
            || inner.mode == CollaborationMode::Plan;
        if !active {
            return Err(CoreError::new(
                CoreErrorType::InvalidStateTransition,
                "You are not in plan mode. This tool is only for exiting plan mode after writing a plan. If your plan was already approved, continue with implementation.",
            )
            .recoverable(true));
        }
        let previous_mode = inner.mode;
        let previous_plan_enabled = inner.plan_enabled.or(Some(true));
        let next = ensure_non_plan_mode(inner.pre_plan_mode.unwrap_or(CollaborationMode::Build));
        inner.mode = next;
        inner.plan_enabled = Some(false);
        inner.pre_plan_mode = None;
        Ok(ExitPlanModeTransition {
            mode: next,
            previous_mode,
            plan_enabled: Some(false),
            previous_plan_enabled,
        })
    }
}

// -----------------------------------------------
// ToolContext
// -----------------------------------------------

/// Execution context handed to every tool handler.
pub struct ToolContext {
    /// Installer-backed environment snapshot injected into child processes.
    pub preinstalled_environment: Arc<PreinstalledEnvironment>,
    pub tool_call_id: String,
    pub session_id: String,
    pub turn_id: Option<String>,
    pub trace_id: String,
    pub working_directory: PathBuf,
    pub workspace_root: PathBuf,
    pub mode: CollaborationMode,
    pub plan_enabled: Option<bool>,
    pub shell_selection: ShellSelection,
    pub cancel: CancelToken,
    pub read_file_state: Arc<Mutex<ReadFileStateMap>>,
    pub session_store: Option<Arc<dyn SessionStorePort>>,
    pub session_mode_port: Option<Arc<dyn SessionModePort>>,
    pub cmd_host: CmdReadonlyHost,
    pub protected_write_paths: Vec<PathBuf>,
    pub memory_root: Option<PathBuf>,
    pub runtime_scope: RuntimeScope,
    pub automation_turn: bool,
    pub off_peak_turn: bool,
    pub input_adjustments: Option<std::collections::BTreeMap<String, serde_json::Value>>,
    pub ports: ToolPorts,
    /// Id of the scheduled automation currently executing, when any.
    pub automation_id: Option<String>,
    /// Override for the user's home directory (tests / sandboxed hosts).
    pub home_directory: Option<PathBuf>,
    /// Host-injected browser routing identity (G8 Q5). Never populated from
    /// model tool input; hosts may leave these `None` and resolve routes
    /// internally from the session/workspace mapping.
    pub browser_workspace_key: Option<String>,
    /// Host-injected remote session id for browser routing; `None` means local.
    pub browser_remote_session_id: Option<String>,
    /// Host-injected trusted window label hint for browser routing.
    pub browser_trusted_window_label: Option<String>,
    /// Session snapshot of the `nativeSearchEnhancementsEnabled` setting.
    ///
    /// When `false` the host degrades content search to a basic literal scan
    /// (see the `Grep` handler); `true` keeps the enhanced regex engine.
    /// Defaults to `true` (upstream schema default, preserves prior behavior).
    pub native_search_enhancements: bool,
}

impl std::fmt::Debug for ToolContext {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ToolContext")
            .field("tool_call_id", &self.tool_call_id)
            .field("session_id", &self.session_id)
            .field("working_directory", &self.working_directory)
            .field("workspace_root", &self.workspace_root)
            .field("mode", &self.mode)
            .field("plan_enabled", &self.plan_enabled)
            .field("shell_selection", &self.shell_selection)
            .finish()
    }
}

impl ToolContext {
    pub fn new(
        working_directory: impl Into<PathBuf>,
        workspace_root: impl Into<PathBuf>,
        session_id: impl Into<String>,
    ) -> Self {
        Self {
            preinstalled_environment: Arc::new(PreinstalledEnvironment::default()),
            tool_call_id: "call_test".to_string(),
            session_id: session_id.into(),
            turn_id: None,
            trace_id: "trace_test".to_string(),
            working_directory: working_directory.into(),
            workspace_root: workspace_root.into(),
            mode: CollaborationMode::Build,
            plan_enabled: None,
            shell_selection: detect_shell_selection_from_env(),
            cancel: CancelToken::new(),
            read_file_state: Arc::new(Mutex::new(ReadFileStateMap::default())),
            session_store: None,
            session_mode_port: None,
            cmd_host: CmdReadonlyHost::from_env(),
            protected_write_paths: Vec::new(),
            memory_root: None,
            runtime_scope: RuntimeScope::Main,
            automation_turn: false,
            off_peak_turn: false,
            input_adjustments: None,
            ports: ToolPorts::default(),
            automation_id: None,
            home_directory: None,
            browser_workspace_key: None,
            browser_remote_session_id: None,
            browser_trusted_window_label: None,
            native_search_enhancements: true,
        }
    }

    /// Sets the session snapshot of `nativeSearchEnhancementsEnabled`. When
    /// `false`, `Grep` degrades to basic literal search (no regex, multiline
    /// or context lines).
    pub fn with_native_search_enhancements(mut self, enabled: bool) -> Self {
        self.native_search_enhancements = enabled;
        self
    }

    /// Replaces the environment snapshot used by all child-process spawn points.
    pub fn with_preinstalled_environment(
        mut self,
        environment: Arc<PreinstalledEnvironment>,
    ) -> Self {
        self.preinstalled_environment = environment;
        self
    }

    pub fn with_mode(mut self, mode: CollaborationMode) -> Self {
        self.mode = mode;
        if mode == CollaborationMode::Plan {
            self.plan_enabled = Some(true);
        }
        self
    }

    pub fn with_session_store(mut self, store: Arc<dyn SessionStorePort>) -> Self {
        self.session_store = Some(store);
        self
    }

    pub fn with_session_mode_port(mut self, port: Arc<dyn SessionModePort>) -> Self {
        self.session_mode_port = Some(port);
        self
    }

    pub fn with_shell_selection(mut self, selection: ShellSelection) -> Self {
        self.shell_selection = selection;
        self
    }

    pub fn with_cancel(mut self, cancel: CancelToken) -> Self {
        self.cancel = cancel;
        self
    }

    pub fn with_read_file_state(mut self, state: Arc<Mutex<ReadFileStateMap>>) -> Self {
        self.read_file_state = state;
        self
    }

    pub fn with_protected_write_paths(mut self, paths: Vec<PathBuf>) -> Self {
        self.protected_write_paths = paths;
        self
    }

    pub fn with_cmd_host(mut self, host: CmdReadonlyHost) -> Self {
        self.cmd_host = host;
        self
    }

    pub fn with_ports(mut self, ports: ToolPorts) -> Self {
        self.ports = ports;
        self
    }

    pub fn with_automation_id(mut self, automation_id: impl Into<String>) -> Self {
        self.automation_id = Some(automation_id.into());
        self.automation_turn = true;
        self
    }

    pub fn with_home_directory(mut self, home_directory: impl Into<PathBuf>) -> Self {
        self.home_directory = Some(home_directory.into());
        self
    }

    /// Set host-injected browser routing identity (never read from model input).
    pub fn with_browser_route(
        mut self,
        workspace_key: impl Into<String>,
        remote_session_id: Option<String>,
    ) -> Self {
        self.browser_workspace_key = Some(workspace_key.into());
        self.browser_remote_session_id = remote_session_id;
        self
    }

    /// Set the host-injected trusted window label hint for browser routing.
    pub fn with_browser_trusted_window_label(mut self, label: impl Into<String>) -> Self {
        self.browser_trusted_window_label = Some(label.into());
        self
    }

    /// Resolve the home directory used by user-level tool roots.
    pub fn resolved_home_directory(&self) -> Option<PathBuf> {
        if let Some(home) = &self.home_directory {
            return Some(home.clone());
        }
        std::env::var_os("HOME")
            .or_else(|| std::env::var_os("USERPROFILE"))
            .map(PathBuf::from)
            .filter(|path| !path.as_os_str().is_empty())
    }

    /// Build a per-call context sharing the same read-file state, session ports and
    /// runtime configuration, with a fresh tool call id and cancellation token.
    pub fn clone_for_call(&self, tool_call_id: impl Into<String>, cancel: CancelToken) -> Self {
        Self {
            preinstalled_environment: Arc::clone(&self.preinstalled_environment),
            tool_call_id: tool_call_id.into(),
            session_id: self.session_id.clone(),
            turn_id: self.turn_id.clone(),
            trace_id: self.trace_id.clone(),
            working_directory: self.working_directory.clone(),
            workspace_root: self.workspace_root.clone(),
            mode: self.mode,
            plan_enabled: self.plan_enabled,
            shell_selection: self.shell_selection.clone(),
            cancel,
            read_file_state: self.read_file_state.clone(),
            session_store: self.session_store.clone(),
            session_mode_port: self.session_mode_port.clone(),
            cmd_host: self.cmd_host.clone(),
            protected_write_paths: self.protected_write_paths.clone(),
            memory_root: self.memory_root.clone(),
            runtime_scope: self.runtime_scope,
            automation_turn: self.automation_turn,
            off_peak_turn: self.off_peak_turn,
            input_adjustments: self.input_adjustments.clone(),
            ports: self.ports.clone(),
            automation_id: self.automation_id.clone(),
            home_directory: self.home_directory.clone(),
            browser_workspace_key: self.browser_workspace_key.clone(),
            browser_remote_session_id: self.browser_remote_session_id.clone(),
            browser_trusted_window_label: self.browser_trusted_window_label.clone(),
            native_search_enhancements: self.native_search_enhancements,
        }
    }

    pub fn runtime_context(&self) -> ToolRuntimeContext {
        ToolRuntimeContext {
            mode: self.mode,
            bash_shell_selection: Some(self.shell_selection.clone()),
            runtime_scope: self.runtime_scope,
            working_directory: Some(self.working_directory.clone()),
            workspace_root: Some(self.workspace_root.clone()),
            cmd_host: self.cmd_host.clone(),
        }
    }
}

// Silence unused import warning when no direct RiskLevel usage in this module.
#[allow(dead_code)]
fn _risk_anchor(_: RiskLevel) {}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::{HashMap, HashSet};

    fn detect(vars: &[(&str, &str)], files: &[&str]) -> ShellSelection {
        let env: HashMap<String, String> = vars
            .iter()
            .map(|(key, value)| (key.to_ascii_lowercase(), value.to_string()))
            .collect();
        let files: HashSet<String> = files.iter().map(|file| file.to_ascii_lowercase()).collect();
        detect_shell_selection(
            true,
            &|key| env.get(&key.to_ascii_lowercase()).cloned(),
            &|path| files.contains(&path.to_string_lossy().to_ascii_lowercase()),
        )
    }

    #[test]
    fn detects_git_bash_from_git_exe_in_path() {
        let selection = detect(
            &[("PATH", r"X:\Git\cmd;Y:\Tools")],
            &[r"X:\Git\cmd\git.exe", r"X:\Git\bin\bash.exe"],
        );
        assert_eq!(selection.dialect, ShellDialect::GitBash);
        assert_eq!(
            selection.path.as_deref(),
            Some(std::path::Path::new(r"X:\Git\bin\bash.exe"))
        );
        assert_eq!(selection.source.as_deref(), Some("discovered"));
    }

    #[test]
    fn detects_git_bash_two_levels_above_git_exe_directory() {
        let selection = detect(
            &[("PATH", r"X:\Git\sub\cmd")],
            &[r"X:\Git\sub\cmd\git.exe", r"X:\Git\bin\bash.exe"],
        );
        assert_eq!(selection.dialect, ShellDialect::GitBash);
        assert_eq!(
            selection.path.as_deref(),
            Some(std::path::Path::new(r"X:\Git\bin\bash.exe"))
        );
    }

    #[test]
    fn detects_bash_exe_directly_on_path_first() {
        let selection = detect(
            &[("PATH", r"X:\Git\cmd;X:\Tools")],
            &[
                r"X:\Git\cmd\git.exe",
                r"X:\Git\bin\bash.exe",
                r"X:\Tools\bash.exe",
            ],
        );
        assert_eq!(selection.dialect, ShellDialect::GitBash);
        assert_eq!(
            selection.path.as_deref(),
            Some(std::path::Path::new(r"X:\Tools\bash.exe"))
        );
        assert_eq!(selection.source.as_deref(), Some("discovered"));
    }

    #[test]
    fn env_overrides_and_fixed_paths_resolve_git_bash() {
        let env_override = detect(
            &[
                ("PATH", r"X:\Tools"),
                ("WITCODE_GIT_BASH_PATH", r"Z:\witcode\bash.exe"),
                ("CLAUDE_CODE_GIT_BASH_PATH", r"Z:\claude\bash.exe"),
            ],
            &[
                r"X:\Tools\bash.exe",
                r"Z:\witcode\bash.exe",
                r"Z:\claude\bash.exe",
            ],
        );
        assert_eq!(env_override.dialect, ShellDialect::GitBash);
        assert_eq!(
            env_override.path.as_deref(),
            Some(std::path::Path::new(r"Z:\witcode\bash.exe"))
        );

        let claude_override = detect(
            &[
                ("WITCODE_GIT_BASH_PATH", r"Z:\missing\bash.exe"),
                ("CLAUDE_CODE_GIT_BASH_PATH", r"Z:\claude\bash.exe"),
            ],
            &[r"Z:\claude\bash.exe"],
        );
        assert_eq!(
            claude_override.path.as_deref(),
            Some(std::path::Path::new(r"Z:\claude\bash.exe"))
        );

        let fixed = detect(&[], &[r"C:\Program Files\Git\bin\bash.exe"]);
        assert_eq!(fixed.dialect, ShellDialect::GitBash);
        assert_eq!(
            fixed.path.as_deref(),
            Some(std::path::Path::new(r"C:\Program Files\Git\bin\bash.exe"))
        );

        let program_files = detect(
            &[("ProgramFiles", r"D:\Program Files")],
            &[r"D:\Program Files\Git\bin\bash.exe"],
        );
        assert_eq!(
            program_files.path.as_deref(),
            Some(std::path::Path::new(r"D:\Program Files\Git\bin\bash.exe"))
        );

        let local_app_data = detect(
            &[("LOCALAPPDATA", r"C:\Users\dev\AppData\Local")],
            &[r"C:\Users\dev\AppData\Local\Programs\Git\bin\bash.exe"],
        );
        assert_eq!(
            local_app_data.path.as_deref(),
            Some(std::path::Path::new(
                r"C:\Users\dev\AppData\Local\Programs\Git\bin\bash.exe"
            ))
        );

        let install_root = detect(
            &[("GIT_INSTALL_ROOT", r"D:\env\Git")],
            &[r"D:\env\Git\bin\bash.exe"],
        );
        assert_eq!(
            install_root.path.as_deref(),
            Some(std::path::Path::new(r"D:\env\Git\bin\bash.exe"))
        );
    }

    #[test]
    fn falls_back_to_powershell_when_git_bash_missing() {
        let absolute = detect(
            &[("PATH", r"X:\Tools"), ("SystemRoot", r"C:\Windows")],
            &[r"C:\Windows\System32\WindowsPowerShell\v1.0\powershell.exe"],
        );
        assert_eq!(absolute.dialect, ShellDialect::PowerShell);
        assert_eq!(
            absolute.path.as_deref(),
            Some(std::path::Path::new(
                r"C:\Windows\System32\WindowsPowerShell\v1.0\powershell.exe"
            ))
        );
        assert_eq!(absolute.source.as_deref(), Some("fallback"));

        let bare = detect(&[("PATH", r"X:\Tools")], &[]);
        assert_eq!(bare.dialect, ShellDialect::PowerShell);
        assert_eq!(
            bare.path.as_deref(),
            Some(std::path::Path::new("powershell.exe"))
        );
        assert_eq!(bare.source.as_deref(), Some("fallback"));
    }

    #[test]
    fn non_windows_keeps_posix_default() {
        let env = |key: &str| (key == "PATH").then(|| r"X:\Git\cmd;X:\Tools".to_string());
        let is_file = |_: &std::path::Path| true;
        let selection = detect_shell_selection(false, &env, &is_file);
        assert_eq!(selection.dialect, ShellDialect::Posix);
        assert_eq!(selection.path, None);
        assert_eq!(selection.source, None);
    }

    #[test]
    fn powershell_dialect_serializes_kebab_case() {
        assert_eq!(ShellDialect::PowerShell.as_str(), "powershell");
        assert_eq!(
            serde_json::to_string(&ShellDialect::PowerShell).unwrap(),
            "\"powershell\""
        );
    }
}
