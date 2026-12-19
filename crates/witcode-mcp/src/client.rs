//! High-level MCP client over a pluggable [`Transport`].
//!
//! Implements JSON-RPC 2.0 request/response correlation, timeouts, cancellation
//! (`notifications/cancelled`), progress tracking (with optional timeout reset), server
//! notifications, server-initiated requests, capability-gated methods and the legacy MCP
//! `initialize` → `notifications/initialized` handshake.

use crate::cancel::CancelToken;
use crate::error::{JsonRpcErrorObject, McpError, JSONRPC_METHOD_NOT_FOUND};
use crate::protocol::{
    decode_result, is_supported_protocol_version, notification_value, parse_incoming_value,
    request_value, response_error_value, response_result_value, CallToolParams, CallToolResult,
    CancelledNotificationParams, ClientCapabilities, GetPromptParams, GetPromptResult,
    Implementation, IncomingMessage, InitializeParams, InitializeResult, ListPromptsResult,
    ListResourceTemplatesResult, ListResourcesResult, ListToolsResult, ProgressNotification,
    Prompt, ProtocolEra, ReadResourceResult, RequestId, Resource, ResourceTemplate,
    ServerCapabilities, Tool, LATEST_PROTOCOL_VERSION, METHOD_INITIALIZE,
    METHOD_NOTIFICATIONS_CANCELLED, METHOD_NOTIFICATIONS_INITIALIZED, METHOD_NOTIFICATIONS_MESSAGE,
    METHOD_NOTIFICATIONS_PROGRESS, METHOD_NOTIFICATIONS_RESOURCES_LIST_CHANGED,
    METHOD_NOTIFICATIONS_RESOURCES_UPDATED, METHOD_NOTIFICATIONS_TOOLS_LIST_CHANGED, METHOD_PING,
    METHOD_PROMPTS_GET, METHOD_PROMPTS_LIST, METHOD_RESOURCES_LIST, METHOD_RESOURCES_READ,
    METHOD_RESOURCES_SUBSCRIBE, METHOD_RESOURCES_TEMPLATES_LIST, METHOD_RESOURCES_UNSUBSCRIBE,
    METHOD_TOOLS_CALL, METHOD_TOOLS_LIST, SUPPORTED_PROTOCOL_VERSIONS,
};
use crate::transport::{BoxFuture, Transport, TransportEvent, TransportKind};
use serde_json::{json, Map, Value};
use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::{broadcast, oneshot, watch, Notify};
use tokio::task::JoinHandle;
use tracing::{debug, warn};
use uuid::Uuid;

const NOTIFICATION_CHANNEL_CAPACITY: usize = 256;
const MAX_PAGINATION_PAGES: usize = 1000;
const CANCEL_NOTIFICATION_TIMEOUT: Duration = Duration::from_secs(2);

#[derive(Debug, Clone)]
pub struct ClientOptions {
    pub client_info: Implementation,
    pub capabilities: ClientCapabilities,
    pub protocol_version: String,
    pub default_timeout_ms: u64,
}

impl Default for ClientOptions {
    fn default() -> Self {
        Self {
            client_info: Implementation::new("witcode", env!("CARGO_PKG_VERSION")),
            capabilities: ClientCapabilities::default().with_mcp_apps(),
            protocol_version: LATEST_PROTOCOL_VERSION.to_string(),
            default_timeout_ms: crate::config::DEFAULT_MCP_TIMEOUT_MS,
        }
    }
}

impl ClientOptions {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn with_timeout_ms(mut self, timeout_ms: u64) -> Self {
        self.default_timeout_ms = timeout_ms;
        self
    }

    pub fn with_capabilities(mut self, capabilities: ClientCapabilities) -> Self {
        self.capabilities = capabilities;
        self
    }

    pub fn with_client_info(mut self, client_info: Implementation) -> Self {
        self.client_info = client_info;
        self
    }
}

#[derive(Debug, Clone, Default)]
pub struct RequestOptions {
    pub timeout_ms: Option<u64>,
    pub cancel: Option<CancelToken>,
}

impl RequestOptions {
    pub fn with_timeout_ms(mut self, timeout_ms: u64) -> Self {
        self.timeout_ms = Some(timeout_ms);
        self
    }

    pub fn with_cancel(mut self, cancel: CancelToken) -> Self {
        self.cancel = Some(cancel);
        self
    }
}

pub type ProgressCallback = Arc<dyn Fn(ProgressNotification) + Send + Sync>;

#[derive(Clone)]
pub struct CallToolOptions {
    pub timeout_ms: Option<u64>,
    pub cancel: Option<CancelToken>,
    pub on_progress: Option<ProgressCallback>,
    pub meta: Option<Map<String, Value>>,
    /// Reset the request timeout whenever a progress notification arrives (upstream default).
    pub reset_timeout_on_progress: bool,
    /// Manager-level: retry once after reconnecting a Streamable HTTP session.
    pub retry_on_reconnect: bool,
}

impl Default for CallToolOptions {
    fn default() -> Self {
        Self {
            timeout_ms: None,
            cancel: None,
            on_progress: None,
            meta: None,
            reset_timeout_on_progress: true,
            retry_on_reconnect: true,
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum ServerNotification {
    ToolListChanged,
    ResourceListChanged,
    ResourceUpdated {
        uri: String,
    },
    LoggingMessage {
        level: String,
        logger: Option<String>,
        data: Value,
    },
    Progress(ProgressNotification),
    RequestCancelled {
        request_id: RequestId,
        reason: Option<String>,
    },
    Other {
        method: String,
        params: Option<Value>,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClosedInfo {
    pub reason: String,
    pub exit_code: Option<i32>,
    pub stderr_tail: Option<String>,
}

/// Handler for server → client JSON-RPC requests other than `ping` (which is answered
/// automatically). Returns the `result` value or a JSON-RPC error object.
pub type IncomingRequestHandler = Arc<
    dyn Fn(String, Option<Value>) -> BoxFuture<'static, Result<Value, JsonRpcErrorObject>>
        + Send
        + Sync,
>;

struct PendingProgress {
    token: String,
    reset: Arc<Notify>,
    callback: Option<ProgressCallback>,
}

struct PendingRequest {
    method: String,
    tx: oneshot::Sender<Result<Value, McpError>>,
    progress: Option<PendingProgress>,
}

struct ClientState {
    protocol_version: Option<String>,
    capabilities: ServerCapabilities,
    server_info: Option<Implementation>,
    instructions: Option<String>,
    initialize_result: Option<InitializeResult>,
    protocol_era: ProtocolEra,
    initialized: bool,
    closed: bool,
}

struct ClientInner {
    transport: Arc<dyn Transport>,
    options: ClientOptions,
    handler: Option<IncomingRequestHandler>,
    next_id: AtomicI64,
    pending: Mutex<HashMap<RequestId, PendingRequest>>,
    progress_tokens: Mutex<HashMap<String, RequestId>>,
    state: Mutex<ClientState>,
    notifications_tx: broadcast::Sender<ServerNotification>,
    closed_tx: watch::Sender<Option<ClosedInfo>>,
    closed_rx: watch::Receiver<Option<ClosedInfo>>,
    event_task: Mutex<Option<JoinHandle<()>>>,
}

impl Drop for ClientInner {
    fn drop(&mut self) {
        if let Ok(mut task) = self.event_task.lock() {
            if let Some(handle) = task.take() {
                handle.abort();
            }
        }
    }
}

#[derive(Clone)]
pub struct McpClient {
    inner: Arc<ClientInner>,
}

struct RequestProgress {
    callback: Option<ProgressCallback>,
    reset_timeout_on_progress: bool,
}

impl RequestProgress {
    fn none() -> Self {
        Self {
            callback: None,
            reset_timeout_on_progress: false,
        }
    }
}

impl McpClient {
    /// Start the transport, spawn the event loop and perform the MCP handshake.
    pub async fn connect(
        transport: Arc<dyn Transport>,
        options: ClientOptions,
    ) -> Result<Self, McpError> {
        Self::connect_with_handler(transport, options, None).await
    }

    pub async fn connect_with_handler(
        transport: Arc<dyn Transport>,
        options: ClientOptions,
        handler: Option<IncomingRequestHandler>,
    ) -> Result<Self, McpError> {
        if let Err(error) = transport.start().await {
            let _ = transport.close().await;
            return Err(error);
        }
        let Some(receiver) = transport.take_events() else {
            let _ = transport.close().await;
            return Err(McpError::Protocol(
                "transport did not expose an event receiver".to_string(),
            ));
        };
        let (notifications_tx, _) = broadcast::channel(NOTIFICATION_CHANNEL_CAPACITY);
        let (closed_tx, closed_rx) = watch::channel(None);
        let inner = Arc::new(ClientInner {
            transport,
            options,
            handler,
            next_id: AtomicI64::new(1),
            pending: Mutex::new(HashMap::new()),
            progress_tokens: Mutex::new(HashMap::new()),
            state: Mutex::new(ClientState {
                protocol_version: None,
                capabilities: ServerCapabilities::default(),
                server_info: None,
                instructions: None,
                initialize_result: None,
                protocol_era: ProtocolEra::Legacy,
                initialized: false,
                closed: false,
            }),
            notifications_tx,
            closed_tx,
            closed_rx,
            event_task: Mutex::new(None),
        });

        let weak = Arc::downgrade(&inner);
        let event_handle = tokio::spawn(async move {
            let mut receiver = receiver;
            while let Some(event) = receiver.recv().await {
                let Some(inner) = weak.upgrade() else {
                    break;
                };
                match event {
                    TransportEvent::Message(value) => handle_incoming_message(&inner, value),
                    TransportEvent::RequestFailed { id, error } => {
                        fail_pending(&inner, &id, error);
                    }
                    TransportEvent::Closed { reason, exit_code } => {
                        let stderr_tail = inner.transport.stderr_tail();
                        mark_closed(
                            &inner,
                            ClosedInfo {
                                reason,
                                exit_code,
                                stderr_tail,
                            },
                        );
                        break;
                    }
                }
            }
            if let Some(inner) = weak.upgrade() {
                let stderr_tail = inner.transport.stderr_tail();
                mark_closed(
                    &inner,
                    ClosedInfo {
                        reason: "transport event stream closed".to_string(),
                        exit_code: None,
                        stderr_tail,
                    },
                );
            }
        });
        *inner
            .event_task
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(event_handle);

        let client = Self { inner };
        let init_options = RequestOptions {
            timeout_ms: Some(client.inner.options.default_timeout_ms),
            cancel: None,
        };
        if let Err(error) = client.initialize(init_options).await {
            client.close().await;
            return Err(error);
        }
        Ok(client)
    }

    async fn initialize(&self, options: RequestOptions) -> Result<InitializeResult, McpError> {
        let params = InitializeParams {
            protocol_version: self.inner.options.protocol_version.clone(),
            capabilities: self.inner.options.capabilities.clone(),
            client_info: self.inner.options.client_info.clone(),
            extra: Map::new(),
        };
        let value = self
            .request_internal(
                METHOD_INITIALIZE,
                Some(serde_json::to_value(&params)?),
                options,
                RequestProgress::none(),
            )
            .await?;
        let result: InitializeResult = decode_result(METHOD_INITIALIZE, value)?;
        if !is_supported_protocol_version(&result.protocol_version) {
            return Err(McpError::UnsupportedProtocolVersion(format!(
                "server returned protocolVersion `{}`; supported legacy versions: {}",
                result.protocol_version,
                SUPPORTED_PROTOCOL_VERSIONS.join(", ")
            )));
        }
        {
            let mut state = self
                .inner
                .state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            state.protocol_version = Some(result.protocol_version.clone());
            state.capabilities = result.capabilities.clone();
            state.server_info = Some(result.server_info.clone());
            state.instructions = result.instructions.clone();
            state.initialize_result = Some(result.clone());
            state.protocol_era = ProtocolEra::Legacy;
            state.initialized = true;
        }
        self.inner
            .transport
            .set_protocol_version(&result.protocol_version);
        self.notify_internal(
            METHOD_NOTIFICATIONS_INITIALIZED,
            None,
            RequestOptions {
                timeout_ms: Some(self.inner.options.default_timeout_ms),
                cancel: None,
            },
        )
        .await?;
        Ok(result)
    }

    pub fn protocol_version(&self) -> Option<String> {
        self.inner
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .protocol_version
            .clone()
    }

    pub fn protocol_era(&self) -> ProtocolEra {
        self.inner
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .protocol_era
    }

    pub fn server_capabilities(&self) -> ServerCapabilities {
        self.inner
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .capabilities
            .clone()
    }

    pub fn server_info(&self) -> Option<Implementation> {
        self.inner
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .server_info
            .clone()
    }

    pub fn instructions(&self) -> Option<String> {
        self.inner
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .instructions
            .clone()
    }

    pub fn initialize_result(&self) -> Option<InitializeResult> {
        self.inner
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .initialize_result
            .clone()
    }

    pub fn supports_tools(&self) -> bool {
        self.server_capabilities().supports_tools()
    }

    pub fn supports_resources(&self) -> bool {
        self.server_capabilities().supports_resources()
    }

    pub fn supports_resource_subscribe(&self) -> bool {
        self.server_capabilities().supports_resource_subscribe()
    }

    pub fn supports_prompts(&self) -> bool {
        self.server_capabilities().supports_prompts()
    }

    pub fn supports_logging(&self) -> bool {
        self.server_capabilities().supports_logging()
    }

    pub fn transport_type(&self) -> TransportKind {
        self.inner.transport.transport_type()
    }

    pub fn pid(&self) -> Option<u32> {
        self.inner.transport.pid()
    }

    pub fn session_id(&self) -> Option<String> {
        self.inner.transport.session_id()
    }

    pub fn stderr_tail(&self) -> Option<String> {
        self.inner.transport.stderr_tail()
    }

    pub fn is_closed(&self) -> bool {
        self.inner
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .closed
    }

    pub fn closed_receiver(&self) -> watch::Receiver<Option<ClosedInfo>> {
        self.inner.closed_rx.clone()
    }

    pub async fn wait_closed(&self) -> ClosedInfo {
        let mut receiver = self.inner.closed_rx.clone();
        let info = match receiver.wait_for(Option::is_some).await {
            Ok(guard) => guard.clone().unwrap_or(ClosedInfo {
                reason: "client closed".to_string(),
                exit_code: None,
                stderr_tail: None,
            }),
            Err(_) => ClosedInfo {
                reason: "client closed".to_string(),
                exit_code: None,
                stderr_tail: None,
            },
        };
        info
    }

    pub fn subscribe_notifications(&self) -> broadcast::Receiver<ServerNotification> {
        self.inner.notifications_tx.subscribe()
    }

    /// Send an arbitrary JSON-RPC request and return the raw `result` value.
    pub async fn request(
        &self,
        method: &str,
        params: Option<Value>,
        options: RequestOptions,
    ) -> Result<Value, McpError> {
        self.request_internal(method, params, options, RequestProgress::none())
            .await
    }

    /// Send an arbitrary JSON-RPC notification.
    pub async fn notify(
        &self,
        method: &str,
        params: Option<Value>,
        options: RequestOptions,
    ) -> Result<(), McpError> {
        self.notify_internal(method, params, options).await
    }

    pub async fn ping(&self) -> Result<Value, McpError> {
        self.ping_with_options(RequestOptions::default()).await
    }

    pub async fn ping_with_options(&self, options: RequestOptions) -> Result<Value, McpError> {
        self.request_internal(METHOD_PING, None, options, RequestProgress::none())
            .await
    }

    pub async fn list_tools_page(&self, cursor: Option<&str>) -> Result<ListToolsResult, McpError> {
        self.list_tools_page_with_options(cursor, RequestOptions::default())
            .await
    }

    pub async fn list_tools_page_with_options(
        &self,
        cursor: Option<&str>,
        options: RequestOptions,
    ) -> Result<ListToolsResult, McpError> {
        let params = match cursor {
            Some(cursor) => json!({ "cursor": cursor }),
            None => json!({}),
        };
        let value = self
            .request_internal(
                METHOD_TOOLS_LIST,
                Some(params),
                options,
                RequestProgress::none(),
            )
            .await?;
        decode_result(METHOD_TOOLS_LIST, value)
    }

    pub async fn list_all_tools(&self) -> Result<Vec<Tool>, McpError> {
        self.list_all_tools_with_options(RequestOptions::default())
            .await
    }

    pub async fn list_all_tools_with_options(
        &self,
        options: RequestOptions,
    ) -> Result<Vec<Tool>, McpError> {
        let mut tools = Vec::new();
        let mut cursor: Option<String> = None;
        let mut seen = HashSet::new();
        for _ in 0..MAX_PAGINATION_PAGES {
            let page = self
                .list_tools_page_with_options(cursor.as_deref(), options.clone())
                .await?;
            tools.extend(page.tools);
            match page.next_cursor {
                Some(next) if !next.is_empty() && seen.insert(next.clone()) => {
                    cursor = Some(next);
                }
                _ => return Ok(tools),
            }
        }
        Err(McpError::Protocol(
            "tools/list pagination exceeded maximum page count".to_string(),
        ))
    }

    pub async fn call_tool(
        &self,
        name: &str,
        arguments: Map<String, Value>,
        options: CallToolOptions,
    ) -> Result<CallToolResult, McpError> {
        let params = CallToolParams {
            name: name.to_string(),
            arguments,
            meta: options.meta.clone(),
            extra: Map::new(),
        };
        let progress = RequestProgress {
            callback: options.on_progress.clone(),
            reset_timeout_on_progress: options.reset_timeout_on_progress,
        };
        let value = self
            .request_internal(
                METHOD_TOOLS_CALL,
                Some(serde_json::to_value(&params)?),
                RequestOptions {
                    timeout_ms: options.timeout_ms,
                    cancel: options.cancel.clone(),
                },
                progress,
            )
            .await?;
        decode_result(METHOD_TOOLS_CALL, value)
    }

    pub async fn list_resources_page(
        &self,
        cursor: Option<&str>,
    ) -> Result<ListResourcesResult, McpError> {
        self.list_resources_page_with_options(cursor, RequestOptions::default())
            .await
    }

    pub async fn list_resources_page_with_options(
        &self,
        cursor: Option<&str>,
        options: RequestOptions,
    ) -> Result<ListResourcesResult, McpError> {
        let params = match cursor {
            Some(cursor) => json!({ "cursor": cursor }),
            None => json!({}),
        };
        let value = self
            .request_internal(
                METHOD_RESOURCES_LIST,
                Some(params),
                options,
                RequestProgress::none(),
            )
            .await?;
        decode_result(METHOD_RESOURCES_LIST, value)
    }

    pub async fn list_all_resources(&self) -> Result<Vec<Resource>, McpError> {
        let mut resources = Vec::new();
        let mut cursor: Option<String> = None;
        let mut seen = HashSet::new();
        for _ in 0..MAX_PAGINATION_PAGES {
            let page = self.list_resources_page(cursor.as_deref()).await?;
            resources.extend(page.resources);
            match page.next_cursor {
                Some(next) if !next.is_empty() && seen.insert(next.clone()) => {
                    cursor = Some(next);
                }
                _ => return Ok(resources),
            }
        }
        Err(McpError::Protocol(
            "resources/list pagination exceeded maximum page count".to_string(),
        ))
    }

    pub async fn list_resource_templates_page(
        &self,
        cursor: Option<&str>,
    ) -> Result<ListResourceTemplatesResult, McpError> {
        self.list_resource_templates_page_with_options(cursor, RequestOptions::default())
            .await
    }

    pub async fn list_resource_templates_page_with_options(
        &self,
        cursor: Option<&str>,
        options: RequestOptions,
    ) -> Result<ListResourceTemplatesResult, McpError> {
        let params = match cursor {
            Some(cursor) => json!({ "cursor": cursor }),
            None => json!({}),
        };
        let value = self
            .request_internal(
                METHOD_RESOURCES_TEMPLATES_LIST,
                Some(params),
                options,
                RequestProgress::none(),
            )
            .await?;
        decode_result(METHOD_RESOURCES_TEMPLATES_LIST, value)
    }

    pub async fn list_all_resource_templates(&self) -> Result<Vec<ResourceTemplate>, McpError> {
        let mut templates = Vec::new();
        let mut cursor: Option<String> = None;
        let mut seen = HashSet::new();
        for _ in 0..MAX_PAGINATION_PAGES {
            let page = self.list_resource_templates_page(cursor.as_deref()).await?;
            templates.extend(page.resource_templates);
            match page.next_cursor {
                Some(next) if !next.is_empty() && seen.insert(next.clone()) => {
                    cursor = Some(next);
                }
                _ => return Ok(templates),
            }
        }
        Err(McpError::Protocol(
            "resources/templates/list pagination exceeded maximum page count".to_string(),
        ))
    }

    pub async fn read_resource(&self, uri: &str) -> Result<ReadResourceResult, McpError> {
        self.read_resource_with_options(uri, RequestOptions::default())
            .await
    }

    pub async fn read_resource_with_options(
        &self,
        uri: &str,
        options: RequestOptions,
    ) -> Result<ReadResourceResult, McpError> {
        let value = self
            .request_internal(
                METHOD_RESOURCES_READ,
                Some(json!({ "uri": uri })),
                options,
                RequestProgress::none(),
            )
            .await?;
        decode_result(METHOD_RESOURCES_READ, value)
    }

    pub async fn subscribe_resource(&self, uri: &str) -> Result<(), McpError> {
        self.subscribe_resource_with_options(uri, RequestOptions::default())
            .await
    }

    pub async fn subscribe_resource_with_options(
        &self,
        uri: &str,
        options: RequestOptions,
    ) -> Result<(), McpError> {
        if !self.supports_resource_subscribe() {
            return Err(McpError::NotSupported("resources.subscribe".to_string()));
        }
        self.request_internal(
            METHOD_RESOURCES_SUBSCRIBE,
            Some(json!({ "uri": uri })),
            options,
            RequestProgress::none(),
        )
        .await
        .map(|_| ())
    }

    pub async fn unsubscribe_resource(&self, uri: &str) -> Result<(), McpError> {
        self.unsubscribe_resource_with_options(uri, RequestOptions::default())
            .await
    }

    pub async fn unsubscribe_resource_with_options(
        &self,
        uri: &str,
        options: RequestOptions,
    ) -> Result<(), McpError> {
        if !self.supports_resource_subscribe() {
            return Err(McpError::NotSupported("resources.subscribe".to_string()));
        }
        self.request_internal(
            METHOD_RESOURCES_UNSUBSCRIBE,
            Some(json!({ "uri": uri })),
            options,
            RequestProgress::none(),
        )
        .await
        .map(|_| ())
    }

    pub async fn list_prompts_page(
        &self,
        cursor: Option<&str>,
    ) -> Result<ListPromptsResult, McpError> {
        self.list_prompts_page_with_options(cursor, RequestOptions::default())
            .await
    }

    pub async fn list_prompts_page_with_options(
        &self,
        cursor: Option<&str>,
        options: RequestOptions,
    ) -> Result<ListPromptsResult, McpError> {
        let params = match cursor {
            Some(cursor) => json!({ "cursor": cursor }),
            None => json!({}),
        };
        let value = self
            .request_internal(
                METHOD_PROMPTS_LIST,
                Some(params),
                options,
                RequestProgress::none(),
            )
            .await?;
        decode_result(METHOD_PROMPTS_LIST, value)
    }

    pub async fn list_all_prompts(&self) -> Result<Vec<Prompt>, McpError> {
        let mut prompts = Vec::new();
        let mut cursor: Option<String> = None;
        let mut seen = HashSet::new();
        for _ in 0..MAX_PAGINATION_PAGES {
            let page = self.list_prompts_page(cursor.as_deref()).await?;
            prompts.extend(page.prompts);
            match page.next_cursor {
                Some(next) if !next.is_empty() && seen.insert(next.clone()) => {
                    cursor = Some(next);
                }
                _ => return Ok(prompts),
            }
        }
        Err(McpError::Protocol(
            "prompts/list pagination exceeded maximum page count".to_string(),
        ))
    }

    pub async fn get_prompt(
        &self,
        name: &str,
        arguments: Option<std::collections::BTreeMap<String, String>>,
    ) -> Result<GetPromptResult, McpError> {
        self.get_prompt_with_options(name, arguments, RequestOptions::default())
            .await
    }

    pub async fn get_prompt_with_options(
        &self,
        name: &str,
        arguments: Option<std::collections::BTreeMap<String, String>>,
        options: RequestOptions,
    ) -> Result<GetPromptResult, McpError> {
        let params = GetPromptParams {
            name: name.to_string(),
            arguments,
            extra: Map::new(),
        };
        let value = self
            .request_internal(
                METHOD_PROMPTS_GET,
                Some(serde_json::to_value(&params)?),
                options,
                RequestProgress::none(),
            )
            .await?;
        decode_result(METHOD_PROMPTS_GET, value)
    }

    async fn notify_internal(
        &self,
        method: &str,
        params: Option<Value>,
        options: RequestOptions,
    ) -> Result<(), McpError> {
        if self.is_closed() {
            return Err(McpError::ConnectionClosed(
                "MCP client is closed".to_string(),
            ));
        }
        let message = notification_value(method, params);
        let timeout_ms = options
            .timeout_ms
            .unwrap_or(self.inner.options.default_timeout_ms);
        let cancel = options.cancel.clone();
        let send_fut = self.inner.transport.send(message);
        tokio::pin!(send_fut);
        let deadline = tokio::time::Instant::now() + Duration::from_millis(timeout_ms);
        let sleep = tokio::time::sleep_until(deadline);
        tokio::pin!(sleep);
        let cancel_fut = cancel_future(&cancel);
        tokio::pin!(cancel_fut);
        tokio::select! {
            result = &mut send_fut => result,
            _ = &mut sleep => Err(McpError::Timeout { operation: method.to_string(), timeout_ms }),
            _ = &mut cancel_fut => Err(McpError::Cancelled { operation: method.to_string(), reason: cancel.as_ref().and_then(CancelToken::reason) }),
        }
    }

    async fn request_internal(
        &self,
        method: &str,
        mut params: Option<Value>,
        options: RequestOptions,
        progress: RequestProgress,
    ) -> Result<Value, McpError> {
        if self.is_closed() {
            return Err(McpError::ConnectionClosed(
                "MCP client is closed".to_string(),
            ));
        }
        if let Some(token) = &options.cancel {
            if token.is_cancelled() {
                return Err(McpError::Cancelled {
                    operation: method.to_string(),
                    reason: token.reason(),
                });
            }
        }
        let id = RequestId::Number(self.inner.next_id.fetch_add(1, Ordering::SeqCst));
        let timeout_ms = options
            .timeout_ms
            .unwrap_or(self.inner.options.default_timeout_ms);
        let timeout_duration = Duration::from_millis(timeout_ms);
        let cancel = options.cancel.clone();

        let mut progress_token: Option<String> = None;
        let reset_notify = Arc::new(Notify::new());
        let pending_progress = if let Some(callback) = progress.callback {
            let token = Uuid::new_v4().to_string();
            inject_progress_token(&mut params, &token);
            progress_token = Some(token.clone());
            Some(PendingProgress {
                token,
                reset: reset_notify.clone(),
                callback: Some(callback),
            })
        } else {
            None
        };
        let reset_enabled = pending_progress.is_some() && progress.reset_timeout_on_progress;

        let (response_tx, mut response_rx) = oneshot::channel();
        {
            let mut pending = self
                .inner
                .pending
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            pending.insert(
                id.clone(),
                PendingRequest {
                    method: method.to_string(),
                    tx: response_tx,
                    progress: pending_progress,
                },
            );
        }
        if let Some(token) = &progress_token {
            let mut tokens = self
                .inner
                .progress_tokens
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            tokens.insert(token.clone(), id.clone());
        }

        let message = request_value(id.clone(), method, params);
        let mut deadline = tokio::time::Instant::now() + timeout_duration;

        // Phase 1: send the request while honoring timeout and cancellation.
        enum SendOutcome {
            Sent,
            Failed(McpError),
            TimedOut,
            Cancelled,
        }
        let send_outcome = {
            let send_fut = self.inner.transport.send(message);
            tokio::pin!(send_fut);
            let sleep = tokio::time::sleep_until(deadline);
            tokio::pin!(sleep);
            let cancel_fut = cancel_future(&cancel);
            tokio::pin!(cancel_fut);
            tokio::select! {
                result = &mut send_fut => match result {
                    Ok(()) => SendOutcome::Sent,
                    Err(error) => SendOutcome::Failed(error),
                },
                _ = &mut sleep => SendOutcome::TimedOut,
                _ = &mut cancel_fut => SendOutcome::Cancelled,
            }
        };

        match send_outcome {
            SendOutcome::Sent => {}
            SendOutcome::Failed(error) => {
                self.remove_pending(&id);
                return Err(error);
            }
            SendOutcome::TimedOut => {
                self.remove_pending(&id);
                self.spawn_cancel_notification(id, "timeout".to_string());
                return Err(McpError::Timeout {
                    operation: method.to_string(),
                    timeout_ms,
                });
            }
            SendOutcome::Cancelled => {
                let reason = cancel.as_ref().and_then(CancelToken::reason);
                self.remove_pending(&id);
                self.spawn_cancel_notification(
                    id,
                    reason.clone().unwrap_or_else(|| "cancelled".to_string()),
                );
                return Err(McpError::Cancelled {
                    operation: method.to_string(),
                    reason,
                });
            }
        }

        // Phase 2: wait for the correlated response.
        loop {
            let sleep = tokio::time::sleep_until(deadline);
            tokio::pin!(sleep);
            let cancel_fut = cancel_future(&cancel);
            tokio::pin!(cancel_fut);
            let reset_fut = reset_future(&reset_notify);
            tokio::pin!(reset_fut);

            tokio::select! {
                result = &mut response_rx => {
                    self.remove_pending(&id);
                    return match result {
                        Ok(result) => result,
                        Err(_) => Err(McpError::ConnectionClosed(
                            "request response channel closed".to_string(),
                        )),
                    };
                }
                _ = &mut sleep => {
                    self.remove_pending(&id);
                    self.spawn_cancel_notification(id, "timeout".to_string());
                    return Err(McpError::Timeout { operation: method.to_string(), timeout_ms });
                }
                _ = &mut cancel_fut => {
                    let reason = cancel.as_ref().and_then(CancelToken::reason);
                    self.remove_pending(&id);
                    self.spawn_cancel_notification(
                        id,
                        reason.clone().unwrap_or_else(|| "cancelled".to_string()),
                    );
                    return Err(McpError::Cancelled { operation: method.to_string(), reason });
                }
                _ = &mut reset_fut, if reset_enabled => {
                    deadline = tokio::time::Instant::now() + timeout_duration;
                }
            }
        }
    }

    fn remove_pending(&self, id: &RequestId) -> Option<PendingRequest> {
        let removed = self
            .inner
            .pending
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .remove(id);
        if let Some(pending) = &removed {
            if let Some(progress) = &pending.progress {
                let mut tokens = self
                    .inner
                    .progress_tokens
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                tokens.remove(&progress.token);
            }
        }
        removed
    }

    fn spawn_cancel_notification(&self, id: RequestId, reason: String) {
        let transport = self.inner.transport.clone();
        let params = json!({
            "requestId": id.as_value(),
            "reason": reason,
        });
        let message = notification_value(METHOD_NOTIFICATIONS_CANCELLED, Some(params));
        tokio::spawn(async move {
            let _ =
                tokio::time::timeout(CANCEL_NOTIFICATION_TIMEOUT, transport.send(message)).await;
        });
    }

    /// Close the client, fail pending requests and close the underlying transport.
    pub async fn close(&self) {
        let inner = &self.inner;
        {
            let mut state = inner
                .state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if state.closed {
                return;
            }
            state.closed = true;
        }
        let info = ClosedInfo {
            reason: "MCP client closed".to_string(),
            exit_code: None,
            stderr_tail: inner.transport.stderr_tail(),
        };
        let _ = inner.closed_tx.send_if_modified(|current| {
            if current.is_none() {
                *current = Some(info.clone());
                true
            } else {
                false
            }
        });
        fail_all_pending(
            inner,
            McpError::ConnectionClosed("MCP client closed".to_string()),
        );
        let _ = inner.transport.close().await;
        if let Some(handle) = inner
            .event_task
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .take()
        {
            handle.abort();
        }
    }
}

fn inject_progress_token(params: &mut Option<Value>, token: &str) {
    let Some(Value::Object(object)) = params.as_mut() else {
        return;
    };
    let meta_value = object
        .entry("_meta".to_string())
        .or_insert_with(|| Value::Object(Map::new()));
    if !meta_value.is_object() {
        *meta_value = Value::Object(Map::new());
    }
    if let Some(meta) = meta_value.as_object_mut() {
        meta.insert(
            crate::protocol::META_PROGRESS_TOKEN.to_string(),
            Value::String(token.to_string()),
        );
    }
}

async fn cancel_future(cancel: &Option<CancelToken>) {
    match cancel {
        Some(token) => token.cancelled().await,
        None => std::future::pending::<()>().await,
    }
}

async fn reset_future(notify: &Arc<Notify>) {
    notify.notified().await;
}

fn handle_incoming_message(inner: &Arc<ClientInner>, value: Value) {
    let message = match parse_incoming_value(value) {
        Ok(message) => message,
        Err(error) => {
            warn!(target: "witcode_mcp::client", %error, "invalid JSON-RPC message from MCP server");
            fail_all_pending(
                inner,
                McpError::Protocol(format!("invalid JSON-RPC message from MCP server: {error}")),
            );
            return;
        }
    };

    match message {
        IncomingMessage::Response {
            id: Some(id),
            result,
        } => {
            complete_pending(inner, &id, result);
        }
        IncomingMessage::Response { id: None, result } => {
            let error = match result {
                Ok(value) => McpError::Protocol(format!(
                    "JSON-RPC response with null id: {}",
                    compact_preview(&value)
                )),
                Err(error) => {
                    McpError::Protocol(format!("JSON-RPC error response with null id: {error}"))
                }
            };
            fail_all_pending(inner, error);
        }
        IncomingMessage::Request { id, method, params } => {
            handle_server_request(inner, id, method, params);
        }
        IncomingMessage::Notification { method, params } => {
            handle_notification(inner, method, params);
        }
    }
}

fn compact_preview(value: &Value) -> String {
    let text = value.to_string();
    if text.chars().count() > 200 {
        let truncated: String = text.chars().take(200).collect();
        format!("{truncated}…")
    } else {
        text
    }
}

fn handle_server_request(
    inner: &Arc<ClientInner>,
    id: RequestId,
    method: String,
    params: Option<Value>,
) {
    let transport = inner.transport.clone();
    if method == METHOD_PING {
        let response = response_result_value(id, json!({}));
        tokio::spawn(async move {
            let _ = transport.send(response).await;
        });
        return;
    }
    if let Some(handler) = inner.handler.clone() {
        let method_for_log = method.clone();
        tokio::spawn(async move {
            let result = handler(method, params).await;
            let response = match result {
                Ok(value) => response_result_value(id, value),
                Err(error) => response_error_value(Some(id), &error),
            };
            if let Err(error) = transport.send(response).await {
                debug!(target: "witcode_mcp::client", method = %method_for_log, %error, "failed to send server-request response");
            }
        });
        return;
    }
    let error = JsonRpcErrorObject::new(
        JSONRPC_METHOD_NOT_FOUND,
        format!("Method not found: {method}"),
    );
    let response = response_error_value(Some(id), &error);
    tokio::spawn(async move {
        let _ = transport.send(response).await;
    });
}

fn handle_notification(inner: &Arc<ClientInner>, method: String, params: Option<Value>) {
    let params_object = params.as_ref().and_then(Value::as_object);
    match method.as_str() {
        METHOD_NOTIFICATIONS_TOOLS_LIST_CHANGED => {
            let _ = inner
                .notifications_tx
                .send(ServerNotification::ToolListChanged);
        }
        METHOD_NOTIFICATIONS_RESOURCES_LIST_CHANGED => {
            let _ = inner
                .notifications_tx
                .send(ServerNotification::ResourceListChanged);
        }
        METHOD_NOTIFICATIONS_RESOURCES_UPDATED => {
            if let Some(uri) = params_object
                .and_then(|object| object.get("uri"))
                .and_then(Value::as_str)
            {
                let _ = inner
                    .notifications_tx
                    .send(ServerNotification::ResourceUpdated {
                        uri: uri.to_string(),
                    });
            } else {
                let _ = inner
                    .notifications_tx
                    .send(ServerNotification::Other { method, params });
            }
        }
        METHOD_NOTIFICATIONS_MESSAGE => {
            let level = params_object
                .and_then(|object| object.get("level"))
                .and_then(Value::as_str)
                .unwrap_or("info")
                .to_string();
            let logger = params_object
                .and_then(|object| object.get("logger"))
                .and_then(Value::as_str)
                .map(str::to_string);
            let data = params_object
                .and_then(|object| object.get("data"))
                .cloned()
                .unwrap_or(Value::Null);
            let _ = inner
                .notifications_tx
                .send(ServerNotification::LoggingMessage {
                    level,
                    logger,
                    data,
                });
        }
        METHOD_NOTIFICATIONS_PROGRESS => {
            let Some(params) = params else {
                return;
            };
            let Ok(notification) = serde_json::from_value::<ProgressNotification>(params) else {
                debug!(target: "witcode_mcp::client", "ignoring malformed progress notification");
                return;
            };
            let token_key = progress_token_key(&notification.progress_token);
            let progress_handler = token_key.as_ref().and_then(|key| {
                let tokens = inner
                    .progress_tokens
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                let request_id = tokens.get(key)?.clone();
                drop(tokens);
                let pending = inner
                    .pending
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                let entry = pending.get(&request_id)?;
                let progress = entry.progress.as_ref()?;
                Some((progress.reset.clone(), progress.callback.clone()))
            });
            if let Some((reset, callback)) = progress_handler {
                if let Some(callback) = callback {
                    callback(notification.clone());
                }
                reset.notify_one();
            }
            let _ = inner
                .notifications_tx
                .send(ServerNotification::Progress(notification));
        }
        METHOD_NOTIFICATIONS_CANCELLED => {
            let Some(params) = params else {
                return;
            };
            let Ok(parsed) = serde_json::from_value::<CancelledNotificationParams>(params) else {
                return;
            };
            let removed = remove_pending_entry(inner, &parsed.request_id);
            if let Some(pending) = removed {
                let _ = pending.tx.send(Err(McpError::Cancelled {
                    operation: pending.method,
                    reason: parsed.reason.clone(),
                }));
            }
            let _ = inner
                .notifications_tx
                .send(ServerNotification::RequestCancelled {
                    request_id: parsed.request_id,
                    reason: parsed.reason,
                });
        }
        _ => {
            let _ = inner
                .notifications_tx
                .send(ServerNotification::Other { method, params });
        }
    }
}

fn progress_token_key(value: &Value) -> Option<String> {
    match value {
        Value::String(text) => Some(text.clone()),
        Value::Number(number) => Some(number.to_string()),
        _ => None,
    }
}

fn remove_pending_entry(inner: &ClientInner, id: &RequestId) -> Option<PendingRequest> {
    let removed = inner
        .pending
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .remove(id);
    if let Some(pending) = &removed {
        if let Some(progress) = &pending.progress {
            let mut tokens = inner
                .progress_tokens
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            tokens.remove(&progress.token);
        }
    }
    removed
}

fn complete_pending(
    inner: &ClientInner,
    id: &RequestId,
    result: Result<Value, JsonRpcErrorObject>,
) {
    let Some(pending) = remove_pending_entry(inner, id) else {
        debug!(target: "witcode_mcp::client", request_id = %id, "ignoring response for unknown request id");
        return;
    };
    let mapped = result.map_err(McpError::JsonRpc);
    let _ = pending.tx.send(mapped);
}

fn fail_pending(inner: &ClientInner, id: &RequestId, error: McpError) {
    if let Some(pending) = remove_pending_entry(inner, id) {
        let _ = pending.tx.send(Err(error));
    }
}

fn fail_all_pending(inner: &ClientInner, error: McpError) {
    let drained: Vec<PendingRequest> = {
        let mut pending = inner
            .pending
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        pending.drain().map(|(_, request)| request).collect()
    };
    if let Ok(mut tokens) = inner.progress_tokens.lock() {
        tokens.clear();
    }
    for pending in drained {
        let _ = pending.tx.send(Err(error.clone()));
    }
}

fn mark_closed(inner: &ClientInner, info: ClosedInfo) {
    {
        let mut state = inner
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if state.closed {
            return;
        }
        state.closed = true;
    }
    let _ = inner.closed_tx.send_if_modified(|current| {
        if current.is_none() {
            *current = Some(info.clone());
            true
        } else {
            false
        }
    });
    let message = match &info.stderr_tail {
        Some(stderr) if !stderr.is_empty() => format!("{}\n\n{}", info.reason, stderr),
        _ => info.reason.clone(),
    };
    fail_all_pending(inner, McpError::ConnectionClosed(message));
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol::parse_incoming_value;

    #[test]
    fn progress_token_is_injected_preserving_other_meta() {
        let mut params = Some(json!({"name": "t", "arguments": {}, "_meta": {"keep": 1}}));
        inject_progress_token(&mut params, "tok");
        let meta = params.as_ref().unwrap().get("_meta").unwrap();
        assert_eq!(meta.get("keep"), Some(&json!(1)));
        assert_eq!(meta.get("progressToken"), Some(&json!("tok")));
    }

    #[test]
    fn server_response_error_is_mapped_to_json_rpc_error() {
        let message = parse_incoming_value(json!({
            "jsonrpc": "2.0", "id": 5,
            "error": {"code": -32602, "message": "bad params"}
        }))
        .unwrap();
        match message {
            IncomingMessage::Response {
                id: Some(RequestId::Number(5)),
                result: Err(error),
            } => {
                assert_eq!(error.code, -32602);
            }
            other => panic!("unexpected {other:?}"),
        }
    }
}
