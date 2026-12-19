//! WitCode v4.2.0 native Rust Host services for plugin UI and Gen UI.
//!
//! This crate implements the four related ServiceChannels:
//!
//! | Channel (wire name) | Contract interface | Implementation |
//! |---|---|---|
//! | `plugin-ui-bridge` | `IPluginUiBridgeService` | [`PluginUiBridgeService`] |
//! | `plugin-ui-sampling` | `IPluginUiSamplingService` | [`PluginUiSamplingService`] |
//! | `plugin-ui-app-tools` | `IPluginUiAppToolsService` | [`PluginUiAppToolsService`] |
//! | `gen-ui` (`onStateChanged`) | `IGenUiService` | [`GenUiService`] |
//!
//! # Method coverage (contract: `contracts/witcode-4.2/service-channels.json`)
//!
//! - `plugin-ui-bridge` (12/12): all methods; HTML selection / size limits /
//!   `_meta` normalization / pending call table / prepare coalescing are local;
//!   workspace-agent and main-process operations go through the injectable
//!   [`bridge::PluginUiBridgeBackend`] trait and fail with `unavailable` when
//!   not wired.
//! - `plugin-ui-sampling` (2/2): local operation ledger with duplicate /
//!   concurrency / timeout / cancel semantics plus injectable
//!   [`sampling::PluginUiSamplingBackend`].
//! - `plugin-ui-app-tools` (4/4): local registration, exposure, claim / resolve
//!   / claim-timeout / call-timeout state machine plus optional
//!   [`app_tools::PluginUiAppToolsBackend`] hooks.
//! - `gen-ui` (5/5 + `onStateChanged`): durable widget state under
//!   `{appConfigDir}/gen-ui-state`, bounded nonsymlink document reads under
//!   `{appConfigDir}/visualizations`, sandbox preparation and change events.
//!
//! # Wiring
//!
//! Each service implements [`witcode_rpc::ServerChannel`]. Register channels
//! individually with the `register_*_channel` helpers or all at once with
//! [`register_all`].

pub mod app_tools;
pub mod bridge;
pub mod channel;
pub mod channels;
pub mod contract;
pub mod error;
pub mod gen_ui;
pub mod model;
pub mod sampling;
pub mod util;
pub mod wire;

pub use app_tools::{
    AppToolInvocation, EnqueuedAppToolCall, McpAppProvidedToolDefinition,
    PluginUiAppToolCallTarget, PluginUiAppToolInstance, PluginUiAppToolsBackend,
    PluginUiAppToolsOptions, PluginUiAppToolsService,
};
pub use bridge::{
    assert_ui_read_resource_size, normalize_csp_origin, normalize_mcp_app_resource_meta,
    pick_html_content, pick_html_resource, PickedHtmlResource, PluginUiBridgeBackend,
    PluginUiBridgeOptions, PluginUiBridgeService, PluginUiFuture,
};
pub use channel::{ChannelBridgeBackend, PluginUiChannelFuture, PluginUiHostChannel};
pub use channels::{
    implemented_channel_names, register_all, register_gen_ui_channel,
    register_plugin_ui_app_tools_channel, register_plugin_ui_bridge_channel,
    register_plugin_ui_sampling_channel, GenUiChannel, PluginUiAppToolsChannel,
    PluginUiBridgeChannel, PluginUiSamplingChannel,
};
pub use contract::{
    events_implemented, implementation_for, methods_implemented, ChannelImplementation,
    GEN_UI_CHANNEL, IMPLEMENTED_CHANNELS,
};
pub use error::{
    bridge_error, event_not_found, invalid_params, method_not_found, plain, protocol_error,
    unavailable, PLUGIN_UI_BRIDGE_ERROR_NAME,
};
pub use gen_ui::{
    assert_gen_ui_fragment, read_gen_ui_document, GenUiOptions, GenUiService, GenUiStateListener,
};
pub use model::*;
pub use sampling::{
    PluginUiSamplingBackend, PluginUiSamplingInstanceValidator, PluginUiSamplingOptions,
    PluginUiSamplingService, MCP_APPS_SAMPLING_MAX_LEDGERS, MCP_APPS_SAMPLING_MAX_TOTAL_OPERATIONS,
};
pub use util::{
    build_mcp_apps_app_tool_model_name, normalize_mime_type, sanitize_mcp_apps_model_name_part,
    sha256_hex,
};
pub use witcode_shared::SERVICE_CHANNELS;
