//! Multi-server MCP manager with upstream-aligned status, trust gating, tool descriptors,
//! notification-driven tool refresh and one-shot HTTP reconnect retry for tool calls.

use crate::client::{CallToolOptions, ClientOptions, ClosedInfo, McpClient, ServerNotification};
use crate::config::{
    extract_mcp_servers_from_config, validate_runtime_support, ConfigDiagnostic, ServerConfig,
    ServerSourceKind, TransportKind, CONFIG_MCP_SERVER_INVALID,
};
use crate::descriptor::{normalize_tool_descriptor, McpAppsToolVisibility, McpToolDescriptor};
use crate::error::{FailureKind, McpError};
use crate::protocol::{
    GetPromptResult, Implementation, ListResourceTemplatesResult, ListResourcesResult,
    McpAuthorizationInfo, Prompt, ProtocolEra, ReadResourceResult, Resource, ResourceTemplate,
    ServerCapabilities, Tool, LATEST_PROTOCOL_VERSION,
};
use crate::redaction::sanitize_mcp_stdio_stderr;
use crate::transport::http::{HttpTransportConfig, StreamableHttpTransport};
use crate::transport::stdio::{StdioTransport, StdioTransportOptions};
use crate::transport::Transport;
use crate::trust::{TrustDecision, TrustGate, WorkspaceMcpTrustReview};
use chrono::{SecondsFormat, Utc};
use serde::Serialize;
use serde_json::{Map, Value};
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, Weak};
use std::time::Duration;
use tokio::sync::broadcast;
use tokio::task::JoinHandle;
use tracing::{debug, warn};
use witcode_shared::PreinstalledEnvironment;

const MANAGER_EVENT_CAPACITY: usize = 256;
const STATUS_ERROR_MAX_CHARS: usize = 512;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum McpServerStatusKind {
    Connecting,
    Connected,
    Disabled,
    Disconnected,
    Failed,
    Untrusted,
}

impl McpServerStatusKind {
    pub fn as_str(self) -> &'static str {
        match self {
            McpServerStatusKind::Connecting => "connecting",
            McpServerStatusKind::Connected => "connected",
            McpServerStatusKind::Disabled => "disabled",
            McpServerStatusKind::Disconnected => "disconnected",
            McpServerStatusKind::Failed => "failed",
            McpServerStatusKind::Untrusted => "untrusted",
        }
    }
}

/// Server status snapshot. Serialized fields exactly match upstream
/// `WitCodeMcpServerStatusSnapshot`; Rust-only runtime details are skipped from JSON.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct McpServerStatus {
    pub status: McpServerStatusKind,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub workspace_trust: Option<WorkspaceMcpTrustReview>,
    pub transport: TransportKind,
    pub tool_count: usize,
    pub updated_at: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub failure_kind: Option<FailureKind>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub server_request_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub protocol_era: Option<ProtocolEra>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub authorization: Option<McpAuthorizationInfo>,

    #[serde(skip)]
    pub name: String,
    #[serde(skip)]
    pub protocol_version: Option<String>,
    #[serde(skip)]
    pub server_info: Option<Implementation>,
    #[serde(skip)]
    pub instructions: Option<String>,
    #[serde(skip)]
    pub capabilities: Option<ServerCapabilities>,
    #[serde(skip)]
    pub stderr: Option<String>,
    #[serde(skip)]
    pub pid: Option<u32>,
    #[serde(skip)]
    pub session_id: Option<String>,
}

impl McpServerStatus {
    pub fn is_connected(&self) -> bool {
        self.status == McpServerStatusKind::Connected
    }

    pub fn pending_trust(&self) -> bool {
        self.status == McpServerStatusKind::Untrusted
            && self
                .workspace_trust
                .as_ref()
                .is_some_and(|review| !review.trusted && review.configured_enabled)
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum McpManagerEvent {
    StatusChanged {
        name: String,
        status: Box<McpServerStatus>,
    },
    ToolsChanged {
        name: String,
        tool_count: usize,
    },
    ResourceUpdated {
        name: String,
        uri: String,
    },
    ResourceListChanged {
        name: String,
    },
    LoggingMessage {
        name: String,
        level: String,
        logger: Option<String>,
        data: Value,
    },
    Notification {
        name: String,
        method: String,
    },
}

#[derive(Clone)]
pub struct McpManagerOptions {
    pub client_info: Implementation,
    pub capabilities: crate::protocol::ClientCapabilities,
    pub working_directory: Option<PathBuf>,
    pub stdio_options: StdioTransportOptions,
    /// Explicit preinstalled-tools environment snapshot applied to stdio children.
    pub preinstalled_environment: Arc<PreinstalledEnvironment>,
    pub trust_gate: Option<Arc<dyn TrustGate>>,
}

impl Default for McpManagerOptions {
    fn default() -> Self {
        Self {
            client_info: Implementation::new("witcode", env!("CARGO_PKG_VERSION")),
            capabilities: crate::protocol::ClientCapabilities::default().with_mcp_apps(),
            working_directory: std::env::current_dir().ok(),
            stdio_options: StdioTransportOptions::default(),
            preinstalled_environment: Arc::new(PreinstalledEnvironment::default()),
            trust_gate: None,
        }
    }
}

impl McpManagerOptions {
    pub fn with_working_directory(mut self, directory: impl Into<PathBuf>) -> Self {
        self.working_directory = Some(directory.into());
        self
    }

    pub fn with_stdio_options(mut self, options: StdioTransportOptions) -> Self {
        self.stdio_options = options;
        self
    }

    /// Injects the installer-backed environment snapshot into stdio transports.
    pub fn with_preinstalled_environment(
        mut self,
        environment: Arc<PreinstalledEnvironment>,
    ) -> Self {
        self.preinstalled_environment = environment;
        self
    }

    pub fn with_trust_gate(mut self, gate: Arc<dyn TrustGate>) -> Self {
        self.trust_gate = Some(gate);
        self
    }
}

struct SlotState {
    config: Option<ServerConfig>,
    status: McpServerStatus,
    client: Option<McpClient>,
    connected_config_key: Option<String>,
    generation: u64,
    tools: Vec<Tool>,
    descriptors: Vec<McpToolDescriptor>,
    watcher: Option<JoinHandle<()>>,
    listener: Option<JoinHandle<()>>,
}

/// 槽位取消标记：槽位被 `dispose_slot` 释放/替换时置位，正在进行的连接必须尽快终止。
///
/// 使用 `AtomicBool` + `Notify` 而不是 `watch`：`dispose_slot` 是同步函数，且取消状态必须
/// 在任何接收者被丢弃后仍然可读，避免出现“取消信号丢失但连接仍继续”的 fail-open 窗口。
struct CancelFlag {
    canceled: AtomicBool,
    notify: tokio::sync::Notify,
}

impl CancelFlag {
    fn new() -> Self {
        Self {
            canceled: AtomicBool::new(false),
            notify: tokio::sync::Notify::new(),
        }
    }

    fn cancel(&self) {
        self.canceled.store(true, Ordering::SeqCst);
        self.notify.notify_waiters();
    }

    fn is_canceled(&self) -> bool {
        self.canceled.load(Ordering::SeqCst)
    }

    /// 等待取消信号。已取消时立即返回；注册 waiter 后再检查标记，避免丢失唤醒。
    async fn canceled(&self) {
        if self.is_canceled() {
            return;
        }
        let notified = self.notify.notified();
        tokio::pin!(notified);
        // `enable` 在 `await` 之前注册 waiter，防止 cancel 恰好发生在检查与等待之间。
        let _ = notified.as_mut().enable();
        if self.is_canceled() {
            return;
        }
        notified.await;
    }
}

struct ServerSlot {
    connect_lock: tokio::sync::Mutex<()>,
    cancel: CancelFlag,
    state: Mutex<SlotState>,
}

impl ServerSlot {
    fn new(config: Option<ServerConfig>, status: McpServerStatus) -> Self {
        Self {
            connect_lock: tokio::sync::Mutex::new(()),
            cancel: CancelFlag::new(),
            state: Mutex::new(SlotState {
                config,
                status,
                client: None,
                connected_config_key: None,
                generation: 0,
                tools: Vec::new(),
                descriptors: Vec::new(),
                watcher: None,
                listener: None,
            }),
        }
    }

    fn cancel(&self) {
        self.cancel.cancel();
    }

    fn is_canceled(&self) -> bool {
        self.cancel.is_canceled()
    }

    async fn canceled(&self) {
        self.cancel.canceled().await;
    }
}

/// 连接完成、写入槽位前的最终校验。
///
/// 只有 generation 未变化、槽位未被取消/替换、manager 未关闭且信任仍然有效时，
/// 才允许把新连接发布到槽位并向 `start_all` 报告 Connected（fail-closed）。
fn can_publish_connection(
    expected_generation: u64,
    actual_generation: u64,
    slot_canceled: bool,
    slot_is_current: bool,
    manager_closed: bool,
    trust_allowed: bool,
) -> bool {
    !slot_canceled
        && slot_is_current
        && !manager_closed
        && trust_allowed
        && actual_generation == expected_generation
}

struct McpManagerInner {
    options: McpManagerOptions,
    servers: Mutex<BTreeMap<String, Arc<ServerSlot>>>,
    events_tx: broadcast::Sender<McpManagerEvent>,
    closed: AtomicBool,
}

#[derive(Clone)]
pub struct McpManager {
    inner: Arc<McpManagerInner>,
}

impl Default for McpManager {
    fn default() -> Self {
        Self::new(McpManagerOptions::default())
    }
}

impl McpManager {
    pub fn new(options: McpManagerOptions) -> Self {
        let (events_tx, _) = broadcast::channel(MANAGER_EVENT_CAPACITY);
        Self {
            inner: Arc::new(McpManagerInner {
                options,
                servers: Mutex::new(BTreeMap::new()),
                events_tx,
                closed: AtomicBool::new(false),
            }),
        }
    }

    pub fn subscribe(&self) -> broadcast::Receiver<McpManagerEvent> {
        self.inner.events_tx.subscribe()
    }

    pub fn is_closed(&self) -> bool {
        self.inner.closed.load(Ordering::SeqCst)
    }

    fn slot(&self, name: &str) -> Option<Arc<ServerSlot>> {
        self.inner
            .servers
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .get(name)
            .cloned()
    }

    /// 槽位是否仍是 manager 中该名字的当前槽位（防止向已被替换的孤儿槽位写连接）。
    fn slot_is_current(&self, name: &str, slot: &Arc<ServerSlot>) -> bool {
        self.slot(name)
            .is_some_and(|current| Arc::ptr_eq(&current, slot))
    }

    /// 使用当前 trust gate 评估服务器信任（与连接开始时的判定完全一致）。
    fn assess_trust(&self, name: &str, config: &ServerConfig) -> TrustDecision {
        match self.inner.options.trust_gate.as_ref() {
            Some(gate) => gate.assess(name, config),
            None => {
                if config.source_kind() == Some(ServerSourceKind::Workspace) {
                    TrustDecision::Untrusted { review: None }
                } else {
                    TrustDecision::Allowed
                }
            }
        }
    }

    /// 服务器当前是否允许连接（已启用且信任评估未拒绝）。
    fn trust_allows_connection(&self, name: &str, config: &ServerConfig) -> bool {
        if !config.enabled() {
            return false;
        }
        let decision = self.assess_trust(name, config);
        trust_denial(self.inner.options.trust_gate.as_deref(), &decision).is_none()
    }

    /// Register (or replace) a server configuration and compute its initial status.
    /// Replacing an existing server aborts its tasks and closes its connection asynchronously.
    pub fn add_server(
        &self,
        name: impl Into<String>,
        config: ServerConfig,
    ) -> Result<(), McpError> {
        let name = name.into();
        if name.trim().is_empty() {
            return Err(McpError::Config(
                "MCP server name must not be empty".to_string(),
            ));
        }
        let status = self.initial_status(&name, &config);
        let slot = Arc::new(ServerSlot::new(Some(config), status.clone()));
        let previous = {
            let mut servers = self
                .inner
                .servers
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            servers.insert(name.clone(), slot)
        };
        if let Some(previous) = previous {
            dispose_slot(&previous);
        }
        let _ = self.inner.events_tx.send(McpManagerEvent::StatusChanged {
            name,
            status: Box::new(status),
        });
        Ok(())
    }

    /// Parse an MCP config document (`mcp.servers` or Claude-style `mcpServers`) and register
    /// every valid server. Invalid entries are returned as diagnostics.
    pub fn add_config_servers(
        &self,
        root: &Value,
        source: Option<ServerSourceKind>,
    ) -> Result<(Vec<String>, Vec<ConfigDiagnostic>), String> {
        let (servers, mut diagnostics) = extract_mcp_servers_from_config(root)?;
        let mut names = Vec::new();
        for (name, mut config) in servers {
            if let Some(kind) = source {
                config.set_source(kind);
            }
            match self.add_server(name.clone(), config) {
                Ok(()) => names.push(name),
                Err(error) => diagnostics.push(ConfigDiagnostic {
                    code: CONFIG_MCP_SERVER_INVALID.to_string(),
                    path: format!("mcp.servers.{name}"),
                    severity: crate::config::DiagnosticSeverity::Warning,
                    message: error.to_string(),
                }),
            }
        }
        Ok((names, diagnostics))
    }

    pub fn status(&self, name: &str) -> Option<McpServerStatus> {
        let slot = self.slot(name)?;
        let status = slot
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .status
            .clone();
        Some(status)
    }

    pub fn statuses(&self) -> BTreeMap<String, McpServerStatus> {
        let slots: Vec<(String, Arc<ServerSlot>)> = {
            let servers = self
                .inner
                .servers
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            servers
                .iter()
                .map(|(name, slot)| (name.clone(), slot.clone()))
                .collect()
        };
        slots
            .into_iter()
            .map(|(name, slot)| {
                let status = slot
                    .state
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .status
                    .clone();
                (name, status)
            })
            .collect()
    }

    /// Connection-only view for CallTool retry handling: invalidate then reconnect.
    async fn connect_server_inner(
        &self,
        name: &str,
        force_reconnect: bool,
    ) -> Result<McpServerStatus, McpError> {
        let slot = self
            .slot(name)
            .ok_or_else(|| McpError::ServerNotFound(name.to_string()))?;
        if self.is_closed() {
            return Err(McpError::ConnectionClosed(
                "MCP manager is closed".to_string(),
            ));
        }
        let _connect_guard = slot.connect_lock.lock().await;
        if self.is_closed() {
            return Err(McpError::ConnectionClosed(
                "MCP manager is closed".to_string(),
            ));
        }
        // 槽位可能在本连接排队等待 connect_lock 时被 add_server 替换/释放。
        if slot.is_canceled() || !self.slot_is_current(name, &slot) {
            return Err(McpError::ConnectionClosed(
                "MCP server slot was replaced while connecting".to_string(),
            ));
        }

        let (config, trust_review, decision) = {
            let state = slot
                .state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let Some(config) = state.config.clone() else {
                return Err(McpError::ServerNotFound(name.to_string()));
            };
            drop(state);
            let trust_review = self
                .inner
                .options
                .trust_gate
                .as_ref()
                .and_then(|gate| gate.review(name, &config));
            let decision = self.assess_trust(name, &config);
            (config, trust_review, decision)
        };
        let config_key = config.config_key();

        // Trust and enablement are evaluated before reusing an existing connection so a
        // revoked trust decision always tears the connection down (fail closed).
        if !config.enabled() {
            let review = trust_review.or_else(|| decision.review().cloned());
            let status = Self::make_status(
                name,
                &config,
                McpServerStatusKind::Disabled,
                review,
                None,
                None,
                None,
            );
            return Ok(self.reset_slot(name, &slot, status).await);
        }

        if let Some(denial) = trust_denial(self.inner.options.trust_gate.as_deref(), &decision) {
            let review = trust_review.or(denial.review);
            let status = Self::make_status(
                name,
                &config,
                McpServerStatusKind::Untrusted,
                review,
                Some(denial.message.to_string()),
                None,
                None,
            );
            return Ok(self.reset_slot(name, &slot, status).await);
        }

        if !force_reconnect {
            let state = slot
                .state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if state.status.status == McpServerStatusKind::Connected
                && state.connected_config_key.as_deref() == Some(config_key.as_str())
                && state
                    .client
                    .as_ref()
                    .is_some_and(|client| !client.is_closed())
            {
                return Ok(state.status.clone());
            }
        }

        if let Err(error) = validate_runtime_support(&config) {
            let status = Self::make_status(
                name,
                &config,
                McpServerStatusKind::Failed,
                trust_review,
                Some(error.to_string()),
                Some(error.failure_kind()),
                None,
            );
            return Ok(self.reset_slot(name, &slot, status).await);
        }

        let transport = match build_transport(&config, &self.inner.options) {
            Ok(transport) => transport,
            Err(error) => {
                let status = Self::make_status(
                    name,
                    &config,
                    McpServerStatusKind::Failed,
                    trust_review,
                    Some(error.to_string()),
                    Some(error.failure_kind()),
                    None,
                );
                return Ok(self.reset_slot(name, &slot, status).await);
            }
        };

        // 构建 transport（可能已启动进程）期间槽位可能被替换：先取消并释放 transport。
        if slot.is_canceled() || !self.slot_is_current(name, &slot) {
            let _ = transport.close().await;
            return Err(McpError::ConnectionClosed(
                "MCP server slot was replaced while connecting".to_string(),
            ));
        }
        let connecting = Self::make_status(
            name,
            &config,
            McpServerStatusKind::Connecting,
            trust_review.clone(),
            None,
            None,
            None,
        );
        self.reset_slot(name, &slot, connecting).await;
        let generation = {
            let state = slot
                .state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            state.generation
        };

        let timeout_ms = config.timeout_ms();
        let timeout_duration = Duration::from_millis(timeout_ms);
        let client_options = ClientOptions {
            client_info: self.inner.options.client_info.clone(),
            capabilities: self.inner.options.capabilities.clone(),
            protocol_version: LATEST_PROTOCOL_VERSION.to_string(),
            default_timeout_ms: timeout_ms,
        };
        // 与取消标记竞速：撤销信任/替换配置会立即中止仍在握手的连接，避免连接
        // 持续到 connect 超时后才被清理。
        let connect_result = tokio::select! {
            result = tokio::time::timeout(
                timeout_duration,
                McpClient::connect(transport.clone(), client_options),
            ) => Some(result),
            _ = slot.canceled() => None,
        };
        let connect_result = match connect_result {
            Some(result) => result,
            None => {
                let _ = transport.close().await;
                return Err(McpError::ConnectionClosed(
                    "MCP server slot was disposed while connecting".to_string(),
                ));
            }
        };

        let client = match connect_result {
            Ok(Ok(client)) => client,
            Ok(Err(error)) => {
                let stderr = transport.stderr_tail();
                let _ = transport.close().await;
                let failure_kind = classify_connect_failure(config.transport_type(), &error);
                let mut status = Self::make_status(
                    name,
                    &config,
                    McpServerStatusKind::Failed,
                    trust_review,
                    Some(error.to_string()),
                    Some(failure_kind),
                    None,
                );
                status.stderr = stderr;
                return Ok(self.finish_connect_failure(name, &slot, generation, status));
            }
            Err(_) => {
                let _ = transport.close().await;
                let stderr = transport.stderr_tail();
                let error = McpError::Timeout {
                    operation: "connect".to_string(),
                    timeout_ms,
                };
                let mut status = Self::make_status(
                    name,
                    &config,
                    McpServerStatusKind::Failed,
                    trust_review,
                    Some(error.to_string()),
                    Some(FailureKind::ConnectionTimeout),
                    None,
                );
                status.stderr = stderr;
                return Ok(self.finish_connect_failure(name, &slot, generation, status));
            }
        };

        let listed_tools = if client.supports_tools() {
            let listed = tokio::select! {
                result = tokio::time::timeout(timeout_duration, client.list_all_tools()) => Some(result),
                _ = slot.canceled() => None,
            };
            match listed {
                Some(Ok(Ok(tools))) => Ok(tools),
                Some(Ok(Err(error))) => Err(error.to_string()),
                Some(Err(_)) => Err(McpError::Timeout {
                    operation: "tools/list".to_string(),
                    timeout_ms,
                }
                .to_string()),
                None => {
                    client.close().await;
                    return Err(McpError::ConnectionClosed(
                        "MCP server slot was disposed while listing tools".to_string(),
                    ));
                }
            }
        } else {
            Ok(Vec::new())
        };

        let tools = match listed_tools {
            Ok(tools) => tools,
            Err(message) => {
                let stderr = client.stderr_tail().or_else(|| transport.stderr_tail());
                client.close().await;
                let mut status = Self::make_status(
                    name,
                    &config,
                    McpServerStatusKind::Failed,
                    trust_review,
                    Some(message),
                    Some(FailureKind::ToolListFailed),
                    None,
                );
                status.stderr = stderr;
                return Ok(self.finish_connect_failure(name, &slot, generation, status));
            }
        };

        let closed_while_listing = {
            let receiver = client.closed_receiver();
            let borrowed = receiver.borrow();
            borrowed.clone()
        };
        if let Some(closed) = closed_while_listing {
            let stderr = closed
                .stderr_tail
                .clone()
                .or_else(|| client.stderr_tail())
                .or_else(|| transport.stderr_tail());
            client.close().await;
            let mut status = Self::make_status(
                name,
                &config,
                McpServerStatusKind::Failed,
                trust_review,
                Some(closed_error_message(&closed)),
                Some(FailureKind::UnexpectedDisconnect),
                None,
            );
            status.stderr = stderr;
            return Ok(self.finish_connect_failure(name, &slot, generation, status));
        }

        let descriptors: Vec<McpToolDescriptor> = tools
            .iter()
            .map(|tool| {
                normalize_tool_descriptor(
                    name,
                    tool,
                    config.common().timeout_ms,
                    config.always_load(),
                )
            })
            .collect();

        let notifications_receiver = client.subscribe_notifications();
        let mut status = Self::make_status(
            name,
            &config,
            McpServerStatusKind::Connected,
            trust_review,
            None,
            None,
            Some(client.protocol_era()),
        );
        status.tool_count = descriptors.len();
        status.protocol_version = client.protocol_version();
        status.server_info = client.server_info();
        status.instructions = client.instructions();
        status.capabilities = Some(client.server_capabilities());
        status.stderr = client.stderr_tail();
        status.pid = client.pid();
        status.session_id = client.session_id();

        // 写入槽位前重新校验 trust：连接期间撤销信任时绝不能发布 Connected。
        let trust_allowed = self.trust_allows_connection(name, &config);
        if !trust_allowed && self.slot_is_current(name, &slot) && !slot.is_canceled() {
            let review = self
                .inner
                .options
                .trust_gate
                .as_ref()
                .and_then(|gate| gate.review(name, &config));
            let (kind, message) = if config.enabled() {
                (
                    McpServerStatusKind::Untrusted,
                    Some("Workspace MCP server is not trusted".to_string()),
                )
            } else {
                (McpServerStatusKind::Disabled, None)
            };
            let status = Self::make_status(name, &config, kind, review, message, None, None);
            client.close().await;
            self.reset_slot(name, &slot, status).await;
            return Err(McpError::ConnectionClosed(
                "MCP server trust changed while connecting".to_string(),
            ));
        }

        let published = {
            let mut state = slot
                .state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let slot_is_current = self.slot_is_current(name, &slot);
            if can_publish_connection(
                generation,
                state.generation,
                slot.is_canceled(),
                slot_is_current,
                self.is_closed(),
                trust_allowed,
            ) {
                state.client = Some(client.clone());
                state.connected_config_key = Some(config_key);
                state.tools = tools;
                state.descriptors = descriptors;
                state.status = status.clone();
                true
            } else {
                false
            }
        };
        if !published {
            client.close().await;
            return Err(McpError::ConnectionClosed(
                "connection was superseded while connecting".to_string(),
            ));
        }
        // 写槽后再次确认槽位未被 add_server 替换：替换发生在本 task 释放槽位锁与
        // 此处检查之间时，关闭连接并按失败返回，绝不向 start_all 报告 Connected。
        if !self.slot_is_current(name, &slot) || slot.is_canceled() || self.is_closed() {
            client.close().await;
            return Err(McpError::ConnectionClosed(
                "connection was superseded while connecting".to_string(),
            ));
        }

        let manager_weak = Arc::downgrade(&self.inner);
        let slot_weak = Arc::downgrade(&slot);
        let watcher = tokio::spawn(run_disconnect_watcher(
            manager_weak.clone(),
            slot_weak.clone(),
            name.to_string(),
            generation,
        ));
        let listener = tokio::spawn(run_notification_listener(
            manager_weak,
            slot_weak,
            name.to_string(),
            generation,
            notifications_receiver,
        ));
        {
            let mut state = slot
                .state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if state.generation == generation && state.client.is_some() {
                state.watcher = Some(watcher);
                state.listener = Some(listener);
            } else {
                drop(state);
                watcher.abort();
                listener.abort();
            }
        }

        if self.slot_is_current(name, &slot) && !slot.is_canceled() {
            let _ = self.inner.events_tx.send(McpManagerEvent::StatusChanged {
                name: name.to_string(),
                status: Box::new(status.clone()),
            });
        }
        Ok(status)
    }

    /// Connect one configured server. Returns the resulting status (connect failures are
    /// reported as `failed`/`untrusted`/`disabled` statuses, not as `Err`).
    pub async fn connect_server(&self, name: &str) -> Result<McpServerStatus, McpError> {
        self.connect_server_inner(name, false).await
    }

    /// Force a fresh connection even if the current one is connected.
    pub async fn reconnect_server(&self, name: &str) -> Result<McpServerStatus, McpError> {
        self.connect_server_inner(name, true).await
    }

    pub async fn connect_all(&self) -> Result<BTreeMap<String, McpServerStatus>, McpError> {
        let names: Vec<String> = {
            let servers = self
                .inner
                .servers
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            servers.keys().cloned().collect()
        };
        let mut statuses = BTreeMap::new();
        for name in names {
            if self.is_closed() {
                break;
            }
            let status = self.connect_server(&name).await?;
            statuses.insert(name, status);
        }
        Ok(statuses)
    }

    pub async fn disconnect_server(&self, name: &str) -> Result<McpServerStatus, McpError> {
        let slot = self
            .slot(name)
            .ok_or_else(|| McpError::ServerNotFound(name.to_string()))?;
        let _guard = slot.connect_lock.lock().await;
        let (config, existing_review) = {
            let state = slot
                .state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let Some(config) = state.config.clone() else {
                return Err(McpError::ServerNotFound(name.to_string()));
            };
            (config, state.status.workspace_trust.clone())
        };
        let trust_review = self
            .inner
            .options
            .trust_gate
            .as_ref()
            .and_then(|gate| gate.review(name, &config))
            .or(existing_review);
        let status = Self::make_status(
            name,
            &config,
            McpServerStatusKind::Disconnected,
            trust_review,
            None,
            None,
            None,
        );
        Ok(self.reset_slot(name, &slot, status).await)
    }

    /// Disconnect all servers, abort manager tasks and release manager resources.
    pub async fn close(&self) {
        if self.inner.closed.swap(true, Ordering::SeqCst) {
            return;
        }
        let names: Vec<String> = {
            let servers = self
                .inner
                .servers
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            servers.keys().cloned().collect()
        };
        for name in names {
            let _ = self.disconnect_server(&name).await;
        }
    }

    /// Refresh the cached tool catalog for a connected server.
    pub async fn refresh_tools(&self, name: &str) -> Result<usize, McpError> {
        let slot = self
            .slot(name)
            .ok_or_else(|| McpError::ServerNotFound(name.to_string()))?;
        let (generation, connected) = {
            let state = slot
                .state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            (state.generation, state.client.is_some())
        };
        if !connected {
            return Err(McpError::ServerNotConnected(name.to_string()));
        }
        self.refresh_tools_for_generation(name, &slot, generation)
            .await
    }

    async fn refresh_tools_for_generation(
        &self,
        name: &str,
        slot: &Arc<ServerSlot>,
        generation: u64,
    ) -> Result<usize, McpError> {
        let (client, config, timeout_ms, connected) = {
            let state = slot
                .state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let Some(client) = state.client.clone() else {
                return Ok(state.descriptors.len());
            };
            let Some(config) = state.config.clone() else {
                return Ok(state.descriptors.len());
            };
            let active = state.generation == generation
                && state.status.status == McpServerStatusKind::Connected;
            let timeout_ms = config.timeout_ms();
            (client, config, timeout_ms, active)
        };
        if !connected {
            return Ok(self
                .slot(name)
                .and_then(|slot| slot.state.lock().ok().map(|state| state.descriptors.len()))
                .unwrap_or(0));
        }
        let listed = if client.supports_tools() {
            match tokio::time::timeout(Duration::from_millis(timeout_ms), client.list_all_tools())
                .await
            {
                Ok(Ok(tools)) => tools,
                Ok(Err(error)) => return Err(error),
                Err(_) => {
                    return Err(McpError::Timeout {
                        operation: "tools/list".to_string(),
                        timeout_ms,
                    })
                }
            }
        } else {
            Vec::new()
        };
        let descriptors: Vec<McpToolDescriptor> = listed
            .iter()
            .map(|tool| {
                normalize_tool_descriptor(
                    name,
                    tool,
                    config.common().timeout_ms,
                    config.always_load(),
                )
            })
            .collect();
        let count = descriptors.len();
        let updated = {
            let mut state = slot
                .state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if state.generation != generation || state.client.is_none() {
                return Ok(state.descriptors.len());
            }
            state.tools = listed;
            state.descriptors = descriptors;
            state.status.tool_count = count;
            state.status.updated_at = now_rfc3339();
            state.status.clone()
        };
        debug!(target: "witcode_mcp::manager", server = name, tool_count = count, "refreshed MCP tool catalog");
        let _ = self.inner.events_tx.send(McpManagerEvent::ToolsChanged {
            name: name.to_string(),
            tool_count: count,
        });
        let _ = updated;
        Ok(count)
    }

    /// All tool descriptors from connected servers, ordered by server then tool order.
    pub fn list_tools(&self) -> Vec<McpToolDescriptor> {
        let slots: Vec<Arc<ServerSlot>> = {
            let servers = self
                .inner
                .servers
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            servers.values().cloned().collect()
        };
        let mut tools = Vec::new();
        for slot in slots {
            let state = slot
                .state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if state.status.status == McpServerStatusKind::Connected {
                tools.extend(state.descriptors.iter().cloned());
            }
        }
        tools
    }

    /// Model-visible descriptors only (`visibility` contains `model`).
    pub fn list_visible_tools(&self) -> Vec<McpToolDescriptor> {
        self.list_tools()
            .into_iter()
            .filter(|descriptor| {
                descriptor
                    .visibility
                    .contains(&McpAppsToolVisibility::Model)
            })
            .collect()
    }

    pub fn server_tools(&self, name: &str) -> Vec<McpToolDescriptor> {
        let Some(slot) = self.slot(name) else {
            return Vec::new();
        };
        let state = slot
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if state.status.status == McpServerStatusKind::Connected {
            state.descriptors.clone()
        } else {
            Vec::new()
        }
    }

    fn descriptor_for_prefixed_name(
        &self,
        prefixed_name: &str,
    ) -> Option<(String, McpToolDescriptor)> {
        let slots: Vec<(String, Arc<ServerSlot>)> = {
            let servers = self
                .inner
                .servers
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            servers
                .iter()
                .map(|(name, slot)| (name.clone(), slot.clone()))
                .collect()
        };
        for (name, slot) in slots {
            let state = slot
                .state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if state.status.status != McpServerStatusKind::Connected {
                continue;
            }
            if let Some(descriptor) = state
                .descriptors
                .iter()
                .find(|descriptor| descriptor.name == prefixed_name)
            {
                return Some((name, descriptor.clone()));
            }
        }
        None
    }

    /// Call a tool using its upstream model-visible name `mcp__<server>__<tool>`.
    pub async fn call_tool(
        &self,
        prefixed_name: &str,
        arguments: Map<String, Value>,
        options: CallToolOptions,
    ) -> Result<crate::protocol::CallToolResult, McpError> {
        let (server, descriptor) = self
            .descriptor_for_prefixed_name(prefixed_name)
            .ok_or_else(|| {
                McpError::Protocol(format!("unknown or unavailable MCP tool `{prefixed_name}`"))
            })?;
        let mut options = options;
        if options.timeout_ms.is_none() {
            options.timeout_ms = descriptor.timeout_ms;
        }
        self.call_tool_on(&server, &descriptor.tool_name, arguments, options)
            .await
    }

    pub async fn call_tool_on(
        &self,
        server: &str,
        tool_name: &str,
        arguments: Map<String, Value>,
        options: CallToolOptions,
    ) -> Result<crate::protocol::CallToolResult, McpError> {
        let slot = self
            .slot(server)
            .ok_or_else(|| McpError::ServerNotFound(server.to_string()))?;
        let client = self.connected_client(server, &slot)?;
        let mut options = options;
        if options.timeout_ms.is_none() {
            let descriptor_timeout = {
                let state = slot
                    .state
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                state
                    .descriptors
                    .iter()
                    .find(|descriptor| descriptor.tool_name == tool_name)
                    .and_then(|descriptor| descriptor.timeout_ms)
            };
            options.timeout_ms = descriptor_timeout;
        }
        let retry_allowed =
            options.retry_on_reconnect && client.transport_type() == TransportKind::Http;
        match client
            .call_tool(tool_name, arguments.clone(), options.clone())
            .await
        {
            Ok(result) => Ok(result),
            Err(error) if retry_allowed && error.is_reconnect_retryable() => {
                debug!(target: "witcode_mcp::manager", server, tool = tool_name, %error, "retrying MCP tool call after HTTP reconnect");
                let status = self.connect_server_inner(server, true).await?;
                if status.status != McpServerStatusKind::Connected {
                    return Err(McpError::ServerNotConnected(format!(
                        "MCP server `{server}` failed to reconnect: {}",
                        status
                            .error
                            .unwrap_or_else(|| status.status.as_str().to_string())
                    )));
                }
                let client = self.connected_client(server, &slot)?;
                client.call_tool(tool_name, arguments, options).await
            }
            Err(error) => Err(error),
        }
    }

    pub async fn ping(&self, server: &str) -> Result<Value, McpError> {
        let slot = self
            .slot(server)
            .ok_or_else(|| McpError::ServerNotFound(server.to_string()))?;
        let client = self.connected_client(server, &slot)?;
        client.ping().await
    }

    pub async fn list_resources(&self, server: &str) -> Result<Vec<Resource>, McpError> {
        let (client, _) = self.resource_client(server, "resources")?;
        if !client.supports_resources() {
            return Err(McpError::NotSupported("resources".to_string()));
        }
        client.list_all_resources().await
    }

    pub async fn list_resources_page(
        &self,
        server: &str,
        cursor: Option<&str>,
    ) -> Result<ListResourcesResult, McpError> {
        let (client, _) = self.resource_client(server, "resources")?;
        if !client.supports_resources() {
            return Err(McpError::NotSupported("resources".to_string()));
        }
        client.list_resources_page(cursor).await
    }

    pub async fn list_resource_templates(
        &self,
        server: &str,
    ) -> Result<Vec<ResourceTemplate>, McpError> {
        let (client, _) = self.resource_client(server, "resources")?;
        if !client.supports_resources() {
            return Err(McpError::NotSupported("resources".to_string()));
        }
        client.list_all_resource_templates().await
    }

    pub async fn list_resource_templates_page(
        &self,
        server: &str,
        cursor: Option<&str>,
    ) -> Result<ListResourceTemplatesResult, McpError> {
        let (client, _) = self.resource_client(server, "resources")?;
        if !client.supports_resources() {
            return Err(McpError::NotSupported("resources".to_string()));
        }
        client.list_resource_templates_page(cursor).await
    }

    pub async fn read_resource(
        &self,
        server: &str,
        uri: &str,
    ) -> Result<ReadResourceResult, McpError> {
        let (client, _) = self.resource_client(server, "resources")?;
        if !client.supports_resources() {
            return Err(McpError::NotSupported("resources".to_string()));
        }
        client.read_resource(uri).await
    }

    pub async fn subscribe_resource(&self, server: &str, uri: &str) -> Result<(), McpError> {
        let (client, _) = self.resource_client(server, "resources")?;
        if !client.supports_resource_subscribe() {
            return Err(McpError::ResourceSubscribeUnsupported(server.to_string()));
        }
        client.subscribe_resource(uri).await
    }

    pub async fn unsubscribe_resource(&self, server: &str, uri: &str) -> Result<(), McpError> {
        let (client, _) = self.resource_client(server, "resources")?;
        if !client.supports_resource_subscribe() {
            return Err(McpError::ResourceSubscribeUnsupported(server.to_string()));
        }
        client.unsubscribe_resource(uri).await
    }

    pub async fn list_prompts(&self, server: &str) -> Result<Vec<Prompt>, McpError> {
        let (client, _) = self.resource_client(server, "prompts")?;
        if !client.supports_prompts() {
            return Err(McpError::NotSupported("prompts".to_string()));
        }
        client.list_all_prompts().await
    }

    pub async fn get_prompt(
        &self,
        server: &str,
        name: &str,
        arguments: Option<std::collections::BTreeMap<String, String>>,
    ) -> Result<GetPromptResult, McpError> {
        let (client, _) = self.resource_client(server, "prompts")?;
        if !client.supports_prompts() {
            return Err(McpError::NotSupported("prompts".to_string()));
        }
        client.get_prompt(name, arguments).await
    }

    fn resource_client(
        &self,
        server: &str,
        feature: &str,
    ) -> Result<(McpClient, Arc<ServerSlot>), McpError> {
        let slot = self
            .slot(server)
            .ok_or_else(|| McpError::ServerNotFound(server.to_string()))?;
        let client = self
            .connected_client(server, &slot)
            .map_err(|_| McpError::ServerNotConnected(format!("{server}: {feature}")))?;
        Ok((client, slot))
    }

    fn connected_client(
        &self,
        server: &str,
        slot: &Arc<ServerSlot>,
    ) -> Result<McpClient, McpError> {
        let state = slot
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if state.status.status != McpServerStatusKind::Connected {
            return Err(McpError::ServerNotConnected(format!(
                "{server} is {}",
                state.status.status.as_str()
            )));
        }
        let client = state
            .client
            .clone()
            .ok_or_else(|| McpError::ServerNotConnected(server.to_string()))?;
        if client.is_closed() {
            return Err(McpError::ServerNotConnected(format!(
                "{server} connection is closed"
            )));
        }
        Ok(client)
    }

    fn initial_status(&self, name: &str, config: &ServerConfig) -> McpServerStatus {
        let trust_review = self
            .inner
            .options
            .trust_gate
            .as_ref()
            .and_then(|gate| gate.review(name, config));
        let decision = self.assess_trust(name, config);
        if !config.enabled() {
            let review = trust_review.or_else(|| decision.review().cloned());
            return Self::make_status(
                name,
                config,
                McpServerStatusKind::Disabled,
                review,
                None,
                None,
                None,
            );
        }
        if let Some(denial) = trust_denial(self.inner.options.trust_gate.as_deref(), &decision) {
            let review = trust_review.or(denial.review);
            return Self::make_status(
                name,
                config,
                McpServerStatusKind::Untrusted,
                review,
                Some(denial.message.to_string()),
                None,
                None,
            );
        }
        Self::make_status(
            name,
            config,
            McpServerStatusKind::Disconnected,
            trust_review,
            None,
            None,
            None,
        )
    }

    fn make_status(
        name: &str,
        config: &ServerConfig,
        kind: McpServerStatusKind,
        workspace_trust: Option<WorkspaceMcpTrustReview>,
        error: Option<String>,
        failure_kind: Option<FailureKind>,
        protocol_era: Option<ProtocolEra>,
    ) -> McpServerStatus {
        McpServerStatus {
            status: kind,
            workspace_trust,
            transport: config.transport_type(),
            tool_count: 0,
            updated_at: now_rfc3339(),
            error: error.map(|message| truncate_status_error(&message)),
            failure_kind,
            server_request_id: None,
            protocol_era,
            authorization: None,
            name: name.to_string(),
            protocol_version: None,
            server_info: None,
            instructions: None,
            capabilities: None,
            stderr: None,
            pid: None,
            session_id: None,
        }
    }

    /// Abort tasks, close any existing client and replace the slot status.
    async fn reset_slot(
        &self,
        name: &str,
        slot: &Arc<ServerSlot>,
        mut status: McpServerStatus,
    ) -> McpServerStatus {
        status.updated_at = now_rfc3339();
        let (old_client, watcher, listener) = {
            let mut state = slot
                .state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            state.generation += 1;
            let old_client = state.client.take();
            let watcher = state.watcher.take();
            let listener = state.listener.take();
            state.connected_config_key = None;
            state.tools.clear();
            state.descriptors.clear();
            state.status = status.clone();
            (old_client, watcher, listener)
        };
        if let Some(handle) = watcher {
            handle.abort();
        }
        if let Some(handle) = listener {
            handle.abort();
        }
        if let Some(client) = old_client {
            client.close().await;
        }
        let _ = self.inner.events_tx.send(McpManagerEvent::StatusChanged {
            name: name.to_string(),
            status: Box::new(status.clone()),
        });
        status
    }

    fn finish_connect_failure(
        &self,
        name: &str,
        slot: &Arc<ServerSlot>,
        generation: u64,
        mut status: McpServerStatus,
    ) -> McpServerStatus {
        // 槽位已被替换/释放时不要写回失败状态，更不能发送覆盖新槽位的状态事件。
        if slot.is_canceled() || !self.slot_is_current(name, slot) {
            return slot
                .state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .status
                .clone();
        }
        status.updated_at = now_rfc3339();
        let status = {
            let mut state = slot
                .state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if state.generation != generation {
                return state.status.clone();
            }
            state.connected_config_key = None;
            state.tools.clear();
            state.descriptors.clear();
            state.client = None;
            state.status = status.clone();
            status
        };
        let _ = self.inner.events_tx.send(McpManagerEvent::StatusChanged {
            name: name.to_string(),
            status: Box::new(status.clone()),
        });
        status
    }

    async fn handle_unexpected_disconnect(
        &self,
        name: &str,
        slot: &Arc<ServerSlot>,
        generation: u64,
        info: ClosedInfo,
    ) -> McpServerStatus {
        let _guard = slot.connect_lock.lock().await;
        let (changed, status, listener, client) = {
            let mut state = slot
                .state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if state.generation != generation || state.client.is_none() {
                return state.status.clone();
            }
            state.generation += 1;
            let client = state.client.take();
            let listener = state.listener.take();
            // Do not abort the watcher handle: it is the current task. Just drop it.
            let _ = state.watcher.take();
            state.connected_config_key = None;
            state.tools.clear();
            state.descriptors.clear();
            let existing_stderr = state.status.stderr.clone();
            let status = &mut state.status;
            status.status = McpServerStatusKind::Failed;
            status.failure_kind = Some(FailureKind::UnexpectedDisconnect);
            status.error = Some(truncate_status_error(&closed_error_message(&info)));
            status.tool_count = 0;
            status.updated_at = now_rfc3339();
            status.protocol_era = None;
            status.protocol_version = None;
            status.server_info = None;
            status.instructions = None;
            status.capabilities = None;
            status.pid = None;
            status.session_id = None;
            status.stderr = info.stderr_tail.clone().or(existing_stderr);
            (true, status.clone(), listener, client)
        };
        if let Some(handle) = listener {
            handle.abort();
        }
        if let Some(client) = client {
            client.close().await;
        }
        if changed {
            let _ = self.inner.events_tx.send(McpManagerEvent::StatusChanged {
                name: name.to_string(),
                status: Box::new(status.clone()),
            });
        }
        status
    }
}

struct TrustDenial {
    review: Option<WorkspaceMcpTrustReview>,
    message: &'static str,
}

fn trust_denial(gate: Option<&dyn TrustGate>, decision: &TrustDecision) -> Option<TrustDenial> {
    match decision {
        TrustDecision::Allowed => None,
        TrustDecision::Pending { review } => Some(TrustDenial {
            review: Some(review.clone()),
            message: "Workspace MCP server is awaiting trust approval",
        }),
        TrustDecision::Untrusted { review } => {
            let message = if gate.is_some() && review.is_some() {
                "Workspace MCP server is not trusted"
            } else {
                "MCP server is not trusted"
            };
            Some(TrustDenial {
                review: review.clone(),
                message,
            })
        }
    }
}

fn build_transport(
    config: &ServerConfig,
    options: &McpManagerOptions,
) -> Result<Arc<dyn Transport>, McpError> {
    match config {
        ServerConfig::Stdio(stdio) => {
            let transport = StdioTransport::from_server_config(
                stdio,
                options.working_directory.as_deref(),
                &options.stdio_options,
            );
            Ok(Arc::new(transport))
        }
        ServerConfig::Http(http) => {
            let http_config = HttpTransportConfig::new(&http.url, http.headers.clone())?;
            let transport = StreamableHttpTransport::new(http_config)?;
            Ok(Arc::new(transport))
        }
        ServerConfig::Sse(_) => Err(McpError::UnsupportedTransport(
            "legacy HTTP+SSE transport is not implemented in this phase".to_string(),
        )),
    }
}

fn classify_connect_failure(kind: TransportKind, error: &McpError) -> FailureKind {
    match (kind, error) {
        (TransportKind::Stdio, McpError::Transport(_))
        | (TransportKind::Stdio, McpError::Io(_)) => FailureKind::ProcessStartFailed,
        (TransportKind::Http, McpError::Transport(_)) => FailureKind::NetworkUnreachable,
        _ => error.failure_kind(),
    }
}

fn closed_error_message(info: &ClosedInfo) -> String {
    match info.exit_code {
        Some(code) => format!(
            "MCP server connection lost: {} (exit code {code})",
            info.reason
        ),
        None => format!("MCP server connection lost: {}", info.reason),
    }
}

fn truncate_status_error(message: &str) -> String {
    let sanitized = sanitize_mcp_stdio_stderr(message);
    if sanitized.chars().count() <= STATUS_ERROR_MAX_CHARS {
        sanitized
    } else {
        let truncated: String = sanitized.chars().take(STATUS_ERROR_MAX_CHARS).collect();
        truncated
    }
}

pub fn now_rfc3339() -> String {
    Utc::now().to_rfc3339_opts(SecondsFormat::Millis, true)
}

fn dispose_slot(slot: &Arc<ServerSlot>) {
    // 先取消：唤醒进行中的 connect / tools-list，并把进程交给后续 close 清理。
    slot.cancel();
    let (client, watcher, listener) = {
        let mut state = slot
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        state.generation += 1;
        (
            state.client.take(),
            state.watcher.take(),
            state.listener.take(),
        )
    };
    if let Some(handle) = watcher {
        handle.abort();
    }
    if let Some(handle) = listener {
        handle.abort();
    }
    if let Some(client) = client {
        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            handle.spawn(async move {
                client.close().await;
            });
        }
    }
}

async fn run_disconnect_watcher(
    manager: Weak<McpManagerInner>,
    slot: Weak<ServerSlot>,
    name: String,
    generation: u64,
) {
    let mut receiver = {
        let Some(slot) = slot.upgrade() else {
            return;
        };
        let state = slot
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let Some(client) = &state.client else {
            return;
        };
        client.closed_receiver()
    };
    let info = match receiver.wait_for(Option::is_some).await {
        Ok(guard) => match guard.clone() {
            Some(info) => info,
            None => return,
        },
        Err(_) => return,
    };
    let Some(slot) = slot.upgrade() else {
        return;
    };
    let Some(inner) = manager.upgrade() else {
        return;
    };
    let manager = McpManager { inner };
    manager
        .handle_unexpected_disconnect(&name, &slot, generation, info)
        .await;
}

async fn run_notification_listener(
    manager: Weak<McpManagerInner>,
    slot: Weak<ServerSlot>,
    name: String,
    generation: u64,
    mut receiver: broadcast::Receiver<ServerNotification>,
) {
    loop {
        let notification = match receiver.recv().await {
            Ok(notification) => notification,
            Err(broadcast::error::RecvError::Lagged(_)) => continue,
            Err(broadcast::error::RecvError::Closed) => break,
        };
        let Some(slot) = slot.upgrade() else {
            break;
        };
        let Some(inner) = manager.upgrade() else {
            break;
        };
        let manager = McpManager { inner };
        let active = {
            let state = slot
                .state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            state.generation == generation && state.client.is_some()
        };
        if !active {
            break;
        }
        match notification {
            ServerNotification::ToolListChanged => {
                if let Err(error) = manager
                    .refresh_tools_for_generation(&name, &slot, generation)
                    .await
                {
                    warn!(target: "witcode_mcp::manager", server = name, %error, "MCP tool catalog refresh failed");
                }
            }
            ServerNotification::ResourceListChanged => {
                let _ = manager
                    .inner
                    .events_tx
                    .send(McpManagerEvent::ResourceListChanged { name: name.clone() });
            }
            ServerNotification::ResourceUpdated { uri } => {
                let _ = manager
                    .inner
                    .events_tx
                    .send(McpManagerEvent::ResourceUpdated {
                        name: name.clone(),
                        uri,
                    });
            }
            ServerNotification::LoggingMessage {
                level,
                logger,
                data,
            } => {
                let _ = manager
                    .inner
                    .events_tx
                    .send(McpManagerEvent::LoggingMessage {
                        name: name.clone(),
                        level,
                        logger,
                        data,
                    });
            }
            ServerNotification::Progress(_) | ServerNotification::RequestCancelled { .. } => {}
            ServerNotification::Other { method, .. } => {
                let _ = manager.inner.events_tx.send(McpManagerEvent::Notification {
                    name: name.clone(),
                    method,
                });
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn publish_recheck_requires_current_trusted_generation() {
        // 正常路径：generation 一致、槽位当前、未取消、manager 未关闭且信任有效。
        assert!(can_publish_connection(3, 3, false, true, false, true));
        // 槽位被 add_server/dispose 替换或取消。
        assert!(!can_publish_connection(3, 3, true, true, false, true));
        assert!(!can_publish_connection(3, 3, false, false, false, true));
        // generation 在连接期间变化（reset/finish/dispose 都会递增）。
        assert!(!can_publish_connection(3, 4, false, true, false, true));
        // manager 关闭或信任在连接期间被撤销。
        assert!(!can_publish_connection(3, 3, false, true, true, true));
        assert!(!can_publish_connection(3, 3, false, true, false, false));
    }

    #[tokio::test]
    async fn cancel_flag_wakes_waiters_and_stays_canceled() {
        let flag = Arc::new(CancelFlag::new());
        let waiter = {
            let flag = Arc::clone(&flag);
            tokio::spawn(async move { flag.canceled().await })
        };
        flag.cancel();
        tokio::time::timeout(Duration::from_secs(1), waiter)
            .await
            .expect("cancel must wake the waiter")
            .expect("waiter task");
        // 取消标记是持久的：取消后再次等待会立即返回（不会丢失唤醒）。
        tokio::time::timeout(Duration::from_secs(1), flag.canceled())
            .await
            .expect("cancellation is sticky");
    }
}
