//! `extension-grants` service: 7 methods plus `onDynamicGrants` and `onDynamicGrantRequests`.

use std::sync::Arc;

use serde_json::{Map, Value as Json};
use witcode_rpc::{Error, EventListener, Subscription, Value};
use witcode_storage::paths::WitcodePaths;

use crate::extension_runtime::{ExtFailure, ExtensionOptions, ExtensionRuntime};
use crate::wire::{
    event_not_found, input_object, json_result, method_not_found, plain_error, void_result,
};

pub const GRANTS_EVENT: &str = "onDynamicGrants";
pub const GRANT_REQUESTS_EVENT: &str = "onDynamicGrantRequests";

pub struct ExtensionGrantsService {
    runtime: Arc<ExtensionRuntime>,
}

fn reject_unknown(map: &Map<String, Json>, allowed: &[&str], what: &str) -> Result<(), String> {
    if let Some(field) = map
        .keys()
        .find(|candidate| !allowed.contains(&candidate.as_str()))
    {
        return Err(format!("{what}: unknown field: {field}"));
    }
    Ok(())
}

fn plugin_id_param(map: &Map<String, Json>, what: &str) -> Result<String, Error> {
    match map.get("pluginId") {
        Some(Json::String(text)) if !text.is_empty() => Ok(text.clone()),
        _ => Err(plain_error(format!(
            "{what}.pluginId must be a non-empty string"
        ))),
    }
}

fn bool_param(map: &Map<String, Json>, key: &str, what: &str) -> Result<bool, Error> {
    match map.get(key) {
        Some(Json::Bool(flag)) => Ok(*flag),
        _ => Err(plain_error(format!("{what}.{key} must be a boolean"))),
    }
}

impl ExtensionGrantsService {
    pub fn new(paths: WitcodePaths) -> Self {
        Self::with_options(ExtensionOptions::new(paths))
    }

    pub fn with_options(options: ExtensionOptions) -> Self {
        Self {
            runtime: ExtensionRuntime::new(options),
        }
    }

    pub fn from_runtime(runtime: Arc<ExtensionRuntime>) -> Self {
        Self { runtime }
    }

    pub fn runtime(&self) -> Arc<ExtensionRuntime> {
        Arc::clone(&self.runtime)
    }

    pub fn listen(
        &self,
        event: &str,
        _arg: &Value,
        listener: EventListener,
    ) -> Result<Subscription, Error> {
        match event {
            GRANTS_EVENT => Ok(self.runtime.subscribe_grants(listener)),
            GRANT_REQUESTS_EVENT => Ok(self.runtime.subscribe_grant_requests(listener)),
            other => Err(event_not_found(other)),
        }
    }

    pub async fn dispatch(&self, command: &str, arg: &Value) -> Result<Value, Error> {
        let params = input_object(arg, command)?;
        match command {
            "grant" => self.grant(&params).map(|()| void_result()),
            "revoke" => self.revoke(&params).map(|()| void_result()),
            "describeEnable" => self.describe_enable(&params).map(json_result),
            "getRecentActions" => self.get_recent_actions(&params).map(json_result),
            "decideActivation" => self.decide_activation(&params).map(|()| void_result()),
            "setNotificationsEnabled" => self
                .set_notifications_enabled(&params)
                .map(|()| void_result()),
            "ackGrantRequest" => self.ack_grant_request(&params).map(|()| void_result()),
            other => Err(method_not_found(other)),
        }
    }

    pub fn grant(&self, params: &Map<String, Json>) -> Result<(), Error> {
        let what = "grant";
        reject_unknown(params, &["pluginId", "grants"], what).map_err(plain_error)?;
        let plugin_id = plugin_id_param(params, what)?;
        let grants = match params.get("grants") {
            Some(Json::Array(items)) => {
                let mut out = Vec::with_capacity(items.len());
                for item in items {
                    match item {
                        Json::String(grant) => out.push(grant.clone()),
                        _ => return Err(plain_error("grant.grants must be an array of strings")),
                    }
                }
                out
            }
            _ => return Err(plain_error("grant.grants must be an array of strings")),
        };
        self.runtime
            .grant(&plugin_id, &grants)
            .map_err(ExtFailure::into_rpc)
    }

    pub fn revoke(&self, params: &Map<String, Json>) -> Result<(), Error> {
        let what = "revoke";
        reject_unknown(params, &["pluginId"], what).map_err(plain_error)?;
        let plugin_id = plugin_id_param(params, what)?;
        self.runtime
            .revoke(&plugin_id)
            .map_err(ExtFailure::into_rpc)
    }

    pub fn describe_enable(&self, params: &Map<String, Json>) -> Result<Json, Error> {
        let what = "describeEnable";
        reject_unknown(params, &["pluginId"], what).map_err(plain_error)?;
        let plugin_id = plugin_id_param(params, what)?;
        Ok(self.runtime.describe_enable(&plugin_id))
    }

    pub fn get_recent_actions(&self, params: &Map<String, Json>) -> Result<Json, Error> {
        let what = "getRecentActions";
        reject_unknown(params, &["pluginId", "limit"], what).map_err(plain_error)?;
        let plugin_id = plugin_id_param(params, what)?;
        let limit = match params.get("limit") {
            None | Some(Json::Null) => 20usize,
            Some(Json::Number(number)) => match number.as_u64() {
                Some(value) if (1..=50).contains(&value) => value as usize,
                _ => {
                    return Err(plain_error(
                        "getRecentActions.limit must be between 1 and 50",
                    ))
                }
            },
            _ => {
                return Err(plain_error(
                    "getRecentActions.limit must be between 1 and 50",
                ))
            }
        };
        let entries = self.runtime.get_recent_actions(&plugin_id, limit);
        Ok(serde_json::json!({ "entries": entries }))
    }

    pub fn decide_activation(&self, params: &Map<String, Json>) -> Result<(), Error> {
        let what = "decideActivation";
        reject_unknown(params, &["pluginId", "allow"], what).map_err(plain_error)?;
        let plugin_id = plugin_id_param(params, what)?;
        let allow = bool_param(params, "allow", what)?;
        self.runtime
            .decide_activation(&plugin_id, allow)
            .map_err(ExtFailure::into_rpc)
    }

    pub fn set_notifications_enabled(&self, params: &Map<String, Json>) -> Result<(), Error> {
        let what = "setNotificationsEnabled";
        reject_unknown(params, &["pluginId", "enabled"], what).map_err(plain_error)?;
        let plugin_id = plugin_id_param(params, what)?;
        let enabled = bool_param(params, "enabled", what)?;
        self.runtime
            .set_notifications_enabled(&plugin_id, enabled)
            .map_err(ExtFailure::into_rpc)
    }

    pub fn ack_grant_request(&self, params: &Map<String, Json>) -> Result<(), Error> {
        let what = "ackGrantRequest";
        reject_unknown(params, &["requestId", "ok", "error"], what).map_err(plain_error)?;
        let request_id = match params.get("requestId") {
            Some(Json::String(text)) if !text.is_empty() => text.clone(),
            _ => {
                return Err(plain_error(
                    "ackGrantRequest.requestId must be a non-empty string",
                ))
            }
        };
        let ok = bool_param(params, "ok", what)?;
        let error = match params.get("error") {
            None | Some(Json::Null) => None,
            Some(Json::String(text)) => Some(text.clone()),
            Some(_) => return Err(plain_error("ackGrantRequest.error must be a string")),
        };
        self.runtime
            .ack_grant_request(&request_id, ok, error.as_deref());
        Ok(())
    }

    /// Relay API used by the capability gateway: ask the window for consent.
    pub async fn request_grant(&self, plugin_id: &str) -> Result<Vec<String>, ExtFailure> {
        self.runtime.request_grant(plugin_id).await
    }
}

/// Bundles the three extension-family services sharing one runtime and event bus.
pub struct ExtensionServices {
    pub runtime: Arc<ExtensionRuntime>,
    pub extensions: Arc<crate::extensions::ExtensionsService>,
    pub views: Arc<crate::extension_views::ExtensionViewsService>,
    pub grants: Arc<ExtensionGrantsService>,
}

impl ExtensionServices {
    pub fn new(paths: WitcodePaths) -> Self {
        Self::with_options(ExtensionOptions::new(paths))
    }

    pub fn with_options(options: ExtensionOptions) -> Self {
        let runtime = ExtensionRuntime::new(options);
        Self {
            extensions: Arc::new(crate::extensions::ExtensionsService::from_runtime(
                Arc::clone(&runtime),
            )),
            views: Arc::new(crate::extension_views::ExtensionViewsService::from_runtime(
                Arc::clone(&runtime),
            )),
            grants: Arc::new(ExtensionGrantsService::from_runtime(Arc::clone(&runtime))),
            runtime,
        }
    }

    pub fn from_runtime(runtime: Arc<ExtensionRuntime>) -> Self {
        Self {
            extensions: Arc::new(crate::extensions::ExtensionsService::from_runtime(
                Arc::clone(&runtime),
            )),
            views: Arc::new(crate::extension_views::ExtensionViewsService::from_runtime(
                Arc::clone(&runtime),
            )),
            grants: Arc::new(ExtensionGrantsService::from_runtime(Arc::clone(&runtime))),
            runtime,
        }
    }
}
