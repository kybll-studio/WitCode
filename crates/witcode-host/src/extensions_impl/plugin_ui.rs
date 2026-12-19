//! 组合 `plugin-ui-bridge` 后端。
//!
//! `plugin-ui-bridge` 同时依赖两个执行域：
//!
//! - **MCP 资源**（`readMcpResource` / `readResource` / 资源与模板列表）必须由
//!   宿主 [`crate::mcp::HostMcpPluginUiBackend`] 提供：它持有 agent 侧的 MCP App
//!   实例登记表与工作区 MCP runtime，并执行插件命名空间 / 实例归属校验；
//! - **沙箱与 UI 工具调用**（`registerSandbox` / `callTool` / `cancelToolCall`
//!   / `subscribeResource` / `listSurfaces`）必须由桌面主进程执行，通过
//!   `plugin-ui` hub 的 [`witcode_plugin_ui::ChannelBridgeBackend`] 转发。
//!
//! 实例身份（`openInstance` / `validateInstance` / `closeInstance`）刻意委托给
//! MCP 资源后端：MCP App 实例由 agent 侧签发并登记到 `HostMcpRuntime` 的
//! 登记表，`readMcpResource` 才能通过归属校验。若把 `openInstance` 交给桌面
//! peer，`prepareSandbox` 的 `readMcpResource` 将永远以
//! `mcp_ui_instance_not_registered` 失败（fail-closed 但不可用）。
//!
//! 每个方法只委托给一个后端，不吞掉、不伪造任何错误；两个后端都未实现的操作
//! 保持 trait 默认的 `unavailable` 语义。

use std::sync::Arc;

use witcode_plugin_ui::{
    McpAppInstance, McpReadResourceResult, PluginSandboxHandle, PluginSandboxRegisterInput,
    PluginUiBridgeBackend, PluginUiCallToolParams, PluginUiCallToolResult,
    PluginUiCancelCallResult, PluginUiCancelToolCallParams, PluginUiFuture,
    PluginUiListResourceTemplatesResult, PluginUiListResourcesParams, PluginUiListResourcesResult,
    PluginUiPluginScope, PluginUiPrepareSandboxParams, PluginUiReadMcpResourceParams,
    PluginUiReadResourceParams, PluginUiReadResourceResult, PluginUiResourceSubscriptionParams,
    PluginUiSurfaceEntry, PluginUiWorkspaceTarget,
};
use witcode_rpc::CancellationToken;

/// 按方法拆分委托的 `plugin-ui-bridge` 后端。
pub struct CompositePluginUiBridgeBackend {
    /// MCP 资源 / 实例身份后端（宿主 MCP runtime）。
    resources: Arc<dyn PluginUiBridgeBackend>,
    /// 沙箱 / UI 工具调用后端（`plugin-ui` hub → 桌面主进程）。
    channel: Arc<dyn PluginUiBridgeBackend>,
}

impl CompositePluginUiBridgeBackend {
    pub fn new(
        resources: Arc<dyn PluginUiBridgeBackend>,
        channel: Arc<dyn PluginUiBridgeBackend>,
    ) -> Self {
        Self { resources, channel }
    }
}

impl std::fmt::Debug for CompositePluginUiBridgeBackend {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("CompositePluginUiBridgeBackend")
            .finish_non_exhaustive()
    }
}

impl PluginUiBridgeBackend for CompositePluginUiBridgeBackend {
    // ── 实例身份：agent 侧登记表（MCP 资源归属校验的前提） ──────────────────
    fn open_instance(
        &self,
        params: &PluginUiPrepareSandboxParams,
    ) -> PluginUiFuture<'_, McpAppInstance> {
        self.resources.open_instance(params)
    }

    fn validate_instance(&self, params: &PluginUiPluginScope) -> PluginUiFuture<'_, ()> {
        self.resources.validate_instance(params)
    }

    fn close_instance(&self, params: &PluginUiPluginScope) -> PluginUiFuture<'_, ()> {
        self.resources.close_instance(params)
    }

    // ── 实例回收：只有桌面主进程持有沙箱，走 channel ─────────────────────────
    fn recycle_instance(&self, params: &PluginUiPluginScope) -> PluginUiFuture<'_, bool> {
        self.channel.recycle_instance(params)
    }

    // ── MCP 资源读取：宿主 MCP runtime ──────────────────────────────────────
    fn read_mcp_resource(
        &self,
        params: PluginUiReadMcpResourceParams,
    ) -> PluginUiFuture<'_, McpReadResourceResult> {
        self.resources.read_mcp_resource(params)
    }

    fn read_mcp_resource_for_ui(
        &self,
        params: &PluginUiReadResourceParams,
    ) -> PluginUiFuture<'_, PluginUiReadResourceResult> {
        self.resources.read_mcp_resource_for_ui(params)
    }

    fn list_mcp_resources_for_ui(
        &self,
        params: &PluginUiListResourcesParams,
    ) -> PluginUiFuture<'_, PluginUiListResourcesResult> {
        self.resources.list_mcp_resources_for_ui(params)
    }

    fn list_mcp_resource_templates_for_ui(
        &self,
        params: &PluginUiListResourcesParams,
    ) -> PluginUiFuture<'_, PluginUiListResourceTemplatesResult> {
        self.resources.list_mcp_resource_templates_for_ui(params)
    }

    // ── 沙箱 / UI 工具调用：桌面主进程（审批语义不变，仍然 fail-closed） ────
    fn register_sandbox(
        &self,
        input: PluginSandboxRegisterInput,
    ) -> PluginUiFuture<'_, PluginSandboxHandle> {
        self.channel.register_sandbox(input)
    }

    fn call_mcp_tool_for_ui(
        &self,
        params: PluginUiCallToolParams,
        cancellation: CancellationToken,
    ) -> PluginUiFuture<'_, PluginUiCallToolResult> {
        self.channel.call_mcp_tool_for_ui(params, cancellation)
    }

    fn cancel_mcp_tool_call_for_ui(
        &self,
        params: &PluginUiCancelToolCallParams,
    ) -> PluginUiFuture<'_, PluginUiCancelCallResult> {
        self.channel.cancel_mcp_tool_call_for_ui(params)
    }

    fn subscribe_mcp_resource_for_ui(
        &self,
        params: &PluginUiResourceSubscriptionParams,
    ) -> PluginUiFuture<'_, ()> {
        self.channel.subscribe_mcp_resource_for_ui(params)
    }

    fn unsubscribe_mcp_resource_for_ui(
        &self,
        params: &PluginUiResourceSubscriptionParams,
    ) -> PluginUiFuture<'_, ()> {
        self.channel.unsubscribe_mcp_resource_for_ui(params)
    }

    fn list_plugin_ui_surfaces(
        &self,
        params: &PluginUiWorkspaceTarget,
    ) -> PluginUiFuture<'_, Vec<PluginUiSurfaceEntry>> {
        self.channel.list_plugin_ui_surfaces(params)
    }
}
