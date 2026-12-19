//! OAuth provider adapters (BigModel, Z.ai / Z.ai CN) and registry plumbing.
//!
//! The upstream built-in adapters do not implement a refresh-token exchange;
//! [`OAuthProviderAdapter::supports_refresh_token`] lets tests or embedders
//! inject an adapter that does, while the built-ins keep the upstream
//! "请重新登录" error path.

use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use reqwest::{Client, Method};
use serde_json::{json, Value as Json};
use witcode_storage::paths::WitcodeEnv;

use crate::credential::CredentialAccess;
use crate::endpoints::{
    build_bigmodel_api_url, build_desktop_oauth_redirect_uri, build_runtime_zai_business_url,
    build_runtime_zai_oauth_url, build_witcode_api_url, resolve_zai_oauth_client_id,
};
use crate::error::{ServiceError, ServiceResult};
use crate::http::{
    read_api_json, slot_client, HttpClientSlot, DEFAULT_OAUTH_TIMEOUT, DEFAULT_PROVIDER_TIMEOUT,
};
use crate::oauth::types::{
    parse_oauth_login_attribution, profile_from_zai_backend_user, read_linked_bigmodel,
    OAuthCallbackParams, OAuthLinkedBigModel, OAuthLoginAttribution, OAuthProviderMeta,
    OAuthTokenSet, OAuthUserProfile, BIGMODEL_PROVIDER_ID, ZAI_CN_PROVIDER_ID, ZAI_PROVIDER_ID,
};

const USERINFO_TIMEOUT: Duration = Duration::from_secs(60);
const BUSINESS_TOKEN_CACHE_SKEW_MS: i64 = 5 * 60 * 1000;
const BIGMODEL_AUTHORIZE_DEFAULT_PATH: &str = "/login";
const BIGMODEL_USERINFO_DEFAULT_PATH: &str = "/api/biz/customer/getCustomerInfo";
const OMNI_TOKEN_PATH: &str = "/api/v1/oauth/token";
const OMNI_PROFILE_PATH: &str = "/api/v1/oauth/profile";
const ZAI_AUTHORIZE_DEFAULT_PATH: &str = "/api/oauth/authorize";
const ZAI_USERINFO_DEFAULT_PATH: &str = "/api/oauth/userinfo";
const ZAI_BUSINESS_LOGIN_DEFAULT_PATH: &str = "/api/auth/z/login";

pub type AdapterFuture<'a, T> = Pin<Box<dyn Future<Output = ServiceResult<T>> + Send + 'a>>;

#[derive(Debug, Clone)]
pub struct OAuthProviderContext {
    pub provider_id: String,
    pub state: String,
    pub redirect_uri: String,
    pub now_ms: i64,
}

#[derive(Debug, Clone)]
pub struct OAuthProviderRuntimeConfig {
    pub id: String,
    pub display_name: String,
    pub enabled: bool,
    pub order: i64,
    pub authorize_url: String,
    pub token_url: String,
    pub userinfo_url: String,
    pub app_id: String,
    pub redirect_uri: String,
    pub business_login_url: String,
}

impl OAuthProviderRuntimeConfig {
    pub fn meta(&self) -> OAuthProviderMeta {
        OAuthProviderMeta {
            id: self.id.clone(),
            display_name: self.display_name.clone(),
            enabled: self.enabled,
            order: self.order,
        }
    }
}

fn read_env_trimmed(env: &WitcodeEnv, key: &str) -> Option<String> {
    env.get_trimmed(key)
}

fn read_env_bool(env: &WitcodeEnv, key: &str, default: bool) -> bool {
    match env.get(key) {
        None => default,
        Some(raw) => {
            let normalized = raw.trim().to_lowercase();
            normalized != "0" && normalized != "false"
        }
    }
}

pub fn build_zai_runtime_config(
    env: &WitcodeEnv,
    id: &str,
    display_name: &str,
    order: i64,
) -> OAuthProviderRuntimeConfig {
    let _ = (ZAI_PROVIDER_ID, ZAI_CN_PROVIDER_ID);
    let authorize_url = read_env_trimmed(env, "ZAI_OAUTH_AUTHORIZE_URL")
        .unwrap_or_else(|| build_runtime_zai_oauth_url(env, ZAI_AUTHORIZE_DEFAULT_PATH));
    let token_url = read_env_trimmed(env, "ZAI_OAUTH_TOKEN_URL")
        .unwrap_or_else(|| build_witcode_api_url(env, OMNI_TOKEN_PATH));
    let userinfo_url = read_env_trimmed(env, "ZAI_OAUTH_USERINFO_URL").unwrap_or_else(|| {
        if id == ZAI_CN_PROVIDER_ID {
            build_witcode_api_url(env, OMNI_PROFILE_PATH)
        } else {
            build_runtime_zai_oauth_url(env, ZAI_USERINFO_DEFAULT_PATH)
        }
    });
    let business_login_url = read_env_trimmed(env, "ZAI_BUSINESS_LOGIN_URL")
        .unwrap_or_else(|| build_runtime_zai_business_url(env, ZAI_BUSINESS_LOGIN_DEFAULT_PATH));
    OAuthProviderRuntimeConfig {
        id: id.to_owned(),
        display_name: display_name.to_owned(),
        enabled: read_env_bool(env, "ZAI_OAUTH_ENABLED", true),
        order,
        authorize_url,
        token_url,
        userinfo_url,
        app_id: resolve_zai_oauth_client_id(env),
        redirect_uri: build_desktop_oauth_redirect_uri(env),
        business_login_url,
    }
}

pub fn build_bigmodel_runtime_config(env: &WitcodeEnv) -> OAuthProviderRuntimeConfig {
    let authorize_url = read_env_trimmed(env, "BIGMODEL_OAUTH_AUTHORIZE_URL")
        .unwrap_or_else(|| build_bigmodel_api_url(env, BIGMODEL_AUTHORIZE_DEFAULT_PATH));
    let token_url = read_env_trimmed(env, "BIGMODEL_OAUTH_TOKEN_URL")
        .unwrap_or_else(|| build_witcode_api_url(env, OMNI_TOKEN_PATH));
    let userinfo_url = read_env_trimmed(env, "BIGMODEL_OAUTH_USERINFO_URL")
        .unwrap_or_else(|| build_bigmodel_api_url(env, BIGMODEL_USERINFO_DEFAULT_PATH));
    OAuthProviderRuntimeConfig {
        id: BIGMODEL_PROVIDER_ID.to_owned(),
        display_name: "BigModel".to_owned(),
        enabled: read_env_bool(env, "BIGMODEL_OAUTH_ENABLED", true),
        order: 0,
        authorize_url,
        token_url,
        userinfo_url,
        app_id: read_env_trimmed(env, "BIGMODEL_OAUTH_APP_ID")
            .unwrap_or_else(|| "zcode".to_owned()),
        redirect_uri: build_desktop_oauth_redirect_uri(env),
        business_login_url: String::new(),
    }
}

pub trait OAuthProviderAdapter: Send + Sync {
    fn meta(&self) -> OAuthProviderMeta;
    fn redirect_uri(&self) -> String;
    fn parse_callback_params(&self, url: &str) -> ServiceResult<OAuthCallbackParams>;
    fn build_authorize_url(&self, context: &OAuthProviderContext) -> ServiceResult<String>;
    fn exchange_token<'a>(
        &'a self,
        params: &'a OAuthCallbackParams,
        context: &'a OAuthProviderContext,
    ) -> AdapterFuture<'a, OAuthTokenSet>;
    fn normalize_polled_token_set<'a>(
        &'a self,
        token_set: OAuthTokenSet,
    ) -> AdapterFuture<'a, OAuthTokenSet> {
        Box::pin(async move { Ok(token_set) })
    }
    fn supports_user_info(&self) -> bool {
        true
    }
    fn fetch_user_info<'a>(
        &'a self,
        _token_set: &'a OAuthTokenSet,
        _context: &'a OAuthProviderContext,
    ) -> AdapterFuture<'a, OAuthUserProfile> {
        Box::pin(async move {
            Err(ServiceError::new(
                "OAuth provider does not implement userinfo fetching",
            ))
        })
    }
    fn supports_refresh_token(&self) -> bool {
        false
    }
    fn refresh_token<'a>(
        &'a self,
        _token_set: &'a OAuthTokenSet,
        _context: &'a OAuthProviderContext,
    ) -> AdapterFuture<'a, OAuthTokenSet> {
        Box::pin(async move {
            Err(ServiceError::new(
                "OAuth provider does not implement refresh token exchange",
            ))
        })
    }
    fn load_legacy_token_set(
        &self,
        _credentials: &dyn CredentialAccess,
    ) -> ServiceResult<Option<OAuthTokenSet>> {
        Ok(None)
    }
}

fn http_headers_authorization(value: &str) -> Vec<(String, String)> {
    vec![
        ("Authorization".to_owned(), value.to_owned()),
        ("Content-Type".to_owned(), "application/json".to_owned()),
    ]
}

fn json_headers() -> Vec<(String, String)> {
    vec![("Content-Type".to_owned(), "application/json".to_owned())]
}

fn parse_url_for_callback(url: &str) -> ServiceResult<url::Url> {
    url::Url::parse(url)
        .map_err(|error| ServiceError::new(format!("Invalid OAuth callback URL: {error}")))
}

fn query_first(pairs: &[(String, String)], key: &str) -> Option<String> {
    pairs
        .iter()
        .find(|(candidate, _)| candidate == key)
        .map(|(_, value)| value.clone())
}

fn non_empty_trimmed(value: Option<&Json>) -> Option<String> {
    value
        .and_then(Json::as_str)
        .map(str::trim)
        .filter(|text| !text.is_empty())
        .map(ToOwned::to_owned)
}

fn non_empty_owned(value: Option<String>) -> Option<String> {
    value
        .map(|text| text.trim().to_owned())
        .filter(|text| !text.is_empty())
}

#[derive(Debug, Clone)]
struct CachedBusinessToken {
    oauth_token: String,
    access_token: String,
    expires_at: Option<i64>,
}

pub struct ZaiProviderAdapter {
    config: OAuthProviderRuntimeConfig,
    client: HttpClientSlot,
    business_token: Mutex<Option<CachedBusinessToken>>,
    last_backend_profile: Mutex<Option<(String, OAuthUserProfile)>>,
}

impl ZaiProviderAdapter {
    pub fn new(config: OAuthProviderRuntimeConfig, client: Client) -> Self {
        Self::new_with_client(config, HttpClientSlot::explicit(client))
    }

    fn new_with_client(config: OAuthProviderRuntimeConfig, client: HttpClientSlot) -> Self {
        Self {
            config,
            client,
            business_token: Mutex::new(None),
            last_backend_profile: Mutex::new(None),
        }
    }

    pub fn runtime_config(&self) -> &OAuthProviderRuntimeConfig {
        &self.config
    }

    fn is_cn(&self) -> bool {
        self.config.id == ZAI_CN_PROVIDER_ID
    }

    async fn resolve_business_token(
        &self,
        oauth_token: &str,
        now_ms: i64,
    ) -> ServiceResult<String> {
        if let Some(cached) = self
            .business_token
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .as_ref()
            .cloned()
        {
            if cached.oauth_token == oauth_token {
                let still_valid = cached
                    .expires_at
                    .map(|expires_at| expires_at - BUSINESS_TOKEN_CACHE_SKEW_MS > now_ms)
                    .unwrap_or(false);
                if still_valid {
                    return Ok(cached.access_token);
                }
            }
        }
        let body = serde_json::to_vec(&json!({ "token": oauth_token }))?;
        let payload = read_api_json(
            slot_client(&self.client)?,
            Method::POST,
            &self.config.business_login_url,
            &json_headers(),
            Some(body),
            DEFAULT_PROVIDER_TIMEOUT,
        )
        .await
        .map_err(|_| ServiceError::new("zai_oauth_required"))?;
        let code_ok = match payload.get("code") {
            None | Some(Json::Null) => true,
            Some(value) => match value.as_f64() {
                Some(number) => number == 0.0 || number == 200.0,
                None => matches!(value.as_str(), Some("0") | Some("200")),
            },
        };
        if !code_ok || payload.get("success").and_then(Json::as_bool) == Some(false) {
            return Err(ServiceError::new("zai_oauth_required"));
        }
        let Some(data) = payload.get("data").and_then(Json::as_object) else {
            return Err(ServiceError::new("zai_oauth_required"));
        };
        let access_token = non_empty_trimmed(data.get("access_token"))
            .or_else(|| non_empty_trimmed(data.get("accessToken")))
            .ok_or_else(|| ServiceError::new("zai_oauth_required"))?;
        if let Some(expires_in) = data.get("expires_in").and_then(Json::as_f64) {
            if expires_in.is_finite() && expires_in > 0.0 {
                let expires_at = now_ms + (expires_in * 1000.0) as i64;
                *self
                    .business_token
                    .lock()
                    .unwrap_or_else(|error| error.into_inner()) = Some(CachedBusinessToken {
                    oauth_token: oauth_token.to_owned(),
                    access_token: access_token.clone(),
                    expires_at: Some(expires_at),
                });
            }
        }
        Ok(access_token)
    }

    fn take_cached_backend_profile(&self, state: &str) -> Option<OAuthUserProfile> {
        let mut guard = self
            .last_backend_profile
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        let matches = guard
            .as_ref()
            .map(|(cached_state, _)| cached_state == state)
            .unwrap_or(false);
        if matches {
            guard.take().map(|(_, profile)| profile)
        } else {
            None
        }
    }
}

impl OAuthProviderAdapter for ZaiProviderAdapter {
    fn meta(&self) -> OAuthProviderMeta {
        self.config.meta()
    }

    fn redirect_uri(&self) -> String {
        self.config.redirect_uri.clone()
    }

    fn parse_callback_params(&self, url: &str) -> ServiceResult<OAuthCallbackParams> {
        let parsed = parse_url_for_callback(url)?;
        let pairs: Vec<(String, String)> = parsed.query_pairs().into_owned().collect();
        let code = query_first(&pairs, "code")
            .or_else(|| query_first(&pairs, "authCode"))
            .filter(|value| !value.is_empty());
        let state = query_first(&pairs, "state").filter(|value| !value.is_empty());
        let (Some(code), Some(state)) = (code, state) else {
            return Err(ServiceError::new(
                "OAuth 回调缺少 code/authCode 或 state 参数",
            ));
        };
        Ok(OAuthCallbackParams {
            state,
            code,
            attribution: parse_oauth_login_attribution(&pairs),
        })
    }

    fn build_authorize_url(&self, context: &OAuthProviderContext) -> ServiceResult<String> {
        if self.is_cn() {
            return Err(ServiceError::new(
                "中国区授权必须使用服务端 init 返回的 URL",
            ));
        }
        let mut url = url::Url::parse(&self.config.authorize_url)
            .map_err(|error| ServiceError::new(format!("Invalid ZAI authorize URL: {error}")))?;
        {
            let mut query = url.query_pairs_mut();
            query.append_pair("redirect_uri", &context.redirect_uri);
            query.append_pair("response_type", "code");
            query.append_pair("client_id", &self.config.app_id);
            query.append_pair("state", &context.state);
        }
        Ok(url.to_string())
    }

    fn exchange_token<'a>(
        &'a self,
        params: &'a OAuthCallbackParams,
        context: &'a OAuthProviderContext,
    ) -> AdapterFuture<'a, OAuthTokenSet> {
        Box::pin(async move {
            let body = serde_json::to_vec(&json!({
                "provider": self.config.id,
                "code": params.code,
                "redirect_uri": context.redirect_uri,
                "state": context.state,
            }))?;
            let payload = read_api_json(
                slot_client(&self.client)?,
                Method::POST,
                &self.config.token_url,
                &json_headers(),
                Some(body),
                DEFAULT_OAUTH_TIMEOUT,
            )
            .await?;
            let code_ok = payload
                .get("code")
                .and_then(Json::as_f64)
                .map(|value| value == 0.0)
                .unwrap_or(false);
            if !code_ok {
                let message = payload
                    .get("msg")
                    .and_then(Json::as_str)
                    .map(str::trim)
                    .filter(|text| !text.is_empty())
                    .unwrap_or("ZAI 后端 token 交换失败");
                return Err(ServiceError::new(message));
            }
            let data = payload
                .get("data")
                .and_then(Json::as_object)
                .ok_or_else(|| ServiceError::new("Token 交换失败：响应缺少 data.token"))?;
            let witcode_jwt_token = non_empty_trimmed(data.get("token"))
                .ok_or_else(|| ServiceError::new("Token 交换失败：响应缺少 data.token"))?;
            let oauth_access_token = data
                .get("zai")
                .and_then(|value| value.get("access_token"))
                .and_then(Json::as_str)
                .map(str::trim)
                .filter(|text| !text.is_empty())
                .map(ToOwned::to_owned)
                .ok_or_else(|| {
                    ServiceError::new("Token 交换失败：响应缺少 data.zai.access_token")
                })?;
            let business_access_token = if self.is_cn() {
                oauth_access_token
            } else {
                self.resolve_business_token(&oauth_access_token, context.now_ms)
                    .await?
            };
            let expires_at = data
                .get("expires_in")
                .and_then(Json::as_f64)
                .filter(|value| value.is_finite() && *value != 0.0)
                .map(|seconds| context.now_ms + (seconds * 1000.0) as i64);
            let linked_big_model: Option<OAuthLinkedBigModel> =
                read_linked_bigmodel(data.get("bigmodel"))?;
            let backend_user = data
                .get("user")
                .and_then(Json::as_object)
                .ok_or_else(|| ServiceError::new("Token 交换失败：响应缺少 data.user.user_id"))?;
            let user_id = backend_user
                .get("user_id")
                .and_then(Json::as_str)
                .map(str::trim)
                .filter(|text| !text.is_empty())
                .ok_or_else(|| ServiceError::new("Token 交换失败：响应缺少 data.user.user_id"))?
                .to_owned();
            let user_value = Json::Object(backend_user.clone());
            let profile = profile_from_zai_backend_user(&user_value);
            let meaningful = ["user_id", "email", "name", "avatar"].iter().any(|key| {
                backend_user
                    .get(*key)
                    .and_then(Json::as_str)
                    .map(str::trim)
                    .map(|text| !text.is_empty())
                    .unwrap_or(false)
            });
            if meaningful {
                let mut guard = self
                    .last_backend_profile
                    .lock()
                    .unwrap_or_else(|error| error.into_inner());
                *guard = Some((context.state.clone(), profile));
            }
            let _ = user_id;
            Ok(OAuthTokenSet {
                access_token: business_access_token,
                refresh_token: None,
                expires_at,
                witcode_jwt_token: Some(witcode_jwt_token),
                linked_big_model,
            })
        })
    }

    fn normalize_polled_token_set<'a>(
        &'a self,
        token_set: OAuthTokenSet,
    ) -> AdapterFuture<'a, OAuthTokenSet> {
        Box::pin(async move {
            if self.is_cn() {
                return Ok(token_set);
            }
            let now_ms = crate::oauth::service::system_now_ms();
            let access_token = self
                .resolve_business_token(&token_set.access_token, now_ms)
                .await?;
            Ok(OAuthTokenSet {
                access_token,
                ..token_set
            })
        })
    }

    fn supports_user_info(&self) -> bool {
        true
    }

    fn fetch_user_info<'a>(
        &'a self,
        token_set: &'a OAuthTokenSet,
        context: &'a OAuthProviderContext,
    ) -> AdapterFuture<'a, OAuthUserProfile> {
        Box::pin(async move {
            if let Some(profile) = self.take_cached_backend_profile(&context.state) {
                return Ok(profile);
            }
            if self.is_cn() {
                let jwt = token_set
                    .witcode_jwt_token
                    .as_deref()
                    .map(str::trim)
                    .filter(|text| !text.is_empty())
                    .ok_or_else(|| ServiceError::new("中国区 profile 缺少 WitCode JWT"))?;
                let headers = vec![("Authorization".to_owned(), format!("Bearer {jwt}"))];
                let payload = read_api_json(
                    slot_client(&self.client)?,
                    Method::GET,
                    &self.config.userinfo_url,
                    &headers,
                    None,
                    USERINFO_TIMEOUT,
                )
                .await?;
                let code_ok = payload
                    .get("code")
                    .and_then(Json::as_f64)
                    .map(|value| value == 0.0)
                    .unwrap_or(false);
                let user = payload.get("data").and_then(|value| value.get("user"));
                let user_id = user
                    .and_then(|value| value.get("user_id"))
                    .and_then(Json::as_str)
                    .map(str::trim)
                    .filter(|text| !text.is_empty());
                let (true, Some(user_value), Some(_)) = (code_ok, user, user_id) else {
                    return Err(ServiceError::new("中国区 profile 响应无效"));
                };
                return Ok(profile_from_zai_backend_user(user_value));
            }
            let headers = http_headers_authorization(&format!("Bearer {}", token_set.access_token));
            let payload = read_api_json(
                slot_client(&self.client)?,
                Method::GET,
                &self.config.userinfo_url,
                &headers,
                None,
                USERINFO_TIMEOUT,
            )
            .await?;
            let user = match payload.get("data") {
                Some(Json::Object(map)) => Json::Object(map.clone()),
                _ => payload,
            };
            let object = user.as_object().cloned().unwrap_or_default();
            let id = non_empty_trimmed(object.get("sub"))
                .or_else(|| non_empty_trimmed(object.get("id")))
                .unwrap_or_else(|| "unknown".to_owned());
            let username = non_empty_trimmed(object.get("name"))
                .or_else(|| non_empty_trimmed(object.get("preferred_username")))
                .or_else(|| non_empty_trimmed(object.get("email")))
                .unwrap_or_else(|| id.clone());
            let avatar_url = object
                .get("picture")
                .and_then(Json::as_str)
                .map(ToOwned::to_owned);
            Ok(OAuthUserProfile {
                id,
                username: username.clone(),
                display_name: username,
                avatar_url,
                raw_profile: None,
            })
        })
    }
}

pub struct BigModelProviderAdapter {
    config: OAuthProviderRuntimeConfig,
    client: HttpClientSlot,
}

impl BigModelProviderAdapter {
    pub fn new(config: OAuthProviderRuntimeConfig, client: Client) -> Self {
        Self::new_with_client(config, HttpClientSlot::explicit(client))
    }

    fn new_with_client(config: OAuthProviderRuntimeConfig, client: HttpClientSlot) -> Self {
        Self { config, client }
    }

    pub fn runtime_config(&self) -> &OAuthProviderRuntimeConfig {
        &self.config
    }
}

impl OAuthProviderAdapter for BigModelProviderAdapter {
    fn meta(&self) -> OAuthProviderMeta {
        self.config.meta()
    }

    fn redirect_uri(&self) -> String {
        self.config.redirect_uri.clone()
    }

    fn parse_callback_params(&self, url: &str) -> ServiceResult<OAuthCallbackParams> {
        let parsed = parse_url_for_callback(url)?;
        let pairs: Vec<(String, String)> = parsed.query_pairs().into_owned().collect();
        let code = query_first(&pairs, "authCode")
            .or_else(|| query_first(&pairs, "code"))
            .filter(|value| !value.is_empty());
        let state = query_first(&pairs, "state").filter(|value| !value.is_empty());
        let (Some(code), Some(state)) = (code, state) else {
            return Err(ServiceError::new(
                "OAuth 回调缺少 authCode/code 或 state 参数",
            ));
        };
        Ok(OAuthCallbackParams {
            state,
            code,
            attribution: parse_oauth_login_attribution(&pairs),
        })
    }

    fn build_authorize_url(&self, context: &OAuthProviderContext) -> ServiceResult<String> {
        let mut url = url::Url::parse(&self.config.authorize_url).map_err(|error| {
            ServiceError::new(format!("Invalid BigModel authorize URL: {error}"))
        })?;
        {
            let mut query = url.query_pairs_mut();
            query.append_pair("redirect", &context.redirect_uri);
            query.append_pair("appId", &self.config.app_id);
            query.append_pair("state", &context.state);
        }
        Ok(url.to_string())
    }

    fn exchange_token<'a>(
        &'a self,
        params: &'a OAuthCallbackParams,
        context: &'a OAuthProviderContext,
    ) -> AdapterFuture<'a, OAuthTokenSet> {
        Box::pin(async move {
            let body = serde_json::to_vec(&json!({
                "provider": BIGMODEL_PROVIDER_ID,
                "code": params.code,
                "redirect_uri": context.redirect_uri,
                "state": context.state,
            }))?;
            let payload = read_api_json(
                slot_client(&self.client)?,
                Method::POST,
                &self.config.token_url,
                &json_headers(),
                Some(body),
                DEFAULT_OAUTH_TIMEOUT,
            )
            .await?;
            if let Some(code) = payload.get("code") {
                let is_zero = code.as_f64().map(|value| value == 0.0).unwrap_or(false);
                if !is_zero {
                    let fallback = format!(
                        "BigModel WitCode token 交换失败（code: {}）",
                        match code {
                            Json::String(text) => text.clone(),
                            Json::Null => "null".to_owned(),
                            other => other.to_string(),
                        }
                    );
                    let message = payload
                        .get("msg")
                        .and_then(Json::as_str)
                        .map(str::trim)
                        .filter(|text| !text.is_empty())
                        .map(ToOwned::to_owned)
                        .unwrap_or(fallback);
                    return Err(ServiceError::new(message));
                }
            }
            let data = payload
                .get("data")
                .and_then(Json::as_object)
                .ok_or_else(|| {
                    ServiceError::new("BigModel WitCode token 交换失败：响应缺少 data.token")
                })?;
            let witcode_jwt_token = non_empty_trimmed(data.get("token")).ok_or_else(|| {
                ServiceError::new("BigModel WitCode token 交换失败：响应缺少 data.token")
            })?;
            let bigmodel = data.get("bigmodel").and_then(Json::as_object);
            let access_token = bigmodel
                .and_then(|value| {
                    non_empty_trimmed(value.get("access_token"))
                        .or_else(|| non_empty_trimmed(value.get("accessToken")))
                })
                .or_else(|| non_empty_trimmed(data.get("access_token")))
                .or_else(|| non_empty_trimmed(data.get("accessToken")))
                .ok_or_else(|| {
                    ServiceError::new(
                        "BigModel WitCode token 交换失败：响应缺少 data.bigmodel.access_token",
                    )
                })?;
            let refresh_token = bigmodel.and_then(|value| {
                non_empty_trimmed(value.get("refresh_token"))
                    .or_else(|| non_empty_trimmed(value.get("refreshToken")))
            });
            Ok(OAuthTokenSet {
                access_token,
                refresh_token,
                expires_at: None,
                witcode_jwt_token: Some(witcode_jwt_token),
                linked_big_model: None,
            })
        })
    }

    fn supports_user_info(&self) -> bool {
        true
    }

    fn fetch_user_info<'a>(
        &'a self,
        token_set: &'a OAuthTokenSet,
        _context: &'a OAuthProviderContext,
    ) -> AdapterFuture<'a, OAuthUserProfile> {
        Box::pin(async move {
            let same_as_jwt = token_set
                .witcode_jwt_token
                .as_deref()
                .map(|jwt| !jwt.is_empty() && jwt == token_set.access_token)
                .unwrap_or(false);
            if same_as_jwt {
                return Ok(OAuthUserProfile::fallback());
            }
            let headers = http_headers_authorization(&token_set.access_token);
            let payload = read_api_json(
                slot_client(&self.client)?,
                Method::GET,
                &self.config.userinfo_url,
                &headers,
                None,
                USERINFO_TIMEOUT,
            )
            .await?;
            let Some(customer) = payload.get("data").and_then(Json::as_object) else {
                return Ok(OAuthUserProfile::fallback());
            };
            let id = non_empty_owned(
                customer
                    .get("customerNumber")
                    .and_then(Json::as_str)
                    .map(ToOwned::to_owned),
            )
            .unwrap_or_else(|| "unknown".to_owned());
            let username = non_empty_owned(
                customer
                    .get("customerName")
                    .and_then(Json::as_str)
                    .map(ToOwned::to_owned),
            )
            .or_else(|| {
                non_empty_owned(
                    customer
                        .get("nickName")
                        .and_then(Json::as_str)
                        .map(ToOwned::to_owned),
                )
            })
            .unwrap_or_else(|| "user".to_owned());
            let avatar_url = customer
                .get("avatar")
                .and_then(Json::as_str)
                .map(ToOwned::to_owned);
            Ok(OAuthUserProfile {
                id,
                username: username.clone(),
                display_name: username,
                avatar_url,
                raw_profile: None,
            })
        })
    }

    fn load_legacy_token_set(
        &self,
        credentials: &dyn CredentialAccess,
    ) -> ServiceResult<Option<OAuthTokenSet>> {
        let access_token = credentials
            .load("auth_token")?
            .map(|value| value.trim().to_owned())
            .filter(|value| !value.is_empty());
        let Some(access_token) = access_token else {
            return Ok(None);
        };
        let refresh_token = credentials
            .load("refresh_token")?
            .map(|value| value.trim().to_owned())
            .filter(|value| !value.is_empty());
        Ok(Some(OAuthTokenSet {
            access_token,
            refresh_token,
            expires_at: None,
            witcode_jwt_token: None,
            linked_big_model: None,
        }))
    }
}

pub fn build_builtin_providers(
    env: &WitcodeEnv,
    client: &Client,
) -> Vec<Arc<dyn OAuthProviderAdapter>> {
    build_builtin_providers_with_client(env, HttpClientSlot::explicit(client.clone()))
}

pub(crate) fn build_builtin_providers_with_client(
    env: &WitcodeEnv,
    client: HttpClientSlot,
) -> Vec<Arc<dyn OAuthProviderAdapter>> {
    let bigmodel = BigModelProviderAdapter::new_with_client(
        build_bigmodel_runtime_config(env),
        client.clone(),
    );
    let zai = ZaiProviderAdapter::new_with_client(
        build_zai_runtime_config(env, ZAI_PROVIDER_ID, "Z.ai", 1),
        client.clone(),
    );
    let zai_cn = ZaiProviderAdapter::new_with_client(
        build_zai_runtime_config(env, ZAI_CN_PROVIDER_ID, "Z.ai (CN)", 2),
        client,
    );
    vec![
        Arc::new(bigmodel) as Arc<dyn OAuthProviderAdapter>,
        Arc::new(zai) as Arc<dyn OAuthProviderAdapter>,
        Arc::new(zai_cn) as Arc<dyn OAuthProviderAdapter>,
    ]
}

pub type CallbackUrlParams = (Vec<(String, String)>, Option<OAuthLoginAttribution>);

pub fn parse_callback_url_params(url: &str) -> ServiceResult<CallbackUrlParams> {
    let parsed = parse_url_for_callback(url)?;
    let pairs: Vec<(String, String)> = parsed.query_pairs().into_owned().collect();
    let attribution = parse_oauth_login_attribution(&pairs);
    Ok((pairs, attribution))
}

pub fn parse_callback_state_from_url(url: &str) -> Option<String> {
    let parsed = url::Url::parse(url).ok()?;
    parsed
        .query_pairs()
        .find(|(key, _)| key == "state")
        .map(|(_, value)| value.trim().to_owned())
        .filter(|value| !value.is_empty())
}
