//! Weixin iLink bot provider and QR login registration flow.

use base64::Engine;
use reqwest::Client;
use serde_json::{json, Map, Value as Json};
use uuid::Uuid;

use crate::bots::providers::{
    bot_str, json_body, load_credential, query_encode, trimmed, BotEndpoints,
    PROVIDER_DEFAULT_TIMEOUT, WEIXIN_LOGIN_TIMEOUT, WEIXIN_UPDATES_TIMEOUT,
};
use crate::credential::CredentialAccess;
use crate::error::{ServiceError, ServiceResult};
use crate::http::{fetch_provider_json, ProviderJsonResponse};

const WEIXIN_BOT_API_PREFIX: &str = "/ilink/bot";
const WEIXIN_LOGIN_INTERVAL_SECONDS: i64 = 3;
const WEIXIN_LOGIN_EXPIRE_SECONDS: i64 = 120;

fn weixin_login_base(endpoints: &BotEndpoints) -> String {
    endpoints.weixin_base()
}

fn unwrap_data(payload: &Json) -> Json {
    let Some(object) = payload.as_object() else {
        return json!({});
    };
    let mut result = object.clone();
    if let Some(Json::Object(data)) = object.get("data") {
        for (key, value) in data {
            result.insert(key.clone(), value.clone());
        }
    }
    Json::Object(result)
}

async fn get_weixin_login_json(
    client: &Client,
    endpoints: &BotEndpoints,
    path: &str,
) -> ServiceResult<Json> {
    let url = format!(
        "{}{WEIXIN_BOT_API_PREFIX}{path}",
        weixin_login_base(endpoints)
    );
    let response = fetch_provider_json(
        client,
        reqwest::Method::GET,
        &url,
        &[("iLink-App-ClientVersion".to_owned(), "1".to_owned())],
        None,
        WEIXIN_LOGIN_TIMEOUT,
    )
    .await?;
    if !response.ok {
        return Err(ServiceError::new(format!(
            "Weixin login {path} failed: HTTP {}",
            response.status
        )));
    }
    let payload = unwrap_data(&response.payload.unwrap_or(Json::Null));
    let ret = payload.get("ret").and_then(Json::as_f64);
    let errcode = payload.get("errcode").and_then(Json::as_f64);
    if ret.map(|value| value != 0.0).unwrap_or(false)
        || errcode.map(|value| value != 0.0).unwrap_or(false)
    {
        let errmsg = trimmed(payload.get("errmsg")).map(ToOwned::to_owned);
        let fallback = format!(
            "ret={} errcode={}",
            ret.map(|value| value.to_string()).unwrap_or_default(),
            errcode.map(|value| value.to_string()).unwrap_or_default()
        )
        .trim()
        .to_owned();
        return Err(ServiceError::new(errmsg.unwrap_or(fallback)));
    }
    Ok(payload)
}

pub async fn begin_registration(
    client: &Client,
    endpoints: &BotEndpoints,
    now_ms: i64,
) -> ServiceResult<Json> {
    let payload = get_weixin_login_json(client, endpoints, "/get_bot_qrcode?bot_type=3").await?;
    let qr_code = trimmed(payload.get("qrcode"))
        .or_else(|| trimmed(payload.get("qr_code")))
        .map(ToOwned::to_owned);
    let qr_url = trimmed(payload.get("qrcode_img_content"))
        .or_else(|| trimmed(payload.get("qrcode_url")))
        .map(ToOwned::to_owned)
        .or_else(|| qr_code.clone());
    let (Some(qr_code), Some(qr_url)) = (qr_code, qr_url) else {
        return Err(ServiceError::new("Weixin login did not return a QR code."));
    };
    let expire_seconds = payload
        .get("expires_in")
        .and_then(Json::as_f64)
        .filter(|value| value.is_finite())
        .map(|value| value as i64)
        .unwrap_or(WEIXIN_LOGIN_EXPIRE_SECONDS);
    Ok(json!({
        "qrCode": qr_code,
        "qrUrl": qr_url,
        "interval": WEIXIN_LOGIN_INTERVAL_SECONDS,
        "expiresAt": now_ms + expire_seconds * 1000,
    }))
}

fn normalize_qr_status(status: Option<&Json>) -> &'static str {
    match status {
        Some(Json::Number(number)) => match number.as_i64() {
            Some(0) => "pending",
            Some(1) => "scanned",
            Some(2) => "success",
            Some(3) | Some(4) => "expired",
            _ => {
                if let Some(float) = number.as_f64() {
                    if float == 0.0 {
                        "pending"
                    } else if float == 1.0 {
                        "scanned"
                    } else if float == 2.0 {
                        "success"
                    } else if float == 3.0 || float == 4.0 {
                        "expired"
                    } else {
                        "pending"
                    }
                } else {
                    "pending"
                }
            }
        },
        Some(Json::String(text)) => match text.to_lowercase().as_str() {
            "confirmed" | "confirm" | "authorized" | "success" | "ok" => "success",
            "scaned" | "scanned" | "scan" | "confirmed_wait" => "scanned",
            "expired" | "timeout" | "cancel" | "cancelled" | "canceled" => "expired",
            "error" | "failed" | "fail" => "error",
            _ => "pending",
        },
        _ => "pending",
    }
}

pub async fn poll_registration(
    client: &Client,
    endpoints: &BotEndpoints,
    params: &Json,
) -> ServiceResult<Json> {
    let qr_code = trimmed(params.get("qrCode"))
        .ok_or_else(|| ServiceError::new("qrCode is required"))?
        .to_owned();
    let path = format!("/get_qrcode_status?qrcode={}", query_encode(&qr_code));
    let payload = match get_weixin_login_json(client, endpoints, &path).await {
        Ok(payload) => payload,
        Err(error) => {
            // Timeouts represent a long-hanging mobile confirmation, not failure.
            let timeout = error.name == "TimeoutError"
                || error.name == "Error" && error.message.to_lowercase().contains("timed out");
            if timeout {
                return Ok(json!({
                    "status": "pending",
                    "interval": WEIXIN_LOGIN_INTERVAL_SECONDS,
                }));
            }
            return Err(error);
        }
    };
    let status_value = payload
        .get("status")
        .or_else(|| payload.get("qrcode_status"))
        .or_else(|| payload.get("qr_status"));
    let status = normalize_qr_status(status_value);
    match status {
        "success" => {
            let bot_token = trimmed(payload.get("bot_token"))
                .or_else(|| trimmed(payload.get("token")))
                .map(ToOwned::to_owned);
            let Some(bot_token) = bot_token else {
                return Ok(json!({
                    "status": "error",
                    "message": "Weixin login succeeded but did not return bot_token.",
                }));
            };
            let bot_id = trimmed(payload.get("ilink_bot_id"))
                .or_else(|| trimmed(payload.get("bot_id")))
                .map(ToOwned::to_owned);
            let mut result = Map::new();
            result.insert("status".to_owned(), Json::String("success".to_owned()));
            result.insert("botToken".to_owned(), Json::String(bot_token));
            if let Some(bot_id) = bot_id {
                result.insert("botId".to_owned(), Json::String(bot_id));
            }
            Ok(Json::Object(result))
        }
        "expired" => Ok(json!({ "status": "expired" })),
        "error" => {
            let message = trimmed(payload.get("errmsg"))
                .map(ToOwned::to_owned)
                .unwrap_or_else(|| "Weixin login failed.".to_owned());
            Ok(json!({ "status": "error", "message": message }))
        }
        other => Ok(json!({
            "status": other,
            "interval": WEIXIN_LOGIN_INTERVAL_SECONDS,
        })),
    }
}

// ---------------------------------------------------------------------------
// iLink Bot API
// ---------------------------------------------------------------------------

fn random_uin_header() -> String {
    let uuid = Uuid::new_v4();
    let bytes = uuid.as_bytes();
    let value = u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]);
    base64::engine::general_purpose::STANDARD.encode(value.to_string())
}

async fn load_token(
    credentials: &dyn CredentialAccess,
    bot: &Json,
) -> ServiceResult<Option<String>> {
    load_credential(credentials, bot, "credentialRef")
}

fn api_headers(token: &str) -> Vec<(String, String)> {
    vec![
        ("content-type".to_owned(), "application/json".to_owned()),
        ("AuthorizationType".to_owned(), "ilink_bot_token".to_owned()),
        ("Authorization".to_owned(), format!("Bearer {token}")),
        ("X-WECHAT-UIN".to_owned(), random_uin_header()),
    ]
}

async fn post_weixin_json(
    client: &Client,
    endpoints: &BotEndpoints,
    token: &str,
    path: &str,
    mut body: Json,
    timeout: std::time::Duration,
) -> ServiceResult<ProviderJsonResponse> {
    let url = format!("{}{WEIXIN_BOT_API_PREFIX}{path}", endpoints.weixin_base());
    if let Some(object) = body.as_object_mut() {
        if !object.contains_key("base_info") {
            object.insert(
                "base_info".to_owned(),
                json!({ "channel_version": "2.0.0" }),
            );
        }
    }
    let response = fetch_provider_json(
        client,
        reqwest::Method::POST,
        &url,
        &api_headers(token),
        Some(json_body(&body)),
        timeout,
    )
    .await?;
    Ok(response)
}

fn weixin_api_error(path: &str, response: &ProviderJsonResponse) -> Option<ServiceError> {
    if !response.ok {
        return Some(ServiceError::new(format!(
            "Weixin iLink {path} failed: HTTP {}",
            response.status
        )));
    }
    let payload = response.payload.clone().unwrap_or(Json::Null);
    let ret = payload.get("ret").and_then(Json::as_f64);
    let errcode = payload.get("errcode").and_then(Json::as_f64);
    if ret.map(|value| value != 0.0).unwrap_or(false)
        || errcode.map(|value| value != 0.0).unwrap_or(false)
    {
        let message = trimmed(payload.get("errmsg"))
            .or_else(|| trimmed(payload.get("message")))
            .map(ToOwned::to_owned)
            .unwrap_or_else(|| {
                format!(
                    "ret={} errcode={}",
                    ret.map(|value| value.to_string()).unwrap_or_default(),
                    errcode.map(|value| value.to_string()).unwrap_or_default()
                )
            });
        return Some(ServiceError::new(format!(
            "Weixin iLink {path} failed: {message}"
        )));
    }
    None
}

pub async fn test_bot(
    client: &Client,
    endpoints: &BotEndpoints,
    credentials: &dyn CredentialAccess,
    bot: &Json,
) -> ServiceResult<Json> {
    if !bot.get("enabled").and_then(Json::as_bool).unwrap_or(false) {
        return Ok(json!({ "ok": false, "message": "Weixin bot is disabled." }));
    }
    let Some(token) = load_token(credentials, bot).await? else {
        return Ok(json!({
            "ok": false,
            "message": "Weixin iLink bot token is missing. Scan the Weixin login QR code first.",
        }));
    };
    let response = match post_weixin_json(
        client,
        endpoints,
        &token,
        "/getconfig",
        json!({}),
        PROVIDER_DEFAULT_TIMEOUT,
    )
    .await
    {
        Ok(response) => response,
        Err(error) => return Ok(json!({ "ok": false, "message": error.message })),
    };
    if let Some(error) = weixin_api_error("/getconfig", &response) {
        return Ok(json!({ "ok": false, "message": error.message }));
    }
    Ok(json!({ "ok": true, "message": "Weixin iLink API is reachable." }))
}

fn normalize_weixin_line_endings(text: &str) -> String {
    text.replace("\r\n", "\n").replace('\n', "\r\n")
}

pub async fn send_message(
    client: &Client,
    endpoints: &BotEndpoints,
    credentials: &dyn CredentialAccess,
    bot: &Json,
    message: &Json,
) -> ServiceResult<Option<String>> {
    let token = load_token(credentials, bot).await?.ok_or_else(|| {
        ServiceError::new("Weixin iLink bot token is missing. Scan the Weixin login QR code first.")
    })?;
    let to_user_id = bot_str(message, "providerUserId").unwrap_or("");
    if to_user_id.is_empty() {
        return Err(ServiceError::new("Weixin delivery target is unavailable"));
    }
    let from_user_id = bot_str(bot, "providerUserId").unwrap_or("");
    let text = message.get("text").and_then(Json::as_str).unwrap_or("");
    let mut msg = Map::new();
    msg.insert(
        "from_user_id".to_owned(),
        Json::String(from_user_id.to_owned()),
    );
    msg.insert("to_user_id".to_owned(), Json::String(to_user_id.to_owned()));
    msg.insert(
        "client_id".to_owned(),
        Json::String(format!("witcode-weixin-{}", Uuid::new_v4())),
    );
    msg.insert("message_type".to_owned(), json!(2));
    msg.insert("message_state".to_owned(), json!(2));
    if let Some(context_token) = bot_str(message, "providerContextToken") {
        msg.insert(
            "context_token".to_owned(),
            Json::String(context_token.to_owned()),
        );
    }
    msg.insert(
        "item_list".to_owned(),
        json!([
            {
                "type": 1,
                "text_item": { "text": normalize_weixin_line_endings(text) }
            }
        ]),
    );
    let response = post_weixin_json(
        client,
        endpoints,
        &token,
        "/sendmessage",
        json!({ "msg": Json::Object(msg) }),
        PROVIDER_DEFAULT_TIMEOUT,
    )
    .await?;
    if let Some(error) = weixin_api_error("/sendmessage", &response) {
        return Err(error);
    }
    Ok(response
        .payload
        .as_ref()
        .and_then(|payload| trimmed(payload.get("message_id")))
        .map(ToOwned::to_owned))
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
    let to_user_id = bot_str(message, "providerUserId").unwrap_or("");
    if to_user_id.is_empty() {
        return Ok(());
    }
    let config = post_weixin_json(
        client,
        endpoints,
        &token,
        "/getconfig",
        json!({}),
        PROVIDER_DEFAULT_TIMEOUT,
    )
    .await?;
    let _ = config;
    let response = post_weixin_json(
        client,
        endpoints,
        &token,
        "/sendtyping",
        json!({
            "to_user_id": to_user_id,
            "typing": true,
            "status": 1,
        }),
        PROVIDER_DEFAULT_TIMEOUT,
    )
    .await?;
    if let Some(error) = weixin_api_error("/sendtyping", &response) {
        return Err(error);
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Callback parsing
// ---------------------------------------------------------------------------

fn first_string(value: &Json, keys: &[&str]) -> Option<String> {
    for key in keys {
        if let Some(text) = trimmed(value.get(*key)) {
            return Some(text.to_owned());
        }
    }
    None
}

fn first_nested_string(value: &Json, parents: &[&str], keys: &[&str]) -> Option<String> {
    if let Some(text) = first_string(value, keys) {
        return Some(text);
    }
    for parent in parents {
        if let Some(child) = value.get(*parent) {
            if let Some(text) = first_string(child, keys) {
                return Some(text);
            }
        }
    }
    None
}

fn infer_attachment_kind(item: &Json, filename: &str) -> &'static str {
    let type_text = ["type", "msg_type", "media_type", "mime_type"]
        .iter()
        .filter_map(|key| item.get(*key).and_then(Json::as_str))
        .collect::<Vec<_>>()
        .join(" ")
        .to_lowercase();
    if type_text.contains("image") || item.get("image_item").is_some() {
        return "image";
    }
    if type_text.contains("audio")
        || type_text.contains("voice")
        || item.get("audio_item").is_some()
    {
        return "audio";
    }
    if type_text.contains("video") || item.get("video_item").is_some() {
        return "video";
    }
    let lower_name = filename.to_lowercase();
    let extension = lower_name.rsplit('.').next().unwrap_or("");
    if ["svg", "png", "jpg", "jpeg", "gif", "webp", "bmp"].contains(&extension) {
        return "image";
    }
    if ["mp3", "wav", "ogg", "silk", "amr", "m4a"].contains(&extension) {
        return "audio";
    }
    if ["mp4", "mov", "webm", "avi", "mkv"].contains(&extension) {
        return "video";
    }
    "file"
}

fn default_extension_mime(extension: &str) -> &'static str {
    match extension.to_lowercase().as_str() {
        "svg" => "image/svg+xml",
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "gif" => "image/gif",
        "webp" => "image/webp",
        "bmp" => "image/bmp",
        "mp3" => "audio/mpeg",
        "wav" => "audio/wav",
        "ogg" => "audio/ogg",
        "m4a" => "audio/mp4",
        "mp4" => "video/mp4",
        "mov" => "video/quicktime",
        "webm" => "video/webm",
        "pdf" => "application/pdf",
        "txt" => "text/plain",
        "json" => "application/json",
        _ => "application/octet-stream",
    }
}

fn stringify_metadata_value(value: &Json) -> Option<String> {
    match value {
        Json::String(text) => Some(text.clone()),
        Json::Number(number) => Some(number.to_string()),
        _ => None,
    }
}

fn parse_weixin_attachments(message: &Json, inner: &Json) -> Vec<Json> {
    let mut attachments = Vec::new();
    let item_lists = [message.get("item_list"), inner.get("item_list")];
    let mut index = 0usize;
    for list in item_lists.into_iter().flatten() {
        let Some(items) = list.as_array() else {
            continue;
        };
        for item in items {
            let item_type = item.get("type").and_then(Json::as_i64);
            let has_text_item = item.get("text_item").is_some();
            if item_type == Some(1)
                || (has_text_item
                    && item.get("image_item").is_none()
                    && item.get("file_item").is_none()
                    && item.get("video_item").is_none()
                    && item.get("audio_item").is_none()
                    && item.get("media_item").is_none())
            {
                continue;
            }
            let media = item
                .get("image_item")
                .or_else(|| item.get("file_item"))
                .or_else(|| item.get("video_item"))
                .or_else(|| item.get("audio_item"))
                .or_else(|| item.get("media_item"))
                .unwrap_or(item);
            let mut payload = media.as_object().cloned().unwrap_or_default();
            if let Some(Json::Object(media_object)) = media.get("media") {
                for (key, value) in media_object {
                    payload.insert(key.clone(), value.clone());
                }
            }
            let payload = Json::Object(payload);
            let provider_file_id = first_nested_string(
                &payload,
                &["media"],
                &[
                    "file_id",
                    "fileId",
                    "media_id",
                    "mediaId",
                    "id",
                    "encrypt_query_param",
                    "encryptQueryParam",
                    "media",
                    "md5",
                ],
            )
            .or_else(|| {
                payload
                    .get("media")
                    .filter(|value| value.is_string() || value.is_number())
                    .and_then(stringify_metadata_value)
            });
            let download_url = first_string(
                &payload,
                &["url", "download_url", "downloadUrl", "full_url", "fullUrl"],
            );
            let data_base64 = first_string(&payload, &["data_base64", "dataBase64", "base64"]);
            if provider_file_id.is_none() && download_url.is_none() && data_base64.is_none() {
                continue;
            }
            index += 1;
            let raw_kind = infer_attachment_kind(item, "");
            let kind = infer_attachment_kind(media, "");
            let kind = if kind != "file" {
                kind
            } else if raw_kind != "file" {
                raw_kind
            } else {
                let explicit = first_string(&payload, &["media_type", "mime_type", "mimeType"])
                    .unwrap_or_default()
                    .to_lowercase();
                if explicit.contains("image") {
                    "image"
                } else if explicit.contains("audio") {
                    "audio"
                } else if explicit.contains("video") {
                    "video"
                } else {
                    "file"
                }
            };
            let filename = first_string(&payload, &["filename", "file_name", "name"])
                .unwrap_or_else(|| match kind {
                    "image" => format!("image-{index}"),
                    "audio" => format!("audio-{index}"),
                    "video" => format!("video-{index}"),
                    _ => format!("file-{index}"),
                });
            let extension = filename.rsplit('.').next().unwrap_or("");
            let mime_type = first_string(&payload, &["mime_type", "mimeType"])
                .unwrap_or_else(|| default_extension_mime(extension).to_owned());
            let mut attachment = Map::new();
            attachment.insert(
                "id".to_owned(),
                Json::String(
                    provider_file_id
                        .clone()
                        .or_else(|| download_url.clone())
                        .unwrap_or_else(|| format!("weixin-{index}")),
                ),
            );
            attachment.insert("kind".to_owned(), Json::String(kind.to_owned()));
            attachment.insert("filename".to_owned(), Json::String(filename));
            attachment.insert("mimeType".to_owned(), Json::String(mime_type));
            if let Some(size) = payload
                .get("size")
                .or_else(|| payload.get("sizeBytes"))
                .or_else(|| payload.get("file_size"))
                .or_else(|| payload.get("len"))
                .or_else(|| payload.get("mid_size"))
                .and_then(Json::as_f64)
                .filter(|value| value.is_finite() && *value >= 0.0)
            {
                if let Some(number) = serde_json::Number::from_f64(size) {
                    attachment.insert("sizeBytes".to_owned(), Json::Number(number));
                }
            }
            if let Some(value) = &provider_file_id {
                attachment.insert("providerFileId".to_owned(), Json::String(value.clone()));
            }
            if let Some(value) = &download_url {
                attachment.insert("downloadUrl".to_owned(), Json::String(value.clone()));
            }
            if let Some(value) = &data_base64 {
                attachment.insert("dataBase64".to_owned(), Json::String(value.clone()));
            }
            let mut metadata = Map::new();
            if let Some(key) = first_string(&payload, &["aeskey", "aes_key", "aesKey"]) {
                metadata.insert("weixinAesKey".to_owned(), Json::String(key));
            }
            if !metadata.is_empty() {
                attachment.insert("providerMetadata".to_owned(), Json::Object(metadata));
            }
            attachments.push(Json::Object(attachment));
        }
    }
    // Direct attachments arrays.
    for source in [message, inner] {
        if let Some(list) = source.get("attachments").and_then(Json::as_array) {
            let mut direct_index = 0usize;
            for value in list {
                let Some(object) = value.as_object() else {
                    continue;
                };
                let kind = object.get("kind").and_then(Json::as_str).unwrap_or("");
                if !matches!(kind, "image" | "audio" | "video" | "file") {
                    continue;
                }
                direct_index += 1;
                let raw_id = trimmed(value.get("id")).map(ToOwned::to_owned);
                let id = raw_id.unwrap_or_else(|| format!("weixin-direct-{direct_index}"));
                let filename = trimmed(value.get("filename"))
                    .map(ToOwned::to_owned)
                    .unwrap_or_else(|| format!("{id}.{kind}"));
                let extension = filename.rsplit('.').next().unwrap_or("");
                let mime_type = trimmed(value.get("mimeType"))
                    .map(ToOwned::to_owned)
                    .unwrap_or_else(|| default_extension_mime(extension).to_owned());
                let mut attachment = Map::new();
                attachment.insert("id".to_owned(), Json::String(id.clone()));
                attachment.insert("kind".to_owned(), Json::String(kind.to_owned()));
                attachment.insert("filename".to_owned(), Json::String(filename));
                attachment.insert("mimeType".to_owned(), Json::String(mime_type));
                if let Some(size) = value
                    .get("sizeBytes")
                    .and_then(Json::as_f64)
                    .filter(|value| value.is_finite() && *value >= 0.0)
                {
                    if let Some(number) = serde_json::Number::from_f64(size) {
                        attachment.insert("sizeBytes".to_owned(), Json::Number(number));
                    }
                }
                for (source_key, target_key) in [
                    ("providerFileId", "providerFileId"),
                    ("downloadUrl", "downloadUrl"),
                    ("dataBase64", "dataBase64"),
                ] {
                    if let Some(text) = trimmed(value.get(source_key)) {
                        attachment.insert(target_key.to_owned(), Json::String(text.to_owned()));
                    }
                }
                if let Some(metadata) = object.get("providerMetadata").and_then(Json::as_object) {
                    let mut strings = Map::new();
                    for (key, entry) in metadata {
                        if let Some(text) = entry.as_str() {
                            strings.insert(key.clone(), Json::String(text.to_owned()));
                        }
                    }
                    if !strings.is_empty() {
                        attachment.insert("providerMetadata".to_owned(), Json::Object(strings));
                    }
                }
                attachments.push(Json::Object(attachment));
            }
        }
    }
    attachments
}

fn read_weixin_text(message: &Json, inner: &Json) -> String {
    let tops = ["text", "content", "message"];
    for key in tops {
        if let Some(text) = message.get(key).and_then(Json::as_str) {
            if !text.trim().is_empty() {
                return text.trim().to_owned();
            }
        }
    }
    if let Some(text) = message
        .get("text")
        .filter(|value| value.is_object())
        .and_then(|value| value.get("text"))
        .and_then(Json::as_str)
    {
        if !text.trim().is_empty() {
            return text.trim().to_owned();
        }
    }
    let mut lines = Vec::new();
    for source in [message, inner] {
        if let Some(items) = source.get("item_list").and_then(Json::as_array) {
            for item in items {
                let is_text = item.get("type").and_then(Json::as_i64) == Some(1)
                    || item.get("text_item").is_some();
                if !is_text {
                    continue;
                }
                let text = item
                    .pointer("/text_item/text")
                    .and_then(Json::as_str)
                    .or_else(|| item.get("text").and_then(Json::as_str))
                    .or_else(|| item.get("content").and_then(Json::as_str));
                if let Some(text) = text {
                    if !text.trim().is_empty() {
                        lines.push(text.to_owned());
                    }
                }
            }
        }
    }
    if !lines.is_empty() {
        return lines.join("\n").trim().to_owned();
    }
    for key in ["text", "content"] {
        if let Some(text) = inner.get(key).and_then(Json::as_str) {
            if !text.trim().is_empty() {
                return text.trim().to_owned();
            }
        }
    }
    String::new()
}

pub fn parse_callback(payload: &Json) -> Vec<Json> {
    if !payload.is_object() {
        return Vec::new();
    }
    let Some(bot_id) = trimmed(payload.get("botId")).map(ToOwned::to_owned) else {
        return Vec::new();
    };
    let container = if payload.get("data").map(Json::is_object).unwrap_or(false) {
        payload.get("data").cloned().unwrap_or(Json::Null)
    } else {
        payload.clone()
    };
    let raw_messages: Vec<Json> = if let Some(items) = container
        .get("msgs")
        .or_else(|| container.get("messages"))
        .or_else(|| container.get("updates"))
        .or_else(|| container.get("items"))
        .or_else(|| container.get("list"))
        .and_then(Json::as_array)
    {
        items
            .iter()
            .filter(|item| item.is_object())
            .cloned()
            .collect()
    } else if let Some(single) = container
        .get("msg")
        .filter(|value| value.is_object())
        .or_else(|| container.get("message").filter(|value| value.is_object()))
    {
        vec![single.clone()]
    } else {
        Vec::new()
    };
    let mut results = Vec::new();
    for message in raw_messages {
        if message.get("message_type").and_then(Json::as_i64) == Some(2) {
            continue;
        }
        let inner = message
            .get("msg")
            .filter(|value| value.is_object())
            .or_else(|| message.get("message").filter(|value| value.is_object()))
            .cloned()
            .unwrap_or_else(|| json!({}));
        let text = read_weixin_text(&message, &inner);
        let attachments = parse_weixin_attachments(&message, &inner);
        let user_id = first_string(
            &message,
            &[
                "from_user_id",
                "from",
                "from_user",
                "fromUser",
                "user",
                "user_id",
                "userId",
            ],
        )
        .or_else(|| first_nested_string(&message, &["from", "sender"], &["id", "wxid", "user_id"]))
        .or_else(|| {
            first_string(
                &inner,
                &[
                    "from_user_id",
                    "from",
                    "from_user",
                    "fromUser",
                    "user",
                    "user_id",
                    "userId",
                ],
            )
        });
        if (text.is_empty() && attachments.is_empty()) || user_id.is_none() {
            continue;
        }
        let Some(user_id) = user_id else {
            continue;
        };
        let display_name = first_string(
            &message,
            &[
                "from_user_name",
                "sender_name",
                "name",
                "displayName",
                "nickname",
            ],
        )
        .or_else(|| first_nested_string(&message, &["from", "sender"], &["name", "nickname"]))
        .or_else(|| first_string(&inner, &["sender_name", "name"]));
        let chat_id = first_string(&message, &["room_id", "roomId", "chat_id", "chatId"])
            .or_else(|| first_string(&message, &["room", "chat"]))
            .or_else(|| first_string(&inner, &["room_id", "chat_id"]));
        let provider_message_id = first_string(
            &message,
            &["id", "msgid", "msgId", "message_id", "messageId"],
        )
        .or_else(|| {
            message.get("id").and_then(|value| match value {
                Json::Number(number) => Some(number.to_string()),
                Json::String(text) => Some(text.clone()),
                _ => None,
            })
        })
        .or_else(|| first_string(&inner, &["id", "msgid", "msgId", "message_id", "messageId"]));
        let context_token = first_string(&message, &["context_token", "contextToken", "context"])
            .or_else(|| first_string(&inner, &["context_token", "contextToken"]));
        let is_group = chat_id.is_some();
        let mut actor = Map::new();
        actor.insert("provider".to_owned(), Json::String("weixin".to_owned()));
        actor.insert("botId".to_owned(), Json::String(bot_id.clone()));
        actor.insert("providerUserId".to_owned(), Json::String(user_id));
        if let Some(display_name) = display_name {
            actor.insert("displayName".to_owned(), Json::String(display_name));
        }
        actor.insert(
            "chatType".to_owned(),
            Json::String(if is_group { "group" } else { "private" }.to_owned()),
        );
        if let Some(chat_id) = chat_id {
            actor.insert("chatId".to_owned(), Json::String(chat_id));
        }
        if let Some(message_id) = &provider_message_id {
            actor.insert(
                "providerMessageId".to_owned(),
                Json::String(message_id.clone()),
            );
        }
        if let Some(context_token) = context_token {
            actor.insert(
                "providerContextToken".to_owned(),
                Json::String(context_token),
            );
        }
        let mut inbound = Map::new();
        inbound.insert("botId".to_owned(), Json::String(bot_id.clone()));
        inbound.insert("text".to_owned(), Json::String(text));
        if !attachments.is_empty() {
            inbound.insert("attachments".to_owned(), Json::Array(attachments));
        }
        inbound.insert("actor".to_owned(), Json::Object(actor));
        results.push(Json::Object(inbound));
    }
    results
}

pub async fn download_attachment(
    _client: &Client,
    _endpoints: &BotEndpoints,
    _credentials: &dyn CredentialAccess,
    _bot: &Json,
    attachment: &Json,
) -> ServiceResult<Option<(Vec<u8>, String)>> {
    // Inline base64 payloads need no cipher. Encrypted Weixin CDN downloads
    // require AES-128-ECB, which is not available with the approved dependency
    // set; return None so callers surface the standard unavailable error.
    if let Some(data) = bot_str(attachment, "dataBase64") {
        if let Ok(bytes) = base64::engine::general_purpose::STANDARD.decode(data) {
            let mime = bot_str(attachment, "mimeType").unwrap_or("application/octet-stream");
            return Ok(Some((bytes, mime.to_owned())));
        }
    }
    Ok(None)
}

#[allow(dead_code)]
pub fn wait_updates_timeout() -> std::time::Duration {
    WEIXIN_UPDATES_TIMEOUT
}
