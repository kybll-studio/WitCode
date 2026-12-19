//! Host 实现的开放式工具服务端口。
//!
//! 这里只放宿主当前能够用真实状态回答的端口实现。其余端口保持未注入，
//! 由 `witcode-tools` 的工具 handler fail-closed 返回明确的“未配置”错误，
//! 不允许伪造数据或静默成功。

use std::sync::{Arc, OnceLock};

use async_trait::async_trait;
use serde_json::Value;
use witcode_provider::ModelConfig;
use witcode_provider_services::ConfigValidationIssue;
use witcode_provider_services::ProviderRuntime;
use witcode_tools::{
    AutomationPort, BrowserToolPort, ChannelReplyPort, CoordinatorResponsePort, CoreError,
    ModelCatalog, ModelCatalogPort, ModelEntry, NodeReplPort, OffPeakPort, PluginDiscoveryPort,
    SessionModePort, SessionStorePort, SubagentPort, ToolPorts, WebSearchBackend,
    WorkflowEscalatePort, WorkflowRuntimePort, WorkflowSubmitPort,
};

/// 运行期可后置注入的工具端口集合（G12）。
///
/// 与 `attach_mcp_runtime` / `attach_model_catalog` 同型：构造 `HostServices`
/// 之后由 host 自身或外部 crate（`witcode-agent-service` / `src-tauri`）调用
/// [`crate::agent::WorkspaceAgentRuntime::attach_tool_ports`] 或 typed attach
/// 方法写入槽位；每个槽位只接受第一次 set，后到调用被忽略（并在 bundle
/// 合并或槽位冲突时记录 warn，不会静默丢失 bundle 中尚未设置的端口）。
///
/// 未设置的槽位保持 `None`，`run_turn` 不会向 `ToolPorts` 写入任何假实现，
/// 对应工具继续 fail-closed 返回“端口未配置/不可用”。
#[derive(Default)]
pub struct HostToolPortOverrides {
    pub subagent: OnceLock<Arc<dyn SubagentPort>>,
    pub coordinator_response: OnceLock<Arc<dyn CoordinatorResponsePort>>,
    pub automation: OnceLock<Arc<dyn AutomationPort>>,
    pub off_peak: OnceLock<Arc<dyn OffPeakPort>>,
    pub plugin_discovery: OnceLock<Arc<dyn PluginDiscoveryPort>>,
    pub channel_reply: OnceLock<Arc<dyn ChannelReplyPort>>,
    pub web_search: OnceLock<Arc<dyn WebSearchBackend>>,
    pub workflow_runtime: OnceLock<Arc<dyn WorkflowRuntimePort>>,
    pub workflow_submit: OnceLock<Arc<dyn WorkflowSubmitPort>>,
    pub workflow_escalate: OnceLock<Arc<dyn WorkflowEscalatePort>>,
    pub node_repl: OnceLock<Arc<dyn NodeReplPort>>,
    pub session_mode: OnceLock<Arc<dyn SessionModePort>>,
    /// 可选跨 turn 会话状态（todos/goal/session mode）。未设置时 `run_turn`
    /// 使用 G6 的 per-turn `HostSessionStorePort`。
    pub session_store: OnceLock<Arc<dyn SessionStorePort>>,
    /// Agent browser tool runtime (G8 Q5-1b, `browser_*` tools). Unset keeps
    /// `ToolPorts.browser = None` so every browser tool fails closed with
    /// `browser_not_available` before any action is attempted.
    pub browser: OnceLock<Arc<dyn BrowserToolPort>>,
}

impl std::fmt::Debug for HostToolPortOverrides {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("HostToolPortOverrides")
            .field("subagent", &self.subagent.get().is_some())
            .field(
                "coordinator_response",
                &self.coordinator_response.get().is_some(),
            )
            .field("automation", &self.automation.get().is_some())
            .field("off_peak", &self.off_peak.get().is_some())
            .field("plugin_discovery", &self.plugin_discovery.get().is_some())
            .field("channel_reply", &self.channel_reply.get().is_some())
            .field("web_search", &self.web_search.get().is_some())
            .field("workflow_runtime", &self.workflow_runtime.get().is_some())
            .field("workflow_submit", &self.workflow_submit.get().is_some())
            .field("workflow_escalate", &self.workflow_escalate.get().is_some())
            .field("node_repl", &self.node_repl.get().is_some())
            .field("session_mode", &self.session_mode.get().is_some())
            .field("session_store", &self.session_store.get().is_some())
            .field("browser", &self.browser.get().is_some())
            .finish()
    }
}

impl HostToolPortOverrides {
    pub fn new() -> Self {
        Self::default()
    }

    /// Merges `incoming` into this bundle slot-by-slot. Slots already set on
    /// `self` keep their existing port (first-write wins) and a duplicate
    /// incoming port is logged; unset slots adopt the incoming port.
    pub fn merge_from(&self, incoming: &HostToolPortOverrides) {
        macro_rules! merge_slot {
            ($field:ident) => {
                if let Some(port) = incoming.$field.get() {
                    if self.$field.get().is_some() {
                        tracing::warn!(
                            slot = stringify!($field),
                            "tool port override already attached; keeping the existing port"
                        );
                    } else if self.$field.set(Arc::clone(port)).is_err() {
                        tracing::warn!(
                            slot = stringify!($field),
                            "tool port override changed concurrently; keeping the existing port"
                        );
                    }
                }
            };
        }
        merge_slot!(subagent);
        merge_slot!(coordinator_response);
        merge_slot!(automation);
        merge_slot!(off_peak);
        merge_slot!(plugin_discovery);
        merge_slot!(channel_reply);
        merge_slot!(web_search);
        merge_slot!(workflow_runtime);
        merge_slot!(workflow_submit);
        merge_slot!(workflow_escalate);
        merge_slot!(node_repl);
        merge_slot!(session_mode);
        merge_slot!(session_store);
        merge_slot!(browser);
    }

    /// Applies every set override onto `ports` (override wins over host
    /// defaults).
    pub fn apply_to(&self, ports: &mut ToolPorts) {
        if let Some(port) = self.subagent.get() {
            ports.subagent = Some(Arc::clone(port));
        }
        if let Some(port) = self.coordinator_response.get() {
            ports.coordinator_response = Some(Arc::clone(port));
        }
        if let Some(port) = self.automation.get() {
            ports.automation = Some(Arc::clone(port));
        }
        if let Some(port) = self.off_peak.get() {
            ports.off_peak = Some(Arc::clone(port));
        }
        if let Some(port) = self.plugin_discovery.get() {
            ports.plugin_discovery = Some(Arc::clone(port));
        }
        if let Some(port) = self.channel_reply.get() {
            ports.channel_reply = Some(Arc::clone(port));
        }
        if let Some(port) = self.web_search.get() {
            ports.web_search = Some(Arc::clone(port));
        }
        if let Some(port) = self.workflow_runtime.get() {
            ports.workflow_runtime = Some(Arc::clone(port));
        }
        if let Some(port) = self.workflow_submit.get() {
            ports.workflow_submit = Some(Arc::clone(port));
        }
        if let Some(port) = self.workflow_escalate.get() {
            ports.workflow_escalate = Some(Arc::clone(port));
        }
        if let Some(port) = self.node_repl.get() {
            ports.node_repl = Some(Arc::clone(port));
        }
        if let Some(port) = self.browser.get() {
            ports.browser = Some(Arc::clone(port));
        }
    }

    /// First-write-wins setter for the browser tool port.
    ///
    /// Returns `Err(rejected)` (the previously stored port is kept) when a
    /// browser port is already attached on this bundle.
    pub fn set_browser_port(
        &self,
        port: Arc<dyn BrowserToolPort>,
    ) -> Result<(), Arc<dyn BrowserToolPort>> {
        match self.browser.set(port) {
            Ok(()) => Ok(()),
            Err(rejected) => {
                tracing::warn!(
                    slot = "browser",
                    "tool port override already attached; keeping the existing port"
                );
                Err(rejected)
            }
        }
    }

    /// Builder-style counterpart to [`Self::set_browser_port`]; an existing
    /// slot wins (first-write-wins, conflict logged).
    pub fn with_browser_port(self, port: Arc<dyn BrowserToolPort>) -> Self {
        let _ = self.set_browser_port(port);
        self
    }

    /// Attached browser tool port, when any (diagnostics / tests).
    pub fn browser_port(&self) -> Option<&Arc<dyn BrowserToolPort>> {
        self.browser.get()
    }

    /// First-write-wins setter for the subagent tool port.
    ///
    /// Returns `Err(rejected)` (the previously stored port is kept) when a
    /// subagent port is already attached on this bundle.
    pub fn set_subagent_port(
        &self,
        port: Arc<dyn SubagentPort>,
    ) -> Result<(), Arc<dyn SubagentPort>> {
        match self.subagent.set(port) {
            Ok(()) => Ok(()),
            Err(rejected) => {
                tracing::warn!(
                    slot = "subagent",
                    "tool port override already attached; keeping the existing port"
                );
                Err(rejected)
            }
        }
    }

    /// Builder-style counterpart to [`Self::set_subagent_port`]; an existing
    /// slot wins (first-write-wins, conflict logged).
    pub fn with_subagent_port(self, port: Arc<dyn SubagentPort>) -> Self {
        let _ = self.set_subagent_port(port);
        self
    }

    /// Attached subagent tool port, when any (diagnostics / tests).
    pub fn subagent_port(&self) -> Option<&Arc<dyn SubagentPort>> {
        self.subagent.get()
    }
}

/// Host-trusted browser routing identity for one agent turn (G8 Q5).
///
/// Every field is derived from host-owned session/workspace/window bindings,
/// never from model tool input:
/// - `workspace_key`: the turn's normalized workspace identity/path key
///   (trimmed identity when non-empty, otherwise the normalized workspace
///   path);
/// - `remote_session_id`: the host-bound remote session id (`None` = local);
/// - `trusted_window_label`: a trusted window label hint from host browser
///   configuration. The `BrowserToolPort` implementation must still bind its
///   own trusted window and must never trust renderer/model input.
///
/// Values are trimmed; empty or control-character values normalize to `None`
/// so missing bindings stay fail-closed rather than being guessed.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct HostBrowserRouteContext {
    pub workspace_key: Option<String>,
    pub remote_session_id: Option<String>,
    pub trusted_window_label: Option<String>,
}

impl HostBrowserRouteContext {
    /// Trim a host-supplied route value; empty or control-character values
    /// fail closed to `None`.
    pub fn normalize_value(raw: &str) -> Option<String> {
        let trimmed = raw.trim();
        if trimmed.is_empty() || trimmed.chars().any(char::is_control) {
            None
        } else {
            Some(trimmed.to_string())
        }
    }

    /// Builds a route context for `workspace_key` with no remote/window
    /// bindings yet.
    pub fn new(workspace_key: impl AsRef<str>) -> Self {
        Self {
            workspace_key: Self::normalize_value(workspace_key.as_ref()),
            remote_session_id: None,
            trusted_window_label: None,
        }
    }

    /// Sets the host-bound remote session id (`None` or blank = local).
    pub fn with_remote_session_id(mut self, remote_session_id: Option<&str>) -> Self {
        self.remote_session_id = remote_session_id.and_then(Self::normalize_value);
        self
    }

    /// Sets the trusted window label hint (`None` or blank = unset).
    pub fn with_trusted_window_label(mut self, trusted_window_label: Option<&str>) -> Self {
        self.trusted_window_label = trusted_window_label.and_then(Self::normalize_value);
        self
    }

    /// True when no route value is known (all fields `None`).
    pub fn is_empty(&self) -> bool {
        self.workspace_key.is_none()
            && self.remote_session_id.is_none()
            && self.trusted_window_label.is_none()
    }
}

/// 由真实 [`ProviderRuntime`] 快照驱动的模型目录。
///
/// `ListModels` / `CreateWorkflow` / `AmendWorkflow` 通过该端口读取宿主当前
/// 已配置的 provider、model、推理档位与可用性；所有数据都来自 provider
/// runtime 的已发布快照，而不是静态猜测。
pub struct HostModelCatalogPort {
    runtime: Arc<ProviderRuntime>,
}

impl HostModelCatalogPort {
    pub fn new(runtime: Arc<ProviderRuntime>) -> Self {
        Self { runtime }
    }

    pub fn runtime(&self) -> &Arc<ProviderRuntime> {
        &self.runtime
    }
}

fn join_issue(issue: &ConfigValidationIssue) -> String {
    let path = issue.path.join(".");
    if path.is_empty() {
        issue.message.clone()
    } else {
        format!("{path}: {}", issue.message)
    }
}

/// 解释一个模型为何不可执行。返回 `None` 表示当前快照中该模型可执行。
fn disabled_reason(
    provider_enabled: bool,
    provider_issues: &[ConfigValidationIssue],
    model_enabled: bool,
    model_executable: bool,
    model_issues: &[ConfigValidationIssue],
) -> Option<String> {
    if !provider_enabled {
        return Some("provider is disabled".to_string());
    }
    if !provider_issues.is_empty() {
        return Some(
            provider_issues
                .iter()
                .map(join_issue)
                .collect::<Vec<_>>()
                .join("; "),
        );
    }
    if !model_enabled {
        return Some("model is disabled".to_string());
    }
    if !model_issues.is_empty() {
        return Some(
            model_issues
                .iter()
                .map(join_issue)
                .collect::<Vec<_>>()
                .join("; "),
        );
    }
    if !model_executable {
        return Some("model is not executable in the current provider snapshot".to_string());
    }
    None
}

#[async_trait]
impl ModelCatalogPort for HostModelCatalogPort {
    async fn list_models(&self) -> Result<ModelCatalog, CoreError> {
        let snapshot = self.runtime.ensure_started().await.map_err(|error| {
            CoreError::configuration(format!("provider runtime failed to start: {error}"))
        })?;
        if snapshot.degraded {
            // 降级快照意味着个人 provider 配置读取失败；此时列出内置模型会
            // 把“读不到配置”伪装成“没有配置”，必须整体 fail-closed。
            return Err(CoreError::configuration(
                "provider configuration is degraded; the model catalog is unavailable until it is repaired",
            ));
        }

        let current = snapshot
            .personal
            .default_model_selection
            .as_ref()
            .map(|selection| format!("{}/{}", selection.provider_id, selection.model_id));

        let mut models = Vec::new();
        for provider in &snapshot.resolution.resolved_providers {
            // 与 model-selection.getView 一致：hidden provider 不对模型暴露。
            if provider.config.get("visibility").and_then(Value::as_str) == Some("hidden") {
                continue;
            }
            for model in &provider.models {
                let config = ModelConfig::from_data(&Value::Object(model.config.clone()))
                    .unwrap_or_default();
                let reasoning_spec = config
                    .option_specs
                    .as_ref()
                    .and_then(|specs| specs.reasoning_level.as_ref());
                let reasoning_levels = reasoning_spec
                    .map(|spec| spec.values.clone().unwrap_or_default())
                    .unwrap_or_default();
                let default_reasoning_level =
                    reasoning_spec.and_then(|spec| spec.initial_value().map(str::to_string));
                let vision = config
                    .properties
                    .as_ref()
                    .map(|properties| properties.supports_image())
                    .unwrap_or(false);
                let context_window = config
                    .properties
                    .as_ref()
                    .and_then(|properties| properties.context_window());
                models.push(ModelEntry {
                    provider: provider.provider_id.clone(),
                    model: model.model_id.clone(),
                    display_name: provider.provider_name.clone(),
                    reasoning_levels,
                    vision,
                    default_reasoning_level,
                    context_window,
                    disabled_reason: disabled_reason(
                        provider.enabled,
                        &provider.provider_issues,
                        model.enabled,
                        model.executable,
                        &model.issues,
                    ),
                });
            }
        }

        Ok(ModelCatalog { current, models })
    }
}
