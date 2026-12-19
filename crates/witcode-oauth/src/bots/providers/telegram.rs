//! Telegram Bot API provider adapter.

use reqwest::Client;
use serde_json::{json, Map, Value as Json};

use crate::bots::providers::{
    bot_str, json_body, load_credential, query_encode, trimmed, BotEndpoints,
    PROVIDER_DEFAULT_TIMEOUT,
};
use crate::credential::CredentialAccess;
use crate::error::{ServiceError, ServiceResult};
use crate::http::fetch_provider_json;

const TELEGRAM_CHUNK_LIMIT: usize = 3900;

async fn load_token(
    credentials: &dyn CredentialAccess,
    bot: &Json,
) -> ServiceResult<Option<String>> {
    load_credential(credentials, bot, "credentialRef")
}

fn token_missing_error() -> ServiceError {
    ServiceError::new("Telegram bot token is missing")
}

pub async fn test_bot(
    client: &Client,
    endpoints: &BotEndpoints,
    credentials: &dyn CredentialAccess,
    bot: &Json,
) -> ServiceResult<Json> {
    let Some(token) = load_token(credentials, bot).await? else {
        return Ok(json!({
            "ok": false,
            "message": "Telegram bot token is missing.",
        }));
    };
    let url = format!("{}/bot{token}/getMe", endpoints.telegram_base());
    let response = match fetch_provider_json(
        client,
        reqwest::Method::GET,
        &url,
        &[],
        None,
        PROVIDER_DEFAULT_TIMEOUT,
    )
    .await
    {
        Ok(response) => response,
        Err(error) => {
            return Ok(json!({ "ok": false, "message": error.message }));
        }
    };
    let payload = response.payload.unwrap_or(Json::Null);
    if payload.is_null() {
        return Ok(json!({
            "ok": false,
            "message": "Telegram getMe failed.",
        }));
    }
    let ok = payload.get("ok").and_then(Json::as_bool).unwrap_or(false);
    let message = if ok {
        "Telegram bot is reachable.".to_owned()
    } else {
        trimmed(payload.get("description"))
            .map(ToOwned::to_owned)
            .unwrap_or_else(|| "Telegram getMe failed.".to_owned())
    };
    Ok(json!({ "ok": ok, "message": message }))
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

fn encode_callback_data(selection: &Json, option_id: &str) -> String {
    let action = selection.get("action").and_then(Json::as_str).unwrap_or("");
    if action == "elicitation.respond" {
        let token = trimmed(selection.get("token")).unwrap_or("");
        return format!("zc:e:{token}:{option_id}");
    }
    if action == "queue.cancel" {
        return format!("zc:cmd:/queue-cancel {option_id}");
    }
    format!("zc:cmd:{}", format_selection_command(selection, option_id))
}

fn build_reply_markup(selection: &Json) -> Option<Json> {
    let options = selection.get("options")?.as_array()?;
    if options.is_empty() {
        return None;
    }
    let mut rows: Vec<Json> = Vec::new();
    for option in options {
        let label = option.get("label").and_then(Json::as_str).unwrap_or("");
        let option_id = option.get("id").and_then(Json::as_str).unwrap_or("");
        rows.push(json!([{
            "text": label,
            "callback_data": encode_callback_data(selection, option_id),
        }]));
    }
    if selection.get("showCancel").and_then(Json::as_bool) != Some(false) {
        let cancel_label = selection
            .get("cancelLabel")
            .and_then(Json::as_str)
            .unwrap_or("取消");
        rows.push(json!([{
            "text": cancel_label,
            "callback_data": "zc:cancel",
        }]));
    }
    Some(json!({ "inline_keyboard": rows }))
}

fn split_chunks(text: &str, limit: usize) -> Vec<String> {
    if text.chars().count() <= limit {
        return vec![text.to_owned()];
    }
    let mut chunks = Vec::new();
    let mut current = String::new();
    for ch in text.chars() {
        if current.chars().count() >= limit {
            chunks.push(std::mem::take(&mut current));
        }
        current.push(ch);
    }
    if !current.is_empty() {
        chunks.push(current);
    }
    chunks
}

pub async fn send_message(
    client: &Client,
    endpoints: &BotEndpoints,
    credentials: &dyn CredentialAccess,
    bot: &Json,
    message: &Json,
) -> ServiceResult<()> {
    let token = load_token(credentials, bot)
        .await?
        .ok_or_else(token_missing_error)?;
    let chat_id = bot_str(message, "providerUserId").unwrap_or("");
    if chat_id.is_empty() {
        return Err(ServiceError::new("Telegram delivery target is unavailable"));
    }
    let base = endpoints.telegram_base();
    let url = format!("{base}/bot{token}/sendMessage");
    let text = message.get("text").and_then(Json::as_str).unwrap_or("");
    let chunks = split_chunks(text, TELEGRAM_CHUNK_LIMIT);
    let selection = message.get("selection").filter(|value| value.is_object());
    let last_index = chunks.len().saturating_sub(1);
    for (index, chunk) in chunks.iter().enumerate() {
        let mut body = Map::new();
        body.insert("chat_id".to_owned(), Json::String(chat_id.to_owned()));
        body.insert("text".to_owned(), Json::String(chunk.clone()));
        let mut use_markdown = index == 0;
        if use_markdown {
            body.insert("parse_mode".to_owned(), Json::String("Markdown".to_owned()));
        }
        let send_markup = |body: &mut Map<String, Json>| {
            if index == last_index {
                if let Some(selection) = selection {
                    if let Some(markup) = build_reply_markup(selection) {
                        body.insert("reply_markup".to_owned(), markup);
                    }
                }
            }
        };
        send_markup(&mut body);
        let mut response = fetch_provider_json(
            client,
            reqwest::Method::POST,
            &url,
            &[("content-type".to_owned(), "application/json".to_owned())],
            Some(json_body(&Json::Object(body.clone()))),
            PROVIDER_DEFAULT_TIMEOUT,
        )
        .await?;
        let mut payload = response.payload.clone().unwrap_or(Json::Null);
        // Retry without Markdown parse_mode when Telegram rejects formatting.
        if !response.ok && response.status == 400 && use_markdown {
            let description = payload
                .get("description")
                .and_then(Json::as_str)
                .unwrap_or("")
                .to_lowercase();
            if description.is_empty()
                || description.contains("parse")
                || description.contains("entities")
                || description.contains("markdown")
            {
                body.remove("parse_mode");
                use_markdown = false;
                response = fetch_provider_json(
                    client,
                    reqwest::Method::POST,
                    &url,
                    &[("content-type".to_owned(), "application/json".to_owned())],
                    Some(json_body(&Json::Object(body))),
                    PROVIDER_DEFAULT_TIMEOUT,
                )
                .await?;
                payload = response.payload.clone().unwrap_or(Json::Null);
            }
        }
        let _ = use_markdown;
        let ok = response.ok && payload.get("ok").and_then(Json::as_bool) == Some(true);
        if !ok {
            let code = payload
                .get("error_code")
                .and_then(Json::as_i64)
                .map(|value| value.to_string())
                .unwrap_or_else(|| response.status.to_string());
            let description = payload
                .get("description")
                .and_then(Json::as_str)
                .unwrap_or("unknown delivery result");
            let mut error =
                ServiceError::new(format!("Telegram send failed ({code}): {description}"));
            if code == "403" || description.to_lowercase().contains("blocked") {
                error = error.with_kind("deliveryRejected");
            }
            return Err(error);
        }
    }
    Ok(())
}

pub async fn send_typing(
    client: &Client,
    endpoints: &BotEndpoints,
    credentials: &dyn CredentialAccess,
    bot: &Json,
    message: &Json,
) -> ServiceResult<()> {
    let Some(token) = load_token(credentials, bot).await? else {
        return Ok(());
    };
    let chat_id = bot_str(message, "providerUserId").unwrap_or("");
    if chat_id.is_empty() {
        return Ok(());
    }
    let url = format!("{}/bot{token}/sendChatAction", endpoints.telegram_base());
    let body = json_body(&json!({ "chat_id": chat_id, "action": "typing" }));
    let _ = fetch_provider_json(
        client,
        reqwest::Method::POST,
        &url,
        &[("content-type".to_owned(), "application/json".to_owned())],
        Some(body),
        PROVIDER_DEFAULT_TIMEOUT,
    )
    .await?;
    Ok(())
}

fn user_id_from(from: Option<&Json>) -> Option<String> {
    let from = from?;
    match from.get("id") {
        Some(Json::Number(number)) => Some(number.to_string()),
        Some(Json::String(text)) if !text.trim().is_empty() => Some(text.trim().to_owned()),
        _ => None,
    }
}

fn display_name_from(from: Option<&Json>) -> Option<String> {
    let from = from?;
    let username = trimmed(from.get("username"));
    let first_name = trimmed(from.get("first_name"));
    match (first_name, username) {
        (Some(name), _) => Some(name.to_owned()),
        (None, Some(username)) => Some(format!("@{username}")),
        _ => None,
    }
}

fn chat_type_from(chat: Option<&Json>) -> &'static str {
    match chat
        .and_then(|value| value.get("type"))
        .and_then(Json::as_str)
    {
        Some("private") => "private",
        _ => "group",
    }
}

fn parse_message_attachments(message: &Json) -> Vec<Json> {
    let mut attachments = Vec::new();
    if let Some(photos) = message.get("photo").and_then(Json::as_array) {
        if let Some(photo) = photos.last() {
            if let Some(file_id) = bot_str(photo, "file_id") {
                let prefix: String = file_id.chars().take(8).collect();
                let mut attachment = Map::new();
                attachment.insert("id".to_owned(), Json::String(file_id.to_owned()));
                attachment.insert("kind".to_owned(), Json::String("image".to_owned()));
                attachment.insert(
                    "filename".to_owned(),
                    Json::String(format!("photo-{prefix}.jpg")),
                );
                attachment.insert("mimeType".to_owned(), Json::String("image/jpeg".to_owned()));
                if let Some(size) = photo
                    .get("file_size")
                    .and_then(Json::as_f64)
                    .filter(|value| value.is_finite())
                {
                    if let Some(number) = serde_json::Number::from_f64(size) {
                        attachment.insert("sizeBytes".to_owned(), Json::Number(number));
                    }
                }
                attachment.insert(
                    "providerFileId".to_owned(),
                    Json::String(file_id.to_owned()),
                );
                attachments.push(Json::Object(attachment));
            }
        }
    }
    for (key, kind, default_mime, extension) in [
        ("document", "file", "application/octet-stream", "bin"),
        ("video", "video", "video/mp4", "mp4"),
        ("audio", "audio", "audio/mpeg", "mp3"),
        ("voice", "audio", "audio/ogg", "ogg"),
    ] {
        if let Some(media) = message.get(key).filter(|value| value.is_object()) {
            let Some(file_id) = bot_str(media, "file_id") else {
                continue;
            };
            let prefix: String = file_id.chars().take(8).collect();
            let filename = bot_str(media, "file_name")
                .map(ToOwned::to_owned)
                .unwrap_or_else(|| format!("{kind}-{prefix}.{extension}"));
            let mime_type = bot_str(media, "mime_type").unwrap_or(default_mime);
            let mut attachment = Map::new();
            attachment.insert("id".to_owned(), Json::String(file_id.to_owned()));
            attachment.insert("kind".to_owned(), Json::String(kind.to_owned()));
            attachment.insert("filename".to_owned(), Json::String(filename));
            attachment.insert("mimeType".to_owned(), Json::String(mime_type.to_owned()));
            if let Some(size) = media
                .get("file_size")
                .and_then(Json::as_f64)
                .filter(|value| value.is_finite())
            {
                if let Some(number) = serde_json::Number::from_f64(size) {
                    attachment.insert("sizeBytes".to_owned(), Json::Number(number));
                }
            }
            attachment.insert(
                "providerFileId".to_owned(),
                Json::String(file_id.to_owned()),
            );
            attachments.push(Json::Object(attachment));
        }
    }
    attachments
}

fn decode_callback_data(data: &str) -> String {
    if data == "zc:cancel" {
        return "/cancel".to_owned();
    }
    if let Some(rest) = data.strip_prefix("zc:e:") {
        let mut parts = rest.splitn(2, ':');
        let token = parts.next().unwrap_or("");
        let value = parts.next().unwrap_or("");
        if token.is_empty() && value.is_empty() {
            return "/elicitation".to_owned();
        }
        if value.is_empty() {
            return format!("/elicitation {token}");
        }
        return format!("/elicitation {token} {value}");
    }
    if let Some(rest) = data.strip_prefix("zc:cmd:") {
        return rest.to_owned();
    }
    if let Some(rest) = data.strip_prefix("zc:") {
        return format!("/{}", rest.replace(':', " "));
    }
    data.to_owned()
}

pub fn parse_callback(payload: &Json) -> Vec<Json> {
    if !payload.is_object() {
        return Vec::new();
    }
    let Some(bot_id) = trimmed(payload.get("botId")).map(ToOwned::to_owned) else {
        return Vec::new();
    };
    let update = payload
        .get("update")
        .filter(|value| value.is_object())
        .unwrap_or(payload);
    if let Some(message) = update.get("message").filter(|value| value.is_object()) {
        let from = message.get("from");
        let Some(user_id) = user_id_from(from) else {
            return Vec::new();
        };
        let text = message
            .get("text")
            .and_then(Json::as_str)
            .or_else(|| message.get("caption").and_then(Json::as_str))
            .unwrap_or("")
            .to_owned();
        let attachments = parse_message_attachments(message);
        if text.trim().is_empty() && attachments.is_empty() {
            return Vec::new();
        }
        let chat = message.get("chat");
        let chat_type = chat_type_from(chat);
        let mut actor = Map::new();
        actor.insert("provider".to_owned(), Json::String("telegram".to_owned()));
        actor.insert("botId".to_owned(), Json::String(bot_id.clone()));
        actor.insert("providerUserId".to_owned(), Json::String(user_id));
        if let Some(name) = display_name_from(from) {
            actor.insert("displayName".to_owned(), Json::String(name));
        }
        actor.insert("chatType".to_owned(), Json::String(chat_type.to_owned()));
        if chat_type == "group" {
            if let Some(chat_id) = chat.and_then(|value| value.get("id")) {
                let text_id = match chat_id {
                    Json::Number(number) => number.to_string(),
                    Json::String(text) => text.clone(),
                    _ => String::new(),
                };
                if !text_id.is_empty() {
                    actor.insert("chatId".to_owned(), Json::String(text_id));
                }
            }
        }
        if let Some(message_id) = message.get("message_id") {
            let text_id = match message_id {
                Json::Number(number) => number.to_string(),
                Json::String(text) => text.clone(),
                _ => String::new(),
            };
            if !text_id.is_empty() {
                actor.insert("providerMessageId".to_owned(), Json::String(text_id));
            }
        }
        let mut inbound = Map::new();
        inbound.insert("botId".to_owned(), Json::String(bot_id));
        inbound.insert("text".to_owned(), Json::String(text));
        if !attachments.is_empty() {
            inbound.insert("attachments".to_owned(), Json::Array(attachments));
        }
        inbound.insert("actor".to_owned(), Json::Object(actor));
        return vec![Json::Object(inbound)];
    }
    if let Some(callback) = update
        .get("callback_query")
        .filter(|value| value.is_object())
    {
        let Some(data) = trimmed(callback.get("data")).map(ToOwned::to_owned) else {
            return Vec::new();
        };
        let from = callback.get("from");
        let Some(user_id) = user_id_from(from) else {
            return Vec::new();
        };
        let command = decode_callback_data(&data);
        let mut actor = Map::new();
        actor.insert("provider".to_owned(), Json::String("telegram".to_owned()));
        actor.insert("botId".to_owned(), Json::String(bot_id.clone()));
        actor.insert("providerUserId".to_owned(), Json::String(user_id));
        if let Some(name) = display_name_from(from) {
            actor.insert("displayName".to_owned(), Json::String(name));
        }
        actor.insert("chatType".to_owned(), Json::String("private".to_owned()));
        let provider_message_id = callback
            .get("id")
            .and_then(|value| match value {
                Json::Number(number) => Some(number.to_string()),
                Json::String(text) => Some(text.clone()),
                _ => None,
            })
            .or_else(|| {
                callback
                    .get("message")
                    .and_then(|message| message.get("message_id"))
                    .and_then(|value| match value {
                        Json::Number(number) => Some(number.to_string()),
                        Json::String(text) => Some(text.clone()),
                        _ => None,
                    })
            });
        if let Some(message_id) = provider_message_id {
            actor.insert("providerMessageId".to_owned(), Json::String(message_id));
        }
        let mut inbound = Map::new();
        inbound.insert("botId".to_owned(), Json::String(bot_id));
        inbound.insert("text".to_owned(), Json::String(command));
        inbound.insert("actor".to_owned(), Json::Object(actor));
        return vec![Json::Object(inbound)];
    }
    Vec::new()
}

#[allow(dead_code)]
fn encoded_token_path(token: &str) -> String {
    query_encode(token)
}
