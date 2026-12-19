//! `witcode-rpc` channel adapter for the native `witcode-session` service.
//!
//! Dispatch follows the upstream `ProxyChannel.fromService` convention: `call`
//! receives one positional params object and returns a JSON value (`undefined`
//! for `void`). `witcode-session` declares no events (`events: []`), so every
//! `listen` fails with `Event not found: <event>`. Unknown methods fail with
//! `Method not found: <command>`.

use std::sync::Arc;

use serde_json::Value as Json;
use witcode_rpc::{
    BoxFuture, CancellationToken, ChannelServer, Error, EventListener, ServerChannel, Subscription,
    Value,
};
use witcode_shared::SERVICE_CHANNELS;

use crate::service::WitCodeSessionService;
use crate::wire::{
    args_from_value, event_not_found, json_to_value, method_not_found, optional_arg, value_to_json,
};

/// Contract method names of the `witcode-session` channel (v4.2.0 contract).
pub const WITCODE_SESSION_METHODS: [&str; 16] = [
    "initializeWorkspace",
    "getWorkspaceRuntimeIdentity",
    "readWorkspacePresentation",
    "createSession",
    "resumeSession",
    "listSessions",
    "readSession",
    "readSessionMessages",
    "readSessionEvents",
    "promoteDeferredDraftSession",
    "closeSession",
    "closeDeferredDraftSession",
    "setModel",
    "setThoughtLevel",
    "setMode",
    "respondProviderRuntimeHeaders",
];

/// Looks up the channel name from `witcode_shared::SERVICE_CHANNELS`
/// (`("WitCodeSession", "witcode-session")`).
pub fn witcode_session_channel_name() -> &'static str {
    SERVICE_CHANNELS
        .iter()
        .find(|(key, _)| *key == "WitCodeSession")
        .map(|(_, name)| *name)
        .expect("SERVICE_CHANNELS must contain the WitCodeSession key")
}

fn to_wire(value: Json) -> Result<Value, Error> {
    Ok(json_to_value(value))
}

fn void_result() -> Result<Value, Error> {
    Ok(Value::Undefined)
}

/// Channel handler dispatching the 16 `witcode-session` RPC methods.
pub struct WitCodeSessionChannel {
    service: Arc<WitCodeSessionService>,
}

impl WitCodeSessionChannel {
    pub fn new(service: Arc<WitCodeSessionService>) -> Self {
        Self { service }
    }

    pub fn channel_name() -> &'static str {
        witcode_session_channel_name()
    }

    async fn dispatch(&self, command: &str, arg: &Value) -> Result<Value, Error> {
        let args = args_from_value(arg);
        let params = optional_arg(&args, 0)
            .map(value_to_json)
            .unwrap_or(Json::Null);
        match command {
            "initializeWorkspace" => to_wire(self.service.initialize_workspace(&params).await?),
            "getWorkspaceRuntimeIdentity" => {
                to_wire(self.service.get_workspace_runtime_identity(&params).await?)
            }
            "readWorkspacePresentation" => {
                to_wire(self.service.read_workspace_presentation(&params).await?)
            }
            "createSession" => to_wire(self.service.create_session(&params).await?),
            "resumeSession" => to_wire(self.service.resume_session(&params).await?),
            "listSessions" => to_wire(self.service.list_sessions(&params).await?),
            "readSession" => to_wire(self.service.read_session(&params).await?),
            "readSessionMessages" => to_wire(self.service.read_session_messages(&params).await?),
            "readSessionEvents" => to_wire(self.service.read_session_events(&params).await?),
            "promoteDeferredDraftSession" => {
                self.service.promote_deferred_draft_session(&params).await?;
                void_result()
            }
            "closeSession" => {
                self.service.close_session(&params).await?;
                void_result()
            }
            "closeDeferredDraftSession" => {
                let closed = self.service.close_deferred_draft_session(&params).await?;
                Ok(Value::Bool(closed))
            }
            "setModel" => to_wire(self.service.set_model(&params).await?),
            "setThoughtLevel" => to_wire(self.service.set_thought_level(&params).await?),
            "setMode" => to_wire(self.service.set_mode(&params).await?),
            "respondProviderRuntimeHeaders" => {
                self.service
                    .respond_provider_runtime_headers(&params)
                    .await?;
                void_result()
            }
            other => Err(method_not_found(other)),
        }
    }
}

impl<C: Send + Sync + 'static> ServerChannel<C> for WitCodeSessionChannel {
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

/// Registers the `witcode-session` channel on the server under the shared
/// contract channel name.
pub fn register_witcode_session_channel<C: Send + Sync + 'static>(
    server: &ChannelServer<C>,
    service: Arc<WitCodeSessionService>,
) {
    server.register_channel(
        witcode_session_channel_name(),
        Arc::new(WitCodeSessionChannel::new(service)),
    );
}

/// Registers all channels owned by this crate (just `witcode-session`).
pub fn register_all<C: Send + Sync + 'static>(
    server: &ChannelServer<C>,
    service: Arc<WitCodeSessionService>,
) {
    register_witcode_session_channel(server, service);
}

/// Channel names implemented by this crate, for self-checks against contracts.
pub fn implemented_channel_names() -> [&'static str; 1] {
    [witcode_session_channel_name()]
}

/// Method names implemented by this crate, for self-checks against contracts.
pub fn implemented_method_names() -> [&'static str; 16] {
    WITCODE_SESSION_METHODS
}
