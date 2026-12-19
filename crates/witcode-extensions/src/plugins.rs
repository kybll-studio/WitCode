//! Legacy `plugins` service (7 methods, no events).
//!
//! Upstream retired this channel to a capability stub; per the native Rust service plan this
//! implementation keeps the legacy wire contract but executes real local plugin operations by
//! sharing the same `PluginStore` as `plugin-management`.

use std::sync::Arc;

use serde_json::{json, Map, Value as Json};
use witcode_rpc::{Error, Value};
use witcode_storage::paths::WitcodePaths;

use crate::plugin_marketplace::{self, MarketplaceHttp};
use crate::plugin_store::{PluginMetadata, PluginStore};
use crate::wire::{
    event_not_found, input_object, json_result, method_not_found, opt_str, plain_error, req_str,
    void_result,
};

/// Options for [`PluginsService`].
#[derive(Debug, Clone)]
pub struct PluginsOptions {
    pub paths: WitcodePaths,
    pub http_base_url: Option<String>,
    pub http_timeout_ms: u64,
}

impl PluginsOptions {
    pub fn new(paths: WitcodePaths) -> Self {
        Self {
            paths,
            http_base_url: None,
            http_timeout_ms: 15_000,
        }
    }
}

pub struct PluginsService {
    store: Arc<PluginStore>,
    http: MarketplaceHttp,
}

fn workspace_from(params: &Map<String, Json>, store: &PluginStore) -> Result<String, Error> {
    match opt_str(params, "workspacePath", "plugins")? {
        Some(workspace) if !workspace.trim().is_empty() => Ok(workspace),
        _ => Ok(store.paths().data_base_dir().to_string_lossy().into_owned()),
    }
}

fn first_error_diagnostic(result: &Json) -> Option<String> {
    result
        .get("diagnostics")
        .and_then(Json::as_array)
        .and_then(|diagnostics| {
            diagnostics
                .iter()
                .find(|diag| diag.get("severity").and_then(Json::as_str) == Some("error"))
                .and_then(|diag| diag.get("message").and_then(Json::as_str))
                .map(ToOwned::to_owned)
        })
}

impl PluginsService {
    pub fn new(paths: WitcodePaths) -> Self {
        Self::with_options(PluginsOptions::new(paths))
    }

    pub fn with_options(options: PluginsOptions) -> Self {
        let http = MarketplaceHttp::new_for_paths(
            options.http_base_url,
            options.http_timeout_ms,
            &options.paths,
        );
        Self {
            store: Arc::new(PluginStore::new(options.paths)),
            http,
        }
    }

    pub fn from_store(store: Arc<PluginStore>, http_base_url: Option<String>) -> Self {
        let http = MarketplaceHttp::new_for_paths(http_base_url, 15_000, store.paths());
        Self { store, http }
    }

    pub fn store(&self) -> Arc<PluginStore> {
        Arc::clone(&self.store)
    }

    /// Returns a static table friendly view of all discovered plugins.
    pub fn list_plugin_metadata(
        &self,
        workspace: &str,
        config_scope: Option<&str>,
    ) -> Result<Vec<PluginMetadata>, Error> {
        self.store
            .list_plugins(workspace, config_scope)
            .map(|outcome| outcome.plugins)
            .map_err(plain_error)
    }

    pub async fn dispatch(&self, command: &str, arg: &Value) -> Result<Value, Error> {
        let params = input_object(arg, command)?;
        match command {
            "getOverview" => self.get_overview(&params).await.map(json_result),
            "addMarketplace" => {
                let workspace = workspace_from(&params, &self.store)?;
                let source = req_str(&params, "source", command)?;
                let _ = workspace;
                plugin_marketplace::add_marketplace(&self.store, &self.http, &source, false)
                    .await
                    .map_err(plain_error)?;
                Ok(void_result())
            }
            "removeMarketplace" => {
                let marketplace = req_str(&params, "marketplace", command)?;
                plugin_marketplace::remove_marketplace(&self.store, &marketplace)
                    .map_err(plain_error)?;
                Ok(void_result())
            }
            "updateMarketplace" => {
                let marketplace = opt_str(&params, "marketplace", command)?;
                let (summaries, diagnostics) = plugin_marketplace::update_marketplaces(
                    &self.store,
                    &self.http,
                    marketplace.as_deref(),
                    &|_| {},
                )
                .await
                .map_err(plain_error)?;
                if let Some(error) = diagnostics
                    .iter()
                    .find(|diag| diag.get("severity").and_then(Json::as_str) == Some("error"))
                {
                    if let Some(message) = error.get("message").and_then(Json::as_str) {
                        return Err(plain_error(message.to_owned()));
                    }
                }
                Ok(json_result(json!({
                    "marketplaces": summaries,
                    "diagnostics": diagnostics,
                })))
            }
            "installPlugin" => {
                let workspace = workspace_from(&params, &self.store)?;
                let plugin_name = req_str(&params, "pluginName", command)?;
                let marketplace = req_str(&params, "marketplace", command)?;
                let result = plugin_marketplace::install_plugin(
                    &self.store,
                    &self.http,
                    &workspace,
                    &marketplace,
                    &plugin_name,
                    false,
                    &|_| {},
                )
                .await;
                if let Some(message) = first_error_diagnostic(&result) {
                    return Err(plain_error(message));
                }
                Ok(void_result())
            }
            "uninstallPlugin" => {
                let workspace = workspace_from(&params, &self.store)?;
                let plugin_name = req_str(&params, "pluginName", command)?;
                let marketplace = req_str(&params, "marketplace", command)?;
                let plugin_id = format!("{plugin_name}@{marketplace}");
                plugin_marketplace::uninstall_plugin(
                    &self.store,
                    &workspace,
                    &plugin_id,
                    true,
                    false,
                )
                .map_err(plain_error)?;
                Ok(void_result())
            }
            "setPluginEnabled" => {
                let workspace = workspace_from(&params, &self.store)?;
                let plugin_name = req_str(&params, "pluginName", command)?;
                let marketplace = req_str(&params, "marketplace", command)?;
                let enabled = match params.get("enabled") {
                    Some(Json::Bool(value)) => *value,
                    _ => return Err(plain_error("plugins: field 'enabled' must be a boolean")),
                };
                let plugin_id = format!("{plugin_name}@{marketplace}");
                let outcome = self
                    .store
                    .list_plugins(&workspace, None)
                    .map_err(plain_error)?;
                let plugin = PluginStore::resolve_plugin_selector(&outcome.plugins, &plugin_id)
                    .map_err(plain_error)?;
                let target_scope = match opt_str(&params, "scope", command)?.as_deref() {
                    Some("workspace") => "workspace",
                    _ => match opt_str(&params, "nativeScope", command)?.as_deref() {
                        Some("project") | Some("local") => "workspace",
                        _ => "user",
                    },
                };
                self.store
                    .set_plugin_enabled_in_config(&workspace, target_scope, &plugin.id, enabled)
                    .map_err(plain_error)?;
                Ok(void_result())
            }
            other => Err(method_not_found(other)),
        }
    }

    pub fn listen(
        &self,
        event: &str,
        _arg: &Value,
        _listener: witcode_rpc::EventListener,
    ) -> Result<witcode_rpc::Subscription, Error> {
        Err(event_not_found(event))
    }

    async fn get_overview(&self, params: &Map<String, Json>) -> Result<Json, Error> {
        let workspace = workspace_from(params, &self.store)?;
        let overview = plugin_marketplace::get_plugins_overview(
            &self.store,
            &self.http,
            &workspace,
            None,
            false,
        )
        .await
        .map_err(plain_error)?;
        let mut map = Map::new();
        for key in ["marketplaces", "availablePlugins", "installedPlugins"] {
            map.insert(
                key.to_owned(),
                overview
                    .get(key)
                    .cloned()
                    .unwrap_or_else(|| Json::Array(Vec::new())),
            );
        }
        map.insert("capability".to_owned(), json!({ "supported": true }));
        Ok(Json::Object(map))
    }
}
