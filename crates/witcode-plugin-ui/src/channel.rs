//! Injectable request/response channel used to reach the desktop UI / workspace
//! owner process that actually hosts MCP App sandboxes.
//!
//! [`ChannelBridgeBackend`] adapts a [`PluginUiHostChannel`] into the
//! [`PluginUiBridgeBackend`] trait consumed by [`crate::bridge::PluginUiBridgeService`].
//! Every call is forwarded verbatim; there is no in-memory fabrication. When the
//! channel has no connected peer (or times out), the channel implementation must
//! return an explicit `unavailable` / `timeout` error and the bridge surfaces it
//! to the caller.
//!
//! # Wire methods
//!
//! Methods deliberately mirror the RPC method names of `plugin-ui-bridge`:
//! `openInstance`, `validateInstance`, `closeInstance`, `recycleInstance`,
//! `readMcpResource`, `registerSandbox`, `callTool`, `cancelToolCall`,
//! `readResource`, `listResources`, `listResourceTemplates`,
//! `subscribeResource`, `unsubscribeResource`, `listSurfaces`.
//! `cancelToolCall` is delivered as a notification so cancellation never blocks
//! on a peer that is already tearing down.

use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

use serde::de::DeserializeOwned;
use serde::Serialize;
use serde_json::Value as Json;
use witcode_rpc::{CancellationToken, Error};

use crate::bridge::{PluginUiBridgeBackend, PluginUiFuture};
use crate::error::bridge_error;
use crate::model::*;

/// Boxed future returned by [`PluginUiHostChannel::request`].
pub type PluginUiChannelFuture<'a, T> = Pin<Box<dyn Future<Output = Result<T, Error>> + Send + 'a>>;

/// A bidirectional message channel to the process that owns the plugin sandbox
/// (normally the Tauri main process / webview host).
///
/// Implementations are responsible for fail-closed behavior: a request without
/// a connected peer must resolve to an explicit `unavailable` error (and a
/// response that never arrives must resolve to a `timeout` error) rather than
/// hang or invent a result.
pub trait PluginUiHostChannel: Send + Sync {
    /// Sends one request and resolves with the peer's JSON result.
    fn request<'a>(&'a self, method: &'a str, params: Json) -> PluginUiChannelFuture<'a, Json>;

    /// Sends one fire-and-forget notification. Returns an error when the
    /// notification could not be delivered to any peer.
    fn notify(&self, method: &str, params: Json) -> Result<(), Error>;
}

/// [`PluginUiBridgeBackend`] backed by a [`PluginUiHostChannel`].
pub struct ChannelBridgeBackend {
    channel: Arc<dyn PluginUiHostChannel>,
}

impl std::fmt::Debug for ChannelBridgeBackend {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("ChannelBridgeBackend")
            .finish_non_exhaustive()
    }
}

impl ChannelBridgeBackend {
    pub fn new(channel: Arc<dyn PluginUiHostChannel>) -> Self {
        Self { channel }
    }

    async fn request_value<T, R>(&self, method: &str, params: &T) -> Result<R, Error>
    where
        T: Serialize + ?Sized,
        R: DeserializeOwned,
    {
        let encoded = encode_params(method, params)?;
        let value = self.channel.request(method, encoded).await?;
        decode_result(method, value)
    }

    async fn request_void<T>(&self, method: &str, params: &T) -> Result<(), Error>
    where
        T: Serialize + ?Sized,
    {
        let encoded = encode_params(method, params)?;
        self.channel.request(method, encoded).await.map(|_| ())
    }
}

fn encode_params<T>(method: &str, params: &T) -> Result<Json, Error>
where
    T: Serialize + ?Sized,
{
    serde_json::to_value(params).map_err(|error| {
        bridge_error(
            "internal",
            format!("Failed to encode {method} params: {error}"),
        )
    })
}

fn decode_result<R>(method: &str, value: Json) -> Result<R, Error>
where
    R: DeserializeOwned,
{
    serde_json::from_value(value).map_err(|error| {
        bridge_error(
            "protocol_error",
            format!("Invalid {method} result: {error}"),
        )
    })
}

impl PluginUiBridgeBackend for ChannelBridgeBackend {
    fn open_instance(
        &self,
        params: &PluginUiPrepareSandboxParams,
    ) -> PluginUiFuture<'_, McpAppInstance> {
        let params = params.clone();
        Box::pin(async move { self.request_value("openInstance", &params).await })
    }

    fn validate_instance(&self, params: &PluginUiPluginScope) -> PluginUiFuture<'_, ()> {
        let params = params.clone();
        Box::pin(async move { self.request_void("validateInstance", &params).await })
    }

    fn close_instance(&self, params: &PluginUiPluginScope) -> PluginUiFuture<'_, ()> {
        let params = params.clone();
        Box::pin(async move { self.request_void("closeInstance", &params).await })
    }

    fn recycle_instance(&self, params: &PluginUiPluginScope) -> PluginUiFuture<'_, bool> {
        let params = params.clone();
        Box::pin(async move { self.request_value("recycleInstance", &params).await })
    }

    fn read_mcp_resource(
        &self,
        params: PluginUiReadMcpResourceParams,
    ) -> PluginUiFuture<'_, McpReadResourceResult> {
        Box::pin(async move { self.request_value("readMcpResource", &params).await })
    }

    fn register_sandbox(
        &self,
        input: PluginSandboxRegisterInput,
    ) -> PluginUiFuture<'_, PluginSandboxHandle> {
        Box::pin(async move { self.request_value("registerSandbox", &input).await })
    }

    fn call_mcp_tool_for_ui(
        &self,
        params: PluginUiCallToolParams,
        cancellation: CancellationToken,
    ) -> PluginUiFuture<'_, PluginUiCallToolResult> {
        Box::pin(async move {
            let encoded = encode_params("callTool", &params)?;
            let cancel_params = PluginUiCancelToolCallParams {
                scope: params.scope.clone(),
                call_id: params.call_id.clone(),
            };
            tokio::select! {
                biased;
                _ = cancellation.cancelled() => {
                    if let Ok(encoded_cancel) = encode_params("cancelToolCall", &cancel_params) {
                        let _ = self.channel.notify("cancelToolCall", encoded_cancel);
                    }
                    Err(Error::named(
                        "AbortError",
                        "MCP App tool call was cancelled",
                    ))
                }
                result = self.channel.request("callTool", encoded) => {
                    decode_result("callTool", result?)
                }
            }
        })
    }

    fn cancel_mcp_tool_call_for_ui(
        &self,
        params: &PluginUiCancelToolCallParams,
    ) -> PluginUiFuture<'_, PluginUiCancelCallResult> {
        let params = params.clone();
        Box::pin(async move {
            // The authoritative pending-call ledger lives in
            // `PluginUiBridgeService`; this only asks the sandbox owner to abort
            // its in-flight request. A delivery failure is reported, but a
            // successfully delivered notification still cannot claim that the
            // remote call was actually aborted, so `cancelled` stays false and
            // the local ledger decides the final answer.
            let encoded = encode_params("cancelToolCall", &params)?;
            self.channel.notify("cancelToolCall", encoded)?;
            Ok(PluginUiCancelCallResult { cancelled: false })
        })
    }

    fn read_mcp_resource_for_ui(
        &self,
        params: &PluginUiReadResourceParams,
    ) -> PluginUiFuture<'_, PluginUiReadResourceResult> {
        let params = params.clone();
        Box::pin(async move { self.request_value("readResource", &params).await })
    }

    fn list_mcp_resources_for_ui(
        &self,
        params: &PluginUiListResourcesParams,
    ) -> PluginUiFuture<'_, PluginUiListResourcesResult> {
        let params = params.clone();
        Box::pin(async move { self.request_value("listResources", &params).await })
    }

    fn list_mcp_resource_templates_for_ui(
        &self,
        params: &PluginUiListResourcesParams,
    ) -> PluginUiFuture<'_, PluginUiListResourceTemplatesResult> {
        let params = params.clone();
        Box::pin(async move { self.request_value("listResourceTemplates", &params).await })
    }

    fn subscribe_mcp_resource_for_ui(
        &self,
        params: &PluginUiResourceSubscriptionParams,
    ) -> PluginUiFuture<'_, ()> {
        let params = params.clone();
        Box::pin(async move { self.request_void("subscribeResource", &params).await })
    }

    fn unsubscribe_mcp_resource_for_ui(
        &self,
        params: &PluginUiResourceSubscriptionParams,
    ) -> PluginUiFuture<'_, ()> {
        let params = params.clone();
        Box::pin(async move { self.request_void("unsubscribeResource", &params).await })
    }

    fn list_plugin_ui_surfaces(
        &self,
        params: &PluginUiWorkspaceTarget,
    ) -> PluginUiFuture<'_, Vec<PluginUiSurfaceEntry>> {
        let params = params.clone();
        Box::pin(async move { self.request_value("listSurfaces", &params).await })
    }
}
