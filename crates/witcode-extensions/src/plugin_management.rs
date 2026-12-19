//! `plugin-management` service: 18 methods plus the `onDynamicPluginOperationProgress` event.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use serde_json::{json, Map, Value as Json};
use witcode_rpc::{Error, EventListener, Subscription, Value};
use witcode_storage::paths::WitcodePaths;

use crate::events::{guard_into_subscription, EventBus, JsonListener};
use crate::plugin_marketplace::{self, MarketplaceHttp};
use crate::plugin_store::{canonical_plugin_id, PluginStore};
use crate::wire::{
    event_not_found, input_object, json_result, method_not_found, opt_bool, opt_str, opt_str_array,
    parse_scope_field, plain_error, req_bool, req_object, req_str,
};

pub const PLUGIN_OPERATION_PROGRESS_EVENT: &str = "onDynamicPluginOperationProgress";

/// Options for [`PluginManagementService`].
#[derive(Debug, Clone)]
pub struct PluginManagementOptions {
    pub paths: WitcodePaths,
    pub http_base_url: Option<String>,
    pub http_timeout_ms: u64,
}

impl PluginManagementOptions {
    pub fn new(paths: WitcodePaths) -> Self {
        Self {
            paths,
            http_base_url: None,
            http_timeout_ms: 15_000,
        }
    }
}

pub struct PluginManagementService {
    store: Arc<PluginStore>,
    http: MarketplaceHttp,
    progress: EventBus,
    operations: Mutex<HashMap<String, bool>>,
}

fn workspace_param(params: &Map<String, Json>, method: &str) -> Result<String, Error> {
    req_str(params, "workspacePath", method)
}

fn error_diagnostics(result: &Json) -> bool {
    result
        .get("diagnostics")
        .and_then(Json::as_array)
        .map(|diagnostics| {
            diagnostics
                .iter()
                .any(|diag| diag.get("severity").and_then(Json::as_str) == Some("error"))
        })
        .unwrap_or(false)
}

impl PluginManagementService {
    pub fn new(paths: WitcodePaths) -> Self {
        Self::with_options(PluginManagementOptions::new(paths))
    }

    pub fn with_options(options: PluginManagementOptions) -> Self {
        let http = MarketplaceHttp::new_for_paths(
            options.http_base_url,
            options.http_timeout_ms,
            &options.paths,
        );
        Self {
            store: Arc::new(PluginStore::new(options.paths)),
            http,
            progress: EventBus::new(),
            operations: Mutex::new(HashMap::new()),
        }
    }

    pub fn store(&self) -> Arc<PluginStore> {
        Arc::clone(&self.store)
    }

    fn emit_progress(&self, operation_id: Option<&str>, state: &str) {
        if let Some(operation_id) = operation_id {
            self.progress.emit(&json!({
                "operationId": operation_id,
                "state": state,
            }));
        }
    }

    fn start_operation(&self, operation_id: Option<&str>) {
        if let Some(operation_id) = operation_id {
            self.operations
                .lock()
                .unwrap()
                .entry(operation_id.to_owned())
                .or_insert(false);
        }
    }

    fn is_cancelled(&self, operation_id: Option<&str>) -> bool {
        operation_id
            .and_then(|id| self.operations.lock().unwrap().get(id).copied())
            .unwrap_or(false)
    }

    fn finish_operation(&self, operation_id: Option<&str>) {
        if let Some(operation_id) = operation_id {
            self.operations.lock().unwrap().remove(operation_id);
        }
    }

    /// Event subscription for `onDynamicPluginOperationProgress(operationId)`.
    pub fn listen(
        &self,
        event: &str,
        arg: &Value,
        listener: EventListener,
    ) -> Result<Subscription, Error> {
        if event != PLUGIN_OPERATION_PROGRESS_EVENT {
            return Err(event_not_found(event));
        }
        let operation_id = match arg {
            Value::String(text) => text.clone(),
            Value::Array(items) => match items.as_slice() {
                [Value::String(text)] => text.clone(),
                _ => {
                    return Err(plain_error(
                        "onDynamicPluginOperationProgress: operationId must be a string",
                    ))
                }
            },
            _ => {
                return Err(plain_error(
                    "onDynamicPluginOperationProgress: operationId must be a string",
                ))
            }
        };
        let filter_listener: JsonListener = Arc::new(move |json: Json| {
            if json.get("operationId").and_then(Json::as_str) == Some(operation_id.as_str()) {
                listener(crate::wire::json_to_value(json));
            }
        });
        Ok(guard_into_subscription(
            self.progress.subscribe(filter_listener),
        ))
    }

    pub async fn dispatch(&self, command: &str, arg: &Value) -> Result<Value, Error> {
        let params = input_object(arg, command)?;
        match command {
            "listPlugins" => self.list_plugins(&params).map(json_result),
            "getPluginsOverview" => self.get_plugins_overview(&params).await.map(json_result),
            "getPluginReferenceCatalog" => {
                self.get_plugin_reference_catalog(&params).map(json_result)
            }
            "resolveSuggestedPluginReference" => self
                .resolve_suggested_plugin_reference(&params)
                .await
                .map(json_result),
            "addPluginMarketplace" => self.add_plugin_marketplace(&params).await.map(json_result),
            "removePluginMarketplace" => self
                .remove_plugin_marketplace(&params)
                .await
                .map(json_result),
            "updatePluginMarketplace" => self
                .update_plugin_marketplace(&params)
                .await
                .map(json_result),
            "installPlugin" => self.install_plugin(&params).await.map(json_result),
            "cancelPluginOperation" => self.cancel_plugin_operation(&params).map(json_result),
            "uninstallPlugin" => self.uninstall_plugin(&params).await.map(json_result),
            "updatePlugin" => self.update_plugin(&params).await.map(json_result),
            "restoreBuiltinPlugin" => self.restore_builtin_plugin(&params).map(json_result),
            "configurePlugin" => self.configure_plugin(&params).map(json_result),
            "resetPluginConfig" => self.reset_plugin_config(&params).map(json_result),
            "validatePlugin" => self.validate_plugin(&params).await.map(json_result),
            "describePlugin" => self.describe_plugin(&params).await.map(json_result),
            "setPluginEnabled" => self.set_plugin_enabled(&params).map(json_result),
            "setWorkspacePluginTrust" => self.set_workspace_plugin_trust(&params).map(json_result),
            other => Err(method_not_found(other)),
        }
    }

    fn list_plugins(&self, params: &Map<String, Json>) -> Result<Json, Error> {
        let command = "listPlugins";
        let workspace = workspace_param(params, command)?;
        let config_scope = parse_scope_field(params, "configScope", command)?;
        let outcome = self
            .store
            .list_plugins(&workspace, config_scope.as_deref())
            .map_err(plain_error)?;
        let plugins: Vec<Json> = outcome
            .plugins
            .iter()
            .map(|plugin| plugin.to_info_json())
            .collect();
        Ok(json!({
            "plugins": plugins,
            "diagnostics": outcome.diagnostics,
        }))
    }

    async fn get_plugins_overview(&self, params: &Map<String, Json>) -> Result<Json, Error> {
        let command = "getPluginsOverview";
        let workspace = workspace_param(params, command)?;
        let config_scope = parse_scope_field(params, "configScope", command)?;
        let include_extension_summary =
            opt_bool(params, "includeExtensionSummary", command)?.unwrap_or(false);
        plugin_marketplace::get_plugins_overview(
            &self.store,
            &self.http,
            &workspace,
            config_scope.as_deref(),
            include_extension_summary,
        )
        .await
        .map_err(plain_error)
    }

    fn get_plugin_reference_catalog(&self, params: &Map<String, Json>) -> Result<Json, Error> {
        let command = "getPluginReferenceCatalog";
        let workspace = workspace_param(params, command)?;
        let _workspace_identity = opt_str(params, "workspaceIdentity", command)?;
        if let Some(session_id) = opt_str(params, "sessionId", command)? {
            if !session_id.is_empty() {
                return Err(plain_error(format!("Session not found: {session_id}")));
            }
        }
        plugin_marketplace::build_reference_catalog(&self.store, &workspace, None)
            .map_err(plain_error)
    }

    async fn resolve_suggested_plugin_reference(
        &self,
        params: &Map<String, Json>,
    ) -> Result<Json, Error> {
        let command = "resolveSuggestedPluginReference";
        let workspace = workspace_param(params, command)?;
        let stable_id = req_str(params, "stableId", command)?;
        let operation_id = opt_str(params, "operationId", command)?;
        let _ = opt_str(params, "clientMode", command)?;
        let _ = opt_str(params, "deliveryKind", command)?;
        let operation_ref = operation_id.as_deref();
        let progress_cb = |state: &str| {
            self.emit_progress(operation_ref, state);
        };
        let result = plugin_marketplace::resolve_suggested_reference(
            &self.store,
            &self.http,
            &workspace,
            &stable_id,
            &progress_cb,
        )
        .await;
        Ok(result)
    }

    async fn add_plugin_marketplace(&self, params: &Map<String, Json>) -> Result<Json, Error> {
        let command = "addPluginMarketplace";
        let _workspace = workspace_param(params, command)?;
        let source = req_str(params, "source", command)?;
        let dry_run = opt_bool(params, "dryRun", command)?.unwrap_or(false);
        let operation_id = opt_str(params, "operationId", command)?;
        let op = operation_id.as_deref();
        self.start_operation(op);
        self.emit_progress(op, "checking");
        let result =
            plugin_marketplace::add_marketplace(&self.store, &self.http, &source, dry_run).await;
        match result {
            Ok(summary) => {
                self.emit_progress(op, "complete");
                self.finish_operation(op);
                Ok(json!({ "marketplace": summary, "diagnostics": [] }))
            }
            Err(error) => {
                self.emit_progress(op, "failed");
                self.finish_operation(op);
                Err(plain_error(error))
            }
        }
    }

    async fn remove_plugin_marketplace(&self, params: &Map<String, Json>) -> Result<Json, Error> {
        let command = "removePluginMarketplace";
        let _workspace = workspace_param(params, command)?;
        let marketplace = req_str(params, "marketplace", command)?;
        if marketplace.trim().is_empty() {
            return Err(plain_error(
                "removePluginMarketplace: marketplace must not be empty",
            ));
        }
        plugin_marketplace::remove_marketplace(&self.store, &marketplace).map_err(plain_error)?;
        let marketplaces =
            plugin_marketplace::marketplace_summaries(&self.store).map_err(plain_error)?;
        Ok(json!({ "marketplaces": marketplaces, "diagnostics": [] }))
    }

    async fn update_plugin_marketplace(&self, params: &Map<String, Json>) -> Result<Json, Error> {
        let command = "updatePluginMarketplace";
        let _workspace = workspace_param(params, command)?;
        let marketplace = opt_str(params, "marketplace", command)?;
        let operation_id = opt_str(params, "operationId", command)?;
        let op = operation_id.as_deref();
        self.start_operation(op);
        self.emit_progress(op, "refreshing");
        let progress_cb = |state: &str| self.emit_progress(op, state);
        let result = plugin_marketplace::update_marketplaces(
            &self.store,
            &self.http,
            marketplace.as_deref(),
            &progress_cb,
        )
        .await;
        match result {
            Ok((summaries, diagnostics)) => {
                let failed = diagnostics
                    .iter()
                    .any(|diag| diag.get("severity").and_then(Json::as_str) == Some("error"));
                self.emit_progress(op, if failed { "failed" } else { "complete" });
                self.finish_operation(op);
                Ok(json!({
                    "marketplaces": summaries,
                    "diagnostics": diagnostics,
                }))
            }
            Err(error) => {
                self.emit_progress(op, "failed");
                self.finish_operation(op);
                Err(plain_error(error))
            }
        }
    }

    async fn install_plugin(&self, params: &Map<String, Json>) -> Result<Json, Error> {
        let command = "installPlugin";
        let workspace = workspace_param(params, command)?;
        let plugin_name = req_str(params, "pluginName", command)?;
        let marketplace = req_str(params, "marketplace", command)?;
        let _scope = parse_scope_field(params, "scope", command)?;
        let dry_run = opt_bool(params, "dryRun", command)?.unwrap_or(false);
        let operation_id = opt_str(params, "operationId", command)?;
        let op = operation_id.as_deref();
        self.start_operation(op);
        self.emit_progress(op, "checking");
        if self.is_cancelled(op) {
            self.emit_progress(op, "cancelled");
            self.finish_operation(op);
            return Ok(json!({
                "installedPlugins": [],
                "dependencyClosure": [],
                "diagnostics": [{
                    "code": "plugin_operation_cancelled",
                    "message": "Plugin operation was cancelled",
                    "severity": "error",
                }],
            }));
        }
        self.emit_progress(op, "installing");
        let progress_cb = |state: &str| self.emit_progress(op, state);
        let result = plugin_marketplace::install_plugin(
            &self.store,
            &self.http,
            &workspace,
            &marketplace,
            &plugin_name,
            dry_run,
            &progress_cb,
        )
        .await;
        if error_diagnostics(&result) {
            self.emit_progress(op, "failed");
        } else if dry_run {
            self.emit_progress(op, "complete");
        } else {
            self.emit_progress(op, "enabling");
            self.emit_progress(op, "complete");
        }
        self.finish_operation(op);
        Ok(result)
    }

    fn cancel_plugin_operation(&self, params: &Map<String, Json>) -> Result<Json, Error> {
        let command = "cancelPluginOperation";
        let operation_id = req_str(params, "operationId", command)?;
        let cancelled = {
            let mut operations = self.operations.lock().unwrap();
            match operations.get_mut(&operation_id) {
                Some(flag) => {
                    *flag = true;
                    true
                }
                None => false,
            }
        };
        if cancelled {
            self.emit_progress(Some(&operation_id), "cancelling");
        }
        Ok(json!({
            "operationId": operation_id,
            "cancelled": cancelled,
        }))
    }

    async fn uninstall_plugin(&self, params: &Map<String, Json>) -> Result<Json, Error> {
        let command = "uninstallPlugin";
        let workspace = workspace_param(params, command)?;
        let plugin_id = match opt_str(params, "pluginId", command)? {
            Some(id) if !id.trim().is_empty() => canonical_plugin_id(&id),
            _ => {
                let plugin_name = opt_str(params, "pluginName", command)?;
                let marketplace = opt_str(params, "marketplace", command)?;
                match (plugin_name, marketplace) {
                    (Some(name), Some(market)) if !name.is_empty() && !market.is_empty() => {
                        format!("{name}@{market}")
                    }
                    _ => {
                        return Err(plain_error(
                            "uninstallPlugin requires pluginId or pluginName with marketplace",
                        ))
                    }
                }
            }
        };
        let remove_cache = opt_bool(params, "removeCache", command)?.unwrap_or(true);
        let removed = plugin_marketplace::uninstall_plugin(
            &self.store,
            &workspace,
            &plugin_id,
            remove_cache,
            false,
        )
        .map_err(plain_error)?;
        let mut out = Map::new();
        if let Some(summary) = removed {
            out.insert("removedPlugin".to_owned(), summary);
        }
        out.insert("diagnostics".to_owned(), Json::Array(Vec::new()));
        Ok(Json::Object(out))
    }

    async fn update_plugin(&self, params: &Map<String, Json>) -> Result<Json, Error> {
        let command = "updatePlugin";
        let workspace = workspace_param(params, command)?;
        let plugin_id = opt_str(params, "pluginId", command)?;
        let marketplace = opt_str(params, "marketplace", command)?;
        let operation_id = opt_str(params, "operationId", command)?;
        let op = operation_id.as_deref();
        self.start_operation(op);
        self.emit_progress(op, "checking");
        let progress_cb = |state: &str| self.emit_progress(op, state);
        let result = plugin_marketplace::update_plugin(
            &self.store,
            &self.http,
            &workspace,
            plugin_id.as_deref(),
            marketplace.as_deref(),
            &progress_cb,
        )
        .await;
        match result {
            Ok(value) => {
                let failed = error_diagnostics(&value);
                self.emit_progress(op, if failed { "failed" } else { "complete" });
                self.finish_operation(op);
                Ok(value)
            }
            Err(error) => {
                self.emit_progress(op, "failed");
                self.finish_operation(op);
                Err(plain_error(error))
            }
        }
    }

    fn restore_builtin_plugin(&self, params: &Map<String, Json>) -> Result<Json, Error> {
        let command = "restoreBuiltinPlugin";
        let _workspace = workspace_param(params, command)?;
        let plugin_id = req_str(params, "pluginId", command)?;
        self.store
            .remove_suppressed_builtin(&plugin_id)
            .map_err(plain_error)?;
        Ok(json!({ "pluginId": plugin_id, "diagnostics": [] }))
    }

    fn configure_plugin(&self, params: &Map<String, Json>) -> Result<Json, Error> {
        let command = "configurePlugin";
        let workspace = workspace_param(params, command)?;
        let plugin_id = req_str(params, "pluginId", command)?;
        let options = req_object(params, "options", command)?.clone();
        let clear_keys = opt_str_array(params, "clearOptionKeys", command)?.unwrap_or_default();
        let scope =
            parse_scope_field(params, "scope", command)?.unwrap_or_else(|| "user".to_owned());
        let dry_run = opt_bool(params, "dryRun", command)?.unwrap_or(false);
        let resolved = self
            .store
            .configure_plugin(
                &workspace,
                &plugin_id,
                &scope,
                &options,
                &clear_keys,
                dry_run,
            )
            .map_err(plain_error)?;
        Ok(json!({ "pluginId": resolved, "diagnostics": [] }))
    }

    fn reset_plugin_config(&self, params: &Map<String, Json>) -> Result<Json, Error> {
        let command = "resetPluginConfig";
        let workspace = workspace_param(params, command)?;
        let plugin_id = req_str(params, "pluginId", command)?;
        let scope =
            parse_scope_field(params, "scope", command)?.unwrap_or_else(|| "user".to_owned());
        let resolved = self
            .store
            .reset_plugin_config(&workspace, &plugin_id, &scope)
            .map_err(plain_error)?;
        Ok(json!({ "pluginId": resolved, "diagnostics": [] }))
    }

    async fn validate_plugin(&self, params: &Map<String, Json>) -> Result<Json, Error> {
        let command = "validatePlugin";
        let workspace = workspace_param(params, command)?;
        let source = opt_str(params, "source", command)?;
        let marketplace = opt_str(params, "marketplace", command)?;
        let plugin_name = opt_str(params, "pluginName", command)?;
        Ok(plugin_marketplace::validate_plugin(
            &self.store,
            &self.http,
            &workspace,
            source.as_deref(),
            marketplace.as_deref(),
            plugin_name.as_deref(),
        )
        .await)
    }

    async fn describe_plugin(&self, params: &Map<String, Json>) -> Result<Json, Error> {
        let command = "describePlugin";
        let workspace = workspace_param(params, command)?;
        let plugin_name = req_str(params, "pluginName", command)?;
        let marketplace = req_str(params, "marketplace", command)?;
        Ok(plugin_marketplace::describe_plugin(
            &self.store,
            &self.http,
            &workspace,
            &marketplace,
            &plugin_name,
        )
        .await)
    }

    fn set_plugin_enabled(&self, params: &Map<String, Json>) -> Result<Json, Error> {
        let command = "setPluginEnabled";
        let workspace = workspace_param(params, command)?;
        let plugin_selector = req_str(params, "pluginId", command)?;
        let enabled = req_bool(params, "enabled", command)?;
        let scope =
            parse_scope_field(params, "scope", command)?.unwrap_or_else(|| "user".to_owned());
        let _ = opt_str(params, "operationId", command)?;
        let outcome = self
            .store
            .list_plugins(&workspace, None)
            .map_err(plain_error)?;
        let plugin = PluginStore::resolve_plugin_selector(&outcome.plugins, &plugin_selector)
            .map_err(plain_error)?;
        self.store
            .set_plugin_enabled_in_config(&workspace, &scope, &plugin.id, enabled)
            .map_err(plain_error)?;
        let mut updated = plugin.clone();
        updated.enabled = enabled;
        updated.enabled_source = Some(scope);
        Ok(json!({
            "plugin": updated.to_info_json(),
            "enabled": enabled,
        }))
    }

    fn set_workspace_plugin_trust(&self, params: &Map<String, Json>) -> Result<Json, Error> {
        let command = "setWorkspacePluginTrust";
        let workspace = workspace_param(params, command)?;
        let workspace_identity = opt_str(params, "workspaceIdentity", command)?;
        let plugin_root = req_str(params, "pluginRoot", command)?;
        let declaration_digest = req_str(params, "declarationDigest", command)?;
        let trusted = req_bool(params, "trusted", command)?;
        if declaration_digest.len() != 64
            || !declaration_digest
                .chars()
                .all(|ch| ch.is_ascii_hexdigit() && !ch.is_ascii_uppercase())
        {
            return Err(plain_error(format!(
                "{command}: declarationDigest must be a 64-character lowercase hex digest"
            )));
        }
        self.store
            .set_workspace_plugin_trust(
                &workspace,
                workspace_identity.as_deref(),
                &plugin_root,
                &declaration_digest,
                trusted,
            )
            .map_err(plain_error)
    }
}
