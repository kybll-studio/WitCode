//! `witcode-task` ServiceChannel adapter over `witcode-rpc`.

use std::sync::Arc;

use serde_json::{Map, Value as Json};
use witcode_rpc::{
    BoxFuture, CancellationToken, ChannelServer, Error, EventListener, ServerChannel, Subscription,
    Value,
};
use witcode_shared::channels::service_channels::WITCODE_TASK;
use witcode_storage::sqlite::project_identity::resolve_workspace_key;

use crate::service::WitCodeTaskService;
use crate::wire::{args_from_value, event_not_found, invalid_params, value_to_json};

/// RPC channel adapter for [`WitCodeTaskService`].
pub struct WitCodeTaskChannel {
    service: WitCodeTaskService,
}

impl WitCodeTaskChannel {
    pub fn new(service: impl Into<WitCodeTaskService>) -> Self {
        Self {
            service: service.into(),
        }
    }

    fn subscribe(
        &self,
        event: &str,
        arg: &Value,
        listener: EventListener,
    ) -> Result<Subscription, Error> {
        let inner = &self.service.inner;
        match event {
            "onDynamicStreamEvent" => {
                let task_id = event_task_id(event, arg)?;
                Ok(inner
                    .hub
                    .subscribe_global_task(&task_id, Arc::clone(&listener)))
            }
            "onDynamicTaskEvent" => {
                let json = value_to_json(arg);
                let object = json
                    .as_object()
                    .ok_or_else(|| invalid_params("onDynamicTaskEvent params must be an object"))?;
                let task_id = event_required_string(object, "taskId", event)?;
                let workspace_path = event_required_string(object, "workspacePath", event)?;
                let workspace_identity = event_optional_string(object, "workspaceIdentity")?;
                let workspace_key =
                    resolve_workspace_key(&workspace_path, workspace_identity.as_deref());
                let task_key = format!("{workspace_key}\u{0}{task_id}");
                let subscription = inner
                    .hub
                    .subscribe_task_scoped(&task_key, Arc::clone(&listener));
                // Replayable/continuous subscribers receive an initial snapshot
                // reconciliation notice so they can pull the task snapshot
                // immediately after subscribing (mirrors the host push path).
                let delivery_kind = object
                    .get("deliveryKind")
                    .and_then(Json::as_str)
                    .unwrap_or("continuous");
                if matches!(delivery_kind, "replayable" | "continuous" | "mixed") {
                    let initial = serde_json::json!({
                        "type": "task_snapshot_updated",
                        "workspacePath": workspace_path,
                        "workspaceIdentity": workspace_identity,
                        "workspaceKey": workspace_key,
                        "taskId": task_id,
                        "traceId": format!("witcode-{task_id}"),
                        "reason": "task_status_changed",
                    });
                    listener(Value::from(initial));
                }
                Ok(subscription)
            }
            "onDynamicTaskReady" => {
                let task_id = event_task_id(event, arg)?;
                Ok(inner.hub.subscribe_ready(&task_id, listener))
            }
            "onDynamicTaskTerminalOutcome" => {
                let task_id = event_task_id(event, arg)?;
                Ok(inner.hub.subscribe_terminal(&task_id, listener))
            }
            "onDynamicWorkspaceEvent" => {
                let json = value_to_json(arg);
                let (workspace_path, workspace_identity) = match json {
                    Json::String(path) => (path, None),
                    Json::Object(object) => (
                        event_required_string(&object, "workspacePath", event)?,
                        event_optional_string(&object, "workspaceIdentity")?,
                    ),
                    _ => {
                        return Err(invalid_params(
                            "onDynamicWorkspaceEvent workspace must be a string or object",
                        ))
                    }
                };
                let workspace_key =
                    resolve_workspace_key(&workspace_path, workspace_identity.as_deref());
                Ok(inner.hub.subscribe_workspace(&workspace_key, listener))
            }
            "onError" => Ok(inner.hub.subscribe_errors(listener)),
            other => Err(event_not_found(other)),
        }
    }
}

fn event_task_id(event: &str, arg: &Value) -> Result<String, Error> {
    match arg {
        Value::String(task_id) if !task_id.trim().is_empty() => Ok(task_id.trim().to_string()),
        _ => Err(invalid_params(format!(
            "{event} requires a non-empty taskId string"
        ))),
    }
}

fn event_required_string(
    object: &Map<String, Json>,
    key: &str,
    event: &str,
) -> Result<String, Error> {
    match object.get(key) {
        Some(Json::String(text)) if !text.trim().is_empty() => Ok(text.trim().to_string()),
        _ => Err(invalid_params(format!(
            "{event} {key} must be a non-empty string"
        ))),
    }
}

fn event_optional_string(object: &Map<String, Json>, key: &str) -> Result<Option<String>, Error> {
    match object.get(key) {
        None | Some(Json::Null) => Ok(None),
        Some(Json::String(text)) => {
            let trimmed = text.trim();
            if trimmed.is_empty() {
                Ok(None)
            } else {
                Ok(Some(trimmed.to_string()))
            }
        }
        Some(_) => Err(invalid_params(format!("{key} must be a string"))),
    }
}

impl<C: Send + Sync + 'static> ServerChannel<C> for WitCodeTaskChannel {
    fn call<'a>(
        &'a self,
        _ctx: Arc<C>,
        command: &'a str,
        arg: Value,
        _cancellation_token: CancellationToken,
    ) -> BoxFuture<'a, Result<Value, Error>> {
        Box::pin(async move {
            let args = args_from_value(&arg);
            self.service.dispatch(command, &args).await
        })
    }

    fn listen(
        &self,
        _ctx: Arc<C>,
        event: &str,
        arg: Value,
        listener: EventListener,
    ) -> Result<Subscription, Error> {
        self.subscribe(event, &arg, listener)
    }
}

/// Registers the `witcode-task` channel on the given RPC server.
pub fn register_witcode_task_channel<C: Send + Sync + 'static>(
    server: &ChannelServer<C>,
    service: impl Into<WitCodeTaskService>,
) {
    server.register_channel(WITCODE_TASK, Arc::new(WitCodeTaskChannel::new(service)));
}

/// Registers every channel implemented by this crate (currently `witcode-task`).
pub fn register_all<C: Send + Sync + 'static>(
    server: &ChannelServer<C>,
    service: impl Into<WitCodeTaskService>,
) {
    register_witcode_task_channel(server, service);
}
