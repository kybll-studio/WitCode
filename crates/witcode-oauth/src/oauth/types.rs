//! OAuth domain types mirrored from `packages/shared/src/oauth.ts`.

use base64::Engine;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value as Json};

use crate::error::{ServiceError, ServiceResult};

pub const BIGMODEL_PROVIDER_ID: &str = "bigmodel";
pub const ZAI_PROVIDER_ID: &str = "zai";
pub const ZAI_CN_PROVIDER_ID: &str = "zai_cn";
pub const OAUTH_LINKED_BIGMODEL_KEY: &str = "oauth:linked_bigmodel";
pub const OAUTH_SESSION_REVISION_KEY: &str = "oauth:session_revision";
pub const ACTIVE_PROVIDER_KEY: &str = "oauth:active_provider";
pub const LOGIN_ATTRIBUTION_KEY: &str = "oauth:login_attribution";
pub const WITCODE_JWT_TOKEN_KEY: &str = "witcodejwt";

pub fn is_zai_oauth_provider(provider: &str) -> bool {
    provider == ZAI_PROVIDER_ID || provider == ZAI_CN_PROVIDER_ID
}

pub fn is_builtin_oauth_provider(provider: &str) -> bool {
    is_zai_oauth_provider(provider) || provider == BIGMODEL_PROVIDER_ID
}

pub fn access_token_key(provider: &str) -> String {
    format!("oauth:{provider}:access_token")
}

pub fn refresh_token_key(provider: &str) -> String {
    format!("oauth:{provider}:refresh_token")
}

pub fn user_info_key(provider: &str) -> String {
    format!("oauth:{provider}:user_info")
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct OAuthProviderMeta {
    pub id: String,
    pub display_name: String,
    pub enabled: bool,
    pub order: i64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OAuthLinkedBigModel {
    pub customer_id: String,
    pub access_token: String,
}

impl OAuthLinkedBigModel {
    pub fn to_json(&self) -> Json {
        json!({ "customerId": self.customer_id, "accessToken": self.access_token })
    }
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct OAuthTokenSet {
    pub access_token: String,
    pub refresh_token: Option<String>,
    pub expires_at: Option<i64>,
    pub witcode_jwt_token: Option<String>,
    pub linked_big_model: Option<OAuthLinkedBigModel>,
}

impl OAuthTokenSet {
    pub fn merge_refreshed(&self, refreshed: OAuthTokenSet) -> OAuthTokenSet {
        OAuthTokenSet {
            access_token: refreshed.access_token,
            refresh_token: refreshed
                .refresh_token
                .or_else(|| self.refresh_token.clone()),
            expires_at: refreshed.expires_at.or(self.expires_at),
            witcode_jwt_token: refreshed
                .witcode_jwt_token
                .or_else(|| self.witcode_jwt_token.clone()),
            linked_big_model: refreshed
                .linked_big_model
                .or_else(|| self.linked_big_model.clone()),
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct OAuthUserProfile {
    pub id: String,
    pub username: String,
    pub display_name: String,
    pub avatar_url: Option<String>,
    pub raw_profile: Option<Json>,
}

impl OAuthUserProfile {
    pub fn fallback() -> Self {
        Self {
            id: "unknown".to_owned(),
            username: "user".to_owned(),
            display_name: "User".to_owned(),
            avatar_url: None,
            raw_profile: None,
        }
    }

    pub fn is_fallback_userinfo(&self) -> bool {
        self.id == "unknown" && self.username == "user" && self.display_name == "User"
    }

    pub fn to_user_info_json(&self) -> Json {
        let mut object = serde_json::Map::new();
        object.insert("id".to_owned(), Json::String(self.id.clone()));
        object.insert("username".to_owned(), Json::String(self.username.clone()));
        object.insert(
            "displayName".to_owned(),
            Json::String(self.display_name.clone()),
        );
        if let Some(avatar) = self.avatar_url.as_deref().filter(|text| !text.is_empty()) {
            object.insert("avatarUrl".to_owned(), Json::String(avatar.to_owned()));
        }
        Json::Object(object)
    }

    /// Persisted user_info JSON: standard profile fields (plus optional
    /// rawProfile) when `include_raw` is set.
    pub fn to_profile_json(&self, include_raw: bool) -> Json {
        let mut object = serde_json::Map::new();
        object.insert("id".to_owned(), Json::String(self.id.clone()));
        object.insert("username".to_owned(), Json::String(self.username.clone()));
        object.insert(
            "displayName".to_owned(),
            Json::String(self.display_name.clone()),
        );
        if let Some(avatar) = self.avatar_url.as_deref().filter(|text| !text.is_empty()) {
            object.insert("avatarUrl".to_owned(), Json::String(avatar.to_owned()));
        }
        if include_raw {
            if let Some(raw) = &self.raw_profile {
                object.insert("rawProfile".to_owned(), raw.clone());
            }
        }
        Json::Object(object)
    }
}

/// Persisted user_info payload matching upstream `commitSession`.
pub fn persisted_profile_json(provider: &str, profile: &OAuthUserProfile) -> Json {
    if is_zai_oauth_provider(provider) {
        if let Some(raw) = &profile.raw_profile {
            return raw.clone();
        }
    }
    profile.to_profile_json(true)
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct OAuthLoginAttribution {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub channel_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub utm_source: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub utm_campaign: Option<String>,
}

impl OAuthLoginAttribution {
    pub fn is_empty(&self) -> bool {
        self.channel_id.is_none() && self.utm_source.is_none() && self.utm_campaign.is_none()
    }

    pub fn to_json(&self) -> Json {
        serde_json::to_value(self).unwrap_or_else(|_| json!({}))
    }
}

pub fn parse_oauth_login_attribution(params: &[(String, String)]) -> Option<OAuthLoginAttribution> {
    let find = |key: &str| -> Option<String> {
        params
            .iter()
            .find(|(candidate, _)| candidate == key)
            .map(|(_, value)| value.trim().to_owned())
            .filter(|value| !value.is_empty())
    };
    let attribution = OAuthLoginAttribution {
        channel_id: find("channel_id"),
        utm_source: find("utm_source"),
        utm_campaign: find("utm_campaign"),
    };
    if attribution.is_empty() {
        None
    } else {
        Some(attribution)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OAuthCallbackParams {
    pub state: String,
    pub code: String,
    pub attribution: Option<OAuthLoginAttribution>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct OAuthAccountAvailability {
    pub login_provider: Option<String>,
    pub user_id: Option<String>,
    pub session_revision: Option<String>,
    pub families: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct OAuthWebsiteSession {
    pub login_provider: String,
    pub user_id: String,
    pub session_revision: Option<String>,
    pub witcode_jwt_token: Option<String>,
    #[serde(rename = "legacyOAuthToken")]
    pub legacy_oauth_token: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct OAuthStartResponse {
    pub provider: String,
    pub authorize_url: String,
    pub state: String,
}

pub fn session_callback_result(provider: &str, profile: &OAuthUserProfile) -> Json {
    json!({
        "kind": "session",
        "provider": provider,
        "userInfo": profile.to_user_info_json(),
    })
}

pub fn attribution_callback_result(provider: &str, attribution: &OAuthLoginAttribution) -> Json {
    json!({
        "kind": "attribution",
        "provider": provider,
        "attribution": attribution.to_json(),
    })
}

pub fn duplicate_callback_result(provider: &str) -> Json {
    json!({
        "kind": "duplicate",
        "provider": provider,
    })
}

/// Reads the linked BigModel block. Only an explicit complete association is
/// accepted; malformed values fail instead of silently clearing old data.
pub fn read_linked_bigmodel(value: Option<&Json>) -> ServiceResult<Option<OAuthLinkedBigModel>> {
    let Some(value) = value else {
        return Ok(None);
    };
    if value.is_null() {
        return Ok(None);
    }
    let Some(object) = value.as_object() else {
        return Err(ServiceError::new("BigModel 关联响应无效"));
    };
    let customer_id = object
        .get("customer_id")
        .and_then(Json::as_str)
        .map(str::trim)
        .unwrap_or("");
    let access_token = object
        .get("access_token")
        .and_then(Json::as_str)
        .map(str::trim)
        .unwrap_or("");
    if customer_id.is_empty() || access_token.is_empty() {
        return Err(ServiceError::new("BigModel 关联响应缺少身份或凭据"));
    }
    Ok(Some(OAuthLinkedBigModel {
        customer_id: customer_id.to_owned(),
        access_token: access_token.to_owned(),
    }))
}

/// Merges display-only fields from the business userinfo into the cached
/// WitCode principal profile.
pub fn merge_oauth_display_profile(
    cached: &OAuthUserProfile,
    business: &OAuthUserProfile,
) -> OAuthUserProfile {
    if business.is_fallback_userinfo() {
        return cached.clone();
    }
    OAuthUserProfile {
        id: cached.id.clone(),
        username: business.username.clone(),
        display_name: business.display_name.clone(),
        avatar_url: business
            .avatar_url
            .clone()
            .or_else(|| cached.avatar_url.clone()),
        raw_profile: cached.raw_profile.clone(),
    }
}

pub fn with_provider_profile_schema(
    provider: &str,
    profile: &OAuthUserProfile,
) -> OAuthUserProfile {
    if provider != BIGMODEL_PROVIDER_ID {
        return profile.clone();
    }
    let mut raw = profile
        .raw_profile
        .clone()
        .filter(Json::is_object)
        .unwrap_or_else(|| json!({}));
    if let Some(object) = raw.as_object_mut() {
        object.remove("witcodeProfileMigrationRetryAfter");
        object.insert("witcodeProfileSchemaVersion".to_owned(), json!(2));
    }
    OAuthUserProfile {
        raw_profile: Some(raw),
        ..profile.clone()
    }
}

fn infer_base64_image_mime_type(bytes: &[u8]) -> &'static str {
    if bytes.len() >= 8
        && bytes[0] == 0x89
        && bytes[1] == 0x50
        && bytes[2] == 0x4e
        && bytes[3] == 0x47
    {
        return "image/png";
    }
    if bytes.len() >= 3 && bytes[0] == 0xff && bytes[1] == 0xd8 && bytes[2] == 0xff {
        return "image/jpeg";
    }
    if bytes.len() >= 6 && &bytes[..3] == b"GIF" {
        return "image/gif";
    }
    if bytes.len() >= 12 && &bytes[..4] == b"RIFF" && &bytes[8..12] == b"WEBP" {
        return "image/webp";
    }
    "image/png"
}

fn to_base64_image_data_url(raw: &str) -> Option<String> {
    let normalized: String = raw.chars().filter(|ch| !ch.is_whitespace()).collect();
    if normalized.len() < 16 {
        return None;
    }
    if !normalized
        .chars()
        .all(|ch| ch.is_ascii_alphanumeric() || ch == '+' || ch == '/' || ch == '=')
    {
        return None;
    }
    if !normalized.is_ascii() {
        return None;
    }
    let decoded = base64::engine::general_purpose::STANDARD
        .decode(normalized.as_bytes())
        .ok()?;
    if decoded.is_empty() {
        return None;
    }
    let canonical = base64::engine::general_purpose::STANDARD
        .encode(&decoded)
        .trim_end_matches('=')
        .to_owned();
    if canonical != normalized.trim_end_matches('=') {
        return None;
    }
    Some(format!(
        "data:{};base64,{normalized}",
        infer_base64_image_mime_type(&decoded)
    ))
}

pub fn normalize_zai_avatar_url(avatar: Option<&str>) -> Option<String> {
    let trimmed = avatar?.trim();
    if trimmed.is_empty() {
        return None;
    }
    let lower = trimmed.to_lowercase();
    if (lower.starts_with("data:image/") && lower.contains(";base64,"))
        || lower.starts_with("http://")
        || lower.starts_with("https://")
    {
        return Some(trimmed.to_owned());
    }
    if let Some(data_url) = to_base64_image_data_url(trimmed) {
        return Some(data_url);
    }
    Some(trimmed.to_owned())
}

pub fn profile_from_zai_backend_user(user: &Json) -> OAuthUserProfile {
    let Some(object) = user.as_object() else {
        return OAuthUserProfile::fallback();
    };
    let user_id = object
        .get("user_id")
        .and_then(Json::as_str)
        .filter(|value| !value.trim().is_empty());
    let id = user_id.unwrap_or("unknown").to_owned();
    let name = object
        .get("name")
        .and_then(Json::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty());
    let email = object
        .get("email")
        .and_then(Json::as_str)
        .filter(|value| !value.is_empty());
    let username = name
        .map(ToOwned::to_owned)
        .or_else(|| email.map(ToOwned::to_owned))
        .unwrap_or_else(|| id.clone());
    let avatar_url = normalize_zai_avatar_url(object.get("avatar").and_then(Json::as_str));
    OAuthUserProfile {
        id,
        username: username.clone(),
        display_name: username,
        avatar_url,
        raw_profile: Some(user.clone()),
    }
}

pub fn profile_from_zai_raw_user(raw: &Json) -> Option<OAuthUserProfile> {
    let object = raw.as_object()?;
    let id = object
        .get("user_id")
        .and_then(Json::as_str)
        .unwrap_or("unknown");
    let name = object
        .get("name")
        .and_then(Json::as_str)
        .map(str::trim)
        .unwrap_or("");
    let email = object.get("email").and_then(Json::as_str).unwrap_or("");
    let username = if !name.is_empty() {
        name.to_owned()
    } else if !email.is_empty() {
        email.to_owned()
    } else {
        id.to_owned()
    };
    if name.is_empty() && email.is_empty() && id == "unknown" {
        return None;
    }
    let avatar_url = normalize_zai_avatar_url(object.get("avatar").and_then(Json::as_str));
    Some(OAuthUserProfile {
        id: id.to_owned(),
        username: username.clone(),
        display_name: username,
        avatar_url,
        raw_profile: Some(raw.clone()),
    })
}

pub fn parse_profile_from_stored(raw: &str, provider: Option<&str>) -> Option<OAuthUserProfile> {
    if raw.is_empty() {
        return None;
    }
    let parsed: Json = serde_json::from_str(raw).ok()?;
    if let Some(object) = parsed.as_object() {
        let id = object.get("id").and_then(Json::as_str);
        let username = object.get("username").and_then(Json::as_str);
        let display_name = object.get("displayName").and_then(Json::as_str);
        if let (Some(id), Some(username), Some(display_name)) = (id, username, display_name) {
            let avatar_url = object
                .get("avatarUrl")
                .and_then(Json::as_str)
                .filter(|value| !value.is_empty())
                .map(ToOwned::to_owned);
            let raw_profile = object
                .get("rawProfile")
                .filter(|value| value.is_object())
                .cloned();
            return Some(OAuthUserProfile {
                id: id.to_owned(),
                username: username.to_owned(),
                display_name: display_name.to_owned(),
                avatar_url,
                raw_profile,
            });
        }
    }
    if provider.map(is_zai_oauth_provider).unwrap_or(false) && parsed.is_object() {
        return profile_from_zai_raw_user(&parsed);
    }
    None
}

#[derive(Debug, Clone, Deserialize)]
pub struct OAuthFlowEnvelope {
    pub code: Option<Json>,
    pub msg: Option<String>,
    pub data: Option<Json>,
}

pub fn envelope_error_message(payload: &Json, fallback: &str) -> String {
    payload
        .get("msg")
        .and_then(Json::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .unwrap_or(fallback)
        .to_owned()
}
