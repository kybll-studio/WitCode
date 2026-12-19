//! `witcode-rpc` channel handlers for the four plugin UI services.
//!
//! Dispatch convention mirrors upstream `ProxyChannel.fromService`: the wire
//! argument of `call` is a positional argument array, results are JSON values
//! (`Value::Undefined` for `void`), unknown methods return
//! `Method not found: <command>` and unknown events return
//! `Event not found: <event>`.

use std::sync::Arc;

use witcode_rpc::{
    BoxFuture, CancellationToken, ChannelServer, Error, EventListener, ServerChannel, Subscription,
    Value,
};
use witcode_shared::channels::service_channels;

use crate::app_tools::PluginUiAppToolsService;
use crate::bridge::PluginUiBridgeService;
use crate::contract::GEN_UI_CHANNEL;
use crate::error::{event_not_found, method_not_found};
use crate::gen_ui::GenUiService;
use crate::model::*;
use crate::sampling::PluginUiSamplingService;
use crate::wire::{args_from_value, parse_param, to_wire};

fn void_result() -> Value {
    Value::Undefined
}

// ── plugin-ui-bridge ─────────────────────────────────────────────────────────

pub struct PluginUiBridgeChannel {
    service: Arc<PluginUiBridgeService>,
}

impl PluginUiBridgeChannel {
    pub fn new(service: Arc<PluginUiBridgeService>) -> Self {
        Self { service }
    }

    pub fn channel_name() -> &'static str {
        service_channels::PLUGIN_UI_BRIDGE
    }

    async fn dispatch(&self, command: &str, arg: &Value) -> Result<Value, Error> {
        let args = args_from_value(arg);
        match command {
            "validateInstance" => {
                let params: PluginUiPluginScope = parse_param(command, &args, 0, "params")?;
                self.service.validate_instance(&params).await?;
                Ok(void_result())
            }
            "recycleInstance" => {
                let params: PluginUiPluginScope = parse_param(command, &args, 0, "params")?;
                let recycled = self.service.recycle_instance(&params).await?;
                Ok(Value::Bool(recycled))
            }
            "closeInstance" => {
                let params: PluginUiPluginScope = parse_param(command, &args, 0, "params")?;
                self.service.close_instance(&params).await?;
                Ok(void_result())
            }
            "prepareSandbox" => {
                let params: PluginUiPrepareSandboxParams =
                    parse_param(command, &args, 0, "params")?;
                let handle = self.service.prepare_sandbox(params).await?;
                to_wire(&handle)
            }
            "callTool" => {
                let params: PluginUiCallToolParams = parse_param(command, &args, 0, "params")?;
                let result = self.service.call_tool(params).await?;
                to_wire(&result)
            }
            "cancelToolCall" => {
                let params: PluginUiCancelToolCallParams =
                    parse_param(command, &args, 0, "params")?;
                let result = self.service.cancel_tool_call(&params).await?;
                to_wire(&result)
            }
            "readResource" => {
                let params: PluginUiReadResourceParams = parse_param(command, &args, 0, "params")?;
                let result = self.service.read_resource(&params).await?;
                to_wire(&result)
            }
            "listResources" => {
                let params: PluginUiListResourcesParams = parse_param(command, &args, 0, "params")?;
                let result = self.service.list_resources(&params).await?;
                to_wire(&result)
            }
            "listResourceTemplates" => {
                let params: PluginUiListResourcesParams = parse_param(command, &args, 0, "params")?;
                let result = self.service.list_resource_templates(&params).await?;
                to_wire(&result)
            }
            "subscribeResource" => {
                let params: PluginUiResourceSubscriptionParams =
                    parse_param(command, &args, 0, "params")?;
                self.service.subscribe_resource(&params).await?;
                Ok(void_result())
            }
            "unsubscribeResource" => {
                let params: PluginUiResourceSubscriptionParams =
                    parse_param(command, &args, 0, "params")?;
                self.service.unsubscribe_resource(&params).await?;
                Ok(void_result())
            }
            "listSurfaces" => {
                let params: PluginUiWorkspaceTarget = parse_param(command, &args, 0, "params")?;
                let surfaces = self.service.list_surfaces(&params).await?;
                to_wire(&surfaces)
            }
            other => Err(method_not_found(other)),
        }
    }
}

impl<C: Send + Sync + 'static> ServerChannel<C> for PluginUiBridgeChannel {
    fn call<'a>(
        &'a self,
        _ctx: Arc<C>,
        command: &'a str,
        arg: Value,
        _cancellation_token: CancellationToken,
    ) -> BoxFuture<'a, Result<Value, Error>> {
        Box::pin(async move { self.dispatch(command, &arg).await })
    }

    fn listen(
        &self,
        _ctx: Arc<C>,
        event: &str,
        _arg: Value,
        _listener: EventListener,
    ) -> Result<Subscription, Error> {
        Err(event_not_found(event))
    }
}

pub fn register_plugin_ui_bridge_channel<C: Send + Sync + 'static>(
    server: &ChannelServer<C>,
    service: Arc<PluginUiBridgeService>,
) {
    server.register_channel(
        PluginUiBridgeChannel::channel_name(),
        Arc::new(PluginUiBridgeChannel::new(service)),
    );
}

// ── plugin-ui-sampling ───────────────────────────────────────────────────────

pub struct PluginUiSamplingChannel {
    service: Arc<PluginUiSamplingService>,
}

impl PluginUiSamplingChannel {
    pub fn new(service: Arc<PluginUiSamplingService>) -> Self {
        Self { service }
    }

    pub fn channel_name() -> &'static str {
        service_channels::PLUGIN_UI_SAMPLING
    }

    async fn dispatch(&self, command: &str, arg: &Value) -> Result<Value, Error> {
        let args = args_from_value(arg);
        match command {
            "sample" => {
                let params: PluginUiSamplingParams = parse_param(command, &args, 0, "params")?;
                let result = self.service.sample(params).await?;
                to_wire(&result)
            }
            "cancelSampling" => {
                let params: PluginUiCancelSamplingParams =
                    parse_param(command, &args, 0, "params")?;
                let result = self.service.cancel_sampling(&params).await?;
                to_wire(&result)
            }
            other => Err(method_not_found(other)),
        }
    }
}

impl<C: Send + Sync + 'static> ServerChannel<C> for PluginUiSamplingChannel {
    fn call<'a>(
        &'a self,
        _ctx: Arc<C>,
        command: &'a str,
        arg: Value,
        _cancellation_token: CancellationToken,
    ) -> BoxFuture<'a, Result<Value, Error>> {
        Box::pin(async move { self.dispatch(command, &arg).await })
    }

    fn listen(
        &self,
        _ctx: Arc<C>,
        event: &str,
        _arg: Value,
        _listener: EventListener,
    ) -> Result<Subscription, Error> {
        Err(event_not_found(event))
    }
}

pub fn register_plugin_ui_sampling_channel<C: Send + Sync + 'static>(
    server: &ChannelServer<C>,
    service: Arc<PluginUiSamplingService>,
) {
    server.register_channel(
        PluginUiSamplingChannel::channel_name(),
        Arc::new(PluginUiSamplingChannel::new(service)),
    );
}

// ── plugin-ui-app-tools ──────────────────────────────────────────────────────

pub struct PluginUiAppToolsChannel {
    service: Arc<PluginUiAppToolsService>,
}

impl PluginUiAppToolsChannel {
    pub fn new(service: Arc<PluginUiAppToolsService>) -> Self {
        Self { service }
    }

    pub fn channel_name() -> &'static str {
        service_channels::PLUGIN_UI_APP_TOOLS
    }

    async fn dispatch(&self, command: &str, arg: &Value) -> Result<Value, Error> {
        let args = args_from_value(arg);
        match command {
            "registerAppTools" => {
                let params: PluginUiRegisterAppToolsParams =
                    parse_param(command, &args, 0, "params")?;
                let result = self.service.register_app_tools(params)?;
                to_wire(&result)
            }
            "unregisterAppTools" => {
                let params: PluginUiAppToolInstanceParams =
                    parse_param(command, &args, 0, "params")?;
                let result = self.service.unregister_app_tools(params)?;
                to_wire(&result)
            }
            "claimAppToolCall" => {
                let params: PluginUiAppToolCallParams = parse_param(command, &args, 0, "params")?;
                let result = self.service.claim_app_tool_call(params)?;
                to_wire(&result)
            }
            "resolveAppToolCall" => {
                let params: PluginUiResolveAppToolCallParams =
                    parse_param(command, &args, 0, "params")?;
                let result = self.service.resolve_app_tool_call(params)?;
                to_wire(&result)
            }
            other => Err(method_not_found(other)),
        }
    }
}

impl<C: Send + Sync + 'static> ServerChannel<C> for PluginUiAppToolsChannel {
    fn call<'a>(
        &'a self,
        _ctx: Arc<C>,
        command: &'a str,
        arg: Value,
        _cancellation_token: CancellationToken,
    ) -> BoxFuture<'a, Result<Value, Error>> {
        Box::pin(async move { self.dispatch(command, &arg).await })
    }

    fn listen(
        &self,
        _ctx: Arc<C>,
        event: &str,
        _arg: Value,
        _listener: EventListener,
    ) -> Result<Subscription, Error> {
        Err(event_not_found(event))
    }
}

pub fn register_plugin_ui_app_tools_channel<C: Send + Sync + 'static>(
    server: &ChannelServer<C>,
    service: Arc<PluginUiAppToolsService>,
) {
    server.register_channel(
        PluginUiAppToolsChannel::channel_name(),
        Arc::new(PluginUiAppToolsChannel::new(service)),
    );
}

// ── gen-ui ───────────────────────────────────────────────────────────────────

pub struct GenUiChannel {
    service: Arc<GenUiService>,
}

impl GenUiChannel {
    pub fn new(service: Arc<GenUiService>) -> Self {
        Self { service }
    }

    pub fn channel_name() -> &'static str {
        GEN_UI_CHANNEL
    }

    async fn dispatch(&self, command: &str, arg: &Value) -> Result<Value, Error> {
        let args = args_from_value(arg);
        match command {
            "readDocument" => {
                let target: GenUiStateTarget = parse_param(command, &args, 0, "target")?;
                let document = self.service.read_document(&target)?;
                to_wire(&document)
            }
            "prepareSandbox" => {
                let params: GenUiPrepareParams = parse_param(command, &args, 0, "input")?;
                let handle = self.service.prepare_sandbox(params).await?;
                to_wire(&handle)
            }
            "getState" => {
                let target: GenUiStateTarget = parse_param(command, &args, 0, "target")?;
                match self.service.get_state(&target)? {
                    Some(state) => to_wire(&state),
                    None => Ok(Value::Null),
                }
            }
            "setState" => {
                let input: GenUiSetStateParams = parse_param(command, &args, 0, "input")?;
                self.service.set_state(&input.target, &input.state)?;
                Ok(void_result())
            }
            "listState" => {
                let scope: GenUiScope = parse_param(command, &args, 0, "scope")?;
                let entries = self.service.list_state(&scope)?;
                to_wire(&entries)
            }
            other => Err(method_not_found(other)),
        }
    }
}

impl<C: Send + Sync + 'static> ServerChannel<C> for GenUiChannel {
    fn call<'a>(
        &'a self,
        _ctx: Arc<C>,
        command: &'a str,
        arg: Value,
        _cancellation_token: CancellationToken,
    ) -> BoxFuture<'a, Result<Value, Error>> {
        Box::pin(async move { self.dispatch(command, &arg).await })
    }

    fn listen(
        &self,
        _ctx: Arc<C>,
        event: &str,
        _arg: Value,
        listener: EventListener,
    ) -> Result<Subscription, Error> {
        if event != "onStateChanged" {
            return Err(event_not_found(event));
        }
        self.service.subscribe_state_changed_listener(listener)
    }
}

pub fn register_gen_ui_channel<C: Send + Sync + 'static>(
    server: &ChannelServer<C>,
    service: Arc<GenUiService>,
) {
    server.register_channel(
        GenUiChannel::channel_name(),
        Arc::new(GenUiChannel::new(service)),
    );
}

// ── Register all / channel list ──────────────────────────────────────────────

/// Registers all four plugin UI channels on `server`.
pub fn register_all<C: Send + Sync + 'static>(
    server: &ChannelServer<C>,
    bridge_service: Arc<PluginUiBridgeService>,
    sampling_service: Arc<PluginUiSamplingService>,
    app_tools_service: Arc<PluginUiAppToolsService>,
    gen_ui_service: Arc<GenUiService>,
) {
    register_plugin_ui_bridge_channel(server, bridge_service);
    register_plugin_ui_sampling_channel(server, sampling_service);
    register_plugin_ui_app_tools_channel(server, app_tools_service);
    register_gen_ui_channel(server, gen_ui_service);
}

/// Channel names implemented by this crate, resolved from the shared
/// `SERVICE_CHANNELS` constants where available (`gen-ui` is a literal).
pub fn implemented_channel_names() -> [&'static str; 4] {
    [
        PluginUiBridgeChannel::channel_name(),
        PluginUiSamplingChannel::channel_name(),
        PluginUiAppToolsChannel::channel_name(),
        GenUiChannel::channel_name(),
    ]
}
