//! `bots` ServiceChannel adapter (34 methods, no events).

use std::sync::Arc;

use witcode_rpc::{
    BoxFuture, CancellationToken, ChannelServer, Error, EventListener, ServerChannel, Subscription,
    Value,
};

use crate::bots::service::BotsService;
use crate::wire::{
    args_from_value, event_not_found, method_not_found, optional_arg, optional_object_arg,
    required_arg, required_object_arg, string_arg, value_to_json,
};

pub const BOTS_CHANNEL_NAME: &str = witcode_shared::channels::service_channels::BOTS;

pub const BOTS_METHODS: [&str; 34] = [
    "beginFeishuRegistration",
    "beginWeixinRegistration",
    "createBindCode",
    "deleteBot",
    "getBotStates",
    "getConfig",
    "getGroupMemberNames",
    "getStatus",
    "getStorageIssues",
    "getTopicDetails",
    "getUserConfigOptions",
    "handleInboundMessage",
    "handleProviderCallback",
    "handleProviderCallbackResponse",
    "listBots",
    "listWorkspaceRefs",
    "pollFeishuRegistration",
    "pollWeixinRegistration",
    "readTopicResource",
    "reconcileGroupResult",
    "recoverStorage",
    "removeBotSecret",
    "replyToChannel",
    "resendGroupResult",
    "resetBotState",
    "retryPrivateDelivery",
    "retryTopicPreparation",
    "saveBot",
    "saveConfig",
    "setGroupEnabled",
    "syncAppRuntimePreferences",
    "testBot",
    "validateTopicResource",
    "watchAutomationRun",
];

pub struct BotsChannel {
    service: Arc<BotsService>,
}

impl BotsChannel {
    pub fn new(service: impl Into<Arc<BotsService>>) -> Self {
        Self {
            service: service.into(),
        }
    }

    pub fn service(&self) -> &Arc<BotsService> {
        &self.service
    }
}

fn void_result() -> Value {
    Value::Undefined
}

async fn dispatch(service: &BotsService, command: &str, arg: &Value) -> Result<Value, Error> {
    let args = args_from_value(arg);
    match command {
        "beginFeishuRegistration" => {
            let params = optional_object_arg(&args, 0, "params")?;
            let json = serde_json::Value::Object(params);
            let result = service
                .begin_feishu_registration(Some(&json))
                .await
                .map_err(Error::from)?;
            Ok(Value::from(result))
        }
        "beginWeixinRegistration" => {
            let result = service
                .begin_weixin_registration()
                .await
                .map_err(Error::from)?;
            Ok(Value::from(result))
        }
        "createBindCode" => {
            let params = optional_object_arg(&args, 0, "params")?;
            let result = service
                .create_bind_code(&serde_json::Value::Object(params))
                .await
                .map_err(Error::from)?;
            Ok(Value::from(result))
        }
        "deleteBot" => {
            let bot_id =
                required_arg(&args, 0, "botId").and_then(|value| string_arg(value, "botId"))?;
            service.delete_bot(&bot_id).await.map_err(Error::from)?;
            Ok(void_result())
        }
        "getBotStates" => {
            let result = service.get_bot_states().map_err(Error::from)?;
            Ok(Value::from(result))
        }
        "getConfig" => {
            let result = service.get_config().map_err(Error::from)?;
            Ok(Value::from(result))
        }
        "getGroupMemberNames" => {
            let params = required_object_arg(&args, 0, "params")?;
            let result = service
                .get_group_member_names(&serde_json::Value::Object(params))
                .await
                .map_err(Error::from)?;
            Ok(Value::from(result))
        }
        "getStatus" => {
            let result = service.get_status().map_err(Error::from)?;
            Ok(Value::from(result))
        }
        "getStorageIssues" => {
            let result = service.get_storage_issues().map_err(Error::from)?;
            Ok(Value::from(result))
        }
        "getTopicDetails" => {
            let params = required_object_arg(&args, 0, "params")?;
            let result = service
                .get_topic_details(&serde_json::Value::Object(params))
                .await
                .map_err(Error::from)?;
            Ok(Value::from(result))
        }
        "getUserConfigOptions" => {
            let _ = optional_object_arg(&args, 0, "params")?;
            let result = service.get_user_config_options().map_err(Error::from)?;
            Ok(Value::from(result))
        }
        "handleInboundMessage" => {
            let message = required_object_arg(&args, 0, "message")?;
            let result = service
                .handle_inbound_message(&serde_json::Value::Object(message))
                .await
                .map_err(Error::from)?;
            Ok(Value::from(serde_json::Value::Array(result)))
        }
        "handleProviderCallback" | "handleProviderCallbackResponse" => {
            let provider = required_arg(&args, 0, "provider")
                .and_then(|value| string_arg(value, "provider"))?;
            let payload = match optional_arg(&args, 1) {
                Some(value) => value_to_json(value),
                None => serde_json::Value::Null,
            };
            let result = if command == "handleProviderCallback" {
                service
                    .handle_provider_callback(&provider, &payload)
                    .await
                    .map_err(Error::from)?
            } else {
                service
                    .handle_provider_callback_response(&provider, &payload)
                    .await
                    .map_err(Error::from)?
            };
            Ok(Value::from(result))
        }
        "listBots" => {
            let result = service.list_bots().map_err(Error::from)?;
            Ok(Value::from(result))
        }
        "listWorkspaceRefs" => {
            let params = optional_object_arg(&args, 0, "params")?;
            let json = serde_json::Value::Object(params);
            let result = service
                .list_workspace_refs(Some(&json))
                .map_err(Error::from)?;
            Ok(Value::from(result))
        }
        "pollFeishuRegistration" => {
            let params = required_object_arg(&args, 0, "params")?;
            let result = service
                .poll_feishu_registration(&serde_json::Value::Object(params))
                .await
                .map_err(Error::from)?;
            Ok(Value::from(result))
        }
        "pollWeixinRegistration" => {
            let params = required_object_arg(&args, 0, "params")?;
            let result = service
                .poll_weixin_registration(&serde_json::Value::Object(params))
                .await
                .map_err(Error::from)?;
            Ok(Value::from(result))
        }
        "readTopicResource" => {
            let params = required_object_arg(&args, 0, "params")?;
            let result = service
                .read_topic_resource(&serde_json::Value::Object(params))
                .await
                .map_err(Error::from)?;
            Ok(Value::from(result))
        }
        "reconcileGroupResult" => {
            let params = required_object_arg(&args, 0, "params")?;
            let result = service
                .reconcile_group_result(&serde_json::Value::Object(params))
                .await
                .map_err(Error::from)?;
            Ok(Value::from(result))
        }
        "recoverStorage" => {
            let issues_value = required_arg(&args, 0, "issues")?;
            let issues = value_to_json(issues_value);
            service
                .recover_storage(&issues)
                .await
                .map_err(Error::from)?;
            Ok(void_result())
        }
        "removeBotSecret" => {
            let bot_id =
                required_arg(&args, 0, "botId").and_then(|value| string_arg(value, "botId"))?;
            let result = service
                .remove_bot_secret(&bot_id)
                .await
                .map_err(Error::from)?;
            Ok(Value::from(result))
        }
        "replyToChannel" => {
            let params = required_object_arg(&args, 0, "request")?;
            let result = service
                .reply_to_channel(&serde_json::Value::Object(params))
                .await
                .map_err(Error::from)?;
            Ok(Value::from(result))
        }
        "resendGroupResult" => {
            let params = required_object_arg(&args, 0, "params")?;
            let result = service
                .resend_group_result(&serde_json::Value::Object(params))
                .await
                .map_err(Error::from)?;
            Ok(Value::from(result))
        }
        "resetBotState" => {
            let context_key = required_arg(&args, 0, "contextKey")
                .and_then(|value| string_arg(value, "contextKey"))?;
            service.reset_bot_state(&context_key).map_err(Error::from)?;
            Ok(void_result())
        }
        "retryPrivateDelivery" => {
            let params = required_object_arg(&args, 0, "params")?;
            service
                .retry_private_delivery(&serde_json::Value::Object(params))
                .await
                .map_err(Error::from)?;
            Ok(void_result())
        }
        "retryTopicPreparation" => {
            let params = required_object_arg(&args, 0, "params")?;
            service
                .retry_topic_preparation(&serde_json::Value::Object(params))
                .await
                .map_err(Error::from)?;
            Ok(void_result())
        }
        "saveBot" => {
            let params = required_object_arg(&args, 0, "params")?;
            let result = service
                .save_bot(&serde_json::Value::Object(params))
                .await
                .map_err(Error::from)?;
            Ok(Value::from(result))
        }
        "saveConfig" => {
            let config = required_object_arg(&args, 0, "config")?;
            let result = service
                .save_config(&serde_json::Value::Object(config))
                .await
                .map_err(Error::from)?;
            Ok(Value::from(result))
        }
        "setGroupEnabled" => {
            let params = required_object_arg(&args, 0, "params")?;
            service
                .set_group_enabled(&serde_json::Value::Object(params))
                .await
                .map_err(Error::from)?;
            Ok(void_result())
        }
        "syncAppRuntimePreferences" => {
            let preferences = match optional_arg(&args, 0) {
                Some(value) => value_to_json(value),
                None => serde_json::Value::Null,
            };
            service
                .sync_app_runtime_preferences(&preferences)
                .await
                .map_err(Error::from)?;
            Ok(void_result())
        }
        "testBot" => {
            let bot_id =
                required_arg(&args, 0, "botId").and_then(|value| string_arg(value, "botId"))?;
            let result = service.test_bot(&bot_id).await.map_err(Error::from)?;
            Ok(Value::from(result))
        }
        "validateTopicResource" => {
            let params = required_object_arg(&args, 0, "params")?;
            service
                .validate_topic_resource(&serde_json::Value::Object(params))
                .await
                .map_err(Error::from)?;
            Ok(void_result())
        }
        "watchAutomationRun" => {
            let params = required_object_arg(&args, 0, "params")?;
            service
                .watch_automation_run(&serde_json::Value::Object(params))
                .await
                .map_err(Error::from)?;
            Ok(void_result())
        }
        other => Err(method_not_found(other)),
    }
}

impl<C: Send + Sync + 'static> ServerChannel<C> for BotsChannel {
    fn call<'a>(
        &'a self,
        _ctx: Arc<C>,
        command: &'a str,
        arg: Value,
        _cancellation_token: CancellationToken,
    ) -> BoxFuture<'a, Result<Value, Error>> {
        Box::pin(async move { dispatch(&self.service, command, &arg).await })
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

pub fn register_bots_channel<C: Send + Sync + 'static>(
    server: &ChannelServer<C>,
    service: impl Into<Arc<BotsService>>,
) {
    let channel: Arc<dyn ServerChannel<C>> = Arc::new(BotsChannel::new(service));
    server.register_channel(BOTS_CHANNEL_NAME, channel);
}
