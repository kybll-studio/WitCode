//! Native port of the WitCode `client-scenes` channel service.
//!
//! `list()` performs GET `/api/v1/client/scenes` and returns the parsed JSON
//! body as-is (upstream `readApiJson` does not validate the envelope; the UI
//! checks `response.code !== 0`). Non-2xx responses become an `ApiError` with
//! the upstream message extraction rules.

use std::sync::Arc;
use std::time::Duration;

use reqwest::Client;
use reqwest::Method;
use serde_json::Value as Json;
use witcode_rpc::{
    BoxFuture, CancellationToken, ChannelServer, Error, EventListener, ServerChannel, Subscription,
    Value,
};
use witcode_shared::channels::service_channels::CLIENT_SCENES;
use witcode_storage::paths::{WitcodeEnv, WitcodePaths};

use crate::error::ServiceResult;
use crate::http::{default_http_client_slot, read_api_json, slot_client, HttpClientSlot};
use crate::settings::{
    load_settings_snapshot, resolve_runtime_witcode_api_url, resolve_witcode_env, SettingsSnapshot,
};
use crate::wire::{args_from_value, event_not_found, json_to_value, method_not_found};

const REQUEST_TIMEOUT_MS: u64 = 15_000;

pub struct ClientScenesServiceOptions {
    pub paths: WitcodePaths,
    pub env: WitcodeEnv,
    pub http: Option<Client>,
    /// Explicit WitCode API base origin (or full URL ending in `/api/v1/client/scenes`)
    /// injected for tests.
    pub endpoint_origin: Option<String>,
    pub request_timeout: Duration,
    pub settings_loader: Option<Arc<dyn Fn() -> SettingsSnapshot + Send + Sync>>,
}

impl ClientScenesServiceOptions {
    pub fn new(paths: WitcodePaths) -> Self {
        let env = paths.env().clone();
        Self {
            paths,
            env,
            http: None,
            endpoint_origin: None,
            request_timeout: Duration::from_millis(REQUEST_TIMEOUT_MS),
            settings_loader: None,
        }
    }

    pub fn with_env(mut self, env: WitcodeEnv) -> Self {
        self.env = env;
        self
    }

    pub fn with_http_client(mut self, http: Client) -> Self {
        self.http = Some(http);
        self
    }

    pub fn with_endpoint_origin(mut self, origin: impl Into<String>) -> Self {
        self.endpoint_origin = Some(origin.into());
        self
    }

    pub fn with_request_timeout(mut self, timeout: Duration) -> Self {
        self.request_timeout = timeout;
        self
    }
}

pub struct ClientScenesService {
    env: WitcodeEnv,
    http: HttpClientSlot,
    endpoint_origin: Option<String>,
    request_timeout: Duration,
    settings_loader: Arc<dyn Fn() -> SettingsSnapshot + Send + Sync>,
    #[allow(dead_code)]
    paths: WitcodePaths,
}

impl ClientScenesService {
    pub fn new(options: ClientScenesServiceOptions) -> Self {
        let paths_for_settings = options.paths.clone();
        let settings_loader = options
            .settings_loader
            .unwrap_or_else(|| Arc::new(move || load_settings_snapshot(&paths_for_settings)));
        let http = default_http_client_slot(options.http, &options.paths);
        Self {
            env: options.env,
            http,
            endpoint_origin: options.endpoint_origin,
            request_timeout: options.request_timeout,
            settings_loader,
            paths: options.paths,
        }
    }

    pub fn endpoint_url(&self) -> String {
        if let Some(origin) = &self.endpoint_origin {
            let trimmed = origin.trim_end_matches('/');
            if trimmed.ends_with("/api/v1/client/scenes") {
                return trimmed.to_owned();
            }
            return format!("{trimmed}/api/v1/client/scenes");
        }
        let settings = (self.settings_loader)();
        let override_origin = if resolve_witcode_env(&self.env) == "test" {
            settings.witcode_endpoint_origin.as_deref()
        } else {
            None
        };
        resolve_runtime_witcode_api_url(&self.env, override_origin, "/api/v1/client/scenes")
    }

    /// `list(): Promise<ClientScenesResponse>`.
    pub async fn list(&self) -> ServiceResult<Json> {
        let url = self.endpoint_url();
        let http = slot_client(&self.http)?;
        read_api_json(
            http,
            Method::GET,
            &url,
            &[("Accept".to_owned(), "application/json".to_owned())],
            None,
            self.request_timeout,
        )
        .await
    }
}

pub struct ClientScenesChannel {
    service: Arc<ClientScenesService>,
}

impl ClientScenesChannel {
    pub fn new(service: Arc<ClientScenesService>) -> Self {
        Self { service }
    }

    async fn dispatch(&self, command: &str, _arg: &Value) -> Result<Value, Error> {
        match command {
            "list" => {
                let response = self
                    .service
                    .list()
                    .await
                    .map_err(crate::wire::service_error_to_rpc)?;
                Ok(json_to_value(response))
            }
            other => Err(method_not_found(other)),
        }
    }
}

impl<C: Send + Sync + 'static> ServerChannel<C> for ClientScenesChannel {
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

pub fn register_client_scenes_channel<C: Send + Sync + 'static>(
    server: &ChannelServer<C>,
    service: Arc<ClientScenesService>,
) {
    server.register_channel(CLIENT_SCENES, Arc::new(ClientScenesChannel::new(service)));
}

#[allow(dead_code)]
fn _args_used(arg: &Value) -> usize {
    args_from_value(arg).len()
}
