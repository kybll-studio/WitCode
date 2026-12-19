//! `extension-views` service: 6 methods plus view open / draft / notification relays.

use std::sync::Arc;

use serde_json::{json, Map, Value as Json};
use witcode_rpc::{Error, EventListener, Subscription, Value};
use witcode_storage::paths::WitcodePaths;

use crate::extension_host::{
    pick_html_resource, validate_resolved_scope, validate_workspace_ref,
    EXTENSION_VIEW_REQUEST_METHODS,
};
use crate::extension_runtime::{ExtFailure, ExtensionOptions, ExtensionRuntime, ViewInstance};
use crate::util::sha256_hex;
use crate::wire::{
    event_not_found, input_object, json_result, method_not_found, plain_error, value_to_json,
    void_result,
};

pub const VIEW_NOTIFICATIONS_EVENT: &str = "onDynamicViewNotifications";
pub const VIEW_OPEN_REQUESTS_EVENT: &str = "onDynamicViewOpenRequests";
pub const DRAFT_REQUESTS_EVENT: &str = "onDynamicDraftRequests";
pub const NOTIFICATION_REQUESTS_EVENT: &str = "onDynamicNotificationRequests";

pub struct ExtensionViewsService {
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

fn parse_ack(
    map: &Map<String, Json>,
    what: &str,
) -> Result<(String, bool, Option<String>), String> {
    let request_id = match map.get("requestId") {
        Some(Json::String(text)) if !text.is_empty() => text.clone(),
        _ => return Err(format!("{what}.requestId must be a non-empty string")),
    };
    let ok = match map.get("ok") {
        Some(Json::Bool(flag)) => *flag,
        _ => return Err(format!("{what}.ok must be a boolean")),
    };
    let error = match map.get("error") {
        None | Some(Json::Null) => None,
        Some(Json::String(text)) => Some(text.clone()),
        Some(_) => return Err(format!("{what}.error must be a string")),
    };
    Ok((request_id, ok, error))
}

impl ExtensionViewsService {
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
        arg: &Value,
        listener: EventListener,
    ) -> Result<Subscription, Error> {
        match event {
            VIEW_NOTIFICATIONS_EVENT => {
                let json = value_to_json(arg);
                let target = match json {
                    Json::Array(mut items) if items.len() == 1 => items.remove(0),
                    other => other,
                };
                let instance_id = target
                    .get("instanceId")
                    .and_then(Json::as_str)
                    .filter(|text| !text.is_empty())
                    .ok_or_else(|| {
                        plain_error(
                            "onDynamicViewNotifications: instanceId must be a non-empty string",
                        )
                    })?
                    .to_owned();
                Ok(self
                    .runtime
                    .subscribe_view_notifications(&instance_id, listener))
            }
            VIEW_OPEN_REQUESTS_EVENT => Ok(self.runtime.subscribe_view_open_requests(listener)),
            DRAFT_REQUESTS_EVENT => Ok(self.runtime.subscribe_draft_requests(listener)),
            NOTIFICATION_REQUESTS_EVENT => {
                Ok(self.runtime.subscribe_notification_requests(listener))
            }
            other => Err(event_not_found(other)),
        }
    }

    pub async fn dispatch(&self, command: &str, arg: &Value) -> Result<Value, Error> {
        let params = input_object(arg, command)?;
        match command {
            "prepareView" => self
                .prepare_view(&params)
                .map(json_result)
                .map_err(ExtFailure::into_rpc),
            "viewRequest" => self
                .view_request(&params)
                .map(json_result)
                .map_err(ExtFailure::into_rpc),
            "closeView" => self
                .close_view(&params)
                .map(|()| void_result())
                .map_err(ExtFailure::into_rpc),
            "ackViewOpen" => {
                let (request_id, ok, error) =
                    parse_ack(&params, "ackViewOpen").map_err(plain_error)?;
                self.runtime
                    .ack_view_open(&request_id, ok, error.as_deref());
                Ok(void_result())
            }
            "ackDraftRequest" => {
                let (request_id, ok, error) =
                    parse_ack(&params, "ackDraftRequest").map_err(plain_error)?;
                self.runtime
                    .ack_draft_request(&request_id, ok, error.as_deref());
                Ok(void_result())
            }
            "ackNotificationRequest" => self
                .ack_notification_request(&params)
                .map(|()| void_result()),
            other => Err(method_not_found(other)),
        }
    }

    fn ack_notification_request(&self, params: &Map<String, Json>) -> Result<(), Error> {
        let what = "ackNotificationRequest";
        reject_unknown(params, &["requestId", "result"], what).map_err(plain_error)?;
        let request_id = match params.get("requestId") {
            Some(Json::String(text)) if !text.is_empty() => text.clone(),
            _ => {
                return Err(plain_error(
                    "ackNotificationRequest.requestId must be a non-empty string",
                ))
            }
        };
        let result = match params.get("result") {
            Some(Json::Object(map)) => Json::Object(map.clone()),
            _ => {
                return Err(plain_error(
                    "ackNotificationRequest.result must be an object",
                ))
            }
        };
        self.runtime.ack_notification_request(&request_id, result);
        Ok(())
    }

    fn connected_gen(&self) -> Result<u32, ExtFailure> {
        let status = self.runtime.backend().status();
        if status.state == crate::extension_host::ExtensionHostState::Running {
            Ok(status.gen)
        } else {
            Err(ExtFailure::new(
                "host-unavailable",
                "extension host is not running",
            ))
        }
    }

    fn cleanup_instance(&self, instance_id: &str, gen: u32) {
        let removed = self.runtime.forget_view_instance(instance_id);
        if let Some(record) = removed {
            let status = self.runtime.backend().status();
            if status.state == crate::extension_host::ExtensionHostState::Running
                && record.gen == status.gen
            {
                let _ = self.runtime.backend().close_view(instance_id);
            }
        }
        let _ = gen;
    }

    fn prepare_view(&self, params: &Map<String, Json>) -> Result<Json, ExtFailure> {
        let what = "prepareView";
        reject_unknown(
            params,
            &["viewId", "scope", "ownerWebContentsId", "input"],
            what,
        )
        .map_err(|message| ExtFailure::new("invalid-input", message))?;
        let view_id = match params.get("viewId") {
            Some(Json::String(text)) if !text.is_empty() => text.clone(),
            _ => {
                return Err(ExtFailure::new(
                    "invalid-input",
                    "prepareView.viewId must be a non-empty string",
                ))
            }
        };
        let scope_json = params
            .get("scope")
            .ok_or_else(|| ExtFailure::new("invalid-input", "prepareView.scope is required"))?;
        let scope = validate_resolved_scope(scope_json, "prepareView.scope")
            .map_err(|message| ExtFailure::new("invalid-input", message))?;
        let owner_web_contents_id = match params.get("ownerWebContentsId") {
            Some(Json::Number(number)) => number.as_i64().ok_or_else(|| {
                ExtFailure::new(
                    "invalid-input",
                    "prepareView.ownerWebContentsId must be an integer",
                )
            })?,
            _ => {
                return Err(ExtFailure::new(
                    "invalid-input",
                    "prepareView.ownerWebContentsId must be an integer",
                ))
            }
        };
        let view_input = match params.get("input") {
            None | Some(Json::Null) => None,
            Some(Json::Object(map)) => {
                reject_unknown(map, &["kind", "path", "workspace"], "prepareView.input")
                    .map_err(|message| ExtFailure::new("invalid-input", message))?;
                if map.get("kind").and_then(Json::as_str) != Some("file") {
                    return Err(ExtFailure::new(
                        "invalid-input",
                        "prepareView.input.kind must be \"file\"",
                    ));
                }
                let path = match map.get("path") {
                    Some(Json::String(text))
                        if !text.is_empty() && text.chars().count() <= 4096 =>
                    {
                        text.clone()
                    }
                    _ => {
                        return Err(ExtFailure::new(
                            "invalid-input",
                            "prepareView.input.path must be a 1-4096 character string",
                        ))
                    }
                };
                let workspace = map
                    .get("workspace")
                    .ok_or_else(|| {
                        ExtFailure::new("invalid-input", "prepareView.input.workspace is required")
                    })
                    .and_then(|workspace| {
                        validate_workspace_ref(workspace, "prepareView.input.workspace")
                            .map_err(|message| ExtFailure::new("invalid-input", message))
                    })?;
                Some(json!({ "kind": "file", "path": path, "workspace": workspace }))
            }
            Some(_) => {
                return Err(ExtFailure::new(
                    "invalid-input",
                    "prepareView.input must be an object",
                ))
            }
        };

        let gen = self.connected_gen()?;
        let Some(registrar) = self.runtime.sandbox_registrar() else {
            return Err(ExtFailure::new(
                "internal",
                "extension view sandbox is unavailable",
            ));
        };
        let Some((plugin_id, static_view, _plugin_name)) = self.runtime.static_view(&view_id)
        else {
            return Err(ExtFailure::new(
                "not-declared",
                format!("view is not declared: {view_id}"),
            ));
        };
        let effective_scope = if static_view.scope.as_deref() == Some("app") {
            json!({ "kind": "app" })
        } else {
            scope.clone()
        };
        let instance_id = uuid::Uuid::new_v4().to_string();
        self.runtime.insert_view_instance(
            &instance_id,
            ViewInstance {
                gen,
                plugin_id: plugin_id.clone(),
                view_id: view_id.clone(),
            },
        );

        let mut open_input = Map::new();
        open_input.insert("instanceId".to_owned(), Json::String(instance_id.clone()));
        open_input.insert("viewId".to_owned(), Json::String(view_id.clone()));
        open_input.insert("scope".to_owned(), effective_scope.clone());
        if let Some(input) = &view_input {
            open_input.insert("input".to_owned(), input.clone());
        }
        let open_result = match self.runtime.backend().open_view(&Json::Object(open_input)) {
            Ok(result) => result,
            Err(error) => {
                self.cleanup_instance(&instance_id, gen);
                return Err(ExtFailure::from(error));
            }
        };
        let local_view_id = view_id
            .split_once('/')
            .map(|(_, local)| local)
            .unwrap_or(view_id.as_str());
        let page_uri = format!("ui://{plugin_id}/{local_view_id}");
        let contents = open_result
            .get("contents")
            .cloned()
            .unwrap_or(open_result.clone());
        let (html, meta) = match pick_html_resource(&contents, &page_uri) {
            Ok(picked) => picked,
            Err((code, message)) => {
                self.cleanup_instance(&instance_id, gen);
                return Err(ExtFailure::new(&code, message));
            }
        };
        let after_open_gen = self.connected_gen();
        if after_open_gen.as_ref().ok().copied() != Some(gen) {
            self.cleanup_instance(&instance_id, after_open_gen.unwrap_or(gen));
            return Err(ExtFailure::new(
                "host-unavailable",
                "extension host restarted while opening",
            ));
        }

        let app_identity = sha256_hex(
            serde_json::to_string(&json!(["extension-view", plugin_id]))
                .unwrap_or_default()
                .as_bytes(),
        );
        let mut sandbox_input = Map::new();
        sandbox_input.insert(
            "contentKind".to_owned(),
            Json::String("extension".to_owned()),
        );
        sandbox_input.insert(
            "instance".to_owned(),
            json!({
                "runtimeId": format!("extension-host:{gen}"),
                "generation": gen,
                "appIdentity": app_identity,
                "token": instance_id,
            }),
        );
        if let Some(workspace) = effective_scope.get("workspace").and_then(Json::as_object) {
            if let Some(path) = workspace.get("workspacePath") {
                sandbox_input.insert("workspacePath".to_owned(), path.clone());
            }
            if let Some(identity) = workspace.get("workspaceIdentity") {
                if !identity.is_null() {
                    sandbox_input.insert("workspaceIdentity".to_owned(), identity.clone());
                }
            }
        }
        sandbox_input.insert(
            "ownerWebContentsId".to_owned(),
            json!(owner_web_contents_id),
        );
        sandbox_input.insert("pluginId".to_owned(), Json::String(plugin_id));
        sandbox_input.insert(
            "scopeId".to_owned(),
            Json::String(format!("extension-view:{instance_id}")),
        );
        sandbox_input.insert("html".to_owned(), Json::String(html));
        if let Some(meta_obj) = meta.as_object() {
            for (key, value) in meta_obj {
                sandbox_input.insert(key.clone(), value.clone());
            }
        }
        let handle = match registrar.register_sandbox(&Json::Object(sandbox_input)) {
            Ok(handle) => handle,
            Err(error) => {
                self.cleanup_instance(&instance_id, gen);
                return Err(ExtFailure::from(error));
            }
        };
        if self.connected_gen().as_ref().ok().copied() != Some(gen) {
            let current_gen = self.connected_gen().unwrap_or(gen);
            self.cleanup_instance(&instance_id, current_gen);
            return Err(ExtFailure::new(
                "host-unavailable",
                "extension host restarted while opening",
            ));
        }
        Ok(json!({
            "instanceId": instance_id,
            "gen": gen,
            "sandbox": handle,
        }))
    }

    fn view_request(&self, params: &Map<String, Json>) -> Result<Json, ExtFailure> {
        let what = "viewRequest";
        reject_unknown(params, &["instanceId", "method", "params"], what)
            .map_err(|message| ExtFailure::new("invalid-input", message))?;
        let instance_id = match params.get("instanceId") {
            Some(Json::String(text)) if !text.is_empty() => text.clone(),
            _ => {
                return Err(ExtFailure::new(
                    "invalid-input",
                    "viewRequest.instanceId must be a non-empty string",
                ))
            }
        };
        let method = match params.get("method") {
            Some(Json::String(text)) if EXTENSION_VIEW_REQUEST_METHODS.contains(&text.as_str()) => {
                text.clone()
            }
            _ => {
                return Err(ExtFailure::new(
                    "invalid-input",
                    "viewRequest.method is not an allowed extension view request method",
                ))
            }
        };
        let request_params = match params.get("params") {
            None | Some(Json::Null) => None,
            Some(Json::Object(map)) => Some(Json::Object(map.clone())),
            Some(_) => {
                return Err(ExtFailure::new(
                    "invalid-input",
                    "viewRequest.params must be an object",
                ))
            }
        };
        let gen = self.connected_gen()?;
        match self.runtime.view_instance(&instance_id) {
            Some(instance) if instance.gen == gen => {}
            _ => {
                return Err(ExtFailure::new(
                    "host-unavailable",
                    format!("view instance is not open: {instance_id}"),
                ))
            }
        }
        let mut payload = Map::new();
        payload.insert("instanceId".to_owned(), Json::String(instance_id));
        payload.insert("method".to_owned(), Json::String(method));
        if let Some(request_params) = request_params {
            payload.insert("params".to_owned(), request_params);
        }
        self.runtime
            .backend()
            .view_request(&Json::Object(payload))
            .map_err(ExtFailure::from)
    }

    fn close_view(&self, params: &Map<String, Json>) -> Result<(), ExtFailure> {
        reject_unknown(params, &["instanceId"], "closeView")
            .map_err(|message| ExtFailure::new("invalid-input", message))?;
        let instance_id = match params.get("instanceId") {
            Some(Json::String(text)) if !text.is_empty() => text.clone(),
            _ => {
                return Err(ExtFailure::new(
                    "invalid-input",
                    "closeView.instanceId must be a non-empty string",
                ))
            }
        };
        let removed = self.runtime.forget_view_instance(&instance_id);
        if let Some(record) = removed {
            let status = self.runtime.backend().status();
            if status.state == crate::extension_host::ExtensionHostState::Running
                && record.gen == status.gen
            {
                self.runtime
                    .backend()
                    .close_view(&instance_id)
                    .map_err(ExtFailure::from)?;
            }
        }
        Ok(())
    }

    // ── relay APIs (capability gateway surface) ──────────────────────────────

    pub async fn request_open(
        &self,
        plugin_id: &str,
        view_id_local: &str,
        scope: Option<Json>,
    ) -> Result<(), ExtFailure> {
        self.runtime
            .request_open(plugin_id, view_id_local, scope)
            .await
    }

    pub async fn request_start_draft(
        &self,
        plugin_id: &str,
        text: &str,
        workspace: Option<Json>,
    ) -> Result<(), ExtFailure> {
        self.runtime
            .request_start_draft(plugin_id, text, workspace)
            .await
    }

    pub async fn request_notification(
        &self,
        plugin_id: &str,
        title: &str,
        body: &str,
        view: Option<&str>,
    ) -> Result<Json, ExtFailure> {
        self.runtime
            .request_notification(plugin_id, title, body, view)
            .await
    }
}
