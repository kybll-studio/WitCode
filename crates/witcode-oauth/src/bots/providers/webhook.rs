//! Generic HTTP webhook bot provider (outbound delivery + inbound callbacks).

use std::time::{Duration, SystemTime, UNIX_EPOCH};

use reqwest::Client;
use serde_json::{json, Map, Value as Json};

use crate::bots::providers::{bot_str, json_body, load_credential, trimmed, BotEndpoints};
use crate::credential::CredentialAccess;
use crate::error::{ServiceError, ServiceResult};
use crate::http::fetch_provider_status;

const RETRY_DELAYS_MS: [u64; 3] = [0, 500, 1_500];

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_millis() as i64)
        .unwrap_or(0)
}

fn format_selection_command(selection: &Json, option_id: &str) -> String {
    let action = selection.get("action").and_then(Json::as_str).unwrap_or("");
    match action {
        "permission.respond" => option_id.to_owned(),
        "elicitation.respond" => match trimmed(selection.get("token")) {
            Some(token) => format!("/elicitation {token} {option_id}"),
            None => format!("/elicitation {option_id}"),
        },
        "model.provider.set" => format!("/model provider {option_id}"),
        "model.set" => format!("/model model {option_id}"),
        other => format!("/{} {option_id}", other.replace(".set", "")),
    }
}

fn build_selection_text(message: &Json) -> String {
    let text = message.get("text").and_then(Json::as_str).unwrap_or("");
    let Some(selection) = message.get("selection").filter(|value| value.is_object()) else {
        return text.to_owned();
    };
    let Some(options) = selection.get("options").and_then(Json::as_array) else {
        return text.to_owned();
    };
    let lines: Vec<String> = options
        .iter()
        .enumerate()
        .map(|(index, option)| {
            let label = option.get("label").and_then(Json::as_str).unwrap_or("");
            let description = trimmed(option.get("description"))
                .map(|value| format!(" - {value}"))
                .unwrap_or_default();
            let option_id = option.get("id").and_then(Json::as_str).unwrap_or("");
            format!(
                "{}. {label}{description}\n{}",
                index + 1,
                format_selection_command(selection, option_id)
            )
        })
        .collect();
    format!("{text}\n{}", lines.join("\n"))
}

async fn post_with_retry(
    client: &Client,
    url: &str,
    headers: &[(String, String)],
    body: Vec<u8>,
) -> ServiceResult<(bool, u16)> {
    let mut last_response: Option<(bool, u16)> = None;
    let mut last_error: Option<ServiceError> = None;
    for delay in RETRY_DELAYS_MS {
        if delay > 0 {
            tokio::time::sleep(Duration::from_millis(delay)).await;
        }
        match fetch_provider_status(
            client,
            reqwest::Method::POST,
            url,
            headers,
            Some(body.clone()),
            Duration::from_secs(15),
        )
        .await
        {
            Ok((ok, status)) => {
                if ok || (400..500).contains(&status) {
                    return Ok((ok, status));
                }
                last_response = Some((ok, status));
            }
            Err(error) => last_error = Some(error),
        }
    }
    if let Some(response) = last_response {
        return Ok(response);
    }
    Err(last_error.unwrap_or_else(|| ServiceError::new("Webhook request failed")))
}

pub async fn test_bot(
    client: &Client,
    _endpoints: &BotEndpoints,
    credentials: &dyn CredentialAccess,
    bot: &Json,
) -> ServiceResult<Json> {
    if !bot.get("enabled").and_then(Json::as_bool).unwrap_or(false) {
        return Ok(json!({ "ok": false, "message": "Webhook bot is disabled." }));
    }
    if bot_str(bot, "webhookSecretRef").is_none() {
        return Ok(json!({
            "ok": false,
            "message": "Webhook secret is missing. Configure a secret before exposing the callback endpoint.",
        }));
    }
    let Some(webhook_url) = bot_str(bot, "webhookUrl").map(ToOwned::to_owned) else {
        return Ok(json!({
            "ok": true,
            "message": "Webhook bot is enabled for inbound callbacks.",
        }));
    };
    let secret = load_credential(credentials, bot, "webhookSecretRef")?.unwrap_or_default();
    let header_name = bot_str(bot, "webhookAuthHeaderName").unwrap_or("x-witcode-bot-secret");
    let headers = vec![
        ("content-type".to_owned(), "application/json".to_owned()),
        (header_name.to_owned(), secret),
    ];
    let body = json_body(&json!({
        "type": "witcode.bot.test",
        "botId": bot_str(bot, "id").unwrap_or(""),
        "provider": "webhook",
        "sentAt": now_ms(),
    }));
    let (ok, status) = post_with_retry(client, &webhook_url, &headers, body).await?;
    Ok(json!({
        "ok": ok,
        "message": if ok {
            "Webhook outbound endpoint is reachable.".to_owned()
        } else {
            format!("Webhook outbound endpoint returned HTTP {status}.")
        },
    }))
}

pub async fn send_message(
    client: &Client,
    _endpoints: &BotEndpoints,
    credentials: &dyn CredentialAccess,
    bot: &Json,
    message: &Json,
) -> ServiceResult<()> {
    let Some(webhook_url) = bot_str(bot, "webhookUrl").map(ToOwned::to_owned) else {
        return Ok(());
    };
    let secret = if bot_str(bot, "webhookSecretRef").is_some() {
        load_credential(credentials, bot, "webhookSecretRef")?
    } else {
        None
    };
    let mut headers = vec![("content-type".to_owned(), "application/json".to_owned())];
    if let Some(secret) = secret {
        let header_name = bot_str(bot, "webhookAuthHeaderName").unwrap_or("x-witcode-bot-secret");
        headers.push((header_name.to_owned(), secret));
    }
    let elicitation = message.get("elicitation").filter(|value| !value.is_null());
    let mut payload = Map::new();
    payload.insert(
        "type".to_owned(),
        Json::String(
            if elicitation.is_some() {
                "witcode.bot.elicitation_request"
            } else {
                "witcode.bot.message"
            }
            .to_owned(),
        ),
    );
    payload.insert(
        "botId".to_owned(),
        Json::String(bot_str(bot, "id").unwrap_or("").to_owned()),
    );
    payload.insert("provider".to_owned(), Json::String("webhook".to_owned()));
    payload.insert(
        "userId".to_owned(),
        Json::String(bot_str(message, "providerUserId").unwrap_or("").to_owned()),
    );
    payload.insert(
        "text".to_owned(),
        Json::String(build_selection_text(message)),
    );
    if let Some(selection) = message.get("selection").filter(|value| !value.is_null()) {
        payload.insert("selection".to_owned(), selection.clone());
    }
    if let Some(elicitation) = elicitation {
        payload.insert("elicitation".to_owned(), elicitation.clone());
    }
    payload.insert("sentAt".to_owned(), json!(now_ms()));
    let (ok, status) = post_with_retry(
        client,
        &webhook_url,
        &headers,
        json_body(&Json::Object(payload)),
    )
    .await?;
    if !ok {
        return Err(ServiceError::new(format!(
            "Webhook outbound endpoint returned HTTP {status}"
        )));
    }
    Ok(())
}

fn parse_attachment(value: &Json, index: usize) -> Option<Json> {
    let object = value.as_object()?;
    let kind = object.get("kind").and_then(Json::as_str)?;
    if !matches!(kind, "image" | "audio" | "video" | "file") {
        return None;
    }
    let id = trimmed(value.get("id"))
        .map(ToOwned::to_owned)
        .unwrap_or_else(|| format!("webhook-{}", index + 1));
    let filename = trimmed(value.get("filename"))
        .map(ToOwned::to_owned)
        .unwrap_or_else(|| format!("{id}.{kind}"));
    let mime_type = trimmed(value.get("mimeType"))
        .map(ToOwned::to_owned)
        .unwrap_or_else(|| "application/octet-stream".to_owned());
    let mut attachment = Map::new();
    attachment.insert("id".to_owned(), Json::String(id));
    attachment.insert("kind".to_owned(), Json::String(kind.to_owned()));
    attachment.insert("filename".to_owned(), Json::String(filename));
    attachment.insert("mimeType".to_owned(), Json::String(mime_type));
    if let Some(size) = value
        .get("sizeBytes")
        .and_then(Json::as_f64)
        .filter(|size| size.is_finite())
    {
        if let Some(number) = serde_json::Number::from_f64(size) {
            attachment.insert("sizeBytes".to_owned(), Json::Number(number));
        }
    }
    for key in ["providerFileId", "downloadUrl", "dataBase64", "localPath"] {
        if let Some(text) = object.get(key).and_then(Json::as_str) {
            attachment.insert(key.to_owned(), Json::String(text.to_owned()));
        }
    }
    Some(Json::Object(attachment))
}

pub fn parse_callback(payload: &Json) -> Vec<Json> {
    let Some(object) = payload.as_object() else {
        return Vec::new();
    };
    let bot_id = object.get("botId").and_then(Json::as_str).unwrap_or("");
    let text = object.get("text").and_then(Json::as_str).unwrap_or("");
    let user_id = object.get("userId").and_then(Json::as_str).unwrap_or("");
    let attachments: Vec<Json> = object
        .get("attachments")
        .and_then(Json::as_array)
        .map(|items| {
            items
                .iter()
                .enumerate()
                .filter_map(|(index, item)| parse_attachment(item, index))
                .collect()
        })
        .unwrap_or_default();
    let elicitation_response =
        if object.get("type").and_then(Json::as_str) == Some("witcode.bot.elicitation_response") {
            let request_id = trimmed(object.get("requestId")).unwrap_or("");
            let action = object.get("action").and_then(Json::as_str).unwrap_or("");
            if !request_id.is_empty() && matches!(action, "accept" | "decline" | "cancel") {
                let mut response = Map::new();
                response.insert("requestId".to_owned(), Json::String(request_id.to_owned()));
                response.insert("action".to_owned(), Json::String(action.to_owned()));
                if let Some(content) = object.get("content").filter(|value| value.is_object()) {
                    response.insert("content".to_owned(), content.clone());
                }
                Some(Json::Object(response))
            } else {
                None
            }
        } else {
            None
        };
    if bot_id.is_empty()
        || (text.is_empty() && attachments.is_empty() && elicitation_response.is_none())
        || user_id.is_empty()
    {
        return Vec::new();
    }
    let mut inbound = Map::new();
    inbound.insert("botId".to_owned(), Json::String(bot_id.to_owned()));
    inbound.insert("text".to_owned(), Json::String(text.to_owned()));
    if !attachments.is_empty() {
        inbound.insert("attachments".to_owned(), Json::Array(attachments));
    }
    if let Some(elicitation_response) = elicitation_response {
        inbound.insert("elicitationResponse".to_owned(), elicitation_response);
    }
    let mut actor = Map::new();
    actor.insert("provider".to_owned(), Json::String("webhook".to_owned()));
    actor.insert("botId".to_owned(), Json::String(bot_id.to_owned()));
    actor.insert(
        "providerUserId".to_owned(),
        Json::String(user_id.to_owned()),
    );
    if let Some(display_name) = object.get("displayName").and_then(Json::as_str) {
        actor.insert(
            "displayName".to_owned(),
            Json::String(display_name.to_owned()),
        );
    }
    actor.insert(
        "chatType".to_owned(),
        Json::String(
            if object.get("chatType").and_then(Json::as_str) == Some("group") {
                "group"
            } else {
                "private"
            }
            .to_owned(),
        ),
    );
    if let Some(chat_id) = object.get("chatId").and_then(Json::as_str) {
        actor.insert("chatId".to_owned(), Json::String(chat_id.to_owned()));
    }
    if let Some(message_id) = object
        .get("messageId")
        .and_then(Json::as_str)
        .or_else(|| object.get("id").and_then(Json::as_str))
    {
        actor.insert(
            "providerMessageId".to_owned(),
            Json::String(message_id.to_owned()),
        );
    }
    inbound.insert("actor".to_owned(), Json::Object(actor));
    vec![Json::Object(inbound)]
}
