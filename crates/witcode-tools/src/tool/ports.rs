//! Host-injected service ports used by open-ended tools.
//!
//! Tools that need a host runtime (subagents, automation queues, model
//! catalogs, workflow execution, ...) call through these optional ports. When
//! a port is missing the handler returns a clear structured error instead of
//! pretending the call succeeded. `ToolPorts` is attached to
//! [`crate::tool::context::ToolContext`] and defaults to all-`None`, keeping
//! existing call sites source compatible.

use std::sync::Arc;

use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::error::CoreError;
use crate::tool::background::BackgroundTaskManager;
use crate::tool::context::ToolContext;

#[derive(Clone, Default)]
pub struct ToolPorts {
    pub background_tasks: Option<Arc<BackgroundTaskManager>>,
    pub ask_user_question: Option<Arc<dyn AskUserQuestionPort>>,
    pub subagent: Option<Arc<dyn SubagentPort>>,
    pub coordinator_response: Option<Arc<dyn CoordinatorResponsePort>>,
    pub automation: Option<Arc<dyn AutomationPort>>,
    pub off_peak: Option<Arc<dyn OffPeakPort>>,
    pub model_catalog: Option<Arc<dyn ModelCatalogPort>>,
    pub plugin_discovery: Option<Arc<dyn PluginDiscoveryPort>>,
    pub topic_resource: Option<Arc<dyn TopicResourcePort>>,
    pub channel_reply: Option<Arc<dyn ChannelReplyPort>>,
    pub tool_search: Option<Arc<dyn ToolSearchPort>>,
    pub mcp_server_wait: Option<Arc<dyn McpServerWaitPort>>,
    pub web_search: Option<Arc<dyn WebSearchBackend>>,
    /// Host-provided settings snapshot for the native multi-engine
    /// `WebSearchAggregate` / `SearchEngines` tools. Missing means "schema
    /// defaults" (enabled, 15s timeout, auto proxy, mainland engines + GitHub).
    pub web_search_aggregate: Option<WebSearchAggregateConfig>,
    pub workflow_runtime: Option<Arc<dyn WorkflowRuntimePort>>,
    pub workflow_submit: Option<Arc<dyn WorkflowSubmitPort>>,
    pub workflow_escalate: Option<Arc<dyn WorkflowEscalatePort>>,
    pub node_repl: Option<Arc<dyn NodeReplPort>>,
    /// Agent browser tool runtime (G8 Q5). Missing port fails closed with
    /// `browser_not_available`; no browser action is attempted.
    pub browser: Option<Arc<dyn BrowserToolPort>>,
}

impl std::fmt::Debug for ToolPorts {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("ToolPorts")
            .field("background_tasks", &self.background_tasks.is_some())
            .field("ask_user_question", &self.ask_user_question.is_some())
            .field("subagent", &self.subagent.is_some())
            .field("coordinator_response", &self.coordinator_response.is_some())
            .field("automation", &self.automation.is_some())
            .field("off_peak", &self.off_peak.is_some())
            .field("model_catalog", &self.model_catalog.is_some())
            .field("plugin_discovery", &self.plugin_discovery.is_some())
            .field("topic_resource", &self.topic_resource.is_some())
            .field("channel_reply", &self.channel_reply.is_some())
            .field("tool_search", &self.tool_search.is_some())
            .field("mcp_server_wait", &self.mcp_server_wait.is_some())
            .field("web_search", &self.web_search.is_some())
            .field("web_search_aggregate", &self.web_search_aggregate.is_some())
            .field("workflow_runtime", &self.workflow_runtime.is_some())
            .field("workflow_submit", &self.workflow_submit.is_some())
            .field("workflow_escalate", &self.workflow_escalate.is_some())
            .field("node_repl", &self.node_repl.is_some())
            .field("browser", &self.browser.is_some())
            .finish()
    }
}

#[async_trait]
pub trait AskUserQuestionPort: Send + Sync {
    /// Receive validated questions and return the user's answers map.
    async fn ask(&self, questions: &Value, context: &ToolContext) -> Result<Value, CoreError>;
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct SubagentLaunchRequest {
    pub description: String,
    pub prompt: String,
    pub subagent_type: Option<String>,
    pub run_in_background: bool,
    pub model: Option<String>,
    pub name: Option<String>,
    /// Structured subagent brief (SPEC §10.5). Empty means "none declared".
    #[serde(default)]
    pub deliverables: Vec<String>,
    #[serde(default)]
    pub constraints: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub side_effect_declaration: Option<String>,
    #[serde(default)]
    pub artifact_refs: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub definition_of_done: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub report_format: Option<String>,
}

#[async_trait]
pub trait SubagentPort: Send + Sync {
    async fn launch(
        &self,
        request: SubagentLaunchRequest,
        context: &ToolContext,
    ) -> Result<Value, CoreError>;

    async fn send_message(
        &self,
        to: &str,
        message: &str,
        summary: Option<&str>,
        context: &ToolContext,
    ) -> Result<Value, CoreError>;
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CoordinatorResponse {
    pub status: String,
    #[serde(rename = "responseId", skip_serializing_if = "Option::is_none")]
    pub response_id: Option<String>,
    pub message: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

#[async_trait]
pub trait CoordinatorResponsePort: Send + Sync {
    async fn respond(
        &self,
        summary: &str,
        message: &str,
        context: &ToolContext,
    ) -> Result<CoordinatorResponse, CoreError>;
}

#[async_trait]
pub trait AutomationPort: Send + Sync {
    /// Create an automation and return the automation object (must contain
    /// `automationId`).
    async fn create(&self, input: &Value, context: &ToolContext) -> Result<Value, CoreError>;
    /// Update an automation and return the full automation object.
    async fn update(&self, input: &Value, context: &ToolContext) -> Result<Value, CoreError>;
    /// Delete an automation by id; returns `true` when something was removed.
    async fn delete(&self, id: &str, context: &ToolContext) -> Result<bool, CoreError>;
    async fn list(&self, context: &ToolContext) -> Result<Vec<Value>, CoreError>;
    /// Pause the currently running automation (`id`); returns the updated
    /// automation or `None` when it was already finished.
    async fn pause_self(&self, id: &str, context: &ToolContext)
        -> Result<Option<Value>, CoreError>;
}

#[async_trait]
pub trait OffPeakPort: Send + Sync {
    async fn create(&self, input: &Value, context: &ToolContext) -> Result<Value, CoreError>;
    async fn list(&self, context: &ToolContext) -> Result<Vec<Value>, CoreError>;
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ModelEntry {
    pub provider: String,
    pub model: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub display_name: Option<String>,
    #[serde(default)]
    pub reasoning_levels: Vec<String>,
    #[serde(default)]
    pub vision: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub default_reasoning_level: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub context_window: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub disabled_reason: Option<String>,
}

impl ModelEntry {
    pub fn id(&self) -> String {
        format!("{}/{}", self.provider, self.model)
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ModelCatalog {
    pub current: Option<String>,
    pub models: Vec<ModelEntry>,
}

#[async_trait]
pub trait ModelCatalogPort: Send + Sync {
    async fn list_models(&self) -> Result<ModelCatalog, CoreError>;
}

#[async_trait]
pub trait PluginDiscoveryPort: Send + Sync {
    async fn search(&self, query: &str, cursor: Option<&str>) -> Result<Value, CoreError>;
    async fn suggest_install(
        &self,
        plugin_id: &str,
        reason: &str,
        reconsider: bool,
    ) -> Result<Value, CoreError>;
}

/// Scoped request to materialize one authorized topic resource.
///
/// Every scope field is derived from the trusted input intent and the
/// execution context; the model can only choose `message_id` and
/// `resource_index` (via `inputId`/`messageId`/`index` tool input).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TopicResourceRequest {
    /// Active task / session id (`ToolContext.session_id`).
    pub task_id: String,
    /// Trusted `sourceCommandId` of the admitted topic input.
    pub input_id: String,
    pub authorization_id: String,
    pub bot_id: String,
    pub chat_id: String,
    pub thread_id: Option<String>,
    pub message_id: String,
    /// Resource position inside the message, defaulting to 0.
    pub resource_index: i64,
    /// Workspace used for the resource scope (`ToolContext.workspace_root`).
    pub workspace_path: String,
    /// Optional workspace identity; the host port may override from its turn.
    pub workspace_identity: Option<String>,
    pub tool_call_id: String,
    pub trace_id: String,
}

/// Result of materializing a topic resource as a managed local file.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TopicResourceOutput {
    pub status: String,
    pub path: String,
    pub file_name: String,
    pub mime: String,
    pub bytes: u64,
    pub message_id: String,
    pub index: i64,
}

#[async_trait]
pub trait TopicResourcePort: Send + Sync {
    /// Materialize one authorized topic resource as a managed local file.
    ///
    /// Port obligations (mirroring upstream `reader.ts:92-128`): the returned
    /// `bytes` must be the exact number of bytes written and stay within the
    /// 20 MiB attachment limit, `mime` and `file_name` must match the decoded
    /// content, and `message_id`/`index` must echo the requested values.
    /// Download/decode/validation failures must return `Err` rather than a
    /// non-success output, and a failed call must not leave partially written
    /// files behind (validate everything before writing, or clean up).
    async fn read(
        &self,
        request: TopicResourceRequest,
        context: &ToolContext,
    ) -> Result<TopicResourceOutput, CoreError>;
}

#[async_trait]
pub trait ChannelReplyPort: Send + Sync {
    async fn reply(&self, parts: &Value, context: &ToolContext) -> Result<Value, CoreError>;
}

#[async_trait]
pub trait ToolSearchPort: Send + Sync {
    /// Search the deferred tool catalog. The port receives the raw `query`
    /// and returns the result payload (`matches`, `query`,
    /// `total_deferred_tools`, optional `tools` definitions
    /// `[{name, description, inputSchema}]` for the matches, and optional
    /// `pending_mcp_servers` / `failed_mcp_servers`).
    async fn search(
        &self,
        query: &str,
        max_results: u32,
        context: &ToolContext,
    ) -> Result<Value, CoreError>;
}

#[async_trait]
pub trait McpServerWaitPort: Send + Sync {
    /// Wait up to `timeout_ms` for MCP servers (`servers = None` means all)
    /// and return the status report payload.
    async fn wait(
        &self,
        servers: Option<&[String]>,
        timeout_ms: u64,
        context: &ToolContext,
    ) -> Result<Value, CoreError>;
}

#[derive(Debug, Clone, Default)]
pub struct WebSearchRequest {
    pub query: String,
    pub allowed_domains: Option<Vec<String>>,
    pub blocked_domains: Option<Vec<String>>,
    pub max_uses: Option<u32>,
    pub model: Option<String>,
}

#[async_trait]
pub trait WebSearchBackend: Send + Sync {
    /// Execute a web search and return raw results:
    /// `{ "results": [{ "title", "url", "pageAge"?, "description"? }],
    ///    "sources"?: [...], "summary"?: "..." }`.
    async fn search(&self, request: WebSearchRequest) -> Result<Value, CoreError>;
}

// -----------------------------------------------
// Native search aggregation settings snapshot
// -----------------------------------------------

/// Canonical engine ids accepted by `WebSearchAggregate` / `SearchEngines`.
pub const WEB_SEARCH_ENGINE_IDS: [&str; 8] = [
    "baidu", "bing", "so", "sogou", "github", "google", "yahoo", "ddg",
];

/// Default engine set (mainland engines + GitHub).
pub const DEFAULT_WEB_SEARCH_ENGINE_IDS: [&str; 5] = ["baidu", "bing", "so", "sogou", "github"];

pub const WEB_SEARCH_AGGREGATE_DEFAULT_TIMEOUT_MS: u64 = 15_000;
pub const WEB_SEARCH_AGGREGATE_MIN_TIMEOUT_MS: u64 = 1_000;
pub const WEB_SEARCH_AGGREGATE_MAX_TIMEOUT_MS: u64 = 60_000;
pub const WEB_SEARCH_AGGREGATE_MAX_PROXY_URL_CHARS: usize = 2_048;

/// Proxy resolution mode for the native search aggregator.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum WebSearchProxyMode {
    /// Probe the usual local proxy ports (`7890`, `7897`, `10809`) in order.
    #[default]
    Auto,
    /// Always connect directly.
    Off,
    /// Use `proxy_url` (`http`/`https`, validated).
    Manual,
}

impl WebSearchProxyMode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::Off => "off",
            Self::Manual => "manual",
        }
    }
}

/// Settings snapshot consumed by the native search aggregation tools.
///
/// The host builds this from `AppSettings` per turn; absent/malformed values
/// fall back to the schema defaults instead of failing the tool call.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WebSearchAggregateConfig {
    pub enabled: bool,
    pub timeout_ms: u64,
    pub proxy_mode: WebSearchProxyMode,
    pub proxy_url: Option<String>,
    pub engines: Vec<String>,
}

impl Default for WebSearchAggregateConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            timeout_ms: WEB_SEARCH_AGGREGATE_DEFAULT_TIMEOUT_MS,
            proxy_mode: WebSearchProxyMode::Auto,
            proxy_url: None,
            engines: DEFAULT_WEB_SEARCH_ENGINE_IDS
                .iter()
                .map(|id| (*id).to_string())
                .collect(),
        }
    }
}

impl WebSearchAggregateConfig {
    /// Maps an input/settings engine identifier to its canonical id.
    ///
    /// Accepts the historical upstream aliases `so360` (→ `so`) and
    /// `duckduckgo` (→ `ddg`); matching is ASCII case-insensitive.
    pub fn canonical_engine_id(id: &str) -> Option<&'static str> {
        match id.trim().to_ascii_lowercase().as_str() {
            "baidu" => Some("baidu"),
            "bing" => Some("bing"),
            "so" | "so360" => Some("so"),
            "sogou" => Some("sogou"),
            "github" => Some("github"),
            "google" => Some("google"),
            "yahoo" => Some("yahoo"),
            "ddg" | "duckduckgo" => Some("ddg"),
            _ => None,
        }
    }

    /// Reads the `webSearchAggregate*` keys from an `AppSettings` map.
    ///
    /// Invalid values never fail the tool call: booleans/numbers/enums fall
    /// back to defaults, invalid engine ids are dropped, and an empty engine
    /// list restores the default set. A malformed manual proxy URL is kept as
    /// `None` so the handler can report a clear configuration error instead of
    /// silently bypassing the user's proxy intent.
    pub fn from_settings(settings: &serde_json::Map<String, Value>) -> Self {
        let defaults = Self::default();
        let enabled = settings
            .get("webSearchAggregateEnabled")
            .and_then(Value::as_bool)
            .unwrap_or(defaults.enabled);
        let timeout_ms = settings
            .get("webSearchAggregateTimeoutMs")
            .and_then(Value::as_u64)
            .filter(|value| {
                (WEB_SEARCH_AGGREGATE_MIN_TIMEOUT_MS..=WEB_SEARCH_AGGREGATE_MAX_TIMEOUT_MS)
                    .contains(value)
            })
            .unwrap_or(defaults.timeout_ms);
        let proxy_mode = match settings
            .get("webSearchAggregateProxyMode")
            .and_then(Value::as_str)
            .map(str::trim)
        {
            Some("off") => WebSearchProxyMode::Off,
            Some("manual") => WebSearchProxyMode::Manual,
            Some("auto") => WebSearchProxyMode::Auto,
            _ => defaults.proxy_mode,
        };
        let proxy_url = settings
            .get("webSearchAggregateProxyUrl")
            .and_then(Value::as_str)
            .and_then(normalize_web_search_proxy_url);
        let engines: Vec<String> = match settings.get("webSearchAggregateEngines") {
            Some(Value::Array(items)) => {
                let mut out: Vec<String> = Vec::new();
                for item in items {
                    let Some(text) = item.as_str() else {
                        continue;
                    };
                    let Some(canonical) = Self::canonical_engine_id(text) else {
                        continue;
                    };
                    if !out.iter().any(|existing| existing == canonical) {
                        out.push(canonical.to_string());
                    }
                }
                if out.is_empty() {
                    defaults.engines.clone()
                } else {
                    out
                }
            }
            _ => defaults.engines.clone(),
        };
        Self {
            enabled,
            timeout_ms,
            proxy_mode,
            proxy_url,
            engines,
        }
    }
}

/// Validates and normalizes a manual proxy URL (`http`/`https`, no
/// credentials, ≤2048 chars). Blank/invalid input returns `None`.
pub fn normalize_web_search_proxy_url(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty()
        || trimmed.chars().count() > WEB_SEARCH_AGGREGATE_MAX_PROXY_URL_CHARS
        || trimmed.chars().any(char::is_control)
    {
        return None;
    }
    let parsed = url::Url::parse(trimmed).ok()?;
    if parsed.scheme() != "http" && parsed.scheme() != "https" {
        return None;
    }
    if parsed.host_str().map(str::is_empty).unwrap_or(true) {
        return None;
    }
    if !parsed.username().is_empty() || parsed.password().is_some() {
        return None;
    }
    Some(trimmed.to_string())
}

#[derive(Debug, Clone)]
pub enum ResolveQuestionOutcome {
    Resolved,
    Failed { reason: String, message: String },
}

#[async_trait]
pub trait WorkflowRuntimePort: Send + Sync {
    async fn create_workflow(
        &self,
        input: &Value,
        context: &ToolContext,
    ) -> Result<Value, CoreError>;
    async fn amend_workflow(
        &self,
        input: &Value,
        context: &ToolContext,
    ) -> Result<Value, CoreError>;
    async fn fill_workflow_hole(
        &self,
        input: &Value,
        context: &ToolContext,
    ) -> Result<Value, CoreError>;
    async fn eval_snippet(&self, input: &Value, context: &ToolContext) -> Result<Value, CoreError>;
    async fn resume_workflow(
        &self,
        run_id: &str,
        context: &ToolContext,
    ) -> Result<Value, CoreError>;
    async fn list_runs(
        &self,
        limit: u32,
        statuses: Option<&[String]>,
        context: &ToolContext,
    ) -> Result<Value, CoreError>;
    async fn get_run(
        &self,
        run_id: &str,
        context: &ToolContext,
    ) -> Result<Option<Value>, CoreError>;
    async fn start_workflow(
        &self,
        input: &Value,
        context: &ToolContext,
    ) -> Result<Value, CoreError>;
    async fn resolve_question(
        &self,
        question_id: &str,
        answer: &str,
        context: &ToolContext,
    ) -> Result<ResolveQuestionOutcome, CoreError>;
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SubmitViolation {
    pub path: String,
    pub expected: String,
    pub got: String,
}

#[derive(Debug, Clone)]
pub enum SubmitOutcome {
    Accepted,
    Rejected(Vec<SubmitViolation>),
}

#[async_trait]
pub trait WorkflowSubmitPort: Send + Sync {
    async fn submit(
        &self,
        result: &Value,
        context: &ToolContext,
    ) -> Result<SubmitOutcome, CoreError>;
}

#[derive(Debug, Clone)]
pub enum EscalateOutcome {
    Answered { answer: String, qid: String },
    Refused { message: String, reason: String },
}

#[async_trait]
pub trait WorkflowEscalatePort: Send + Sync {
    async fn escalate(
        &self,
        question: &str,
        context: Option<&str>,
        tool_context: &ToolContext,
    ) -> Result<EscalateOutcome, CoreError>;
}

#[derive(Debug, Clone)]
pub struct NodeReplRequest {
    pub code: String,
    pub timeout_ms: u64,
    pub title: Option<String>,
    pub working_directory: std::path::PathBuf,
}

#[async_trait]
pub trait NodeReplPort: Send + Sync {
    async fn execute(
        &self,
        request: NodeReplRequest,
        context: &ToolContext,
    ) -> Result<Value, CoreError>;
}

// -----------------------------------------------
// Browser agent tools port (G8 Q5)
// -----------------------------------------------

/// Trusted host routing context attached to every browser tool request.
///
/// Every field is derived from [`ToolContext`] and host-owned session state.
/// None of these values may ever be populated from model tool input:
/// `workspaceKey`, `remoteSessionId`, trusted window label and session
/// identity are ownership inputs enforced by the host port implementation.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BrowserToolRoute {
    /// Owner session (`ToolContext.session_id`). The agent may only operate on
    /// tabs owned by this session.
    pub session_id: String,
    /// Workspace root path recorded for the call.
    pub workspace_root: String,
    /// Host-injected workspace identity (never model input).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workspace_key: Option<String>,
    /// Host-injected remote session id; `None` means local (never model input).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub remote_session_id: Option<String>,
    /// Host-injected trusted window label hint. The port implementation must
    /// still bind its own trusted window and never trust renderer/model input.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub trusted_window_label: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub turn_id: Option<String>,
    pub tool_call_id: String,
    pub trace_id: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum BrowserTabsAction {
    #[default]
    List,
    State,
}

/// Viewport-relative clip rectangle in CSS pixels.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BrowserScreenshotClip {
    pub x: f64,
    pub y: f64,
    pub width: f64,
    pub height: f64,
}

/// One browser tool operation requested by the model (validated and mapped by
/// `handlers::browser`). Future interaction tools (Q5-2) add variants here.
/// Host-injected identity such as `browserId`/`browserGeneration` is resolved
/// by the host at execution time and is deliberately absent.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(
    tag = "type",
    rename_all = "camelCase",
    rename_all_fields = "camelCase"
)]
pub enum BrowserToolAction {
    Tabs {
        #[serde(default)]
        action: BrowserTabsAction,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        tab_id: Option<String>,
    },
    Open {
        url: String,
        #[serde(default)]
        activate: bool,
    },
    Navigate {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        tab_id: Option<String>,
        url: String,
        #[serde(default)]
        activate: bool,
    },
    Back {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        tab_id: Option<String>,
    },
    Forward {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        tab_id: Option<String>,
    },
    Reload {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        tab_id: Option<String>,
    },
    Snapshot {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        tab_id: Option<String>,
        max_elements: u32,
        include_text: bool,
        max_text_chars: u32,
    },
    Screenshot {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        tab_id: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        clip: Option<BrowserScreenshotClip>,
        #[serde(default)]
        full_page: bool,
    },
    Close {
        tab_id: String,
    },
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BrowserToolRequest {
    /// Host-owned routing/ownership context; never populated from model input.
    pub route: BrowserToolRoute,
    pub action: BrowserToolAction,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BrowserTabSummary {
    pub tab_id: String,
    #[serde(default)]
    pub title: String,
    #[serde(default)]
    pub url: String,
    #[serde(default)]
    pub loading: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub residency: Option<String>,
    #[serde(default)]
    pub selected: bool,
    #[serde(default)]
    pub active: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BrowserPageState {
    #[serde(default)]
    pub url: String,
    #[serde(default)]
    pub title: String,
    #[serde(default)]
    pub loading: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub residency: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub can_go_back: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub can_go_forward: Option<bool>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum BrowserNavigationStatus {
    Started,
    Completed,
    Timeout,
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BrowserRect {
    pub x: f64,
    pub y: f64,
    pub width: f64,
    pub height: f64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BrowserSnapshotElement {
    #[serde(rename = "ref")]
    pub ref_id: String,
    #[serde(default)]
    pub role: String,
    #[serde(default)]
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub value: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bounds: Option<BrowserRect>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub enabled: Option<bool>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BrowserTabsResult {
    #[serde(default)]
    pub tabs: Vec<BrowserTabSummary>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub active_tab_id: Option<String>,
    /// Set for `action = "state"` when a specific tab was queried.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tab_id: Option<String>,
    /// Set for `action = "state"`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub state: Option<BrowserPageState>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BrowserNavigationResult {
    pub tab_id: String,
    pub state: BrowserPageState,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub navigation: Option<BrowserNavigationStatus>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub visible: Option<bool>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BrowserSnapshotResult {
    pub tab_id: String,
    pub snapshot_id: String,
    #[serde(default)]
    pub url: String,
    #[serde(default)]
    pub title: String,
    #[serde(default)]
    pub text: String,
    #[serde(default)]
    pub elements: Vec<BrowserSnapshotElement>,
    /// Host-side truncation: set when element/text limits are hit, when more
    /// than the capped number of accessibility bounds lookups (64) are needed,
    /// or when the bounds pass stops early (time budget or lookup error) with
    /// unqueried bounds remaining. The handler applies additional bounds and
    /// ORs this flag.
    #[serde(default)]
    pub truncated: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BrowserScreenshotResult {
    pub tab_id: String,
    #[serde(default = "default_png_mime_type")]
    pub mime_type: String,
    #[serde(default)]
    pub width: u32,
    #[serde(default)]
    pub height: u32,
    #[serde(default)]
    pub size: u64,
    /// PNG bytes base64-encoded. The Q5-1a text-only handler validates the
    /// bounds and never forwards raw image bytes into model text; future
    /// multimodal support (D-Q3) consumes this field.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub data_base64: Option<String>,
    /// Optional host-managed reference to a safely stored capture.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub image_ref: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub truncated: Option<bool>,
}

fn default_png_mime_type() -> String {
    "image/png".to_string()
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BrowserCloseResult {
    pub tab_id: String,
    pub closed: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "operation", content = "result", rename_all = "camelCase")]
pub enum BrowserToolResponse {
    Tabs(BrowserTabsResult),
    Open(BrowserNavigationResult),
    Navigate(BrowserNavigationResult),
    Back(BrowserNavigationResult),
    Forward(BrowserNavigationResult),
    Reload(BrowserNavigationResult),
    Snapshot(BrowserSnapshotResult),
    Screenshot(BrowserScreenshotResult),
    Close(BrowserCloseResult),
}

/// Structured browser tool failure with a stable, model-correctable code.
///
/// Port implementations must keep `message` model-safe: no host paths, no
/// secrets/cookies, no raw stack traces. The handler sanitizes codes/messages
/// defensively before surfacing them to the model.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BrowserToolError {
    pub code: String,
    pub message: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub details: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub retryable: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub recoverable: Option<bool>,
}

impl BrowserToolError {
    pub const BROWSER_NOT_AVAILABLE: &'static str = "browser_not_available";
    pub const TAB_NOT_FOUND: &'static str = "tab_not_found";
    pub const TAB_NOT_OWNED: &'static str = "tab_not_owned";
    pub const TAB_SUSPENDED: &'static str = "tab_suspended";
    pub const GUEST_NOT_ATTACHED: &'static str = "guest_not_attached";
    pub const ATTACH_TIMEOUT: &'static str = "attach_timeout";
    pub const URL_BLOCKED: &'static str = "url_blocked";
    pub const NAVIGATION_FAILED: &'static str = "navigation_failed";
    pub const ACTION_TIMEOUT: &'static str = "action_timeout";
    pub const CANCELLED: &'static str = "cancelled";
    pub const SCREENSHOT_TOO_LARGE: &'static str = "screenshot_too_large";
    pub const DOWNLOAD_BLOCKED: &'static str = "download_blocked";
    pub const PERMISSION_DENIED: &'static str = "permission_denied";
    pub const UNSUPPORTED: &'static str = "unsupported";

    pub fn new(code: impl Into<String>, message: impl Into<String>) -> Self {
        Self {
            code: code.into(),
            message: message.into(),
            details: None,
            retryable: None,
            recoverable: None,
        }
    }

    pub fn browser_not_available() -> Self {
        Self::new(
            Self::BROWSER_NOT_AVAILABLE,
            "Browser tools are not available in this runtime because no browser tool port is configured",
        )
    }

    pub fn with_details(mut self, details: Value) -> Self {
        self.details = Some(details);
        self
    }

    pub fn retryable(mut self, retryable: bool) -> Self {
        self.retryable = Some(retryable);
        self
    }

    pub fn recoverable(mut self, recoverable: bool) -> Self {
        self.recoverable = Some(recoverable);
        self
    }
}

/// Host port that executes agent browser tool actions against the embedded
/// browser runtime. Implementations (host/Tauri) own owner-scope checks, URL
/// and CDP policy, approval/limits, cancellation and event emission.
#[async_trait]
pub trait BrowserToolPort: Send + Sync {
    /// Execute one validated browser tool request.
    ///
    /// Port obligations:
    /// - authorize [`BrowserToolRequest::route`] and only operate on
    ///   agent-owned tabs of that session/workspace/window;
    /// - resolve `browserId`/`browserGeneration` host-side from live tab state;
    /// - enforce URL policy, CDP allowlists, screenshot limits and timeouts;
    /// - respect `context.cancel`;
    /// - return `Err(BrowserToolError)` with stable codes and model-safe messages.
    async fn execute(
        &self,
        request: BrowserToolRequest,
        context: &ToolContext,
    ) -> Result<BrowserToolResponse, BrowserToolError>;
}
