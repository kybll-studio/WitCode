//! Bot provider network adapters (Feishu/Lark, Weixin iLink, Webhook,
//! Telegram) plus Feishu/Weixin registration endpoints.

pub mod feishu;
pub mod telegram;
pub mod webhook;
pub mod weixin;

use std::time::Duration;

use reqwest::Client;
use serde_json::{json, Value as Json};

use crate::credential::CredentialAccess;
use crate::error::{ServiceError, ServiceResult};

#[derive(Debug, Clone)]
pub struct BotEndpoints {
    pub feishu_open_base_url: String,
    pub lark_open_base_url: String,
    pub feishu_accounts_base_url: String,
    pub lark_accounts_base_url: String,
    pub weixin_ilink_base_url: String,
    pub telegram_api_base_url: String,
}

impl Default for BotEndpoints {
    fn default() -> Self {
        Self {
            feishu_open_base_url: "https://open.feishu.cn".to_owned(),
            lark_open_base_url: "https://open.larksuite.com".to_owned(),
            feishu_accounts_base_url: "https://accounts.feishu.cn".to_owned(),
            lark_accounts_base_url: "https://accounts.larksuite.com".to_owned(),
            weixin_ilink_base_url: "https://ilinkai.weixin.qq.com".to_owned(),
            telegram_api_base_url: "https://api.telegram.org".to_owned(),
        }
    }
}

impl BotEndpoints {
    pub fn feishu_open_base(&self, provider: &str) -> String {
        let base = if provider == "lark" {
            &self.lark_open_base_url
        } else {
            &self.feishu_open_base_url
        };
        base.trim_end_matches('/').to_owned()
    }

    pub fn feishu_accounts_base(&self, domain: &str) -> String {
        let base = if domain == "lark" {
            &self.lark_accounts_base_url
        } else {
            &self.feishu_accounts_base_url
        };
        base.trim_end_matches('/').to_owned()
    }

    pub fn weixin_base(&self) -> String {
        self.weixin_ilink_base_url.trim_end_matches('/').to_owned()
    }

    pub fn telegram_base(&self) -> String {
        self.telegram_api_base_url.trim_end_matches('/').to_owned()
    }
}

pub const FEISHU_TIMEOUT: Duration = Duration::from_secs(10);
pub const FEISHU_DOWNLOAD_TIMEOUT: Duration = Duration::from_secs(30);
pub const WEIXIN_LOGIN_TIMEOUT: Duration = Duration::from_secs(30);
pub const WEIXIN_UPDATES_TIMEOUT: Duration = Duration::from_secs(90);
pub const PROVIDER_DEFAULT_TIMEOUT: Duration = Duration::from_secs(15);

pub fn trimmed(value: Option<&Json>) -> Option<&str> {
    value
        .and_then(Json::as_str)
        .map(str::trim)
        .filter(|text| !text.is_empty())
}

pub fn bot_str<'a>(bot: &'a Json, key: &str) -> Option<&'a str> {
    trimmed(bot.get(key))
}

pub fn load_credential(
    credentials: &dyn CredentialAccess,
    bot: &Json,
    ref_key: &str,
) -> ServiceResult<Option<String>> {
    let Some(reference) = bot_str(bot, ref_key) else {
        return Ok(None);
    };
    let Some(value) = credentials.load(reference)? else {
        return Ok(None);
    };
    let trimmed_value = value.trim();
    if trimmed_value.is_empty() {
        Ok(None)
    } else {
        Ok(Some(trimmed_value.to_owned()))
    }
}

pub fn provider_not_found_error(provider: &str) -> ServiceError {
    ServiceError::new(format!("Unsupported bot provider: {provider}"))
}

pub fn json_body(value: &Json) -> Vec<u8> {
    serde_json::to_vec(value).unwrap_or_else(|_| b"{}".to_vec())
}

pub fn query_encode(value: &str) -> String {
    url::form_urlencoded::byte_serialize(value.as_bytes()).collect()
}

pub fn json_string_property<'a>(value: &'a Json, key: &str) -> Option<&'a str> {
    value.get(key).and_then(Json::as_str)
}

/// Resolve a bot display name from the provider API (best effort).
pub async fn resolve_name(
    client: &Client,
    endpoints: &BotEndpoints,
    credentials: &dyn CredentialAccess,
    bot: &Json,
) -> ServiceResult<Option<String>> {
    let provider = bot_str(bot, "provider").unwrap_or("");
    match provider {
        "feishu" | "lark" => {
            feishu::resolve_display_name(client, endpoints, credentials, bot).await
        }
        "webhook" => Ok(trimmed(bot.get("webhookUrl")).map(|_| "Webhook".to_owned())),
        _ => Ok(None),
    }
}

/// `testBot` adapter behavior. Returns `{ok, message, provider}`.
pub async fn test_bot(
    client: &Client,
    endpoints: &BotEndpoints,
    credentials: &dyn CredentialAccess,
    bot: &Json,
) -> ServiceResult<Json> {
    let provider = bot_str(bot, "provider").unwrap_or("");
    let result = match provider {
        "feishu" | "lark" => feishu::test_bot(client, endpoints, credentials, bot).await,
        "weixin" => weixin::test_bot(client, endpoints, credentials, bot).await,
        "webhook" => webhook::test_bot(client, endpoints, credentials, bot).await,
        "telegram" => telegram::test_bot(client, endpoints, credentials, bot).await,
        other => {
            return Ok(json!({
                "ok": false,
                "message": format!("{other} is reserved for a future version."),
                "provider": other,
            }))
        }
    }?;
    let mut object = result.as_object().cloned().unwrap_or_default();
    object.insert("provider".to_owned(), Json::String(provider.to_owned()));
    Ok(Json::Object(object))
}

/// Send one outbound message through the bot provider. Returns the provider
/// message id when the platform returns one.
pub async fn send_outbound(
    client: &Client,
    endpoints: &BotEndpoints,
    credentials: &dyn CredentialAccess,
    bot: &Json,
    message: &Json,
    delivery_id: Option<&str>,
) -> ServiceResult<Option<String>> {
    let provider = bot_str(bot, "provider").unwrap_or("");
    match provider {
        "feishu" | "lark" => {
            feishu::send_message(client, endpoints, credentials, bot, message, delivery_id).await
        }
        "weixin" => weixin::send_message(client, endpoints, credentials, bot, message).await,
        "webhook" => {
            webhook::send_message(client, endpoints, credentials, bot, message).await?;
            Ok(None)
        }
        "telegram" => {
            telegram::send_message(client, endpoints, credentials, bot, message).await?;
            Ok(None)
        }
        other => Err(provider_not_found_error(other)),
    }
}

/// Send a typing indicator (best effort; provider errors are ignored by callers).
pub async fn send_typing(
    client: &Client,
    endpoints: &BotEndpoints,
    credentials: &dyn CredentialAccess,
    bot: &Json,
    message: &Json,
) -> ServiceResult<()> {
    let provider = bot_str(bot, "provider").unwrap_or("");
    match provider {
        "telegram" => telegram::send_typing(client, endpoints, credentials, bot, message).await,
        "weixin" => weixin::send_typing(client, endpoints, credentials, bot, message).await,
        _ => Ok(()),
    }
}

/// Parses a provider callback payload into inbound messages.
pub fn parse_callback(provider: &str, payload: &Json) -> Vec<Json> {
    match provider {
        "feishu" | "lark" => feishu::parse_callback(payload),
        "weixin" => weixin::parse_callback(payload),
        "webhook" => webhook::parse_callback(payload),
        "telegram" => telegram::parse_callback(payload),
        _ => Vec::new(),
    }
}

/// Resolves the display name of an inbound actor.
pub async fn resolve_actor_display_name(
    client: &Client,
    endpoints: &BotEndpoints,
    credentials: &dyn CredentialAccess,
    bot: &Json,
    actor: &Json,
) -> ServiceResult<Option<String>> {
    let provider = bot_str(bot, "provider").unwrap_or("");
    match provider {
        "feishu" | "lark" => {
            feishu::resolve_actor_display_name(client, endpoints, credentials, bot, actor).await
        }
        _ => Ok(None),
    }
}

pub async fn get_group_info(
    client: &Client,
    endpoints: &BotEndpoints,
    credentials: &dyn CredentialAccess,
    bot: &Json,
    chat_id: &str,
) -> ServiceResult<Option<Json>> {
    let provider = bot_str(bot, "provider").unwrap_or("");
    match provider {
        "feishu" | "lark" => {
            feishu::get_group_info(client, endpoints, credentials, bot, chat_id).await
        }
        _ => Ok(None),
    }
}

pub async fn get_group_member_names(
    client: &Client,
    endpoints: &BotEndpoints,
    credentials: &dyn CredentialAccess,
    bot: &Json,
    chat_id: &str,
) -> ServiceResult<Json> {
    let provider = bot_str(bot, "provider").unwrap_or("");
    match provider {
        "feishu" | "lark" => {
            feishu::get_group_member_names(client, endpoints, credentials, bot, chat_id).await
        }
        _ => Err(ServiceError::new(
            "Group member names are unavailable for this provider.",
        )),
    }
}

pub async fn read_topic_resource_message(
    client: &Client,
    endpoints: &BotEndpoints,
    credentials: &dyn CredentialAccess,
    bot: &Json,
    target: &Json,
) -> ServiceResult<Json> {
    let provider = bot_str(bot, "provider").unwrap_or("");
    match provider {
        "feishu" | "lark" => {
            feishu::read_topic_resource_message(client, endpoints, credentials, bot, target).await
        }
        _ => Err(ServiceError::new(
            "Archived resource must be readable in the same topic",
        )),
    }
}

#[allow(clippy::too_many_arguments)]
pub async fn download_attachment(
    client: &Client,
    endpoints: &BotEndpoints,
    credentials: &dyn CredentialAccess,
    bot: &Json,
    message: &Json,
    attachment: &Json,
) -> ServiceResult<Option<(Vec<u8>, String)>> {
    let provider = bot_str(bot, "provider").unwrap_or("");
    match provider {
        "feishu" | "lark" => {
            feishu::download_attachment(client, endpoints, credentials, bot, message, attachment)
                .await
        }
        "weixin" => {
            weixin::download_attachment(client, endpoints, credentials, bot, attachment).await
        }
        _ => Ok(None),
    }
}
