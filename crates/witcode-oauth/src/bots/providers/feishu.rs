//! Feishu / Lark provider adapter: tenant tokens, messaging, registration,
//! contact lookups, topic resources and callback parsing.

use std::collections::HashMap;
use std::sync::{Mutex, OnceLock};
use std::time::{SystemTime, UNIX_EPOCH};

use base64::Engine;
use reqwest::Client;
use serde_json::{json, Map, Value as Json};
use url::Url;
use uuid::Uuid;

use crate::bots::providers::{
    bot_str, load_credential, trimmed, BotEndpoints, FEISHU_DOWNLOAD_TIMEOUT, FEISHU_TIMEOUT,
};
use crate::credential::CredentialAccess;
use crate::error::{ServiceError, ServiceResult};
use crate::http::{fetch_bytes, fetch_provider_json};

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_millis() as i64)
        .unwrap_or(0)
}

#[derive(Clone)]
struct CachedToken {
    token: String,
    expires_at_ms: i64,
}

fn token_cache() -> &'static Mutex<HashMap<String, CachedToken>> {
    static CACHE: OnceLock<Mutex<HashMap<String, CachedToken>>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

fn credential_value(
    credentials: &dyn CredentialAccess,
    bot: &Json,
    ref_key: &str,
) -> ServiceResult<Option<String>> {
    load_credential(credentials, bot, ref_key)
}

async fn get_tenant_token(
    client: &Client,
    endpoints: &BotEndpoints,
    credentials: &dyn CredentialAccess,
    bot: &Json,
) -> ServiceResult<Option<String>> {
    let provider = bot_str(bot, "provider").unwrap_or("feishu");
    let app_id = bot_str(bot, "feishuAppId").map(ToOwned::to_owned);
    let app_secret = credential_value(credentials, bot, "credentialRef")?;
    let (Some(app_id), Some(app_secret)) = (app_id, app_secret) else {
        return Ok(None);
    };
    let base = endpoints.feishu_open_base(provider);
    let cache_key = format!("{base}|{app_id}|{app_secret}");
    if let Ok(cache) = token_cache().lock() {
        if let Some(entry) = cache.get(&cache_key) {
            if entry.expires_at_ms > now_ms() + 60_000 {
                return Ok(Some(entry.token.clone()));
            }
        }
    }
    let url = format!("{base}/open-apis/auth/v3/tenant_access_token/internal");
    let body = serde_json::to_vec(&json!({ "app_id": app_id, "app_secret": app_secret }))
        .map_err(ServiceError::from)?;
    let response = fetch_provider_json(
        client,
        reqwest::Method::POST,
        &url,
        &[("content-type".to_owned(), "application/json".to_owned())],
        Some(body),
        FEISHU_TIMEOUT,
    )
    .await?;
    if !response.ok {
        return Err(ServiceError::new(format!(
            "Feishu tenant_access_token failed: HTTP {}",
            response.status
        )));
    }
    let payload = response.payload.unwrap_or(Json::Null);
    let code = payload.get("code").and_then(Json::as_i64);
    let token = trimmed(payload.get("tenant_access_token")).map(ToOwned::to_owned);
    if code != Some(0) || token.is_none() {
        let message = trimmed(payload.get("msg"))
            .map(ToOwned::to_owned)
            .unwrap_or_else(|| "Feishu tenant_access_token failed.".to_owned());
        return Err(ServiceError::new(message));
    }
    let expire = payload.get("expire").and_then(Json::as_i64).unwrap_or(7200);
    let token = token.unwrap_or_default();
    if let Ok(mut cache) = token_cache().lock() {
        cache.insert(
            cache_key,
            CachedToken {
                token: token.clone(),
                expires_at_ms: now_ms().saturating_add(expire.max(0) * 1000),
            },
        );
    }
    Ok(Some(token))
}

/// Resolves the current bot's `open_id` through `/open-apis/bot/v3/info`.
pub async fn fetch_bot_open_id(
    client: &Client,
    endpoints: &BotEndpoints,
    credentials: &dyn CredentialAccess,
    bot: &Json,
) -> ServiceResult<String> {
    let token = get_tenant_token(client, endpoints, credentials, bot)
        .await?
        .ok_or_else(|| ServiceError::new("Feishu credentials unavailable"))?;
    let provider = bot_str(bot, "provider").unwrap_or("feishu");
    let base = endpoints.feishu_open_base(provider);
    let url = format!("{base}/open-apis/bot/v3/info");
    let response = fetch_provider_json(
        client,
        reqwest::Method::GET,
        &url,
        &bearer_headers(&token),
        None,
        FEISHU_TIMEOUT,
    )
    .await?;
    if !response.ok {
        return Err(ServiceError::new(format!(
            "Feishu bot info failed: HTTP {}",
            response.status
        )));
    }
    let payload = response.payload.unwrap_or(Json::Null);
    let code = payload.get("code").and_then(Json::as_i64);
    if code != Some(0) {
        let message = trimmed(payload.get("msg"))
            .map(ToOwned::to_owned)
            .unwrap_or_else(|| "Feishu bot info failed.".to_owned());
        return Err(ServiceError::new(message));
    }
    trimmed(payload.pointer("/bot/open_id"))
        .map(ToOwned::to_owned)
        .ok_or_else(|| ServiceError::new("Feishu bot info did not return open_id."))
}

fn bearer_headers(token: &str) -> Vec<(String, String)> {
    vec![
        ("authorization".to_owned(), format!("Bearer {token}")),
        ("content-type".to_owned(), "application/json".to_owned()),
    ]
}

pub async fn test_bot(
    client: &Client,
    endpoints: &BotEndpoints,
    credentials: &dyn CredentialAccess,
    bot: &Json,
) -> ServiceResult<Json> {
    if !bot.get("enabled").and_then(Json::as_bool).unwrap_or(false) {
        return Ok(json!({ "ok": false, "message": "Feishu bot is disabled." }));
    }
    if bot_str(bot, "feishuAppId").is_none() || bot_str(bot, "credentialRef").is_none() {
        return Ok(json!({
            "ok": false,
            "message": "Feishu App ID and App Secret are required.",
        }));
    }
    match get_tenant_token(client, endpoints, credentials, bot).await {
        Ok(Some(_)) => Ok(json!({
            "ok": true,
            "message": "Feishu app credentials are valid.",
        })),
        Ok(None) => Ok(json!({
            "ok": false,
            "message": "Feishu App ID and App Secret are required.",
        })),
        Err(error) => Ok(json!({ "ok": false, "message": error.message })),
    }
}

pub async fn resolve_display_name(
    client: &Client,
    endpoints: &BotEndpoints,
    credentials: &dyn CredentialAccess,
    bot: &Json,
) -> ServiceResult<Option<String>> {
    let Some(token) = get_tenant_token(client, endpoints, credentials, bot).await? else {
        return Ok(None);
    };
    let provider = bot_str(bot, "provider").unwrap_or("feishu");
    let base = endpoints.feishu_open_base(provider);
    let app_id = bot_str(bot, "feishuAppId").unwrap_or("me");
    let mut first_error: Option<ServiceError> = None;
    if app_id != "me" {
        let url = format!(
            "{base}/open-apis/application/v6/applications/{}?lang=zh_cn",
            crate::bots::providers::query_encode(app_id)
        );
        match fetch_provider_json(
            client,
            reqwest::Method::GET,
            &url,
            &bearer_headers(&token),
            None,
            FEISHU_TIMEOUT,
        )
        .await
        {
            Ok(response) if response.ok => {
                if let Some(name) = read_app_display_name(response.payload.as_ref()) {
                    return Ok(Some(name));
                }
            }
            Ok(response) => {
                first_error = Some(ServiceError::new(format!(
                    "Feishu application info failed: HTTP {}",
                    response.status
                )));
            }
            Err(error) => first_error = Some(error),
        }
    }
    // Fallback: bot/v3/info.
    let info_url = format!("{base}/open-apis/bot/v3/info");
    match fetch_provider_json(
        client,
        reqwest::Method::GET,
        &info_url,
        &bearer_headers(&token),
        None,
        FEISHU_TIMEOUT,
    )
    .await
    {
        Ok(response) if response.ok => {
            let payload = response.payload.unwrap_or(Json::Null);
            if payload.get("code").and_then(Json::as_i64).unwrap_or(1) == 0 {
                return Ok(payload
                    .pointer("/bot/app_name")
                    .and_then(Json::as_str)
                    .map(str::trim)
                    .filter(|name| !name.is_empty())
                    .map(ToOwned::to_owned));
            }
            Ok(None)
        }
        Ok(_) => Ok(None),
        Err(error) => {
            if let Some(first) = first_error {
                // Upstream rethrows only when an explicit application lookup failed
                // and fallback did not resolve; resolveName callers ignore errors.
                let _ = first;
            }
            let _ = error;
            Ok(None)
        }
    }
}

fn read_app_display_name(payload: Option<&Json>) -> Option<String> {
    let payload = payload?;
    let app = payload.get("data")?.get("app")?;
    if let Some(name) = trimmed(app.get("app_name")) {
        return Some(name.to_owned());
    }
    let primary = trimmed(app.get("primary_language"));
    if let Some(i18n) = app.get("i18n").and_then(Json::as_array) {
        if let Some(primary) = primary {
            if let Some(language) = i18n
                .iter()
                .find(|item| trimmed(item.get("language")) == Some(primary))
            {
                if let Some(name) = trimmed(language.get("name")) {
                    return Some(name.to_owned());
                }
            }
        }
        for item in i18n {
            if let Some(name) = trimmed(item.get("name")) {
                return Some(name.to_owned());
            }
        }
    }
    None
}

fn selection_text(message: &Json) -> String {
    if let Some(text) = message.get("text").and_then(Json::as_str) {
        if let Some(selection) = message.get("selection").and_then(Json::as_object) {
            let lines = selection
                .get("options")
                .and_then(Json::as_array)
                .map(|options| {
                    options
                        .iter()
                        .filter_map(|option| option.get("label").and_then(Json::as_str))
                        .collect::<Vec<_>>()
                        .join("\n")
                })
                .unwrap_or_default();
            if !lines.is_empty() {
                return format!("{text}\n{lines}");
            }
        }
        return text.to_owned();
    }
    String::new()
}

fn build_card(text: &str) -> Json {
    json!({
        "config": { "wide_screen_mode": true },
        "elements": [
            { "tag": "markdown", "content": text }
        ]
    })
}

fn split_text_chunks(text: &str, limit: usize) -> Vec<String> {
    if text.chars().count() <= limit {
        return vec![text.to_owned()];
    }
    let mut chunks = Vec::new();
    let mut current = String::new();
    for line in text.split_inclusive('\n') {
        if !current.is_empty() && current.chars().count() + line.chars().count() > limit {
            chunks.push(std::mem::take(&mut current));
        }
        if line.chars().count() > limit {
            let mut piece = String::new();
            for ch in line.chars() {
                if piece.chars().count() >= limit {
                    chunks.push(std::mem::take(&mut piece));
                }
                piece.push(ch);
            }
            if !piece.is_empty() {
                if !current.is_empty() {
                    chunks.push(std::mem::take(&mut current));
                }
                chunks.push(piece);
            }
        } else {
            current.push_str(line);
        }
    }
    if !current.is_empty() || chunks.is_empty() {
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
    delivery_id: Option<&str>,
) -> ServiceResult<Option<String>> {
    let provider = bot_str(bot, "provider").unwrap_or("feishu");
    let base = endpoints.feishu_open_base(provider);
    let reply_to = bot_str(message, "replyToMessageId").map(ToOwned::to_owned);
    let thread_id = bot_str(message, "threadId").map(ToOwned::to_owned);
    let root_message_id = bot_str(message, "rootMessageId").map(ToOwned::to_owned);
    let effective_reply = reply_to.clone().or_else(|| {
        if thread_id.is_some() {
            root_message_id.clone()
        } else {
            None
        }
    });
    if thread_id.is_some() && reply_to.is_none() && root_message_id.is_none() {
        return Err(
            ServiceError::new("Topic reply target is unavailable").with_kind("deliveryRejected")
        );
    }
    let provider_user_id = bot_str(message, "providerUserId").unwrap_or("");
    if provider_user_id.is_empty() {
        return Err(ServiceError::new("Feishu delivery target is unavailable"));
    }
    let text = selection_text(message);
    let token = match get_tenant_token(client, endpoints, credentials, bot).await {
        Ok(Some(token)) => token,
        Ok(None) => return Err(ServiceError::new("Feishu credentials unavailable")),
        Err(error) => {
            if delivery_id.is_some() {
                return Err(ServiceError::new(format!(
                    "Feishu credentials unavailable: {}",
                    error.message
                )));
            }
            return Err(error);
        }
    };
    let chunks = if text.is_empty() {
        vec![String::new()]
    } else {
        split_text_chunks(&text, 3600)
    };
    let receive_id_type = if provider_user_id.starts_with("oc_") {
        "chat_id"
    } else {
        "open_id"
    };
    let mut last_message_id: Option<String> = None;
    for (part_index, chunk) in chunks.iter().enumerate() {
        let card_content = build_card(chunk).to_string();
        let uuid = delivery_id.map(|base_id| {
            let base: String = base_id.chars().take(40).collect();
            format!("{base}-{part_index}")
        });
        let (url, body) = match &effective_reply {
            Some(reply_message_id) => {
                let mut body = Map::new();
                body.insert(
                    "msg_type".to_owned(),
                    Json::String("interactive".to_owned()),
                );
                body.insert("content".to_owned(), Json::String(card_content));
                if thread_id.is_some() {
                    body.insert("reply_in_thread".to_owned(), Json::Bool(true));
                }
                if let Some(uuid) = &uuid {
                    body.insert("uuid".to_owned(), Json::String(uuid.clone()));
                }
                (
                    format!(
                        "{base}/open-apis/im/v1/messages/{}/reply",
                        crate::bots::providers::query_encode(reply_message_id)
                    ),
                    Json::Object(body),
                )
            }
            None => {
                let mut body = Map::new();
                body.insert(
                    "receive_id".to_owned(),
                    Json::String(provider_user_id.to_owned()),
                );
                body.insert(
                    "msg_type".to_owned(),
                    Json::String("interactive".to_owned()),
                );
                body.insert("content".to_owned(), Json::String(card_content));
                if let Some(uuid) = &uuid {
                    body.insert("uuid".to_owned(), Json::String(uuid.clone()));
                }
                (
                    format!("{base}/open-apis/im/v1/messages?receive_id_type={receive_id_type}"),
                    Json::Object(body),
                )
            }
        };
        let response = fetch_provider_json(
            client,
            reqwest::Method::POST,
            &url,
            &bearer_headers(&token),
            Some(crate::bots::providers::json_body(&body)),
            FEISHU_TIMEOUT,
        )
        .await?;
        let payload = response.payload.clone().unwrap_or(Json::Null);
        let code = payload.get("code").and_then(Json::as_i64);
        let ok_code = response.ok && code == Some(0);
        if !ok_code {
            let msg = payload.get("msg").and_then(Json::as_str).unwrap_or("");
            let log_id = payload
                .get("log_id")
                .and_then(Json::as_str)
                .or(response.response_log_id.as_deref())
                .unwrap_or("");
            let code_label = code
                .map(|value| value.to_string())
                .unwrap_or_else(|| "unknown".to_owned());
            let mut error = ServiceError::new(format!(
                "Feishu send interactive message failed: HTTP {}, code={}, msg={}, log_id={}, receive_id_type={}",
                response.status, code_label, msg, log_id, receive_id_type
            ));
            if code == Some(230011) {
                error = error.with_kind("deliveryReplyUnavailable");
            } else if code == Some(230049) {
                error = error.with_kind("deliveryOutcomeUnknown");
            } else if !matches!(code, Some(230049)) {
                error = error.with_kind("deliveryRejected");
            }
            return Err(error);
        }
        let message_id = payload
            .pointer("/data/message_id")
            .and_then(Json::as_str)
            .map(ToOwned::to_owned);
        if (uuid.is_some() || effective_reply.is_some()) && message_id.is_none() {
            return Err(
                ServiceError::new("Feishu delivery outcome is unknown: no message_id")
                    .with_kind("deliveryOutcomeUnknown"),
            );
        }
        last_message_id = message_id;
    }
    Ok(last_message_id)
}

pub async fn get_group_info(
    client: &Client,
    endpoints: &BotEndpoints,
    credentials: &dyn CredentialAccess,
    bot: &Json,
    chat_id: &str,
) -> ServiceResult<Option<Json>> {
    let Some(token) = get_tenant_token(client, endpoints, credentials, bot).await? else {
        return Ok(None);
    };
    let provider = bot_str(bot, "provider").unwrap_or("feishu");
    let base = endpoints.feishu_open_base(provider);
    let url = format!(
        "{base}/open-apis/im/v1/chats/{}",
        crate::bots::providers::query_encode(chat_id)
    );
    let response = fetch_provider_json(
        client,
        reqwest::Method::GET,
        &url,
        &bearer_headers(&token),
        None,
        FEISHU_TIMEOUT,
    )
    .await?;
    if !response.ok {
        return Ok(None);
    }
    let payload = response.payload.unwrap_or(Json::Null);
    if payload.get("code").and_then(Json::as_i64).unwrap_or(1) != 0 {
        return Ok(None);
    }
    let data = payload.get("data").cloned().unwrap_or(Json::Null);
    let name = data
        .get("name")
        .and_then(Json::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .unwrap_or(chat_id)
        .to_owned();
    let chat_mode = if data.get("chat_mode").and_then(Json::as_str) == Some("topic") {
        "topic"
    } else {
        "group"
    };
    Ok(Some(json!({ "name": name, "chatMode": chat_mode })))
}

pub async fn get_group_member_names(
    client: &Client,
    endpoints: &BotEndpoints,
    credentials: &dyn CredentialAccess,
    bot: &Json,
    chat_id: &str,
) -> ServiceResult<Json> {
    let Some(token) = get_tenant_token(client, endpoints, credentials, bot).await? else {
        return Err(ServiceError::new("Feishu credentials unavailable"));
    };
    let provider = bot_str(bot, "provider").unwrap_or("feishu");
    let base = endpoints.feishu_open_base(provider);
    let mut names = Map::new();
    let mut page_token: Option<String> = None;
    let mut seen_tokens = std::collections::HashSet::new();
    loop {
        let mut url = format!(
            "{base}/open-apis/im/v1/chats/{}/members?member_id_type=open_id&page_size=100",
            crate::bots::providers::query_encode(chat_id)
        );
        if let Some(token_value) = &page_token {
            url.push_str("&page_token=");
            url.push_str(&crate::bots::providers::query_encode(token_value));
        }
        let response = fetch_provider_json(
            client,
            reqwest::Method::GET,
            &url,
            &bearer_headers(&token),
            None,
            FEISHU_TIMEOUT,
        )
        .await?;
        let payload = response.payload.unwrap_or(Json::Null);
        let code = payload.get("code").and_then(Json::as_i64);
        if !response.ok || code != Some(0) {
            let message = payload
                .get("msg")
                .and_then(Json::as_str)
                .map(str::trim)
                .filter(|text| !text.is_empty())
                .unwrap_or("Cannot read group members");
            return Err(ServiceError::new(message.to_owned()));
        }
        let data = payload
            .get("data")
            .and_then(Json::as_object)
            .ok_or_else(|| ServiceError::new("Cannot read group members"))?;
        if let Some(items) = data.get("items").and_then(Json::as_array) {
            for item in items {
                let Some(member_id) = bot_str(item, "member_id") else {
                    continue;
                };
                let name = bot_str(item, "name").unwrap_or(member_id);
                names.insert(member_id.to_owned(), Json::String(name.to_owned()));
            }
        }
        let has_more = data
            .get("has_more")
            .and_then(Json::as_bool)
            .unwrap_or(false);
        let next = data
            .get("page_token")
            .and_then(Json::as_str)
            .map(ToOwned::to_owned);
        match next {
            Some(next) if has_more && seen_tokens.insert(next.clone()) => {
                page_token = Some(next);
            }
            _ => break,
        }
    }
    Ok(Json::Object(names))
}

pub async fn resolve_actor_display_name(
    client: &Client,
    endpoints: &BotEndpoints,
    credentials: &dyn CredentialAccess,
    bot: &Json,
    actor: &Json,
) -> ServiceResult<Option<String>> {
    let Some(token) = get_tenant_token(client, endpoints, credentials, bot).await? else {
        return Ok(None);
    };
    let user_id = bot_str(actor, "providerUserId").unwrap_or("");
    if user_id.is_empty() {
        return Ok(None);
    }
    let provider = bot_str(bot, "provider").unwrap_or("feishu");
    let base = endpoints.feishu_open_base(provider);
    let url = format!(
        "{base}/open-apis/contact/v3/users/{}?user_id_type=open_id",
        crate::bots::providers::query_encode(user_id)
    );
    let Ok(response) = fetch_provider_json(
        client,
        reqwest::Method::GET,
        &url,
        &bearer_headers(&token),
        None,
        FEISHU_TIMEOUT,
    )
    .await
    else {
        return Ok(None);
    };
    if !response.ok {
        return Ok(None);
    }
    let payload = response.payload.unwrap_or(Json::Null);
    if payload.get("code").and_then(Json::as_i64) != Some(0) {
        return Ok(None);
    }
    Ok(payload
        .pointer("/data/user/name")
        .and_then(Json::as_str)
        .map(str::trim)
        .filter(|name| !name.is_empty())
        .map(ToOwned::to_owned))
}

// ---------------------------------------------------------------------------
// Registration
// ---------------------------------------------------------------------------

async fn post_registration(
    client: &Client,
    endpoints: &BotEndpoints,
    domain: &str,
    form: &[(&str, &str)],
) -> ServiceResult<Json> {
    let base = endpoints.feishu_accounts_base(domain);
    let url = format!("{base}/oauth/v1/app/registration");
    let body: String = url::form_urlencoded::Serializer::new(String::new())
        .extend_pairs(form.iter().copied())
        .finish();
    let response = fetch_provider_json(
        client,
        reqwest::Method::POST,
        &url,
        &[(
            "content-type".to_owned(),
            "application/x-www-form-urlencoded".to_owned(),
        )],
        Some(body.into_bytes()),
        FEISHU_TIMEOUT,
    )
    .await?;
    if !response.ok {
        return Err(ServiceError::new(format!(
            "Feishu app registration failed: HTTP {}",
            response.status
        )));
    }
    Ok(response.payload.unwrap_or_else(|| json!({})))
}

pub fn normalize_domain(value: Option<&str>) -> String {
    match value.map(str::trim) {
        Some("lark") => "lark".to_owned(),
        _ => "feishu".to_owned(),
    }
}

pub async fn begin_registration(
    client: &Client,
    endpoints: &BotEndpoints,
    domain: &str,
    now_ms: i64,
) -> ServiceResult<Json> {
    let domain = normalize_domain(Some(domain));
    let poll_domain = "feishu";
    let init_payload =
        post_registration(client, endpoints, poll_domain, &[("action", "init")]).await?;
    let supports_client_secret = init_payload
        .get("supported_auth_methods")
        .and_then(Json::as_array)
        .map(|methods| {
            methods
                .iter()
                .any(|method| method.as_str() == Some("client_secret"))
        })
        .unwrap_or(false);
    if !supports_client_secret {
        return Err(ServiceError::new(
            "Current Feishu environment does not support client_secret registration.",
        ));
    }
    let begin_payload = post_registration(
        client,
        endpoints,
        poll_domain,
        &[
            ("action", "begin"),
            ("archetype", "PersonalAgent"),
            ("auth_method", "client_secret"),
            ("request_user_info", "open_id"),
        ],
    )
    .await?;
    let device_code = trimmed(begin_payload.get("device_code")).map(ToOwned::to_owned);
    let verification_uri =
        trimmed(begin_payload.get("verification_uri_complete")).map(ToOwned::to_owned);
    let (Some(device_code), Some(verification_uri)) = (device_code, verification_uri) else {
        return Err(ServiceError::new(
            "Feishu app registration did not return a device code.",
        ));
    };
    let qr_url = if let Ok(mut url) = Url::parse(&verification_uri) {
        url.query_pairs_mut()
            .append_pair("from", "sdk")
            .append_pair("source", "node-sdk/zcode")
            .append_pair("tp", "sdk");
        url.to_string()
    } else {
        let separator = if verification_uri.contains('?') {
            '&'
        } else {
            '?'
        };
        format!("{verification_uri}{separator}from=sdk&source=node-sdk%2Fzcode&tp=sdk")
    };
    let expire_in = begin_payload
        .get("expire_in")
        .and_then(Json::as_i64)
        .unwrap_or(600);
    let interval = begin_payload
        .get("interval")
        .and_then(Json::as_i64)
        .unwrap_or(5);
    let user_code = begin_payload
        .get("user_code")
        .and_then(Json::as_str)
        .unwrap_or("")
        .to_owned();
    Ok(json!({
        "deviceCode": device_code,
        "qrUrl": qr_url,
        "userCode": user_code,
        "interval": interval,
        "expiresAt": now_ms + expire_in * 1000,
        "domain": domain,
        "pollDomain": poll_domain,
    }))
}

pub async fn poll_registration(
    client: &Client,
    endpoints: &BotEndpoints,
    params: &Json,
) -> ServiceResult<Json> {
    let device_code = trimmed(params.get("deviceCode"))
        .ok_or_else(|| ServiceError::new("deviceCode is required"))?
        .to_owned();
    let domain = normalize_domain(trimmed(params.get("domain")));
    let poll_domain = normalize_domain(trimmed(params.get("pollDomain")).or(Some(domain.as_str())));
    let payload = post_registration(
        client,
        endpoints,
        &poll_domain,
        &[("action", "poll"), ("device_code", &device_code)],
    )
    .await?;
    let tenant_brand = payload
        .pointer("/user_info/tenant_brand")
        .and_then(Json::as_str)
        .map(ToOwned::to_owned);
    let result_domain = tenant_brand.clone().unwrap_or_else(|| domain.clone());
    if tenant_brand.as_deref() == Some("lark") && poll_domain != "lark" {
        return Ok(json!({
            "status": "pending",
            "interval": 0,
            "domain": result_domain,
            "pollDomain": "lark",
        }));
    }
    let client_id = trimmed(payload.get("client_id")).map(ToOwned::to_owned);
    let client_secret = trimmed(payload.get("client_secret")).map(ToOwned::to_owned);
    if let (Some(app_id), Some(app_secret)) = (client_id, client_secret) {
        let app_name = trimmed(payload.get("app_name"))
            .or_else(|| trimmed(payload.get("client_name")))
            .or_else(|| trimmed(payload.get("name")))
            .or_else(|| trimmed(payload.pointer("/app/app_name")))
            .or_else(|| trimmed(payload.pointer("/app/name")))
            .map(ToOwned::to_owned);
        let mut result = Map::new();
        result.insert("status".to_owned(), Json::String("success".to_owned()));
        result.insert("appId".to_owned(), Json::String(app_id));
        result.insert("appSecret".to_owned(), Json::String(app_secret));
        result.insert("domain".to_owned(), Json::String(result_domain));
        if let Some(app_name) = app_name {
            result.insert("appName".to_owned(), Json::String(app_name));
        }
        if let Some(open_id) = trimmed(payload.pointer("/user_info/open_id")) {
            result.insert("openId".to_owned(), Json::String(open_id.to_owned()));
        }
        return Ok(Json::Object(result));
    }
    let error = trimmed(payload.get("error")).map(ToOwned::to_owned);
    match error.as_deref() {
        None | Some("authorization_pending") => Ok(json!({
            "status": "pending",
            "interval": 5,
            "domain": result_domain,
        })),
        Some("slow_down") => Ok(json!({
            "status": "pending",
            "interval": 10,
            "domain": result_domain,
        })),
        Some("access_denied") => Ok(json!({
            "status": "access_denied",
            "domain": result_domain,
        })),
        Some("expired_token") => Ok(json!({
            "status": "expired",
            "domain": result_domain,
        })),
        Some(other) => {
            let description = trimmed(payload.get("error_description")).unwrap_or("unknown");
            Ok(json!({
                "status": "error",
                "message": format!("{other}: {description}"),
                "domain": result_domain,
            }))
        }
    }
}

// ---------------------------------------------------------------------------
// Topic resource reading & download
// ---------------------------------------------------------------------------

fn first_attachment_ref(content: &Json, kind: &str, message_id: &str) -> Option<Json> {
    let (keys, default_name, default_mime): (&[&str], &str, &str) = match kind {
        "image" => (&["image_key"], "image", "image/png"),
        "file" => (&["file_key"], "file", "application/octet-stream"),
        "audio" => (&["file_key", "audio_key"], "audio", "audio/mpeg"),
        "video" => (&["file_key", "media_key"], "video", "video/mp4"),
        _ => (
            &["file_key", "image_key", "media_key", "audio_key", "key"],
            "file",
            "application/octet-stream",
        ),
    };
    for key in keys {
        if let Some(file_id) = bot_str(content, key) {
            let filename = bot_str(content, "file_name")
                .or_else(|| bot_str(content, "filename"))
                .map(ToOwned::to_owned)
                .unwrap_or_else(|| {
                    let prefix: String = file_id.chars().take(8).collect();
                    format!("{default_name}-{prefix}")
                });
            let mime_type = bot_str(content, "mime_type")
                .or_else(|| bot_str(content, "mimeType"))
                .unwrap_or(default_mime);
            let mut attachment = Map::new();
            attachment.insert("id".to_owned(), Json::String(file_id.to_owned()));
            attachment.insert("kind".to_owned(), Json::String(kind.to_owned()));
            attachment.insert("filename".to_owned(), Json::String(filename));
            attachment.insert("mimeType".to_owned(), Json::String(mime_type.to_owned()));
            if let Some(size) = content
                .get("size")
                .and_then(Json::as_f64)
                .filter(|size| size.is_finite() && *size >= 0.0)
            {
                attachment.insert(
                    "sizeBytes".to_owned(),
                    Json::Number(serde_json::Number::from_f64(size).unwrap_or_else(|| 0.into())),
                );
            }
            attachment.insert(
                "providerMetadata".to_owned(),
                json!({ "resourceMessageId": message_id }),
            );
            return Some(Json::Object(attachment));
        }
    }
    None
}

fn collect_post_images(node: &Json, message_id: &str, out: &mut Vec<Json>) {
    match node {
        Json::Array(items) => {
            for item in items {
                collect_post_images(item, message_id, out);
            }
        }
        Json::Object(map) => {
            if map.get("tag").and_then(Json::as_str) == Some("img") {
                if let Some(image_key) = bot_str(node, "image_key") {
                    let prefix: String = image_key.chars().take(8).collect();
                    out.push(json!({
                        "id": image_key,
                        "kind": "image",
                        "filename": format!("image-{prefix}"),
                        "mimeType": "image/png",
                        "providerMetadata": { "resourceMessageId": message_id },
                    }));
                }
                return;
            }
            for value in map.values() {
                collect_post_images(value, message_id, out);
            }
        }
        _ => {}
    }
}

fn post_content_variant(content: &Json) -> &Json {
    if content.get("content").is_some() || content.get("title").is_some() {
        return content;
    }
    for locale in ["zh_cn", "en_us", "ja_jp"] {
        if let Some(variant) = content.get(locale) {
            if variant.is_object() {
                return variant;
            }
        }
    }
    content
}

fn post_text(content: &Json, mentions: &[Json]) -> Option<String> {
    let variant = post_content_variant(content);
    let mut lines = Vec::new();
    if let Some(title) = trimmed(variant.get("title")) {
        lines.push(title.to_owned());
    }
    if let Some(paragraphs) = variant.get("content").and_then(Json::as_array) {
        for paragraph in paragraphs {
            let mut line = String::new();
            if let Some(elements) = paragraph.as_array() {
                for element in elements {
                    let tag = element.get("tag").and_then(Json::as_str).unwrap_or("");
                    match tag {
                        "text" | "md" => {
                            if let Some(text) = element.get("text").and_then(Json::as_str) {
                                line.push_str(text);
                            }
                        }
                        "a" => {
                            let text = element.get("text").and_then(Json::as_str).unwrap_or("");
                            let href = element.get("href").and_then(Json::as_str).unwrap_or("");
                            line.push_str(&format!("{text} {href}"));
                        }
                        "at" => {
                            let user_id = bot_str(element, "user_id");
                            let name = bot_str(element, "user_name").or_else(|| {
                                mentions
                                    .iter()
                                    .find(|mention| {
                                        bot_str(mention, "key") == user_id
                                            || mention.pointer("/id/open_id").and_then(Json::as_str)
                                                == user_id
                                    })
                                    .and_then(|mention| bot_str(mention, "name"))
                            });
                            if let Some(name) = name {
                                line.push_str(&format!("@{name}"));
                            }
                        }
                        _ => {}
                    }
                }
            }
            lines.push(line);
        }
    }
    let joined = lines.join("\n");
    let trimmed_text = joined.trim();
    if trimmed_text.is_empty() {
        None
    } else {
        Some(trimmed_text.to_owned())
    }
}

pub async fn read_topic_resource_message(
    client: &Client,
    endpoints: &BotEndpoints,
    credentials: &dyn CredentialAccess,
    bot: &Json,
    target: &Json,
) -> ServiceResult<Json> {
    let token = get_tenant_token(client, endpoints, credentials, bot)
        .await?
        .ok_or_else(|| ServiceError::new("Feishu credentials unavailable"))?;
    let provider = bot_str(bot, "provider").unwrap_or("feishu");
    let base = endpoints.feishu_open_base(provider);
    let target_message_id = bot_str(target, "messageId").unwrap_or("");
    let target_chat_id = bot_str(target, "chatId").unwrap_or("");
    let target_thread_id = bot_str(target, "threadId").unwrap_or("");
    if target_message_id.is_empty() {
        return Err(ServiceError::new(
            "Archived resource must be readable in the same topic",
        ));
    }
    let url = format!(
        "{base}/open-apis/im/v1/messages/{}",
        crate::bots::providers::query_encode(target_message_id)
    );
    let response = fetch_provider_json(
        client,
        reqwest::Method::GET,
        &url,
        &bearer_headers(&token),
        None,
        FEISHU_TIMEOUT,
    )
    .await?;
    let payload = response.payload.unwrap_or(Json::Null);
    if !response.ok || payload.get("code").and_then(Json::as_i64) != Some(0) {
        return Err(ServiceError::new(
            "Archived resource must be readable in the same topic",
        ));
    }
    let item = payload
        .pointer("/data/items")
        .and_then(Json::as_array)
        .and_then(|items| {
            items
                .iter()
                .find(|item| bot_str(item, "message_id") == Some(target_message_id))
        })
        .ok_or_else(|| ServiceError::new("Archived resource must be readable in the same topic"))?;
    if item.get("deleted").and_then(Json::as_bool) == Some(true) {
        return Err(ServiceError::new(
            "Archived resource must be readable in the same topic",
        ));
    }
    if bot_str(item, "chat_id") != Some(target_chat_id)
        || bot_str(item, "thread_id") != Some(target_thread_id)
    {
        return Err(ServiceError::new(
            "Archived resource must be readable in the same topic",
        ));
    }
    let body = item.get("body").cloned().unwrap_or(Json::Null);
    let msg_type = bot_str(item, "msg_type")
        .or_else(|| bot_str(&body, "msg_type"))
        .unwrap_or("");
    let content = match body.get("content") {
        Some(Json::String(text)) => serde_json::from_str::<Json>(text).unwrap_or(Json::Null),
        Some(value) => value.clone(),
        None => Json::Null,
    };
    let mut attachments = Vec::new();
    match msg_type {
        "file" => {
            if let Some(attachment) = first_attachment_ref(&content, "file", target_message_id) {
                attachments.push(attachment);
            }
        }
        "image" => {
            if let Some(attachment) = first_attachment_ref(&content, "image", target_message_id) {
                attachments.push(attachment);
            }
        }
        "post" => collect_post_images(&content, target_message_id, &mut attachments),
        _ => {}
    }
    if attachments.is_empty() {
        return Err(ServiceError::new(
            "Archived message has no supported resources",
        ));
    }
    Ok(json!({
        "messageId": target_message_id,
        "chatId": target_chat_id,
        "threadId": target_thread_id,
        "attachments": attachments,
    }))
}

pub async fn download_attachment(
    client: &Client,
    endpoints: &BotEndpoints,
    credentials: &dyn CredentialAccess,
    bot: &Json,
    message: &Json,
    attachment: &Json,
) -> ServiceResult<Option<(Vec<u8>, String)>> {
    let Some(token) = get_tenant_token(client, endpoints, credentials, bot).await? else {
        return Ok(None);
    };
    let provider = bot_str(bot, "provider").unwrap_or("feishu");
    let base = endpoints.feishu_open_base(provider);
    let resource_message_id = trimmed(attachment.pointer("/providerMetadata/resourceMessageId"))
        .or_else(|| trimmed(message.get("providerMessageId")))
        .unwrap_or("");
    let file_id = bot_str(attachment, "providerFileId")
        .or_else(|| bot_str(attachment, "id"))
        .unwrap_or("");
    if resource_message_id.is_empty() || file_id.is_empty() {
        return Ok(None);
    }
    let kind = bot_str(attachment, "kind").unwrap_or("file");
    let resource_type = match kind {
        "image" => "image",
        "video" => "media",
        _ => "file",
    };
    let url = format!(
        "{base}/open-apis/im/v1/messages/{}/resources/{}?type={resource_type}",
        crate::bots::providers::query_encode(resource_message_id),
        crate::bots::providers::query_encode(file_id)
    );
    let headers = vec![("authorization".to_owned(), format!("Bearer {token}"))];
    let (ok, status, bytes) = fetch_bytes(
        client,
        reqwest::Method::GET,
        &url,
        &headers,
        FEISHU_DOWNLOAD_TIMEOUT,
    )
    .await?;
    if !ok {
        return Err(ServiceError::new(format!(
            "Feishu attachment download failed: HTTP {status}"
        )));
    }
    let mime = bot_str(attachment, "mimeType").unwrap_or("application/octet-stream");
    Ok(Some((bytes, mime.to_owned())))
}

// ---------------------------------------------------------------------------
// Callback parsing
// ---------------------------------------------------------------------------

fn is_bot_sender(sender_type: Option<&str>) -> bool {
    matches!(sender_type, Some("app") | Some("bot"))
}

fn is_group_control_card(node: &Json) -> bool {
    match node {
        Json::Array(items) => items.iter().any(is_group_control_card),
        Json::Object(map) => {
            if let Some(tag) = map.get("tag").and_then(Json::as_str) {
                let lower = tag.to_lowercase();
                let is_control = [
                    "button",
                    "action",
                    "form",
                    "input",
                    "select",
                    "multi_select",
                    "date_picker",
                    "time_picker",
                    "datetime_picker",
                    "picker",
                    "checker",
                    "overflow",
                ]
                .iter()
                .any(|prefix| lower == *prefix || lower.starts_with(&format!("{prefix}_")));
                if is_control {
                    return true;
                }
            }
            for (key, value) in map {
                if key == "value" {
                    continue;
                }
                if is_group_control_card(value) {
                    return true;
                }
            }
            false
        }
        _ => false,
    }
}

fn collect_visible_text(node: &Json, out: &mut Vec<String>) {
    match node {
        Json::String(text) => {
            if !text.trim().is_empty() {
                out.push(text.clone());
            }
        }
        Json::Array(items) => {
            for item in items {
                collect_visible_text(item, out);
            }
        }
        Json::Object(map) => {
            for (key, value) in map {
                if matches!(
                    key.as_str(),
                    "elements" | "body" | "header" | "title" | "text" | "content"
                ) {
                    collect_visible_text(value, out);
                }
            }
        }
        _ => {}
    }
}

fn read_group_conversation_card_text(content: &Json, mentions: &[Json]) -> String {
    let mut parts = Vec::new();
    collect_visible_text(content, &mut parts);
    let joined = parts.join("\n");
    let mut result = String::new();
    let mut rest = joined.as_str();
    while let Some(start) = rest.find("<at id=\"") {
        result.push_str(&rest[..start]);
        let after = &rest[start + 8..];
        let Some(quote_end) = after.find('"') else {
            result.push_str("<at id=\"");
            rest = after;
            continue;
        };
        let id = &after[..quote_end];
        let after_id = &after[quote_end..];
        let Some(gt) = after_id.find('>') else {
            result.push_str(after_id);
            rest = "";
            break;
        };
        let after_gt = &after_id[gt + 1..];
        let Some(close) = after_gt.find("</at>") else {
            result.push_str(after_gt);
            rest = "";
            break;
        };
        let name = mentions
            .iter()
            .find(|mention| {
                mention.pointer("/id/open_id").and_then(Json::as_str) == Some(id)
                    || bot_str(mention, "key") == Some(id)
            })
            .and_then(|mention| bot_str(mention, "name"));
        if let Some(name) = name {
            result.push('@');
            result.push_str(name);
        } else {
            result.push_str("@unknown");
        }
        rest = &after_gt[close + 5..];
    }
    result.push_str(rest);
    result.trim().to_owned()
}

fn first_string(value: &Json, keys: &[&str]) -> Option<String> {
    for key in keys {
        if let Some(text) = trimmed(value.get(*key)) {
            return Some(text.to_owned());
        }
    }
    None
}

fn read_feishu_attachment(msg_type: &str, content: &Json) -> Option<(String, Json)> {
    match msg_type {
        "image" | "file" | "audio" | "media" => {
            let kind = match msg_type {
                "image" => "image",
                "audio" => "audio",
                "media" => "video",
                _ => "file",
            };
            let file_id = first_string(
                content,
                &["image_key", "file_key", "media_key", "audio_key", "key"],
            )?;
            let filename = first_string(content, &["file_name", "filename"]).unwrap_or_else(|| {
                let prefix: String = file_id.chars().take(8).collect();
                format!("{msg_type}-{prefix}")
            });
            let default_mime = match kind {
                "image" => "image/png",
                "audio" => "audio/mpeg",
                "video" => "video/mp4",
                _ => "application/octet-stream",
            };
            let mime_type = first_string(content, &["mime_type", "mimeType"])
                .unwrap_or_else(|| default_mime.to_owned());
            let mut attachment = Map::new();
            attachment.insert("providerFileId".to_owned(), Json::String(file_id));
            attachment.insert("kind".to_owned(), Json::String(kind.to_owned()));
            attachment.insert("filename".to_owned(), Json::String(filename));
            attachment.insert("mimeType".to_owned(), Json::String(mime_type));
            if let Some(size) = content.get("file_size").and_then(Json::as_f64) {
                if size.is_finite() && size >= 0.0 {
                    if let Some(number) = serde_json::Number::from_f64(size) {
                        attachment.insert("sizeBytes".to_owned(), Json::Number(number));
                    }
                }
            }
            Some((kind.to_owned(), Json::Object(attachment)))
        }
        _ => None,
    }
}

fn replace_mention_placeholders(text: &str, mentions: &[Json]) -> String {
    let mut result = text.to_owned();
    for mention in mentions {
        if let Some(key) = bot_str(mention, "key") {
            if let Some(name) = bot_str(mention, "name") {
                result = result.replace(key, &format!("@{name}"));
            }
        }
    }
    result
}

fn mention_open_id(mention: &Json) -> Option<&str> {
    trimmed(mention.pointer("/id/open_id"))
        .or_else(|| trimmed(mention.pointer("/id/user_id")))
        .or_else(|| trimmed(mention.pointer("/id/union_id")))
}

fn valid_mention_target(target: &str) -> bool {
    let mut chars = target.chars();
    if !target.starts_with("ou_") || target.len() <= 3 {
        return false;
    }
    chars.all(|ch| ch.is_ascii_alphanumeric() || ch == '_' || ch == '-')
}

struct GroupMessage {
    text: String,
    command_text: String,
    mentioned_bot: bool,
    content_parts: Vec<Json>,
}

fn build_group_message(
    raw_text: &str,
    mentions: &[Json],
    bot_open_id: &str,
    sender_type: Option<&str>,
    sender_open_id: &str,
) -> Option<GroupMessage> {
    if bot_open_id.is_empty() {
        return None;
    }
    let sender_is_bot = is_bot_sender(sender_type);
    if !sender_is_bot && sender_type.is_some() && sender_type != Some("user") {
        return None;
    }
    if sender_is_bot && sender_open_id == bot_open_id {
        return None;
    }
    // Collect the first occurrence positions of each mention key.
    let mut positions: Vec<(usize, usize, &Json)> = Vec::new();
    for mention in mentions {
        let Some(key) = bot_str(mention, "key") else {
            continue;
        };
        if let Some(start) = raw_text.find(key) {
            positions.push((start, start + key.len(), mention));
        }
    }
    positions.sort_by_key(|(start, _, _)| *start);
    let mut parts: Vec<Json> = Vec::new();
    let mut mentioned_bot = false;
    let mut cursor = 0usize;
    let mut mention_index = 0usize;
    let push_text = |parts: &mut Vec<Json>, text: &str| {
        if !text.is_empty() {
            parts.push(json!({ "type": "text", "text": text }));
        }
    };
    for (start, end, mention) in positions {
        if start < cursor {
            continue;
        }
        push_text(&mut parts, &raw_text[cursor..start]);
        let target = mention_open_id(mention).unwrap_or("");
        let name = bot_str(mention, "name").unwrap_or("");
        if valid_mention_target(target) {
            mention_index += 1;
            if target == bot_open_id {
                mentioned_bot = true;
            }
            parts.push(json!({
                "type": "channelMention",
                "refId": format!("m{mention_index}"),
                "targetId": target,
                "idType": "open_id",
                "channel": "feishu",
                "entityType": "unknown",
                "name": name,
            }));
        } else {
            push_text(&mut parts, &format!("@{name}"));
        }
        cursor = end;
    }
    push_text(&mut parts, &raw_text[cursor..]);
    // Trim leading/trailing text content parts.
    while let Some(Json::Object(first)) = parts.first() {
        if first.get("type").and_then(Json::as_str) == Some("text") {
            if let Some(text) = first.get("text").and_then(Json::as_str) {
                let trimmed_text = text.trim_start().to_owned();
                if trimmed_text.is_empty() {
                    parts.remove(0);
                    continue;
                }
                if trimmed_text != text {
                    parts[0] = json!({ "type": "text", "text": trimmed_text });
                }
            }
        }
        break;
    }
    while let Some(Json::Object(last)) = parts.last() {
        if last.get("type").and_then(Json::as_str) == Some("text") {
            if let Some(text) = last.get("text").and_then(Json::as_str) {
                let trimmed_text = text.trim_end().to_owned();
                if trimmed_text.is_empty() {
                    let len = parts.len();
                    parts.remove(len - 1);
                    continue;
                }
                if trimmed_text != text {
                    let len = parts.len();
                    parts[len - 1] = json!({ "type": "text", "text": trimmed_text });
                }
            }
        }
        break;
    }
    let mut text = String::new();
    for part in &parts {
        match part.get("type").and_then(Json::as_str) {
            Some("text") => {
                if let Some(value) = part.get("text").and_then(Json::as_str) {
                    text.push_str(value);
                }
            }
            Some("channelMention") => {
                if let Some(name) = part.get("name").and_then(Json::as_str) {
                    text.push('@');
                    text.push_str(name);
                }
            }
            _ => {}
        }
    }
    let mut command_text = text.trim_start().to_owned();
    loop {
        let mut stripped = false;
        for mention in mentions {
            if mention_open_id(mention) == Some(bot_open_id) {
                if let Some(name) = bot_str(mention, "name") {
                    let prefix = format!("@{name}");
                    if command_text.starts_with(&prefix) {
                        command_text = command_text[prefix.len()..].trim_start().to_owned();
                        stripped = true;
                    }
                }
            }
        }
        if !stripped {
            break;
        }
    }
    Some(GroupMessage {
        text: text.trim().to_owned(),
        command_text,
        mentioned_bot,
        content_parts: parts,
    })
}

fn parse_group_card(value: &Json) -> Option<Json> {
    let object = value.as_object()?;
    let chat_id = object.get("chatId")?.as_str()?;
    if chat_id.trim().is_empty() {
        return None;
    }
    let authorization_id = object.get("authorizationId")?.as_str()?;
    if authorization_id.trim().is_empty() {
        return None;
    }
    if !object.contains_key("taskId") {
        return None;
    }
    let task_id = match object.get("taskId") {
        Some(Json::String(text)) if !text.trim().is_empty() => Json::String(text.clone()),
        Some(Json::Null) => Json::Null,
        _ => return None,
    };
    let mut card = Map::new();
    card.insert("chatId".to_owned(), Json::String(chat_id.to_owned()));
    if let Some(thread_id) = object.get("threadId").and_then(Json::as_str) {
        if !thread_id.trim().is_empty() {
            card.insert("threadId".to_owned(), Json::String(thread_id.to_owned()));
        }
    }
    if let Some(conversation_thread_id) = object.get("conversationThreadId") {
        match conversation_thread_id {
            Json::Null => {
                card.insert("conversationThreadId".to_owned(), Json::Null);
            }
            Json::String(text) if !text.trim().is_empty() => {
                card.insert(
                    "conversationThreadId".to_owned(),
                    Json::String(text.clone()),
                );
            }
            _ => {}
        }
    }
    card.insert("taskId".to_owned(), task_id);
    card.insert(
        "authorizationId".to_owned(),
        Json::String(authorization_id.to_owned()),
    );
    Some(Json::Object(card))
}

fn parse_card_action(payload: &Json, event: &Json, provider: &str, bot_id: &str) -> Option<Json> {
    let action = event.get("action")?.as_object()?;
    let value = action.get("value").and_then(Json::as_object);
    let form_value = action.get("form_value").and_then(Json::as_object);
    let behavior = action
        .get("behaviors")
        .and_then(Json::as_array)
        .and_then(|items| items.first())
        .and_then(Json::as_object);
    let behavior_value = behavior
        .and_then(|item| item.get("value"))
        .and_then(Json::as_object);
    let read_command = |key: &str| -> Option<String> {
        value
            .and_then(|map| map.get(key))
            .and_then(Json::as_str)
            .or_else(|| {
                behavior_value
                    .and_then(|map| map.get(key))
                    .and_then(Json::as_str)
            })
            .map(ToOwned::to_owned)
    };
    let raw_command = read_command("command").or_else(|| read_command("text"));
    let submitted_answer = form_value.and_then(|map| map.get("answer"));
    let command = raw_command.and_then(|raw| {
        if let Some(index) = raw.find("__form__:") {
            let token = raw.split_whitespace().nth(1).unwrap_or("").to_owned();
            let rest = &raw[index + "__form__:".len()..];
            let encoded = match submitted_answer {
                Some(answer) if !answer.is_null() => {
                    let json_text = serde_json::to_string(answer).unwrap_or_default();
                    url::form_urlencoded::byte_serialize(json_text.as_bytes()).collect::<String>()
                }
                _ => rest.to_owned(),
            };
            if token.is_empty() {
                Some(format!("/elicitation {encoded}"))
            } else {
                Some(format!("/elicitation {token} {encoded}"))
            }
        } else {
            let trimmed_raw = raw.trim();
            if trimmed_raw.is_empty() {
                None
            } else {
                Some(trimmed_raw.to_owned())
            }
        }
    })?;
    let open_id = event
        .pointer("/operator/operator_id/open_id")
        .and_then(Json::as_str)
        .or_else(|| event.pointer("/operator/open_id").and_then(Json::as_str))
        .or_else(|| event.get("open_id").and_then(Json::as_str))
        .or_else(|| event.get("user_id").and_then(Json::as_str))
        .or_else(|| payload.get("open_id").and_then(Json::as_str))
        .or_else(|| payload.get("user_id").and_then(Json::as_str))
        .map(ToOwned::to_owned)?;
    let context = event.get("context").and_then(Json::as_object);
    let context_chat_type = context
        .and_then(|ctx| ctx.get("chat_type"))
        .and_then(Json::as_str)
        .map(ToOwned::to_owned)
        .or_else(|| {
            event
                .get("chat_type")
                .and_then(Json::as_str)
                .map(ToOwned::to_owned)
        })
        .or_else(|| {
            payload
                .get("chat_type")
                .and_then(Json::as_str)
                .map(ToOwned::to_owned)
        });
    let chat_id = context.and_then(|ctx| {
        trimmed(ctx.get("open_chat_id"))
            .or_else(|| trimmed(ctx.get("chat_id")))
            .map(ToOwned::to_owned)
    });
    let message = event.get("message");
    let header = payload.get("header");
    let provider_message_id = event
        .get("event_id")
        .and_then(Json::as_str)
        .or_else(|| {
            header
                .and_then(|h| h.get("event_id"))
                .and_then(Json::as_str)
        })
        .or_else(|| payload.get("uuid").and_then(Json::as_str))
        .or_else(|| payload.get("event_id").and_then(Json::as_str))
        .or_else(|| {
            context
                .and_then(|ctx| ctx.get("open_message_id"))
                .and_then(Json::as_str)
        })
        .or_else(|| {
            context
                .and_then(|ctx| ctx.get("message_id"))
                .and_then(Json::as_str)
        })
        .or_else(|| {
            message
                .and_then(|msg| msg.get("message_id"))
                .and_then(Json::as_str)
        })
        .or_else(|| action.get("value_id").and_then(Json::as_str))
        .map(ToOwned::to_owned);
    let chat_type_source = payload
        .get("witcodeChatType")
        .and_then(Json::as_str)
        .map(ToOwned::to_owned)
        .or(context_chat_type);
    let is_group = matches!(
        chat_type_source.as_deref(),
        Some("group") | Some("topic_group")
    );
    let group_card = value
        .and_then(|map| map.get("groupCard"))
        .or_else(|| behavior_value.and_then(|map| map.get("groupCard")))
        .and_then(parse_group_card);
    let mut actor = Map::new();
    actor.insert("provider".to_owned(), Json::String(provider.to_owned()));
    actor.insert("botId".to_owned(), Json::String(bot_id.to_owned()));
    actor.insert("providerUserId".to_owned(), Json::String(open_id.clone()));
    actor.insert(
        "chatType".to_owned(),
        Json::String(if is_group { "group" } else { "private" }.to_owned()),
    );
    if is_group {
        if let Some(chat_id) = &chat_id {
            actor.insert("chatId".to_owned(), Json::String(chat_id.clone()));
        }
        if let Some(thread_id) = group_card
            .as_ref()
            .and_then(|card| card.get("threadId"))
            .and_then(Json::as_str)
        {
            actor.insert("threadId".to_owned(), Json::String(thread_id.to_owned()));
        }
    }
    if let Some(provider_message_id) = provider_message_id {
        actor.insert(
            "providerMessageId".to_owned(),
            Json::String(provider_message_id),
        );
    }
    let mut inbound = Map::new();
    inbound.insert("botId".to_owned(), Json::String(bot_id.to_owned()));
    inbound.insert("text".to_owned(), Json::String(command));
    if is_group {
        inbound.insert("groupCardAction".to_owned(), Json::Bool(true));
    }
    if let Some(group_card) = group_card {
        inbound.insert("groupCard".to_owned(), group_card);
    }
    inbound.insert("actor".to_owned(), Json::Object(actor));
    Some(Json::Object(inbound))
}

pub fn parse_callback(payload: &Json) -> Vec<Json> {
    let Some(payload_object) = payload.as_object() else {
        return Vec::new();
    };
    let _ = payload_object;
    let Some(bot_id) = trimmed(payload.get("botId")).map(ToOwned::to_owned) else {
        return Vec::new();
    };
    let provider = if payload.get("witcodeProvider").and_then(Json::as_str) == Some("lark") {
        "lark"
    } else {
        "feishu"
    };
    let event = payload
        .get("event")
        .filter(|value| value.is_object())
        .unwrap_or(payload);
    if event.get("action").map(Json::is_object).unwrap_or(false) {
        return parse_card_action(payload, event, provider, &bot_id)
            .into_iter()
            .collect();
    }
    let Some(message) = event.get("message").filter(|value| value.is_object()) else {
        return Vec::new();
    };
    let sender = event.get("sender").cloned().unwrap_or(Json::Null);
    let sender_type = bot_str(&sender, "sender_type").map(ToOwned::to_owned);
    let sender_id = sender.get("sender_id").cloned().unwrap_or(Json::Null);
    let content = match payload.get("witcodeNativeCardContent") {
        Some(value) if value.is_object() => value.clone(),
        _ => match message.get("content") {
            Some(Json::String(text)) => {
                serde_json::from_str::<Json>(text).unwrap_or_else(|_| json!({}))
            }
            Some(value) if value.is_object() => value.clone(),
            _ => json!({}),
        },
    };
    let msg_type = bot_str(message, "message_type")
        .or_else(|| bot_str(message, "msg_type"))
        .unwrap_or("")
        .to_owned();
    if payload
        .get("witcodeIgnoreInteractionMessage")
        .and_then(Json::as_bool)
        == Some(true)
    {
        return Vec::new();
    }
    if is_bot_sender(sender_type.as_deref())
        && msg_type == "interactive"
        && is_group_control_card(&content)
    {
        return Vec::new();
    }
    let message_id = bot_str(message, "message_id")
        .or_else(|| bot_str(event, "message_id"))
        .map(ToOwned::to_owned);
    let incoming_chat_type = bot_str(message, "chat_type")
        .or_else(|| bot_str(event, "chat_type"))
        .map(ToOwned::to_owned);
    if incoming_chat_type.as_deref() == Some("topic_group") {
        return Vec::new();
    }
    let mentions = message
        .get("mentions")
        .and_then(Json::as_array)
        .cloned()
        .unwrap_or_default();
    let mut attachments: Vec<Json> = Vec::new();
    let message_id_ref = message_id.as_deref().unwrap_or("");
    if let Some((_, attachment)) = read_feishu_attachment(&msg_type, &content) {
        let mut attachment = attachment;
        if let Some(object) = attachment.as_object_mut() {
            object.insert(
                "providerMetadata".to_owned(),
                json!({ "resourceMessageId": message_id_ref }),
            );
        }
        attachments.push(attachment);
    }
    if msg_type == "post" {
        let variant = post_content_variant(&content);
        if let Some(files) = variant.get("files").and_then(Json::as_array) {
            for file in files {
                if let Some(file_key) = bot_str(file, "file_key") {
                    let filename = bot_str(file, "file_name")
                        .or_else(|| bot_str(file, "filename"))
                        .map(ToOwned::to_owned)
                        .unwrap_or_else(|| {
                            format!("file-{}", file_key.chars().take(8).collect::<String>())
                        });
                    attachments.push(json!({
                        "id": file_key,
                        "kind": "file",
                        "filename": filename,
                        "mimeType": "application/octet-stream",
                        "providerMetadata": { "resourceMessageId": message_id_ref },
                    }));
                }
            }
        }
        collect_post_images(&content, message_id_ref, &mut attachments);
    }
    let raw_text = if msg_type == "interactive" {
        read_group_conversation_card_text(&content, &mentions)
    } else if msg_type == "post" {
        post_text(&content, &mentions).unwrap_or_default()
    } else {
        content
            .get("text")
            .and_then(Json::as_str)
            .map(ToOwned::to_owned)
            .unwrap_or_default()
    };
    let raw_text = if raw_text.trim().is_empty() {
        trimmed(event.get("text_without_at_bot"))
            .or_else(|| trimmed(event.get("text")))
            .unwrap_or("")
            .to_owned()
    } else {
        raw_text
    };
    let raw_text = if msg_type == "text" {
        replace_mention_placeholders(&raw_text, &mentions)
    } else {
        raw_text
    };
    let is_group = incoming_chat_type.as_deref() == Some("group");
    let bot_open_id = trimmed(payload.get("witcodeBotOpenId"))
        .unwrap_or("")
        .to_owned();
    let thread_id = bot_str(message, "thread_id").map(ToOwned::to_owned);
    let root_id = bot_str(message, "root_id").map(ToOwned::to_owned);
    let chat_id = bot_str(message, "chat_id")
        .or_else(|| bot_str(event, "open_chat_id"))
        .map(ToOwned::to_owned);
    let user_id = trimmed(sender_id.get("open_id"))
        .or_else(|| trimmed(sender_id.get("user_id")))
        .or_else(|| trimmed(sender_id.get("union_id")))
        .or_else(|| trimmed(event.get("open_id")))
        .or_else(|| trimmed(event.get("user_id")))
        .map(ToOwned::to_owned);
    let bot_sender = is_bot_sender(sender_type.as_deref());
    let group_message = if is_group {
        build_group_message(
            &raw_text,
            &mentions,
            &bot_open_id,
            sender_type.as_deref(),
            user_id.as_deref().unwrap_or(""),
        )
    } else {
        None
    };
    if bot_sender {
        if !is_group {
            return Vec::new();
        }
        let mentioned = group_message
            .as_ref()
            .map(|message| message.mentioned_bot)
            .unwrap_or(false);
        if thread_id.is_none() && !mentioned {
            return Vec::new();
        }
    }
    if is_group {
        let Some(group_message) = &group_message else {
            return Vec::new();
        };
        if !group_message.mentioned_bot && thread_id.is_none() {
            return Vec::new();
        }
    }
    let text = if is_group {
        group_message
            .as_ref()
            .map(|message| message.text.clone())
            .unwrap_or_default()
    } else {
        strip_feishu_mentions(&raw_text, &mentions)
            .trim()
            .to_owned()
    };
    if text.is_empty() && attachments.is_empty() && !is_group {
        return Vec::new();
    }
    let Some(user_id) = user_id else {
        return Vec::new();
    };
    if is_group && chat_id.is_none() {
        return Vec::new();
    }
    let mut inbound = Map::new();
    inbound.insert("botId".to_owned(), Json::String(bot_id.clone()));
    inbound.insert("text".to_owned(), Json::String(text));
    if let Some(sender_type) = &sender_type {
        if bot_sender {
            inbound.insert("senderType".to_owned(), Json::String("app".to_owned()));
        } else {
            inbound.insert("senderType".to_owned(), Json::String(sender_type.clone()));
        }
    }
    inbound.insert("botOpenId".to_owned(), Json::String(bot_open_id.clone()));
    if let Some(group_message) = &group_message {
        inbound.insert(
            "mentionedBot".to_owned(),
            Json::Bool(group_message.mentioned_bot),
        );
        if !group_message.command_text.is_empty() {
            inbound.insert(
                "commandText".to_owned(),
                Json::String(group_message.command_text.clone()),
            );
        }
        if !group_message.content_parts.is_empty() {
            let parts: Vec<Json> = group_message
                .content_parts
                .iter()
                .map(|part| {
                    if part.get("type").and_then(Json::as_str) == Some("channelMention") {
                        let mut next = part.clone();
                        if let Some(object) = next.as_object_mut() {
                            let ref_id = object
                                .get("refId")
                                .and_then(Json::as_str)
                                .unwrap_or("")
                                .to_owned();
                            object.insert(
                                "refId".to_owned(),
                                Json::String(format!("{message_id_ref}:{ref_id}")),
                            );
                            object.insert("channel".to_owned(), Json::String(provider.to_owned()));
                        }
                        next
                    } else {
                        part.clone()
                    }
                })
                .collect();
            inbound.insert("contentParts".to_owned(), Json::Array(parts));
        }
        if thread_id.is_some() {
            inbound.insert(
                "topicRootIsCurrentBot".to_owned(),
                Json::Bool(root_id.as_deref() == Some(bot_open_id.as_str())),
            );
        }
    } else if let Some(sender_type) = &sender_type {
        inbound.insert("senderType".to_owned(), Json::String(sender_type.clone()));
    }
    if let Some(referenced) = payload.get("witcodeReferencedMessage") {
        let valid = referenced.get("messageId").and_then(Json::as_str).is_some()
            && referenced.get("text").and_then(Json::as_str).is_some();
        if valid {
            inbound.insert("referencedMessage".to_owned(), referenced.clone());
        }
    }
    if !attachments.is_empty() {
        inbound.insert("attachments".to_owned(), Json::Array(attachments));
    }
    let display_name = bot_str(&sender, "sender_name")
        .or_else(|| bot_str(event, "sender_name"))
        .or_else(|| {
            mentions
                .iter()
                .find(|mention| mention_open_id(mention) == Some(user_id.as_str()))
                .and_then(|mention| bot_str(mention, "name"))
        })
        .map(ToOwned::to_owned);
    let mut actor = Map::new();
    actor.insert("provider".to_owned(), Json::String(provider.to_owned()));
    actor.insert("botId".to_owned(), Json::String(bot_id));
    actor.insert("providerUserId".to_owned(), Json::String(user_id));
    if let Some(display_name) = display_name {
        actor.insert("displayName".to_owned(), Json::String(display_name));
    }
    actor.insert(
        "chatType".to_owned(),
        Json::String(if is_group { "group" } else { "private" }.to_owned()),
    );
    if is_group {
        if let Some(chat_id) = chat_id {
            actor.insert("chatId".to_owned(), Json::String(chat_id));
        }
        if let Some(thread_id) = thread_id.clone() {
            actor.insert("threadId".to_owned(), Json::String(thread_id));
            let root = root_id
                .clone()
                .or_else(|| message_id.clone())
                .unwrap_or_default();
            actor.insert("rootMessageId".to_owned(), Json::String(root));
        }
    }
    if let Some(message_id) = message_id {
        actor.insert("providerMessageId".to_owned(), Json::String(message_id));
    }
    inbound.insert("actor".to_owned(), Json::Object(actor));
    vec![Json::Object(inbound)]
}

fn strip_feishu_mentions(text: &str, mentions: &[Json]) -> String {
    let mut result = text.to_owned();
    for mention in mentions {
        if let Some(key) = bot_str(mention, "key") {
            if key.starts_with("@_") {
                result = result.replace(key, "");
            }
        }
    }
    // Remove <at ...>...</at> tags if present.
    while let Some(start) = result.find("<at ") {
        if let Some(end) = result[start..].find("</at>") {
            result.replace_range(start..start + end + 5, "");
        } else {
            break;
        }
    }
    result
}

/// Returns the app id and secret from a verified registration result for
/// direct bot creation helpers (not exposed as RPC).
pub fn base64_standard(bytes: &[u8]) -> String {
    base64::engine::general_purpose::STANDARD.encode(bytes)
}

#[allow(dead_code)]
pub fn new_random_id() -> String {
    Uuid::new_v4().to_string()
}
