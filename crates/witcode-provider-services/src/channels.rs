//! `witcode-rpc` channel handlers for `provider-settings`, `model-selection`,
//! `provider-provisioning-target` and `provider-provisioning-status`.
//!
//! The dispatch convention mirrors upstream `ProxyChannel.fromService`: the wire
//! argument of a `call` is a positional argument array, results are JSON values,
//! unknown methods return `Method not found: <command>` and unknown events
//! return `Event not found: <event>` (never a silent success).

use std::sync::Arc;

use serde_json::Value as Json;
use witcode_rpc::{
    BoxFuture, CancellationToken, ChannelServer, Error, EventListener, ServerChannel, Subscription,
    Value,
};
use witcode_shared::SERVICE_CHANNELS;

use crate::json_config::{parse_model_config_sparse, parse_provider_config_sparse};
use crate::model_selection::ModelSelectionService;
use crate::provider_settings::{
    parse_connectivity_input, parse_create_provider_input, parse_provider_rule_metadata,
    parse_resolve_model_config_input, parse_save_personal_model_draft_input,
    ProviderSettingsService,
};
use crate::provisioning_status::ProviderProvisioningStatusService;
use crate::provisioning_target::ProviderProvisioningTargetService;
use crate::wire::{
    args_from_value, event_not_found, json_result, method_not_found, optional_arg,
    optional_json_arg, required_arg, string_arg, string_array_arg, value_to_json,
};

/// Methods dispatched by `ProviderSettingsChannel`.
pub const PROVIDER_SETTINGS_METHODS: &[&str] = &[
    "getView",
    "refresh",
    "createPersonalProvider",
    "resolveModelConfig",
    "savePersonalProviderOverlay",
    "deletePersonalProvider",
    "reorderPersonalProviders",
    "reorderPersonalModels",
    "addPersonalModel",
    "renamePersonalModel",
    "deletePersonalModel",
    "savePersonalModelDraft",
    "setPersonalModelEnabled",
    "testModelConnectivity",
];
/// Events dispatched by `ProviderSettingsChannel`.
pub const PROVIDER_SETTINGS_EVENTS: &[&str] = &["onDidChange"];
/// Methods dispatched by `ModelSelectionChannel`.
pub const MODEL_SELECTION_METHODS: &[&str] = &["getView"];
/// Events dispatched by `ModelSelectionChannel`.
pub const MODEL_SELECTION_EVENTS: &[&str] = &["onDidChange"];
/// Methods dispatched by `ProviderProvisioningTargetChannel`.
pub const PROVIDER_PROVISIONING_TARGET_METHODS: &[&str] = &["apply"];
/// Methods dispatched by `ProviderProvisioningStatusChannel`.
pub const PROVIDER_PROVISIONING_STATUS_METHODS: &[&str] = &["getStatus", "retry"];

fn shared_channel_name(key: &str) -> &'static str {
    SERVICE_CHANNELS
        .iter()
        .find(|(candidate, _)| *candidate == key)
        .map(|(_, name)| *name)
        .expect("witcode-shared SERVICE_CHANNELS must contain the WitCode v4.2 service key")
}

fn channel_name_provider_settings() -> &'static str {
    shared_channel_name("ProviderSettings")
}

fn channel_name_model_selection() -> &'static str {
    shared_channel_name("ModelSelection")
}

fn channel_name_provider_provisioning_target() -> &'static str {
    shared_channel_name("ProviderProvisioningTarget")
}

fn channel_name_provider_provisioning_status() -> &'static str {
    shared_channel_name("ProviderProvisioningStatus")
}

fn map_service_error(message: String) -> Error {
    Error::new(message)
}

fn required_json_arg(args: &[&Value], index: usize, name: &str) -> Result<Json, Error> {
    let value = required_arg(args, index, name)?;
    Ok(value_to_json(value))
}

// ── provider-settings ────────────────────────────────────────────────────────

pub struct ProviderSettingsChannel {
    service: Arc<ProviderSettingsService>,
}

impl ProviderSettingsChannel {
    pub fn new(service: Arc<ProviderSettingsService>) -> Self {
        Self { service }
    }

    pub fn channel_name() -> &'static str {
        channel_name_provider_settings()
    }

    async fn dispatch(&self, command: &str, arg: &Value) -> Result<Value, Error> {
        let args = args_from_value(arg);
        match command {
            "getView" => self
                .service
                .get_view()
                .await
                .map(json_result)
                .map_err(map_service_error),
            "refresh" => {
                let reason = string_arg(required_arg(&args, 0, "reason")?, "reason")?;
                self.service
                    .refresh(&reason)
                    .await
                    .map(json_result)
                    .map_err(map_service_error)
            }
            "createPersonalProvider" => {
                let input = optional_json_arg(&args, 0);
                let parsed = parse_create_provider_input(input.as_ref()).map_err(Error::new)?;
                self.service
                    .create_personal_provider(parsed)
                    .await
                    .map(json_result)
                    .map_err(map_service_error)
            }
            "resolveModelConfig" => {
                let input = required_json_arg(&args, 0, "input")?;
                let parsed = parse_resolve_model_config_input(&input).map_err(Error::new)?;
                self.service
                    .resolve_model_config(parsed)
                    .await
                    .map(json_result)
                    .map_err(map_service_error)
            }
            "savePersonalProviderOverlay" => {
                let provider_id = string_arg(required_arg(&args, 0, "providerId")?, "providerId")?;
                let config_json = required_json_arg(&args, 1, "config")?;
                let config = parse_provider_config_sparse(&config_json).map_err(Error::new)?;
                let metadata_json = optional_json_arg(&args, 2);
                let metadata =
                    parse_provider_rule_metadata(metadata_json.as_ref()).map_err(Error::new)?;
                self.service
                    .save_personal_provider_overlay(&provider_id, config, metadata)
                    .await
                    .map(json_result)
                    .map_err(map_service_error)
            }
            "deletePersonalProvider" => {
                let provider_id = string_arg(required_arg(&args, 0, "providerId")?, "providerId")?;
                self.service
                    .delete_personal_provider(&provider_id)
                    .await
                    .map(json_result)
                    .map_err(map_service_error)
            }
            "reorderPersonalProviders" => {
                let provider_ids =
                    string_array_arg(required_arg(&args, 0, "providerIds")?, "providerIds")?;
                self.service
                    .reorder_personal_providers(&provider_ids)
                    .await
                    .map(json_result)
                    .map_err(map_service_error)
            }
            "reorderPersonalModels" => {
                let provider_id = string_arg(required_arg(&args, 0, "providerId")?, "providerId")?;
                let model_ids = string_array_arg(required_arg(&args, 1, "modelIds")?, "modelIds")?;
                self.service
                    .reorder_personal_models(&provider_id, &model_ids)
                    .await
                    .map(json_result)
                    .map_err(map_service_error)
            }
            "addPersonalModel" => {
                let provider_id = string_arg(required_arg(&args, 0, "providerId")?, "providerId")?;
                let model_id = string_arg(required_arg(&args, 1, "modelId")?, "modelId")?;
                let config_json = required_json_arg(&args, 2, "config")?;
                let config = parse_model_config_sparse(&config_json).map_err(Error::new)?;
                let use_recommended_config = match optional_arg(&args, 3) {
                    None | Some(Value::Null) | Some(Value::Undefined) => None,
                    Some(Value::Bool(value)) => Some(*value),
                    Some(_) => return Err(Error::new("useRecommendedConfig must be a boolean")),
                };
                self.service
                    .add_personal_model(&provider_id, &model_id, config, use_recommended_config)
                    .await
                    .map(json_result)
                    .map_err(map_service_error)
            }
            "renamePersonalModel" => {
                let provider_id = string_arg(required_arg(&args, 0, "providerId")?, "providerId")?;
                let current_model_id =
                    string_arg(required_arg(&args, 1, "currentModelId")?, "currentModelId")?;
                let next_model_id =
                    string_arg(required_arg(&args, 2, "nextModelId")?, "nextModelId")?;
                self.service
                    .rename_personal_model(&provider_id, &current_model_id, &next_model_id)
                    .await
                    .map(json_result)
                    .map_err(map_service_error)
            }
            "deletePersonalModel" => {
                let provider_id = string_arg(required_arg(&args, 0, "providerId")?, "providerId")?;
                let model_id = string_arg(required_arg(&args, 1, "modelId")?, "modelId")?;
                self.service
                    .delete_personal_model(&provider_id, &model_id)
                    .await
                    .map(json_result)
                    .map_err(map_service_error)
            }
            "savePersonalModelDraft" => {
                let input = required_json_arg(&args, 0, "input")?;
                let parsed = parse_save_personal_model_draft_input(&input).map_err(Error::new)?;
                self.service
                    .save_personal_model_draft(parsed)
                    .await
                    .map(json_result)
                    .map_err(map_service_error)
            }
            "setPersonalModelEnabled" => {
                let provider_id = string_arg(required_arg(&args, 0, "providerId")?, "providerId")?;
                let model_id = string_arg(required_arg(&args, 1, "modelId")?, "modelId")?;
                let enabled = match optional_arg(&args, 2) {
                    Some(Value::Bool(value)) => *value,
                    _ => return Err(Error::new("Model enabled 必须是 boolean")),
                };
                self.service
                    .set_personal_model_enabled(&provider_id, &model_id, enabled)
                    .await
                    .map(json_result)
                    .map_err(map_service_error)
            }
            "testModelConnectivity" => {
                let input = required_json_arg(&args, 0, "input")?;
                let parsed = parse_connectivity_input(&input).map_err(Error::new)?;
                self.service
                    .test_model_connectivity(parsed)
                    .await
                    .map(json_result)
                    .map_err(map_service_error)
            }
            other => Err(method_not_found(other)),
        }
    }

    fn subscribe(&self, event: &str, listener: EventListener) -> Result<Subscription, Error> {
        if event != "onDidChange" {
            return Err(event_not_found(event));
        }
        let id = self.service.subscribe_view(Arc::new(move |view| {
            listener(json_result(view));
        }));
        let service = Arc::clone(&self.service);
        Ok(Subscription::new(move || {
            service.unsubscribe_view(id);
        }))
    }
}

impl<C: Send + Sync + 'static> ServerChannel<C> for ProviderSettingsChannel {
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
        self.subscribe(event, listener)
    }
}

// ── model-selection ──────────────────────────────────────────────────────────

pub struct ModelSelectionChannel {
    service: Arc<ModelSelectionService>,
}

impl ModelSelectionChannel {
    pub fn new(service: Arc<ModelSelectionService>) -> Self {
        Self { service }
    }

    pub fn channel_name() -> &'static str {
        channel_name_model_selection()
    }

    async fn dispatch(&self, command: &str, arg: &Value) -> Result<Value, Error> {
        let args = args_from_value(arg);
        match command {
            "getView" => {
                let input = optional_json_arg(&args, 0);
                self.service
                    .get_view(input)
                    .await
                    .map(json_result)
                    .map_err(map_service_error)
            }
            other => Err(method_not_found(other)),
        }
    }

    fn subscribe(&self, event: &str, listener: EventListener) -> Result<Subscription, Error> {
        if event != "onDidChange" {
            return Err(event_not_found(event));
        }
        let id = self.service.subscribe(Arc::new(move |view| {
            listener(json_result(view));
        }));
        let service = Arc::clone(&self.service);
        Ok(Subscription::new(move || {
            service.unsubscribe(id);
        }))
    }
}

impl<C: Send + Sync + 'static> ServerChannel<C> for ModelSelectionChannel {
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
        self.subscribe(event, listener)
    }
}

// ── provider-provisioning-target ─────────────────────────────────────────────

pub struct ProviderProvisioningTargetChannel {
    service: Arc<ProviderProvisioningTargetService>,
}

impl ProviderProvisioningTargetChannel {
    pub fn new(service: Arc<ProviderProvisioningTargetService>) -> Self {
        Self { service }
    }

    pub fn channel_name() -> &'static str {
        channel_name_provider_provisioning_target()
    }

    async fn dispatch(&self, command: &str, arg: &Value) -> Result<Value, Error> {
        let args = args_from_value(arg);
        match command {
            "apply" => {
                let input = required_json_arg(&args, 0, "input")?;
                self.service
                    .apply(&input)
                    .await
                    .map(json_result)
                    .map_err(map_service_error)
            }
            other => Err(method_not_found(other)),
        }
    }
}

impl<C: Send + Sync + 'static> ServerChannel<C> for ProviderProvisioningTargetChannel {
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

// ── provider-provisioning-status ─────────────────────────────────────────────

pub struct ProviderProvisioningStatusChannel {
    service: Arc<ProviderProvisioningStatusService>,
}

impl ProviderProvisioningStatusChannel {
    pub fn new(service: Arc<ProviderProvisioningStatusService>) -> Self {
        Self { service }
    }

    pub fn channel_name() -> &'static str {
        channel_name_provider_provisioning_status()
    }

    async fn dispatch(&self, command: &str, arg: &Value) -> Result<Value, Error> {
        let args = args_from_value(arg);
        match command {
            "getStatus" => {
                let params = required_json_arg(&args, 0, "params")?;
                self.service
                    .get_status(&params)
                    .await
                    .map(json_result)
                    .map_err(Error::new)
            }
            "retry" => {
                let params = required_json_arg(&args, 0, "params")?;
                self.service
                    .retry(&params)
                    .await
                    .map(json_result)
                    .map_err(Error::new)
            }
            other => Err(method_not_found(other)),
        }
    }
}

impl<C: Send + Sync + 'static> ServerChannel<C> for ProviderProvisioningStatusChannel {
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

// ── Registration helpers ─────────────────────────────────────────────────────

/// Services registered by [`register_all`].
pub struct ProviderChannelServices {
    pub provider_settings: Arc<ProviderSettingsService>,
    pub model_selection: Arc<ModelSelectionService>,
    pub provisioning_target: Arc<ProviderProvisioningTargetService>,
    pub provisioning_status: Arc<ProviderProvisioningStatusService>,
}

impl ProviderChannelServices {
    pub fn new(
        provider_settings: Arc<ProviderSettingsService>,
        model_selection: Arc<ModelSelectionService>,
        provisioning_target: Arc<ProviderProvisioningTargetService>,
        provisioning_status: Arc<ProviderProvisioningStatusService>,
    ) -> Self {
        Self {
            provider_settings,
            model_selection,
            provisioning_target,
            provisioning_status,
        }
    }
}

pub fn register_provider_settings_channel<C: Send + Sync + 'static>(
    server: &ChannelServer<C>,
    service: Arc<ProviderSettingsService>,
) {
    server.register_channel(
        channel_name_provider_settings(),
        Arc::new(ProviderSettingsChannel::new(service)),
    );
}

pub fn register_model_selection_channel<C: Send + Sync + 'static>(
    server: &ChannelServer<C>,
    service: Arc<ModelSelectionService>,
) {
    server.register_channel(
        channel_name_model_selection(),
        Arc::new(ModelSelectionChannel::new(service)),
    );
}

pub fn register_provider_provisioning_target_channel<C: Send + Sync + 'static>(
    server: &ChannelServer<C>,
    service: Arc<ProviderProvisioningTargetService>,
) {
    server.register_channel(
        channel_name_provider_provisioning_target(),
        Arc::new(ProviderProvisioningTargetChannel::new(service)),
    );
}

pub fn register_provider_provisioning_status_channel<C: Send + Sync + 'static>(
    server: &ChannelServer<C>,
    service: Arc<ProviderProvisioningStatusService>,
) {
    server.register_channel(
        channel_name_provider_provisioning_status(),
        Arc::new(ProviderProvisioningStatusChannel::new(service)),
    );
}

/// Registers all four provider service channels on `server`.
pub fn register_all<C: Send + Sync + 'static>(
    server: &ChannelServer<C>,
    services: &ProviderChannelServices,
) {
    register_provider_settings_channel(server, Arc::clone(&services.provider_settings));
    register_model_selection_channel(server, Arc::clone(&services.model_selection));
    register_provider_provisioning_target_channel(
        server,
        Arc::clone(&services.provisioning_target),
    );
    register_provider_provisioning_status_channel(
        server,
        Arc::clone(&services.provisioning_status),
    );
}

/// Channel names implemented by this crate.
pub fn implemented_channel_names() -> [&'static str; 4] {
    [
        channel_name_provider_settings(),
        channel_name_model_selection(),
        channel_name_provider_provisioning_target(),
        channel_name_provider_provisioning_status(),
    ]
}
