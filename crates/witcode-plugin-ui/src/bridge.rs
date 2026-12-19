//! `plugin-ui-bridge` service (mirrors upstream
//! `packages/services/src/plugin-ui-bridge/pluginUiBridgeService.ts`).
//!
//! The host service validates `ui://` resources, coalesces concurrent
//! `prepareSandbox` calls, enforces the HTML / resource-read size limits and
//! proxies UI-originated MCP requests to the workspace agent through an
//! injectable [`PluginUiBridgeBackend`]. When no backend is injected (or a
//! backend does not implement a required operation), calls fail with an
//! explicit `unavailable` error instead of fabricating results.
//!
//! In-flight UI tool calls are tracked in a pending-request table keyed by
//! `(sessionId, instance.token, callId)`, mirroring the agent-side
//! `activeUiToolCalls` / `finishedUiToolCalls` registry: duplicate call ids are
//! rejected, cancellation aborts the pending call, and an optional per-call
//! timeout cancels the backend call.

use std::collections::{HashMap, HashSet};
use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde_json::{json, Map, Value as Json};
use tokio::sync::watch;
use url::Url;
use witcode_rpc::{CancellationToken, CancellationTokenSource, Error};

use crate::error::{bridge_error, plain, unavailable};
use crate::model::*;
use crate::util::{decoded_base64_length, normalize_mime_type, utf8_len};

/// Boxed future returned by [`PluginUiBridgeBackend`] methods.
pub type PluginUiFuture<'a, T> = Pin<Box<dyn Future<Output = Result<T, Error>> + Send + 'a>>;

/// Injectable workspace-agent / desktop-host operations used by the bridge.
///
/// Every method has a default `unavailable` implementation so partial host
/// wiring is explicit: unimplemented operations fail instead of returning empty
/// or fabricated data.
pub trait PluginUiBridgeBackend: Send + Sync {
    fn open_instance(
        &self,
        _params: &PluginUiPrepareSandboxParams,
    ) -> PluginUiFuture<'_, McpAppInstance> {
        Box::pin(async { Err(unavailable("instance identity")) })
    }

    fn validate_instance(&self, _params: &PluginUiPluginScope) -> PluginUiFuture<'_, ()> {
        Box::pin(async {
            Err(bridge_error(
                "unavailable",
                "Plugin UI instance validation is unavailable in this runtime",
            ))
        })
    }

    fn close_instance(&self, _params: &PluginUiPluginScope) -> PluginUiFuture<'_, ()> {
        Box::pin(async {
            Err(bridge_error(
                "unavailable",
                "Plugin UI instance closing is unavailable in this runtime",
            ))
        })
    }

    fn recycle_instance(&self, _params: &PluginUiPluginScope) -> PluginUiFuture<'_, bool> {
        Box::pin(async {
            Err(bridge_error(
                "unavailable",
                "Plugin UI instance recycling is unavailable in this runtime",
            ))
        })
    }

    fn read_mcp_resource(
        &self,
        _params: PluginUiReadMcpResourceParams,
    ) -> PluginUiFuture<'_, McpReadResourceResult> {
        Box::pin(async {
            Err(bridge_error(
                "unavailable",
                "Plugin UI sandbox is unavailable in this runtime",
            ))
        })
    }

    fn register_sandbox(
        &self,
        _input: PluginSandboxRegisterInput,
    ) -> PluginUiFuture<'_, PluginSandboxHandle> {
        Box::pin(async {
            Err(bridge_error(
                "unavailable",
                "Plugin UI sandbox is unavailable in this runtime",
            ))
        })
    }

    fn call_mcp_tool_for_ui(
        &self,
        _params: PluginUiCallToolParams,
        _cancellation: CancellationToken,
    ) -> PluginUiFuture<'_, PluginUiCallToolResult> {
        Box::pin(async {
            Err(bridge_error(
                "unavailable",
                "Plugin UI tool calls are unavailable in this runtime",
            ))
        })
    }

    fn cancel_mcp_tool_call_for_ui(
        &self,
        _params: &PluginUiCancelToolCallParams,
    ) -> PluginUiFuture<'_, PluginUiCancelCallResult> {
        Box::pin(async { Ok(PluginUiCancelCallResult { cancelled: false }) })
    }

    fn read_mcp_resource_for_ui(
        &self,
        _params: &PluginUiReadResourceParams,
    ) -> PluginUiFuture<'_, PluginUiReadResourceResult> {
        Box::pin(async {
            Err(bridge_error(
                "unavailable",
                "Plugin UI resource reads are unavailable in this runtime",
            ))
        })
    }

    fn list_mcp_resources_for_ui(
        &self,
        _params: &PluginUiListResourcesParams,
    ) -> PluginUiFuture<'_, PluginUiListResourcesResult> {
        Box::pin(async { Err(unavailable("resource listing")) })
    }

    fn list_mcp_resource_templates_for_ui(
        &self,
        _params: &PluginUiListResourcesParams,
    ) -> PluginUiFuture<'_, PluginUiListResourceTemplatesResult> {
        Box::pin(async { Err(unavailable("resource listing")) })
    }

    fn subscribe_mcp_resource_for_ui(
        &self,
        _params: &PluginUiResourceSubscriptionParams,
    ) -> PluginUiFuture<'_, ()> {
        Box::pin(async { Err(unavailable("resource subscriptions")) })
    }

    fn unsubscribe_mcp_resource_for_ui(
        &self,
        _params: &PluginUiResourceSubscriptionParams,
    ) -> PluginUiFuture<'_, ()> {
        Box::pin(async { Err(unavailable("resource subscriptions")) })
    }

    fn list_plugin_ui_surfaces(
        &self,
        _params: &PluginUiWorkspaceTarget,
    ) -> PluginUiFuture<'_, Vec<PluginUiSurfaceEntry>> {
        Box::pin(async {
            Err(bridge_error(
                "unavailable",
                "Plugin UI surfaces are unavailable in this runtime",
            ))
        })
    }
}

/// Options for [`PluginUiBridgeService`].
#[derive(Clone, Default)]
pub struct PluginUiBridgeOptions {
    pub backend: Option<Arc<dyn PluginUiBridgeBackend>>,
    /// Optional host-imposed timeout for in-flight UI tool calls. `None`
    /// leaves the call's lifetime to the workspace agent.
    pub tool_call_timeout: Option<Duration>,
}

impl std::fmt::Debug for PluginUiBridgeOptions {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("PluginUiBridgeOptions")
            .field("backend", &self.backend.as_ref().map(|_| "<backend>"))
            .field("tool_call_timeout", &self.tool_call_timeout)
            .finish()
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct ToolCallKey {
    session_id: String,
    instance_token: String,
    call_id: String,
}

type PrepareWaiters = HashMap<
    String,
    (
        u64,
        watch::Receiver<Option<Result<PluginSandboxHandle, Error>>>,
    ),
>;

#[derive(Default)]
struct BridgeState {
    pending: HashMap<ToolCallKey, CancellationTokenSource>,
    finished: HashSet<ToolCallKey>,
    preparing: PrepareWaiters,
}

/// Callback invoked with an instance token after the instance was closed or
/// recycled, so lifecycle-bound services (for example `plugin-ui-sampling`)
/// can abort in-flight work and release per-instance resources.
type InstanceInvalidator = Arc<dyn Fn(&str) + Send + Sync>;

/// `plugin-ui-bridge` Host service.
pub struct PluginUiBridgeService {
    backend: Option<Arc<dyn PluginUiBridgeBackend>>,
    tool_call_timeout: Mutex<Option<Duration>>,
    state: Mutex<BridgeState>,
    instance_invalidator: Mutex<Option<InstanceInvalidator>>,
    next_prepare_id: AtomicU64,
}

impl std::fmt::Debug for PluginUiBridgeService {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("PluginUiBridgeService")
            .field("has_backend", &self.backend.is_some())
            .field("tool_call_timeout", &*lock(&self.tool_call_timeout))
            .finish()
    }
}

impl Default for PluginUiBridgeService {
    fn default() -> Self {
        Self::new()
    }
}

fn timeout_error(call_id: &str, timeout_ms: u128) -> Error {
    Error::named(
        "TimeoutError",
        format!("Plugin UI tool call {call_id} timed out after {timeout_ms} ms"),
    )
    .with_code("timeout")
}

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

impl PluginUiBridgeService {
    /// Creates a bridge with no backend attached; every backend-dependent
    /// operation fails with an explicit `unavailable` error.
    pub fn new() -> Self {
        Self::with_options(PluginUiBridgeOptions::default())
    }

    /// Creates a bridge bound to an injectable backend.
    pub fn with_backend(backend: Arc<dyn PluginUiBridgeBackend>) -> Self {
        Self::with_options(PluginUiBridgeOptions {
            backend: Some(backend),
            tool_call_timeout: None,
        })
    }

    /// Creates a bridge from explicit options.
    pub fn with_options(options: PluginUiBridgeOptions) -> Self {
        Self {
            backend: options.backend,
            tool_call_timeout: Mutex::new(options.tool_call_timeout),
            state: Mutex::new(BridgeState::default()),
            instance_invalidator: Mutex::new(None),
            next_prepare_id: AtomicU64::new(0),
        }
    }

    /// Enables (or clears) the optional in-flight tool-call timeout.
    pub fn set_tool_call_timeout(&self, timeout: Option<Duration>) {
        *lock(&self.tool_call_timeout) = timeout;
    }

    /// Installs a lifecycle hook invoked after an instance is closed or
    /// recycled (used to wire the sampling service's ledger invalidation on the
    /// direct bridge/channel path as well as the agent-service path).
    pub fn set_instance_invalidator(&self, invalidator: Arc<dyn Fn(&str) + Send + Sync>) {
        *lock(&self.instance_invalidator) = Some(invalidator);
    }

    fn notify_instance_closed(&self, instance_token: &str) {
        let invalidator = lock(&self.instance_invalidator).clone();
        if let Some(invalidator) = invalidator {
            invalidator(instance_token);
        }
    }

    /// Number of currently active (pending) UI tool calls.
    pub fn pending_tool_call_count(&self) -> usize {
        lock(&self.state).pending.len()
    }

    // ── Instance lifecycle ───────────────────────────────────────────────────

    pub async fn validate_instance(&self, params: &PluginUiPluginScope) -> Result<(), Error> {
        params.validate()?;
        let backend = self.require_instance_backend("validation")?;
        backend.validate_instance(params).await
    }

    pub async fn close_instance(&self, params: &PluginUiPluginScope) -> Result<(), Error> {
        params.validate()?;
        let backend = self.require_instance_backend("closing")?;
        backend.close_instance(params).await?;
        self.cancel_pending_for_instance(&params.instance.token);
        self.notify_instance_closed(&params.instance.token);
        Ok(())
    }

    pub async fn recycle_instance(&self, params: &PluginUiPluginScope) -> Result<bool, Error> {
        params.validate()?;
        let backend = self.require_instance_backend("recycling")?;
        let recycled = backend.recycle_instance(params).await?;
        if recycled {
            self.cancel_pending_for_instance(&params.instance.token);
            self.notify_instance_closed(&params.instance.token);
        }
        Ok(recycled)
    }

    fn require_instance_backend(
        &self,
        operation: &str,
    ) -> Result<Arc<dyn PluginUiBridgeBackend>, Error> {
        self.backend.clone().ok_or_else(|| {
            bridge_error(
                "unavailable",
                format!("Plugin UI instance {operation} is unavailable in this runtime"),
            )
        })
    }

    // ── Sandbox preparation ─────────────────────────────────────────────────

    pub async fn prepare_sandbox(
        &self,
        params: PluginUiPrepareSandboxParams,
    ) -> Result<PluginSandboxHandle, Error> {
        params.validate()?;
        let backend = self
            .backend
            .clone()
            .ok_or_else(|| unavailable("instance identity"))?;
        let instance = backend.open_instance(&params).await?;
        instance.validate()?;

        // Merge key comes from the Agent connection credential (runtimeId,
        // token, generation) plus the resource URI. Disconnected generations
        // must not coalesce with a fresh HTML read.
        let key = serde_json::to_string(&json!([
            instance.runtime_id,
            instance.token,
            instance.generation,
            params.resource_uri
        ]))
        .unwrap_or_default();

        let existing = {
            let state = lock(&self.state);
            state.preparing.get(&key).map(|(_, rx)| rx.clone())
        };
        if let Some(mut receiver) = existing {
            let value = receiver
                .wait_for(|slot| slot.is_some())
                .await
                .map_err(|_| plain("Plugin UI sandbox preparation was cancelled"))?;
            let slot: Option<Result<PluginSandboxHandle, Error>> = (*value).clone();
            return slot.expect("wait_for guarantees a completed preparation result");
        }

        let id = self.next_prepare_id.fetch_add(1, Ordering::Relaxed) + 1;
        let (sender, receiver) = watch::channel::<Option<Result<PluginSandboxHandle, Error>>>(None);
        {
            let mut state = lock(&self.state);
            state.preparing.insert(key.clone(), (id, receiver));
        }

        let result = self
            .prepare_sandbox_once(&backend, &params, &instance)
            .await;
        // Publish to waiters before removing the entry so concurrent callers
        // observe the shared result.
        let _ = sender.send(Some(result.clone()));
        {
            let mut state = lock(&self.state);
            if matches!(state.preparing.get(&key), Some((existing_id, _)) if *existing_id == id) {
                state.preparing.remove(&key);
            }
        }
        result
    }

    async fn prepare_sandbox_once(
        &self,
        backend: &Arc<dyn PluginUiBridgeBackend>,
        params: &PluginUiPrepareSandboxParams,
        instance: &McpAppInstance,
    ) -> Result<PluginSandboxHandle, Error> {
        let scope = PluginUiPluginScope {
            workspace_path: params.workspace_path.clone(),
            workspace_identity: params.workspace_identity.clone(),
            instance: instance.clone(),
            session_id: params.session_id.clone(),
            plugin_id: params.plugin_id.clone(),
            server_name: params.server_name.clone(),
        };

        let started_at = Instant::now();
        tracing::info!(
            session_id = %params.session_id,
            plugin_id = %params.plugin_id,
            scope_id = %params.scope_id,
            resource_uri = %params.resource_uri,
            "prepareSandbox start"
        );

        let read_result = match backend
            .read_mcp_resource(PluginUiReadMcpResourceParams {
                scope: scope.clone(),
                uri: params.resource_uri.clone(),
            })
            .await
        {
            Ok(result) => result,
            Err(error) => {
                tracing::warn!(
                    scope_id = %params.scope_id,
                    resource_uri = %params.resource_uri,
                    error = %error.message(),
                    "prepareSandbox readResource failed"
                );
                let _ = backend.close_instance(&scope).await;
                return Err(error);
            }
        };

        let picked = match pick_html_resource(&read_result, &params.resource_uri) {
            Ok(picked) => picked,
            Err(error) => {
                let _ = backend.close_instance(&scope).await;
                return Err(error);
            }
        };

        let meta = match picked.meta.clone() {
            Some(meta) => Some(meta),
            None => read_list_level_resource_meta(backend, &scope, params).await,
        };

        let csp = meta
            .as_ref()
            .and_then(|meta| meta.csp.clone())
            .or_else(|| params.csp.clone());
        let prefers_border = meta
            .as_ref()
            .and_then(|meta| meta.prefers_border)
            .or(params.prefers_border);

        tracing::info!(
            scope_id = %params.scope_id,
            html_bytes = utf8_len(&picked.html),
            has_resource_meta = meta.is_some(),
            duration_ms = started_at.elapsed().as_millis(),
            "prepareSandbox resource ready"
        );

        let input = PluginSandboxRegisterInput {
            instance: instance.clone(),
            owner_web_contents_id: params.owner_web_contents_id,
            scope_id: params.scope_id.clone(),
            html: picked.html,
            content_kind: None,
            workspace_path: Some(params.workspace_path.clone()),
            workspace_identity: params
                .workspace_identity
                .clone()
                .filter(|value| !value.is_empty()),
            session_id: Some(params.session_id.clone()),
            plugin_id: Some(params.plugin_id.clone()),
            server_name: Some(params.server_name.clone()),
            csp,
            csp_relaxations: meta.as_ref().and_then(|meta| meta.csp_relaxations.clone()),
            permissions: meta.as_ref().and_then(|meta| meta.permissions.clone()),
            prefers_border,
            height_hint: meta.as_ref().and_then(|meta| meta.height_hint),
            min_frame_height: meta.as_ref().and_then(|meta| meta.min_frame_height),
            show_inline: meta.as_ref().and_then(|meta| meta.show_inline),
            background_retention: meta.as_ref().and_then(|meta| meta.background_retention),
        };

        match backend.register_sandbox(input).await {
            Ok(handle) => {
                tracing::info!(
                    scope_id = %params.scope_id,
                    sandbox_id = %handle.sandbox_id,
                    init_id = handle.init_id,
                    duration_ms = started_at.elapsed().as_millis(),
                    "prepareSandbox registered"
                );
                Ok(handle)
            }
            Err(error) => {
                tracing::warn!(
                    scope_id = %params.scope_id,
                    error = %error.message(),
                    "prepareSandbox register failed"
                );
                let _ = backend.close_instance(&scope).await;
                Err(error)
            }
        }
    }

    // ── UI tool calls ───────────────────────────────────────────────────────

    pub async fn call_tool(
        &self,
        params: PluginUiCallToolParams,
    ) -> Result<PluginUiCallToolResult, Error> {
        params.validate()?;
        let backend = self.backend.clone().ok_or_else(|| {
            bridge_error(
                "unavailable",
                "Plugin UI tool calls are unavailable in this runtime",
            )
        })?;

        let key = ToolCallKey {
            session_id: params.scope.session_id.clone(),
            instance_token: params.scope.instance.token.clone(),
            call_id: params.call_id.clone(),
        };
        let source = {
            let mut state = lock(&self.state);
            if state.pending.contains_key(&key) || state.finished.contains(&key) {
                return Err(plain("Duplicate MCP App callId"));
            }
            let source = CancellationTokenSource::new();
            state.pending.insert(key.clone(), source.clone());
            source
        };

        let token = source.token();
        let timeout = *lock(&self.tool_call_timeout);
        let started_at = Instant::now();
        let params_for_call = params.clone();
        let backend_for_call = Arc::clone(&backend);
        let timeout_call_id = params.call_id.clone();
        let result = {
            let call_future = backend_for_call.call_mcp_tool_for_ui(params_for_call, token.clone());
            let timeout_future = async move {
                match timeout {
                    Some(duration) => {
                        tokio::time::sleep(duration).await;
                        Some(timeout_error(&timeout_call_id, duration.as_millis()))
                    }
                    None => std::future::pending::<Option<Error>>().await,
                }
            };
            tokio::pin!(call_future);
            tokio::pin!(timeout_future);
            tokio::select! {
                biased;
                _ = token.cancelled() => Err(Error::named(
                    "AbortError",
                    "MCP App tool call was cancelled",
                )),
                timed = &mut timeout_future => Err(timed.unwrap_or_else(|| {
                    Error::named("TimeoutError", "Plugin UI tool call timed out")
                })),
                result = &mut call_future => result,
            }
        };

        let timed_out = matches!(
            &result,
            Err(Error::Rpc(rpc)) if rpc.name == "TimeoutError"
        );
        if timed_out {
            // Best-effort abort of the backend call; the timeout error wins.
            let _ = backend
                .cancel_mcp_tool_call_for_ui(&PluginUiCancelToolCallParams {
                    scope: params.scope.clone(),
                    call_id: params.call_id.clone(),
                })
                .await;
        }

        {
            let mut state = lock(&self.state);
            state.pending.remove(&key);
            state.finished.insert(key);
        }

        match &result {
            Ok(value) => tracing::info!(
                plugin_id = %params.scope.plugin_id,
                server_name = %params.scope.server_name,
                tool_name = %params.tool_name,
                call_id = %params.call_id,
                duration_ms = started_at.elapsed().as_millis(),
                is_error = value.is_error.unwrap_or(false),
                "Plugin UI tool call completed"
            ),
            Err(error) => tracing::info!(
                plugin_id = %params.scope.plugin_id,
                server_name = %params.scope.server_name,
                tool_name = %params.tool_name,
                call_id = %params.call_id,
                duration_ms = started_at.elapsed().as_millis(),
                error = %error.message(),
                "Plugin UI tool call failed"
            ),
        }
        result
    }

    pub async fn cancel_tool_call(
        &self,
        params: &PluginUiCancelToolCallParams,
    ) -> Result<PluginUiCancelCallResult, Error> {
        params.validate()?;
        let key = ToolCallKey {
            session_id: params.scope.session_id.clone(),
            instance_token: params.scope.instance.token.clone(),
            call_id: params.call_id.clone(),
        };
        let local_cancelled = {
            let mut state = lock(&self.state);
            let pending = state.pending.remove(&key);
            state.finished.insert(key);
            match pending {
                Some(source) => {
                    source.cancel();
                    true
                }
                None => false,
            }
        };

        let Some(backend) = &self.backend else {
            return Ok(PluginUiCancelCallResult {
                cancelled: local_cancelled,
            });
        };
        let backend_result = backend.cancel_mcp_tool_call_for_ui(params).await?;
        Ok(PluginUiCancelCallResult {
            cancelled: local_cancelled || backend_result.cancelled,
        })
    }

    fn cancel_pending_for_instance(&self, instance_token: &str) {
        let cancelled: Vec<ToolCallKey> = {
            let mut state = lock(&self.state);
            let keys: Vec<ToolCallKey> = state
                .pending
                .keys()
                .filter(|key| key.instance_token == instance_token)
                .cloned()
                .collect();
            for key in &keys {
                if let Some(source) = state.pending.remove(key) {
                    source.cancel();
                }
                state.finished.insert(key.clone());
            }
            keys
        };
        if !cancelled.is_empty() {
            tracing::debug!(
                cancelled = cancelled.len(),
                "Plugin UI instance closed; aborted pending tool calls"
            );
        }
    }

    // ── Resource proxy ──────────────────────────────────────────────────────

    pub async fn read_resource(
        &self,
        params: &PluginUiReadResourceParams,
    ) -> Result<PluginUiReadResourceResult, Error> {
        params.validate()?;
        let backend = self.backend.clone().ok_or_else(|| {
            bridge_error(
                "unavailable",
                "Plugin UI resource reads are unavailable in this runtime",
            )
        })?;
        let result = backend.read_mcp_resource_for_ui(params).await?;
        assert_ui_read_resource_size(&result, &params.uri)?;
        Ok(result)
    }

    pub async fn list_resources(
        &self,
        params: &PluginUiListResourcesParams,
    ) -> Result<PluginUiListResourcesResult, Error> {
        params.validate()?;
        let backend = self
            .backend
            .clone()
            .ok_or_else(|| unavailable("resource listing"))?;
        backend.list_mcp_resources_for_ui(params).await
    }

    pub async fn list_resource_templates(
        &self,
        params: &PluginUiListResourcesParams,
    ) -> Result<PluginUiListResourceTemplatesResult, Error> {
        params.validate()?;
        let backend = self
            .backend
            .clone()
            .ok_or_else(|| unavailable("resource listing"))?;
        backend.list_mcp_resource_templates_for_ui(params).await
    }

    pub async fn subscribe_resource(
        &self,
        params: &PluginUiResourceSubscriptionParams,
    ) -> Result<(), Error> {
        params.validate()?;
        let backend = self
            .backend
            .clone()
            .ok_or_else(|| unavailable("resource subscriptions"))?;
        backend.subscribe_mcp_resource_for_ui(params).await
    }

    pub async fn unsubscribe_resource(
        &self,
        params: &PluginUiResourceSubscriptionParams,
    ) -> Result<(), Error> {
        params.validate()?;
        let backend = self
            .backend
            .clone()
            .ok_or_else(|| unavailable("resource subscriptions"))?;
        backend.unsubscribe_mcp_resource_for_ui(params).await
    }

    // ── Surfaces ────────────────────────────────────────────────────────────

    pub async fn list_surfaces(
        &self,
        params: &PluginUiWorkspaceTarget,
    ) -> Result<Vec<PluginUiSurfaceEntry>, Error> {
        params.validate()?;
        let backend = self.backend.clone().ok_or_else(|| {
            bridge_error(
                "unavailable",
                "Plugin UI surfaces are unavailable in this runtime",
            )
        })?;
        backend.list_plugin_ui_surfaces(params).await
    }
}

async fn read_list_level_resource_meta(
    backend: &Arc<dyn PluginUiBridgeBackend>,
    scope: &PluginUiPluginScope,
    params: &PluginUiPrepareSandboxParams,
) -> Option<McpAppResourceMeta> {
    let mut cursor: Option<String> = None;
    for _page in 0..8 {
        let list_params = PluginUiListResourcesParams {
            scope: scope.clone(),
            cursor: cursor.clone(),
        };
        let result = backend.list_mcp_resources_for_ui(&list_params).await.ok()?;
        if let Some(entry) = result
            .resources
            .iter()
            .find(|item| item.uri == params.resource_uri)
        {
            return normalize_mcp_app_resource_meta(entry.meta.as_ref());
        }
        match result.next_cursor {
            Some(next) if !next.is_empty() => cursor = Some(next),
            _ => return None,
        }
    }
    None
}

// ── HTML selection / limits ──────────────────────────────────────────────────

#[derive(Debug, Clone, PartialEq)]
pub struct PickedHtmlResource {
    pub html: String,
    pub meta: Option<McpAppResourceMeta>,
}

/// Selects the HTML content item from an MCP `resources/read` result.
///
/// Mirrors upstream `pickHtmlResource`: prefers a content item matching the
/// requested URI with an allowed HTML mimeType, otherwise the first allowed
/// HTML item; blob content and oversized HTML are rejected outright.
pub fn pick_html_resource(
    result: &McpReadResourceResult,
    uri: &str,
) -> Result<PickedHtmlResource, Error> {
    if result.contents.is_empty() {
        return Err(bridge_error(
            "resource_not_found",
            format!("MCP resource has no contents: {uri}"),
        ));
    }
    let is_html = |mime_type: Option<&str>| -> bool {
        match normalize_mime_type(mime_type) {
            Some(normalized) => MCP_APPS_HTML_MIME_TYPES.contains(&normalized.as_str()),
            None => false,
        }
    };
    let content = result
        .contents
        .iter()
        .find(|item| item.uri == uri && is_html(item.mime_type.as_deref()))
        .or_else(|| {
            result
                .contents
                .iter()
                .find(|item| is_html(item.mime_type.as_deref()))
        });
    let Some(content) = content else {
        let first = &result.contents[0];
        let mime = first.mime_type.as_deref().unwrap_or("(missing)");
        return Err(bridge_error(
            "unsupported_mime_type",
            format!("MCP resource mimeType is not HTML: {mime}"),
        ));
    };
    let Some(text) = content.text.as_ref() else {
        return Err(bridge_error(
            "unsupported_mime_type",
            "MCP resource must return HTML as text, blob is not accepted",
        ));
    };
    if utf8_len(text) > MCP_APPS_HTML_MAX_BYTES {
        return Err(bridge_error(
            "resource_too_large",
            format!("MCP resource exceeds {MCP_APPS_HTML_MAX_BYTES} bytes"),
        ));
    }
    Ok(PickedHtmlResource {
        html: text.clone(),
        meta: normalize_mcp_app_resource_meta(content.meta.as_ref()),
    })
}

/// Compatibility helper: HTML text only.
pub fn pick_html_content(result: &McpReadResourceResult, uri: &str) -> Result<String, Error> {
    pick_html_resource(result, uri).map(|picked| picked.html)
}

/// 8 MiB decoded-size guard for UI-originated `resources/read` results.
pub fn assert_ui_read_resource_size(
    result: &PluginUiReadResourceResult,
    uri: &str,
) -> Result<(), Error> {
    let mut total = 0usize;
    for content in &result.contents {
        if let Some(text) = &content.text {
            total += utf8_len(text);
        }
        if let Some(blob) = &content.blob {
            total += decoded_base64_length(blob);
        }
    }
    if total > MCP_APPS_UI_READ_RESOURCE_MAX_BYTES {
        return Err(bridge_error(
            "resource_too_large",
            format!(
                "MCP resource {uri} decodes to {total} bytes, exceeding the {MCP_APPS_UI_READ_RESOURCE_MAX_BYTES} byte limit for resources/read"
            ),
        ));
    }
    Ok(())
}

// ── `_meta` normalization (mirrors shared/src/mcp-apps/toolMeta.ts) ──────────

fn read_boolean(value: Option<&Json>) -> Option<bool> {
    value.and_then(Json::as_bool)
}

fn read_positive_int(value: Option<&Json>) -> Option<i64> {
    let number = value.and_then(Json::as_f64)?;
    if number.is_finite() && number > 0.0 {
        Some(number.round() as i64)
    } else {
        None
    }
}

/// Validates/normalizes a single CSP origin: `https:`/`wss:` any host,
/// `http:`/`ws:` only `127.0.0.1`; no credentials, query, hash or path.
pub fn normalize_csp_origin(value: &Json) -> Option<String> {
    let raw = value.as_str()?.trim();
    let url = Url::parse(raw).ok()?;
    let host = url.host_str()?;
    let scheme = url.scheme();
    let loopback = host == "127.0.0.1" && (scheme == "http" || scheme == "ws");
    if scheme != "https" && scheme != "wss" && !loopback {
        return None;
    }
    if !url.username().is_empty() || url.password().is_some() {
        return None;
    }
    if url.query().is_some() || url.fragment().is_some() {
        return None;
    }
    let path = url.path();
    if path != "/" && !path.is_empty() {
        return None;
    }
    // `Origin` produces scheme://host[:port] with default ports omitted and
    // host lowercased, matching the WHATWG URL origin used upstream.
    let mut origin = format!("{}://{}", url.scheme(), host);
    if let Some(port) = url.port() {
        origin.push(':');
        origin.push_str(&port.to_string());
    }
    Some(origin)
}

fn read_origin_list(value: Option<&Json>) -> Option<Vec<String>> {
    let array = value?.as_array()?;
    let mut origins: Vec<String> = Vec::new();
    for item in array {
        if let Some(origin) = normalize_csp_origin(item) {
            if !origins.contains(&origin) {
                origins.push(origin);
            }
        }
    }
    Some(origins)
}

fn read_csp(
    modern: Option<&Map<String, Json>>,
    legacy: Option<&Map<String, Json>>,
) -> Option<McpToolUiCsp> {
    let pick = |camel: &str, snake: &str| -> Option<Vec<String>> {
        read_origin_list(modern.and_then(|map| map.get(camel)))
            .or_else(|| read_origin_list(legacy.and_then(|map| map.get(camel))))
            .or_else(|| read_origin_list(legacy.and_then(|map| map.get(snake))))
    };
    let connect = pick("connectDomains", "connect_domains");
    let resource = pick("resourceDomains", "resource_domains");
    let frame = pick("frameDomains", "frame_domains");
    let base_uri = pick("baseUriDomains", "base_uri_domains");
    if connect.is_none() && resource.is_none() && frame.is_none() && base_uri.is_none() {
        return None;
    }
    Some(McpToolUiCsp {
        connect_domains: connect,
        resource_domains: resource,
        frame_domains: frame,
        base_uri_domains: base_uri,
    })
}

fn normalize_csp_relaxations(meta: &Map<String, Json>) -> Option<McpAppCspRelaxations> {
    let root = meta.get("witcode/csp")?.as_object()?;
    let mut relaxations = McpAppCspRelaxations {
        unsafe_eval: None,
        wasm_unsafe_eval: None,
    };
    if root.get("unsafeEval").and_then(Json::as_bool) == Some(true) {
        relaxations.unsafe_eval = Some(true);
    }
    if root.get("wasmUnsafeEval").and_then(Json::as_bool) == Some(true) {
        relaxations.wasm_unsafe_eval = Some(true);
    }
    if relaxations.unsafe_eval.is_none() && relaxations.wasm_unsafe_eval.is_none() {
        None
    } else {
        Some(relaxations)
    }
}

fn normalize_resource_permissions(ui: Option<&Map<String, Json>>) -> Option<Vec<String>> {
    let root = ui?.get("permissions")?.as_object()?;
    let permissions: Vec<String> = ["camera", "microphone", "geolocation", "clipboardWrite"]
        .into_iter()
        .filter(|key| root.get(*key).and_then(Json::as_object).is_some())
        .map(ToOwned::to_owned)
        .collect();
    if permissions.is_empty() {
        None
    } else {
        Some(permissions)
    }
}

/// Normalizes resource-level `_meta` (`normalizeMcpAppResourceMeta`).
pub fn normalize_mcp_app_resource_meta(
    meta: Option<&Map<String, Json>>,
) -> Option<McpAppResourceMeta> {
    let root = meta?;
    let ui = root.get("ui").and_then(Json::as_object);
    let legacy_csp = root.get("openai/widgetCSP").and_then(Json::as_object);
    let ui_csp = ui
        .and_then(|value| value.get("csp"))
        .and_then(Json::as_object);

    let result = McpAppResourceMeta {
        csp: read_csp(ui_csp, legacy_csp),
        prefers_border: read_boolean(ui.and_then(|value| value.get("prefersBorder")))
            .or_else(|| read_boolean(root.get("openai/widgetPrefersBorder"))),
        height_hint: read_positive_int(root.get("openai/widgetHeightHint")),
        min_frame_height: read_positive_int(root.get("openai/widgetMinFrameHeight")),
        show_inline: read_boolean(ui.and_then(|value| value.get("showInline")))
            .or_else(|| read_boolean(root.get("openai/widgetShowCodexWidgetInline"))),
        background_retention: read_boolean(ui.and_then(|value| value.get("backgroundRetention"))),
        csp_relaxations: normalize_csp_relaxations(root),
        permissions: normalize_resource_permissions(ui),
    };
    if result.is_empty() {
        None
    } else {
        Some(result)
    }
}
