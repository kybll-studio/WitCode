//! Native host implementations for the extension host, sandbox, mention and
//! plugin-UI backends.
//!
//! `witcode-extensions` and `witcode-plugin-ui` define injectable backend traits
//! whose defaults are explicitly `unavailable`. This module provides the real
//! host-side implementations:
//!
//! | Service | Backend | Transport |
//! |---|---|---|
//! | `extensions` (host) | [`HostExtensionHostGateway`] | `extension-host` hub |
//! | `extension-views` sandbox | [`HostExtensionSandboxRegistrar`] | `plugin-ui` hub |
//! | `gen-ui` sandbox | [`HostGenUiSandboxRegistrar`] | `plugin-ui` hub |
//! | `plugin-ui-bridge` | [`CompositePluginUiBridgeBackend`]（MCP 资源后端 + [`witcode_plugin_ui::ChannelBridgeBackend`]） | MCP runtime + `plugin-ui` hub |
//! | `composer.mention` (tool) | [`HostMentionToolBackend`] | `session-agent` hub |
//!
//! Plugin discovery, manifest parsing and trust/enable state are *not*
//! re-implemented here: they remain in `witcode-extensions`' `PluginStore` /
//! `ExtensionRuntime` (including workspace trust and fail-closed refusal to
//! run untrusted plugins). The backends below only provide the execution and
//! sandbox bridge that the native host cannot perform in-process.
//!
//! Everything is fail-closed: with no peer attached, calls return structured
//! `unavailable` errors; nothing is reported as successful.

mod app_tools;
mod capability_host;
mod channel;
mod extension_host;
mod extension_host_bridge;
mod mention;
mod plugin_ui;
mod sampling;
mod sandbox;

use std::sync::Arc;
use std::time::Duration;

use witcode_plugin_ui::{
    ChannelBridgeBackend, PluginUiBridgeBackend, PluginUiBridgeService, PluginUiHostChannel,
    PluginUiSamplingBackend, SandboxRegistrar,
};

pub use app_tools::{
    build_app_tool_call_payload, is_valid_app_tool_definition, AppToolCallPublisher,
    HostPluginUiAppToolsBackend, SessionReservedToolNamesFn, V4AppToolCallPublisher,
};
pub use capability_host::{ExtensionSessionWorkspaceResolver, HostCapabilityHost};
pub use channel::{HostChannelError, HostChannelHub, HostChannelListener, HostChannelMessage};
pub use extension_host::{extension_host_running, HostExtensionHostGateway, MAX_LOG_ENTRIES};
pub(crate) use extension_host_bridge::{
    sanitize_error_text, supervisor_error_message, RedactedNetwork,
};
pub use extension_host_bridge::{
    ExtensionHostBridge, ExtensionHostBridgeConfig, LOG_FORWARD_BATCH_MAX,
    LOG_FORWARD_FLUSH_INTERVAL,
};
pub use mention::{HostMentionToolBackend, MENTION_CALL_METHOD};
pub use plugin_ui::CompositePluginUiBridgeBackend;
pub use sampling::HostPluginUiSamplingBackend;
pub use sandbox::{
    sandbox_capability, HostExtensionSandboxRegistrar, HostGenUiSandboxRegistrar,
    SandboxCapability, SANDBOX_REGISTER_METHOD,
};

/// Default per-request timeout for every hub (30 s).
pub const DEFAULT_CHANNEL_TIMEOUT: Duration = Duration::from_secs(30);

/// Bundle of host backends that `HostServices` wiring can inject.
///
/// Separate hubs keep peer roles isolated: the desktop UI/main process serves
/// sandbox + plugin-UI requests, the extension host supervisor serves
/// `extension.*`, and the session agent serves mention tool calls.
pub struct HostExtensionBackends {
    /// Hub for the desktop UI/main process (sandbox host).
    pub plugin_ui_hub: Arc<HostChannelHub>,
    /// Hub for the extension host supervisor.
    pub extension_host_hub: Arc<HostChannelHub>,
    /// Hub for the session agent (tool-backed mentions).
    pub session_hub: Arc<HostChannelHub>,
    /// Extension host connection facade.
    pub extension_host: Arc<HostExtensionHostGateway>,
    /// `extension-views` sandbox registrar.
    pub extension_sandbox: Arc<HostExtensionSandboxRegistrar>,
    /// `gen-ui` sandbox registrar.
    pub gen_ui_sandbox: Arc<HostGenUiSandboxRegistrar>,
    /// Tool-backed mention backend.
    pub mention_tools: Arc<HostMentionToolBackend>,
    /// `plugin-ui-bridge` backend (wraps `plugin_ui_hub`).
    pub plugin_ui_bridge: Arc<dyn PluginUiBridgeBackend>,
    /// `plugin-ui-sampling` execution backend. `None` keeps the service's
    /// fail-closed `unavailable` default; `HostServices` injects the real
    /// provider-backed [`HostPluginUiSamplingBackend`].
    pub plugin_ui_sampling: Option<Arc<dyn PluginUiSamplingBackend>>,
    /// `plugin-ui-app-tools` backend (G3). `None` keeps the service's no-op
    /// hooks; `HostServices` injects the real [`HostPluginUiAppToolsBackend`].
    pub plugin_ui_app_tools: Option<Arc<HostPluginUiAppToolsBackend>>,
}

impl std::fmt::Debug for HostExtensionBackends {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("HostExtensionBackends")
            .field("plugin_ui_hub", &self.plugin_ui_hub)
            .field("extension_host_hub", &self.extension_host_hub)
            .field("session_hub", &self.session_hub)
            .field("extension_host", &self.extension_host)
            .field("extension_sandbox", &self.extension_sandbox)
            .field("gen_ui_sandbox", &self.gen_ui_sandbox)
            .field("mention_tools", &self.mention_tools)
            .field("plugin_ui_bridge", &"<backend>")
            .field(
                "plugin_ui_sampling",
                &self.plugin_ui_sampling.as_ref().map(|_| "<backend>"),
            )
            .field(
                "plugin_ui_app_tools",
                &self.plugin_ui_app_tools.as_ref().map(|_| "<backend>"),
            )
            .finish()
    }
}

impl Default for HostExtensionBackends {
    fn default() -> Self {
        Self::new()
    }
}

impl HostExtensionBackends {
    pub fn new() -> Self {
        Self::with_timeout(DEFAULT_CHANNEL_TIMEOUT)
    }

    pub fn with_timeout(timeout: Duration) -> Self {
        let plugin_ui_hub = Arc::new(HostChannelHub::new("plugin-ui").with_timeout(timeout));
        let extension_host_hub =
            Arc::new(HostChannelHub::new("extension-host").with_timeout(timeout));
        let session_hub = Arc::new(HostChannelHub::new("session-agent").with_timeout(timeout));

        let extension_host = Arc::new(HostExtensionHostGateway::new(Arc::clone(
            &extension_host_hub,
        )));
        let extension_sandbox = Arc::new(HostExtensionSandboxRegistrar::new(Arc::clone(
            &plugin_ui_hub,
        )));
        let gen_ui_sandbox = Arc::new(HostGenUiSandboxRegistrar::new(Arc::clone(&plugin_ui_hub)));
        let mention_tools = Arc::new(HostMentionToolBackend::new(Arc::clone(&session_hub)));

        let ui_channel: Arc<dyn PluginUiHostChannel> = plugin_ui_hub.clone();
        let plugin_ui_bridge: Arc<dyn PluginUiBridgeBackend> =
            Arc::new(ChannelBridgeBackend::new(ui_channel));

        Self {
            plugin_ui_hub,
            extension_host_hub,
            session_hub,
            extension_host,
            extension_sandbox,
            gen_ui_sandbox,
            mention_tools,
            plugin_ui_bridge,
            plugin_ui_sampling: None,
            plugin_ui_app_tools: None,
        }
    }

    /// Injects the real `plugin-ui-sampling` execution backend.
    pub fn with_plugin_ui_sampling_backend(
        mut self,
        backend: Arc<dyn PluginUiSamplingBackend>,
    ) -> Self {
        self.plugin_ui_sampling = Some(backend);
        self
    }

    /// Sampling execution backend bound to this bundle, if injected.
    pub fn plugin_ui_sampling_backend(&self) -> Option<Arc<dyn PluginUiSamplingBackend>> {
        self.plugin_ui_sampling.clone()
    }

    /// Injects the real `plugin-ui-app-tools` backend.
    pub fn with_plugin_ui_app_tools_backend(
        mut self,
        backend: Arc<HostPluginUiAppToolsBackend>,
    ) -> Self {
        self.plugin_ui_app_tools = Some(backend);
        self
    }

    /// App-tools backend bound to this bundle, if injected.
    pub fn plugin_ui_app_tools_backend(&self) -> Option<Arc<HostPluginUiAppToolsBackend>> {
        self.plugin_ui_app_tools.clone()
    }

    /// Creates a `plugin-ui-bridge` service bound to this bundle.
    ///
    /// Channel-only variant: every method goes through the `plugin-ui` hub.
    /// Production wiring uses [`Self::compose_plugin_ui_bridge_backend`] so
    /// MCP resource reads stay on the host MCP runtime.
    pub fn create_plugin_ui_bridge_service(&self) -> PluginUiBridgeService {
        PluginUiBridgeService::with_backend(Arc::clone(&self.plugin_ui_bridge))
    }

    /// Composes the production `plugin-ui-bridge` backend: MCP resource reads
    /// and instance identity go to `resource_backend` (the host
    /// `HostMcpPluginUiBackend`), sandbox registration and UI tool calls go to
    /// this bundle's `plugin-ui` hub.
    pub fn compose_plugin_ui_bridge_backend(
        &self,
        resource_backend: Arc<dyn PluginUiBridgeBackend>,
    ) -> Arc<dyn PluginUiBridgeBackend> {
        Arc::new(CompositePluginUiBridgeBackend::new(
            resource_backend,
            Arc::clone(&self.plugin_ui_bridge),
        ))
    }

    /// Sandbox registrar for `gen-ui`.
    pub fn gen_ui_registrar(&self) -> Arc<dyn SandboxRegistrar> {
        self.gen_ui_sandbox.clone()
    }

    /// Registrar for `extension-views`.
    pub fn extension_sandbox_registrar(
        &self,
    ) -> Arc<dyn witcode_extensions::ExtensionSandboxRegistrar> {
        self.extension_sandbox.clone()
    }

    /// Current sandbox capability (desktop main-process connectivity).
    pub fn sandbox_capability(&self) -> SandboxCapability {
        self.extension_sandbox.capability()
    }
}
