//! `oauth` ServiceChannel adapter (16 methods + `onDidChangeSession` event).

use std::sync::Arc;

use serde_json::Value as Json;
use witcode_rpc::{
    BoxFuture, CancellationToken, ChannelServer, Error, EventListener, ServerChannel, Subscription,
    Value,
};

use crate::error::ServiceResult;
use crate::oauth::service::{OAuthExpectedAvailability, OAuthService};
use crate::wire::{
    args_from_value, event_not_found, json_to_value, method_not_found, optional_string_arg,
    required_arg, string_arg, value_to_json,
};

pub const OAUTH_CHANNEL_NAME: &str = witcode_shared::channels::service_channels::O_AUTH;
pub const OAUTH_SESSION_EVENT: &str = "onDidChangeSession";

pub const OAUTH_METHODS: [&str; 16] = [
    "getProviders",
    "getActiveProvider",
    "startOAuth",
    "startOAuthWithPolling",
    "pollPendingOAuth",
    "handleCallback",
    "cancelPending",
    "refreshToken",
    "restoreSession",
    "restoreCachedSession",
    "restoreCachedSessionState",
    "getWebsiteSession",
    "getAccountAvailability",
    "refreshAccountProfile",
    "logout",
    "logoutAll",
];

pub const OAUTH_EVENTS: [&str; 1] = [OAUTH_SESSION_EVENT];

pub struct OAuthChannel {
    service: Arc<OAuthService>,
}

impl OAuthChannel {
    pub fn new(service: impl Into<Arc<OAuthService>>) -> Self {
        Self {
            service: service.into(),
        }
    }

    pub fn service(&self) -> &Arc<OAuthService> {
        &self.service
    }
}

fn wire_error(error: Error) -> crate::error::ServiceError {
    crate::error::ServiceError::new(error.to_string())
}

async fn dispatch(service: &OAuthService, command: &str, arg: &Value) -> ServiceResult<Value> {
    let args = args_from_value(arg);
    match command {
        "getProviders" => {
            let providers = service.get_providers().await;
            Ok(json_to_value(serde_json::to_value(providers)?))
        }
        "getActiveProvider" => {
            let provider = service.get_active_provider().await?;
            Ok(json_to_value(match provider {
                Some(provider) => Json::String(provider),
                None => Json::Null,
            }))
        }
        "startOAuth" => {
            let value = required_arg(&args, 0, "provider").map_err(wire_error)?;
            let provider = string_arg(value, "provider").map_err(wire_error)?;
            let started = service.start_oauth(&provider).await?;
            Ok(json_to_value(serde_json::to_value(started)?))
        }
        "startOAuthWithPolling" => {
            let value = required_arg(&args, 0, "provider").map_err(wire_error)?;
            let provider = string_arg(value, "provider").map_err(wire_error)?;
            let started = service.start_oauth_with_polling(&provider).await?;
            Ok(json_to_value(serde_json::to_value(started)?))
        }
        "pollPendingOAuth" => {
            let result = service.poll_pending_oauth().await?;
            Ok(json_to_value(result))
        }
        "handleCallback" => {
            let value = required_arg(&args, 0, "url").map_err(wire_error)?;
            let url = string_arg(value, "url").map_err(wire_error)?;
            let result = service.handle_callback(&url).await?;
            Ok(json_to_value(result))
        }
        "cancelPending" => {
            let provider = optional_string_arg(&args, 0, "provider").map_err(wire_error)?;
            service.cancel_pending(provider).await?;
            Ok(Value::Undefined)
        }
        "refreshToken" => {
            let provider = optional_string_arg(&args, 0, "provider").map_err(wire_error)?;
            service.refresh_token(provider).await?;
            Ok(Value::Undefined)
        }
        "restoreSession" => {
            let result = service.restore_session().await?;
            Ok(json_to_value(result.unwrap_or(Json::Null)))
        }
        "restoreCachedSession" => {
            let result = service.restore_cached_session().await?;
            Ok(json_to_value(result.unwrap_or(Json::Null)))
        }
        "restoreCachedSessionState" => {
            let state = service.restore_cached_session_state().await?;
            Ok(json_to_value(state.to_json()))
        }
        "getWebsiteSession" => {
            let session = service.get_website_session().await?;
            Ok(json_to_value(
                serde_json::to_value(session).unwrap_or(Json::Null),
            ))
        }
        "getAccountAvailability" => {
            let availability = service.get_account_availability().await?;
            Ok(json_to_value(serde_json::to_value(availability)?))
        }
        "refreshAccountProfile" => {
            let expected = match args.first() {
                None | Some(Value::Undefined) | Some(Value::Null) => None,
                Some(value) => {
                    let json = value_to_json(value);
                    if !json.is_object() {
                        return Err(crate::error::ServiceError::new(
                            "expected must be an object",
                        ));
                    }
                    Some(OAuthExpectedAvailability::from_json(&json))
                }
            };
            let availability = service.refresh_account_profile(expected).await?;
            Ok(json_to_value(serde_json::to_value(availability)?))
        }
        "logout" => {
            let provider = optional_string_arg(&args, 0, "provider").map_err(wire_error)?;
            service.logout(provider).await?;
            Ok(Value::Undefined)
        }
        "logoutAll" => {
            service.logout_all().await?;
            Ok(Value::Undefined)
        }
        _ => Ok(Value::Undefined),
    }
}

impl<C: Send + Sync + 'static> ServerChannel<C> for OAuthChannel {
    fn call<'a>(
        &'a self,
        _ctx: Arc<C>,
        command: &'a str,
        arg: Value,
        _cancellation_token: CancellationToken,
    ) -> BoxFuture<'a, Result<Value, Error>> {
        let command_owned = command.to_owned();
        Box::pin(async move {
            if !OAUTH_METHODS.contains(&command_owned.as_str()) {
                return Err(method_not_found(&command_owned));
            }
            dispatch(&self.service, &command_owned, &arg)
                .await
                .map_err(Into::into)
        })
    }

    fn listen(
        &self,
        _ctx: Arc<C>,
        event: &str,
        _arg: Value,
        listener: EventListener,
    ) -> Result<Subscription, Error> {
        match event {
            OAUTH_SESSION_EVENT => Ok(self.service.subscribe_session_changes(listener)),
            other => Err(event_not_found(other)),
        }
    }
}

pub fn register_oauth_channel<C: Send + Sync + 'static>(
    server: &ChannelServer<C>,
    service: impl Into<Arc<OAuthService>>,
) {
    server.register_channel(OAUTH_CHANNEL_NAME, Arc::new(OAuthChannel::new(service)));
}
