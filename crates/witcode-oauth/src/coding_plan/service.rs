//! `CodingPlanSubscriptionService` port of `codingPlanSubscriptionService.ts`
//! and its BigModel/Z.ai provider.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use reqwest::{Client, Method};
use serde_json::{json, Map, Value as Json};
use witcode_storage::paths::{WitcodeEnv, WitcodePaths};

use crate::credential::{create_store_access, CredentialAccess};
use crate::endpoints::{
    build_witcode_api_url, resolve_bigmodel_api_origin, resolve_client_platform_key,
    resolve_zai_business_base_url, WITCODE_VERSION,
};
use crate::error::{ServiceError, ServiceResult};
use crate::http::{default_http_client_slot, read_api_json, slot_client, HttpClientSlot};
use crate::oauth::repo::{OAuthAccountMaterial, OAuthCredentialRepo};
use crate::oauth::service::{OAuthClock, SystemClock};

pub const BIGMODEL_CODING_PLAN_API_PREFIX: &str = "/api/biz";
pub const ZAI_CODING_PLAN_PAY_API_PREFIX: &str = "/api/pay";
pub const WITCODE_CLIENT_CONFIG_API_PREFIX: &str = "/api/v1/client/configs";
const REQUEST_TIMEOUT: Duration = Duration::from_secs(15);
const CLIENT_CONFIG_CACHE_TTL_MS: i64 = 60 * 60 * 1000;
const CODING_PLAN_ZAI_OVERSEAS_PAYMENT_REQUIRED: &str = "coding_plan_zai_overseas_payment_required";
const CODING_PLAN_SYSTEM_BUSY: &str = "coding_plan_system_busy";
const WITCODE_JWT_TOKEN_KEY: &str = "witcodejwt";

pub const BIGMODEL_INDIVIDUAL_CODING_PLAN: &str = "account:bigmodel-individual-coding-plan";
pub const BIGMODEL_TEAM_CODING_PLAN: &str = "account:bigmodel-team-coding-plan";
pub const BIGMODEL_START_PLAN: &str = "account:bigmodel-start-plan";
pub const ZAI_INDIVIDUAL_CODING_PLAN: &str = "account:zai-individual-coding-plan";
pub const ZAI_TEAM_CODING_PLAN: &str = "account:zai-team-coding-plan";
pub const ZAI_START_PLAN: &str = "account:zai-start-plan";

const DEFAULT_DYNAMIC_WORKFLOW_MODE: &str = "disabled";
const DYNAMIC_WORKFLOW_MODE_ON_FETCH_FAILURE: &str = "onDemand";

pub fn is_zai_coding_plan_provider_id(provider_id: &str) -> bool {
    matches!(
        provider_id,
        ZAI_INDIVIDUAL_CODING_PLAN | ZAI_TEAM_CODING_PLAN | ZAI_START_PLAN
    )
}

pub trait OffPeakModelSelectionProvider: Send + Sync {
    fn resolve(&self) -> ServiceResult<Json>;
}

pub trait DynamicWorkflowUserModeProvider: Send + Sync {
    fn resolve(&self) -> ServiceResult<Json>;
}

fn empty_model_selection_view() -> Json {
    json!({ "revision": 0, "providers": [] })
}

#[derive(Default)]
pub struct CodingPlanSubscriptionServiceOptions {
    pub paths: Option<WitcodePaths>,
    pub credentials: Option<Arc<dyn CredentialAccess>>,
    pub http_client: Option<Client>,
    pub clock: Option<Arc<dyn OAuthClock>>,
    pub env_overrides: Vec<(String, String)>,
    pub off_peak_model_selection_view: Option<Arc<dyn OffPeakModelSelectionProvider>>,
    pub dynamic_workflow_user_mode: Option<Arc<dyn DynamicWorkflowUserModeProvider>>,
}

impl CodingPlanSubscriptionServiceOptions {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn paths(mut self, paths: WitcodePaths) -> Self {
        self.paths = Some(paths);
        self
    }

    pub fn credentials(mut self, credentials: Arc<dyn CredentialAccess>) -> Self {
        self.credentials = Some(credentials);
        self
    }

    pub fn http_client(mut self, client: Client) -> Self {
        self.http_client = Some(client);
        self
    }

    pub fn clock(mut self, clock: Arc<dyn OAuthClock>) -> Self {
        self.clock = Some(clock);
        self
    }

    pub fn env_var(mut self, key: impl Into<String>, value: impl Into<String>) -> Self {
        self.env_overrides.push((key.into(), value.into()));
        self
    }

    pub fn witcode_base_url(self, value: impl Into<String>) -> Self {
        self.env_var("WITCODE_BASE_URL", value)
    }

    pub fn bigmodel_base_url(self, value: impl Into<String>) -> Self {
        self.env_var("BIGMODEL_API_BASE_URL", value)
    }

    pub fn zai_business_base_url(self, value: impl Into<String>) -> Self {
        self.env_var("ZAI_BUSINESS_BASE_URL", value)
    }

    pub fn off_peak_model_selection_provider(
        mut self,
        provider: Arc<dyn OffPeakModelSelectionProvider>,
    ) -> Self {
        self.off_peak_model_selection_view = Some(provider);
        self
    }

    pub fn dynamic_workflow_user_mode_provider(
        mut self,
        provider: Arc<dyn DynamicWorkflowUserModeProvider>,
    ) -> Self {
        self.dynamic_workflow_user_mode = Some(provider);
        self
    }
}

struct ClientConfigCache {
    key: String,
    snapshot: Option<Json>,
    expires_at_ms: i64,
}

struct CodingPlanInner {
    paths: WitcodePaths,
    env: WitcodeEnv,
    http_client: HttpClientSlot,
    clock: Arc<dyn OAuthClock>,
    credentials_override: Option<Arc<dyn CredentialAccess>>,
    lazy_credentials: Mutex<Option<Arc<dyn CredentialAccess>>>,
    off_peak_model_selection_view: Option<Arc<dyn OffPeakModelSelectionProvider>>,
    dynamic_workflow_user_mode: Option<Arc<dyn DynamicWorkflowUserModeProvider>>,
    client_config_cache: Mutex<ClientConfigCache>,
}

#[derive(Clone)]
pub struct CodingPlanSubscriptionService {
    inner: Arc<CodingPlanInner>,
}

struct EndpointConfig {
    provider_id: String,
    host: String,
    headers: Vec<(String, String)>,
}

#[derive(Debug, Clone)]
struct TeamPlanProjectContext {
    organization_id: String,
    organization_name: Option<Json>,
    project_id: String,
    project_name: Option<Json>,
}

#[derive(Debug, Clone)]
struct ApiKeyPrewarmStatus {
    status: &'static str,
    reason: Option<&'static str>,
    message: Option<String>,
}

struct TeamPlanContext {
    organization_id: String,
    project_id: String,
}

fn lock_cache(mutex: &Mutex<ClientConfigCache>) -> std::sync::MutexGuard<'_, ClientConfigCache> {
    mutex.lock().unwrap_or_else(|error| error.into_inner())
}

fn is_unrenderable_remote_error(message: &str) -> bool {
    let normalized = message.trim().to_lowercase();
    if normalized.is_empty() {
        return false;
    }
    if normalized.starts_with("<!doctype") {
        return true;
    }
    if [
        "errors.aliyun.com",
        "request has been blocked",
        "unexpected token '<'",
        "unexpected end of json input",
        "invalid json response",
    ]
    .iter()
    .any(|needle| normalized.contains(needle))
    {
        return true;
    }
    for keyword in ["html", "head", "body", "script", "style", "title", "meta"] {
        let mut search = normalized.as_str();
        while let Some(index) = search.find('<') {
            let after_lt = search[index + 1..].trim_start();
            if let Some(rest) = after_lt.strip_prefix(keyword) {
                let boundary_ok = rest
                    .chars()
                    .next()
                    .map(|ch| !(ch.is_ascii_alphanumeric() || ch == '_'))
                    .unwrap_or(true);
                if boundary_ok {
                    return true;
                }
            }
            search = &search[index + 1..];
        }
    }
    false
}

fn normalize_remote_error_message(
    message: Option<&str>,
    provider_id: &str,
    code: Option<&Json>,
) -> String {
    let trimmed = message.map(str::trim).filter(|text| !text.is_empty());
    if let Some(message) = trimmed {
        if is_unrenderable_remote_error(message) {
            return CODING_PLAN_SYSTEM_BUSY.to_owned();
        }
    }
    let provider_name = if is_zai_coding_plan_provider_id(provider_id) {
        "Z.ai"
    } else {
        "BigModel"
    };
    if let Some(message) = trimmed {
        return message.to_owned();
    }
    let suffix = match code {
        Some(value) if is_js_truthy(value) => format!(": {}", display_code(value)),
        _ => String::new(),
    };
    format!("{provider_name} request failed{suffix}")
}

fn display_code(value: &Json) -> String {
    match value {
        Json::String(text) => text.clone(),
        Json::Null => "null".to_owned(),
        other => other.to_string(),
    }
}

fn is_js_truthy(value: &Json) -> bool {
    match value {
        Json::Null => false,
        Json::Bool(inner) => *inner,
        Json::Number(number) => number.as_f64().map(|value| value != 0.0).unwrap_or(false),
        Json::String(text) => !text.is_empty(),
        Json::Array(_) | Json::Object(_) => true,
    }
}

fn payload_msg_str(payload: &Json) -> Option<&str> {
    payload
        .get("msg")
        .and_then(Json::as_str)
        .map(str::trim)
        .filter(|text| !text.is_empty())
}

fn code_is_defined_and_not(payload: &Json, expected: f64) -> bool {
    match payload.get("code") {
        None => false,
        Some(value) => !value
            .as_f64()
            .map(|number| number == expected)
            .unwrap_or(false),
    }
}

fn unwrap_envelope(payload: &Json, provider_id: &str) -> ServiceResult<Json> {
    if let Some(code) = payload.get("code") {
        let ok = code.as_f64().map(|number| number == 200.0).unwrap_or(false);
        if !ok {
            return Err(ServiceError::new(normalize_remote_error_message(
                payload_msg_str(payload),
                provider_id,
                Some(code),
            )));
        }
    }
    if payload.get("success").and_then(Json::as_bool) == Some(false) {
        return Err(ServiceError::new(normalize_remote_error_message(
            payload_msg_str(payload),
            provider_id,
            None,
        )));
    }
    match payload.get("data") {
        None | Some(Json::Null) => {
            let provider_name = if is_zai_coding_plan_provider_id(provider_id) {
                "Z.ai"
            } else {
                "BigModel"
            };
            Err(ServiceError::new(
                payload_msg_str(payload)
                    .map(ToOwned::to_owned)
                    .unwrap_or_else(|| format!("{provider_name} response missing data")),
            ))
        }
        Some(data) => Ok(data.clone()),
    }
}

async fn read_coding_plan_api_json(
    client: &Client,
    method: Method,
    url: &str,
    headers: &[(String, String)],
    body: Option<Vec<u8>>,
    timeout: Duration,
) -> ServiceResult<Json> {
    match read_api_json(client, method, url, headers, body, timeout).await {
        Ok(payload) => Ok(payload),
        Err(mut error) => {
            if is_unrenderable_remote_error(&error.message) {
                error.message = CODING_PLAN_SYSTEM_BUSY.to_owned();
            }
            Err(error)
        }
    }
}

fn login_auth_headers(token: &str) -> Vec<(String, String)> {
    vec![
        ("Authorization".to_owned(), token.to_owned()),
        ("Content-Type".to_owned(), "application/json".to_owned()),
    ]
}

fn encode_uri_component(value: &str) -> String {
    let mut encoded = String::new();
    for byte in value.as_bytes() {
        match *byte {
            b'A'..=b'Z'
            | b'a'..=b'z'
            | b'0'..=b'9'
            | b'-'
            | b'_'
            | b'.'
            | b'!'
            | b'~'
            | b'*'
            | b'\''
            | b'('
            | b')' => encoded.push(*byte as char),
            other => encoded.push_str(&format!("%{other:02X}")),
        }
    }
    encoded
}

fn js_param_value(map: &Map<String, Json>, key: &str) -> String {
    match map.get(key) {
        Some(Json::String(text)) => text.clone(),
        Some(Json::Null) | None => "undefined".to_owned(),
        Some(other) => other.to_string(),
    }
}

fn request_object(request: &Json) -> Map<String, Json> {
    request.as_object().cloned().unwrap_or_default()
}

fn copy_field(source: &Map<String, Json>, key: &str, target: &mut Map<String, Json>) {
    if let Some(value) = source.get(key) {
        target.insert(key.to_owned(), value.clone());
    }
}

fn copy_field_or_nullish(
    source: &Map<String, Json>,
    key: &str,
    default: Json,
    target: &mut Map<String, Json>,
) {
    let value = match source.get(key) {
        None | Some(Json::Null) => default,
        Some(value) => value.clone(),
    };
    target.insert(key.to_owned(), value);
}

fn trimmed_field(object: &Map<String, Json>, key: &str) -> String {
    object
        .get(key)
        .and_then(Json::as_str)
        .map(str::trim)
        .unwrap_or("")
        .to_owned()
}

fn json_finite_number(value: Option<&Json>) -> Option<f64> {
    value
        .and_then(Json::as_f64)
        .filter(|number| number.is_finite())
}

fn number_to_json(value: f64) -> Json {
    if value.fract() == 0.0 && value.abs() <= 9_007_199_254_740_991.0 {
        json!(value as i64)
    } else {
        json!(value)
    }
}

fn finite_number_or_zero(value: Option<&Json>) -> Json {
    match value {
        Some(value) if json_finite_number(Some(value)).is_some() => value.clone(),
        _ => json!(0),
    }
}

fn read_server_time_milliseconds(value: Option<&Json>) -> Option<f64> {
    match value.and_then(Json::as_f64) {
        Some(number) if number.is_finite() && number >= 0.0 => Some(number * 1000.0),
        _ => None,
    }
}

impl CodingPlanSubscriptionService {
    pub fn new(paths: WitcodePaths) -> Self {
        Self::with_options(CodingPlanSubscriptionServiceOptions::new().paths(paths))
    }

    pub fn with_options(options: CodingPlanSubscriptionServiceOptions) -> Self {
        let paths = options.paths.unwrap_or_else(|| {
            WitcodePaths::from_env().unwrap_or_else(|_| {
                WitcodePaths::with_base_dir(std::env::temp_dir().join("witcode-oauth"))
            })
        });
        let mut env = paths.env().clone();
        for (key, value) in options.env_overrides {
            env.set(key, value);
        }
        let http_client = default_http_client_slot(options.http_client, &paths);
        Self {
            inner: Arc::new(CodingPlanInner {
                paths,
                env,
                http_client,
                clock: options
                    .clock
                    .unwrap_or_else(|| Arc::new(SystemClock::new())),
                credentials_override: options.credentials,
                lazy_credentials: Mutex::new(None),
                off_peak_model_selection_view: options.off_peak_model_selection_view,
                dynamic_workflow_user_mode: options.dynamic_workflow_user_mode,
                client_config_cache: Mutex::new(ClientConfigCache {
                    key: String::new(),
                    snapshot: None,
                    expires_at_ms: 0,
                }),
            }),
        }
    }

    pub fn paths(&self) -> &WitcodePaths {
        &self.inner.paths
    }

    pub fn env(&self) -> &WitcodeEnv {
        &self.inner.env
    }

    fn http_client(&self) -> ServiceResult<&Client> {
        slot_client(&self.inner.http_client)
    }

    fn now_ms(&self) -> i64 {
        self.inner.clock.now_ms()
    }

    fn credentials(&self) -> ServiceResult<Arc<dyn CredentialAccess>> {
        if let Some(credentials) = &self.inner.credentials_override {
            return Ok(Arc::clone(credentials));
        }
        let mut guard = self
            .inner
            .lazy_credentials
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        if let Some(credentials) = guard.as_ref() {
            return Ok(Arc::clone(credentials));
        }
        let credentials = create_store_access(&self.inner.paths)?;
        *guard = Some(Arc::clone(&credentials));
        Ok(credentials)
    }

    fn repo(&self) -> ServiceResult<OAuthCredentialRepo> {
        Ok(OAuthCredentialRepo::new(self.credentials()?, &[]))
    }

    async fn load_witcode_jwt_token(&self) -> ServiceResult<Option<String>> {
        let credentials = self.credentials()?;
        let raw = credentials.load(WITCODE_JWT_TOKEN_KEY)?;
        Ok(raw
            .map(|value| value.trim().to_owned())
            .filter(|value| !value.is_empty()))
    }

    async fn resolve_optional_witcode_authorization(&self) -> Option<String> {
        let token = self.load_witcode_jwt_token().await.ok().flatten()?;
        let valid = !token.is_empty() && token.bytes().all(|byte| (0x21..=0x7e).contains(&byte));
        if valid {
            Some(format!("Bearer {token}"))
        } else {
            None
        }
    }

    async fn load_bigmodel_access_token(&self) -> ServiceResult<String> {
        let repo = self.repo()?;
        let account = repo.load_family_material("bigmodel").await?;
        let Some(account) = account else {
            return Err(ServiceError::new("bigmodel_oauth_required"));
        };
        let token = account.access_token.trim().to_owned();
        if token.is_empty() {
            return Err(ServiceError::new("bigmodel_oauth_required"));
        }
        if account
            .witcode_jwt_token
            .as_deref()
            .map(|jwt| jwt == token)
            .unwrap_or(false)
        {
            return Err(ServiceError::new("bigmodel_oauth_required"));
        }
        Ok(token)
    }

    async fn load_zai_authorization(&self) -> ServiceResult<String> {
        let repo = self.repo()?;
        let account = repo.load_family_material("zai").await?;
        let token = account
            .map(|account| account.access_token.trim().to_owned())
            .unwrap_or_default();
        if token.is_empty() {
            return Err(ServiceError::new("zai_oauth_required"));
        }
        Ok(token)
    }

    async fn resolve_endpoint_config(
        &self,
        provider_id: Option<&str>,
    ) -> ServiceResult<EndpointConfig> {
        let provider_id = provider_id
            .filter(|value| !value.is_empty())
            .unwrap_or(BIGMODEL_INDIVIDUAL_CODING_PLAN)
            .to_owned();
        if is_zai_coding_plan_provider_id(&provider_id) {
            let authorization = self.load_zai_authorization().await?;
            Ok(EndpointConfig {
                provider_id,
                host: resolve_zai_business_base_url(&self.inner.env),
                headers: login_auth_headers(&authorization),
            })
        } else {
            let token = self.load_bigmodel_access_token().await?;
            Ok(EndpointConfig {
                provider_id,
                host: resolve_bigmodel_api_origin(&self.inner.env),
                headers: login_auth_headers(&token),
            })
        }
    }

    async fn post_biz(
        &self,
        provider_id: Option<&str>,
        path: &str,
        body: &Json,
    ) -> ServiceResult<Json> {
        let endpoint = self.resolve_endpoint_config(provider_id).await?;
        let url = format!(
            "{}{}{}",
            endpoint.host, BIGMODEL_CODING_PLAN_API_PREFIX, path
        );
        let body_bytes = serde_json::to_vec(body)?;
        let payload = read_coding_plan_api_json(
            self.http_client()?,
            Method::POST,
            &url,
            &endpoint.headers,
            Some(body_bytes),
            REQUEST_TIMEOUT,
        )
        .await?;
        unwrap_envelope(&payload, &endpoint.provider_id)
    }

    async fn get_url(&self, provider_id: Option<&str>, url: &str) -> ServiceResult<Json> {
        let endpoint = self.resolve_endpoint_config(provider_id).await?;
        let payload = read_coding_plan_api_json(
            self.http_client()?,
            Method::GET,
            url,
            &endpoint.headers,
            None,
            REQUEST_TIMEOUT,
        )
        .await?;
        unwrap_envelope(&payload, &endpoint.provider_id)
    }

    async fn post_zai_pay(
        &self,
        provider_id: Option<&str>,
        path: &str,
        body: &Json,
    ) -> ServiceResult<Json> {
        let endpoint = self.resolve_endpoint_config(provider_id).await?;
        if !is_zai_coding_plan_provider_id(&endpoint.provider_id) {
            return Err(ServiceError::new(CODING_PLAN_ZAI_OVERSEAS_PAYMENT_REQUIRED));
        }
        let url = format!(
            "{}{}{}",
            endpoint.host, ZAI_CODING_PLAN_PAY_API_PREFIX, path
        );
        let body_bytes = serde_json::to_vec(body)?;
        let payload = read_coding_plan_api_json(
            self.http_client()?,
            Method::POST,
            &url,
            &endpoint.headers,
            Some(body_bytes),
            REQUEST_TIMEOUT,
        )
        .await?;
        unwrap_envelope(&payload, &endpoint.provider_id)
    }

    async fn get_zai_pay(&self, provider_id: Option<&str>, path: &str) -> ServiceResult<Json> {
        let endpoint = self.resolve_endpoint_config(provider_id).await?;
        if !is_zai_coding_plan_provider_id(&endpoint.provider_id) {
            return Err(ServiceError::new(CODING_PLAN_ZAI_OVERSEAS_PAYMENT_REQUIRED));
        }
        let url = format!(
            "{}{}{}",
            endpoint.host, ZAI_CODING_PLAN_PAY_API_PREFIX, path
        );
        let payload = read_coding_plan_api_json(
            self.http_client()?,
            Method::GET,
            &url,
            &endpoint.headers,
            None,
            REQUEST_TIMEOUT,
        )
        .await?;
        unwrap_envelope(&payload, &endpoint.provider_id)
    }

    async fn get_client_configs(&self) -> ServiceResult<Json> {
        let authorization = self.resolve_optional_witcode_authorization().await;
        let config_url = build_witcode_api_url(&self.inner.env, WITCODE_CLIENT_CONFIG_API_PREFIX);
        let mut url = url::Url::parse(&config_url)
            .map_err(|error| ServiceError::new(format!("Invalid client config URL: {error}")))?;
        {
            let mut query = url.query_pairs_mut();
            query.append_pair("app_version", WITCODE_VERSION);
            query.append_pair("platform", &resolve_client_platform_key());
        }
        let url_string = url.to_string();
        let key = serde_json::to_string(&json!([url_string, authorization]))?;
        let now = self.now_ms();
        {
            let mut cache = lock_cache(&self.inner.client_config_cache);
            if cache.key != key {
                cache.key = key.clone();
                cache.snapshot = None;
                cache.expires_at_ms = 0;
            }
            if let Some(snapshot) = &cache.snapshot {
                if cache.expires_at_ms > now {
                    return Ok(snapshot.clone());
                }
            }
        }
        let headers = authorization
            .as_ref()
            .map(|value| vec![("Authorization".to_owned(), value.clone())])
            .unwrap_or_default();
        let payload = read_coding_plan_api_json(
            self.http_client()?,
            Method::GET,
            &url_string,
            &headers,
            None,
            REQUEST_TIMEOUT,
        )
        .await?;
        {
            let mut cache = lock_cache(&self.inner.client_config_cache);
            if cache.key == key {
                cache.snapshot = Some(payload.clone());
                cache.expires_at_ms = self.now_ms() + CLIENT_CONFIG_CACHE_TTL_MS;
            }
        }
        Ok(payload)
    }

    fn throw_client_config_code_error(&self, payload: &Json) -> ServiceResult<()> {
        if code_is_defined_and_not(payload, 0.0) {
            return Err(ServiceError::new(
                payload_msg_str(payload)
                    .map(ToOwned::to_owned)
                    .unwrap_or_else(|| "WitCode client config request failed".to_owned()),
            ));
        }
        Ok(())
    }

    // ------------------------------------------------------------------
    // Client-config backed methods
    // ------------------------------------------------------------------

    pub async fn get_static_products(&self) -> ServiceResult<Json> {
        let payload = self.get_client_configs().await?;
        self.throw_client_config_code_error(&payload)?;
        let products = payload
            .get("data")
            .and_then(|value| value.get("configs"))
            .and_then(|value| value.get("codingPlanStaticProducts"));
        let Some(Json::Object(products)) = products else {
            return Err(ServiceError::new(
                "WitCode client config missing Coding Plan products",
            ));
        };
        Ok(normalize_static_product_provider_ids(products.clone()))
    }

    pub async fn get_static_team_products(&self) -> ServiceResult<Json> {
        let payload = self.get_client_configs().await?;
        self.throw_client_config_code_error(&payload)?;
        let products = payload
            .get("data")
            .and_then(|value| value.get("configs"))
            .and_then(|value| value.get("codingPlanStaticTeamProducts"));
        let Some(Json::Object(products)) = products else {
            return Err(ServiceError::new(
                "WitCode client config missing Coding Plan team products",
            ));
        };
        for value in products.values() {
            let valid = value
                .as_array()
                .map(|items| items.iter().all(is_coding_plan_static_team_product))
                .unwrap_or(false);
            if !valid {
                return Err(ServiceError::new(
                    "WitCode client config has invalid Coding Plan team products",
                ));
            }
        }
        Ok(normalize_static_product_provider_ids(products.clone()))
    }

    pub async fn get_start_plan_preview(&self) -> ServiceResult<Json> {
        let payload = self.get_client_configs().await?;
        self.throw_client_config_code_error(&payload)?;
        let preview = payload
            .get("data")
            .and_then(|value| value.get("configs"))
            .and_then(|value| value.get("startPlanPreview"));
        let Some(preview) = preview.filter(|value| is_js_truthy(value)) else {
            return Ok(Json::Null);
        };
        let Some(object) = preview.as_object() else {
            return Err(ServiceError::new(
                "WitCode client config invalid Start Plan preview",
            ));
        };
        let plan_id = object.get("planId").and_then(Json::as_str);
        let name = object.get("name").and_then(Json::as_str);
        let entitlements = object.get("entitlements").and_then(Json::as_array);
        let (Some(plan_id), Some(name), Some(entitlements)) = (plan_id, name, entitlements) else {
            return Err(ServiceError::new(
                "WitCode client config invalid Start Plan preview",
            ));
        };
        let entitlements: Vec<Json> = entitlements
            .iter()
            .filter(|entitlement| {
                let Some(object) = entitlement.as_object() else {
                    return false;
                };
                let Some(grant_units) = object.get("grantUnits") else {
                    return false;
                };
                grant_units.as_f64().is_some()
                    && object.get("meter").map(Json::is_string).unwrap_or(false)
                    && object.get("period").map(Json::is_string).unwrap_or(false)
                    && object.get("showName").map(Json::is_string).unwrap_or(false)
                    && object.get("unitType").map(Json::is_string).unwrap_or(false)
            })
            .cloned()
            .collect();
        Ok(json!({
            "planId": plan_id,
            "name": name,
            "entitlements": entitlements,
        }))
    }

    pub async fn get_manual_claim_plan_previews(&self) -> ServiceResult<Json> {
        let token = self.load_witcode_jwt_token().await?;
        let base_url = build_witcode_api_url(&self.inner.env, "/api/v1/zcode-plan/billing/preview");
        let mut url = url::Url::parse(&base_url)
            .map_err(|error| ServiceError::new(format!("Invalid preview URL: {error}")))?;
        {
            let mut query = url.query_pairs_mut();
            query.append_pair("app_version", WITCODE_VERSION);
            query.append_pair("platform", &resolve_client_platform_key());
        }
        let headers = token
            .as_ref()
            .map(|token| vec![("Authorization".to_owned(), format!("Bearer {token}"))])
            .unwrap_or_default();
        let payload = read_coding_plan_api_json(
            self.http_client()?,
            Method::GET,
            url.as_str(),
            &headers,
            None,
            REQUEST_TIMEOUT,
        )
        .await?;
        if code_is_defined_and_not(&payload, 0.0) {
            return Err(ServiceError::new(
                payload_msg_str(&payload).unwrap_or("manual_claim_preview_failed"),
            ));
        }
        let Some(data) = payload.get("data").filter(|value| is_js_truthy(value)) else {
            return Err(ServiceError::new(
                payload_msg_str(&payload).unwrap_or("manual_claim_preview_missing_data"),
            ));
        };
        let server_time = read_server_time_milliseconds(data.get("server_time"));
        let plans = data
            .get("plans")
            .and_then(Json::as_array)
            .map(|plans| {
                plans
                    .iter()
                    .filter_map(|plan| {
                        let object = plan.as_object()?;
                        let plan_id = object
                            .get("plan_id")
                            .and_then(Json::as_str)
                            .map(str::trim)
                            .filter(|value| !value.is_empty())?;
                        let name = object
                            .get("name")
                            .and_then(Json::as_str)
                            .map(str::trim)
                            .filter(|value| !value.is_empty())
                            .unwrap_or(plan_id);
                        let description = object
                            .get("description")
                            .and_then(Json::as_str)
                            .map(str::trim)
                            .unwrap_or("");
                        let priority = finite_number_or_zero(object.get("priority"));
                        let entitlements = object
                            .get("entitlements")
                            .and_then(Json::as_array)
                            .map(|entitlements| {
                                entitlements
                                    .iter()
                                    .filter_map(|entitlement| {
                                        let entry = entitlement.as_object()?;
                                        let entitlement_id = entry
                                            .get("entitlement_id")
                                            .and_then(Json::as_str)
                                            .map(str::trim)
                                            .filter(|value| !value.is_empty())?;
                                        let mut out = Map::new();
                                        out.insert(
                                            "entitlementId".to_owned(),
                                            Json::String(entitlement_id.to_owned()),
                                        );
                                        out.insert(
                                            "showName".to_owned(),
                                            Json::String(
                                                entry
                                                    .get("show_name")
                                                    .and_then(Json::as_str)
                                                    .map(str::trim)
                                                    .unwrap_or("")
                                                    .to_owned(),
                                            ),
                                        );
                                        out.insert(
                                            "meter".to_owned(),
                                            Json::String(
                                                entry
                                                    .get("meter")
                                                    .and_then(Json::as_str)
                                                    .map(str::trim)
                                                    .unwrap_or("")
                                                    .to_owned(),
                                            ),
                                        );
                                        out.insert(
                                            "unitType".to_owned(),
                                            Json::String(
                                                entry
                                                    .get("unit_type")
                                                    .and_then(Json::as_str)
                                                    .map(str::trim)
                                                    .unwrap_or("")
                                                    .to_owned(),
                                            ),
                                        );
                                        let capabilities = match entry.get("capabilities") {
                                            None | Some(Json::Null) => json!([]),
                                            Some(value) => value.clone(),
                                        };
                                        out.insert("capabilities".to_owned(), capabilities);
                                        out.insert(
                                            "grantUnits".to_owned(),
                                            finite_number_or_zero(entry.get("grant_units")),
                                        );
                                        out.insert(
                                            "period".to_owned(),
                                            Json::String(
                                                entry
                                                    .get("period")
                                                    .and_then(Json::as_str)
                                                    .map(str::trim)
                                                    .unwrap_or("")
                                                    .to_owned(),
                                            ),
                                        );
                                        out.insert(
                                            "priority".to_owned(),
                                            finite_number_or_zero(entry.get("priority")),
                                        );
                                        if let Some(effective_at) =
                                            entry.get("effective_at").filter(|value| {
                                                json_finite_number(Some(value)).is_some()
                                            })
                                        {
                                            out.insert(
                                                "effectiveAt".to_owned(),
                                                effective_at.clone(),
                                            );
                                        }
                                        Some(Json::Object(out))
                                    })
                                    .collect::<Vec<_>>()
                            })
                            .unwrap_or_default();
                        let mut out = Map::new();
                        out.insert("planId".to_owned(), Json::String(plan_id.to_owned()));
                        out.insert("name".to_owned(), Json::String(name.to_owned()));
                        out.insert(
                            "description".to_owned(),
                            Json::String(description.to_owned()),
                        );
                        out.insert("priority".to_owned(), priority);
                        out.insert("entitlements".to_owned(), Json::Array(entitlements));
                        Some(Json::Object(out))
                    })
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default();
        let mut out = Map::new();
        if let Some(server_time) = server_time {
            out.insert("serverTime".to_owned(), number_to_json(server_time));
        }
        out.insert("plans".to_owned(), Json::Array(plans));
        Ok(Json::Object(out))
    }

    pub async fn claim_manual_plan(&self, request: &Json) -> ServiceResult<Json> {
        let token = self.load_witcode_jwt_token().await?;
        let Some(token) = token else {
            return Ok(json!({ "success": false, "code": 401, "message": "" }));
        };
        let request_map = request_object(request);
        let mut body = Map::new();
        copy_field(&request_map, "planId", &mut body);
        if let Some(value) = body.remove("planId") {
            body.insert("plan_id".to_owned(), value);
        }
        let body_bytes = serde_json::to_vec(&Json::Object(body))?;
        let url = build_witcode_api_url(&self.inner.env, "/api/v1/zcode-plan/billing/claim");
        let headers = vec![
            ("Authorization".to_owned(), format!("Bearer {token}")),
            ("Content-Type".to_owned(), "application/json".to_owned()),
            (
                "X-WitCode-App-Version".to_owned(),
                WITCODE_VERSION.to_owned(),
            ),
            ("X-Platform".to_owned(), resolve_client_platform_key()),
        ];
        let payload = read_coding_plan_api_json(
            self.http_client()?,
            Method::POST,
            &url,
            &headers,
            Some(body_bytes),
            REQUEST_TIMEOUT,
        )
        .await?;
        let code: f64 = match payload.get("code") {
            Some(Json::Number(number)) => number.as_f64().unwrap_or(-1.0),
            Some(Json::String(text))
                if !text.is_empty() && text.chars().all(|ch| ch.is_ascii_digit()) =>
            {
                text.parse::<f64>().unwrap_or(-1.0)
            }
            _ => -1.0,
        };
        let code_for_json: Json = if code.fract() == 0.0 {
            json!(code as i64)
        } else {
            json!(code)
        };
        let data = payload.get("data");
        let server_time =
            read_server_time_milliseconds(data.and_then(|value| value.get("server_time")));
        let plan = data
            .and_then(|value| value.get("plan"))
            .filter(|value| is_js_truthy(value));
        if code != 0.0 || plan.is_none() {
            let failure_ends_at = plan
                .and_then(|plan| plan.get("ends_at"))
                .and_then(Json::as_f64)
                .filter(|value| value.is_finite());
            let message = data
                .and_then(|value| value.get("message"))
                .and_then(Json::as_str)
                .unwrap_or("")
                .to_owned();
            let mut out = Map::new();
            out.insert("success".to_owned(), Json::Bool(false));
            out.insert("code".to_owned(), code_for_json);
            out.insert("message".to_owned(), Json::String(message));
            if let Some(server_time) = server_time {
                out.insert("serverTime".to_owned(), number_to_json(server_time));
            }
            if let Some(failure_ends_at) = failure_ends_at {
                out.insert("failureEndsAt".to_owned(), number_to_json(failure_ends_at));
            }
            return Ok(Json::Object(out));
        }
        let plan = plan.expect("checked");
        let plan_object = plan.as_object().cloned().unwrap_or_default();
        let message = payload
            .get("msg")
            .and_then(Json::as_str)
            .map(str::trim)
            .unwrap_or("")
            .to_owned();
        let request_plan_id = request_map.get("planId").cloned();
        let plan_id = plan_object
            .get("plan_id")
            .and_then(Json::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(ToOwned::to_owned)
            .or_else(|| {
                request_plan_id
                    .as_ref()
                    .and_then(Json::as_str)
                    .map(ToOwned::to_owned)
            });
        let mut out_plan = Map::new();
        out_plan.insert(
            "userPlanId".to_owned(),
            Json::String(
                plan_object
                    .get("user_plan_id")
                    .and_then(Json::as_str)
                    .map(str::trim)
                    .unwrap_or("")
                    .to_owned(),
            ),
        );
        if let Some(plan_id) = plan_id {
            out_plan.insert("planId".to_owned(), Json::String(plan_id));
        }
        out_plan.insert(
            "status".to_owned(),
            Json::String(
                plan_object
                    .get("status")
                    .and_then(Json::as_str)
                    .map(str::trim)
                    .unwrap_or("")
                    .to_owned(),
            ),
        );
        if let Some(starts_at) = plan_object
            .get("starts_at")
            .and_then(Json::as_f64)
            .filter(|value| value.is_finite())
        {
            out_plan.insert("startsAt".to_owned(), number_to_json(starts_at));
        }
        if let Some(ends_at) = plan_object
            .get("ends_at")
            .and_then(Json::as_f64)
            .filter(|value| value.is_finite())
        {
            out_plan.insert("endsAt".to_owned(), number_to_json(ends_at));
        }
        let entitlements = plan_object
            .get("entitlements")
            .and_then(Json::as_array)
            .map(|entitlements| {
                entitlements
                    .iter()
                    .filter_map(|entitlement| {
                        let entry = entitlement.as_object()?;
                        let entitlement_id = entry
                            .get("entitlement_id")
                            .and_then(Json::as_str)
                            .map(str::trim)
                            .filter(|value| !value.is_empty())?;
                        let mut out = Map::new();
                        out.insert(
                            "entitlementId".to_owned(),
                            Json::String(entitlement_id.to_owned()),
                        );
                        out.insert(
                            "showName".to_owned(),
                            Json::String(
                                entry
                                    .get("show_name")
                                    .and_then(Json::as_str)
                                    .map(str::trim)
                                    .unwrap_or("")
                                    .to_owned(),
                            ),
                        );
                        if let Some(effective_at) = entry
                            .get("effective_at")
                            .filter(|value| json_finite_number(Some(value)).is_some())
                        {
                            out.insert("effectiveAt".to_owned(), effective_at.clone());
                        }
                        Some(Json::Object(out))
                    })
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default();
        out_plan.insert("entitlements".to_owned(), Json::Array(entitlements));
        let mut out = Map::new();
        out.insert("success".to_owned(), Json::Bool(true));
        out.insert("code".to_owned(), code_for_json);
        out.insert("message".to_owned(), Json::String(message));
        if let Some(server_time) = server_time {
            out.insert("serverTime".to_owned(), number_to_json(server_time));
        }
        out.insert("plan".to_owned(), Json::Object(out_plan));
        Ok(Json::Object(out))
    }

    pub async fn get_off_peak_client_config(&self, options: Option<&Json>) -> ServiceResult<Json> {
        let force_refresh = options
            .and_then(|value| value.get("forceRefresh"))
            .and_then(Json::as_bool)
            .unwrap_or(false);
        if self.inner.env.get("WITCODE_OFFPEAK_MOCK").map(str::trim) == Some("1") {
            let view = self.resolve_off_peak_model_selection_view()?;
            let has_models = model_selection_view_has_models(&view);
            let coding_plan_active = self
                .inner
                .env
                .get("WITCODE_OFFPEAK_MOCK_NO_PLAN")
                .map(str::trim)
                != Some("1");
            return Ok(json!({
                "enabled": has_models,
                "modelSelectionView": view,
                "codingPlanActive": coding_plan_active,
            }));
        }
        if force_refresh {
            self.clear_client_config_cache();
        }
        let payload = self.get_client_configs().await?;
        let view = self.resolve_off_peak_model_selection_view()?;
        let has_models = model_selection_view_has_models(&view);
        let enabled = payload
            .get("data")
            .and_then(|value| value.get("configs"))
            .and_then(|value| value.get("offPeak"))
            .and_then(|value| value.get("enable_offpeak_task"))
            .and_then(Json::as_bool)
            == Some(true)
            && has_models;
        Ok(json!({
            "enabled": enabled,
            "modelSelectionView": view,
        }))
    }

    pub async fn get_dynamic_workflow_client_config(
        &self,
        options: Option<&Json>,
    ) -> ServiceResult<Json> {
        let force_refresh = options
            .and_then(|value| value.get("forceRefresh"))
            .and_then(Json::as_bool)
            .unwrap_or(false);
        let env_override =
            normalize_dynamic_workflow_mode(self.inner.env.get("WITCODE_DYNAMIC_WORKFLOW_MODE"));
        let offer = if let Some(override_mode) = env_override {
            create_dynamic_workflow_config(override_mode, "override")
        } else {
            if force_refresh {
                self.clear_client_config_cache();
            }
            match self.get_client_configs().await {
                Ok(payload) => {
                    let remote = payload
                        .get("data")
                        .and_then(|value| value.get("configs"))
                        .and_then(|value| value.get("dynamicWorkflow"));
                    let remote_mode = remote
                        .filter(|value| value.is_object())
                        .and_then(|value| value.get("mode"))
                        .and_then(|value| normalize_dynamic_workflow_mode_value(value));
                    match remote_mode {
                        Some(mode) => create_dynamic_workflow_config(mode, "remote"),
                        None => {
                            create_dynamic_workflow_config(DEFAULT_DYNAMIC_WORKFLOW_MODE, "default")
                        }
                    }
                }
                Err(error) => {
                    tracing::warn!(error = %error, "动态工作流灰度配置读取失败，按需加载处理");
                    create_dynamic_workflow_config(
                        DYNAMIC_WORKFLOW_MODE_ON_FETCH_FAILURE,
                        "default",
                    )
                }
            }
        };
        let Some(user_provider) = &self.inner.dynamic_workflow_user_mode else {
            return Ok(offer.to_json());
        };
        let user_mode_value = user_provider.resolve()?;
        let choice = normalize_dynamic_workflow_mode_value(&user_mode_value);
        let Some(choice) = choice else {
            return Ok(offer.to_json());
        };
        Ok(json!({
            "mode": choice,
            "enabled": choice != "disabled",
            "source": offer.source,
            "offeredMode": offer.offered_mode,
            "userMode": choice,
        }))
    }

    pub async fn get_model_context_budget_strategy(&self) -> ServiceResult<Json> {
        Ok(Json::String("preflight-v1".to_owned()))
    }

    pub async fn get_billing_discount(&self) -> ServiceResult<Option<Json>> {
        let payload = self.get_client_configs().await?;
        self.throw_client_config_code_error(&payload)?;
        let Some(Json::Object(configs)) = payload
            .get("data")
            .and_then(|value| value.get("configs"))
            .filter(|value| value.is_object())
        else {
            return Ok(None);
        };
        Ok(configs.get("codingPlanBillingDiscount").cloned())
    }

    pub async fn get_request_verification_config(&self) -> ServiceResult<Json> {
        let payload = self.get_client_configs().await?;
        if code_is_defined_and_not(&payload, 0.0)
            || payload.get("success").and_then(Json::as_bool) == Some(false)
        {
            return Err(ServiceError::new(
                "Request verification configuration is invalid",
            ));
        }
        Ok(Json::Null)
    }

    pub async fn get_force_update_config(&self) -> ServiceResult<Json> {
        let payload = self.get_client_configs().await?;
        self.throw_client_config_code_error(&payload)?;
        let force_update = payload
            .get("data")
            .and_then(|value| value.get("configs"))
            .and_then(|value| value.get("forceUpdate"))
            .filter(|value| is_js_truthy(value));
        let Some(force_update) = force_update else {
            return Ok(Json::Null);
        };
        let Some(minimal_version) = force_update
            .get("minimalVersion")
            .and_then(Json::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty())
        else {
            return Ok(Json::Null);
        };
        Ok(json!({ "minimalVersion": minimal_version }))
    }

    // ------------------------------------------------------------------
    // Purchase and payment methods
    // ------------------------------------------------------------------

    pub async fn batch_preview(&self, request: &Json) -> ServiceResult<Json> {
        let map = request_object(request);
        let mut body = Map::new();
        copy_field(&map, "invitationCode", &mut body);
        let provider_id = map.get("providerId").and_then(Json::as_str);
        self.post_biz(provider_id, "/pay/batch-preview", &Json::Object(body))
            .await
    }

    pub async fn preview(&self, request: &Json) -> ServiceResult<Json> {
        let map = request_object(request);
        let provider_id = map.get("providerId").and_then(Json::as_str);
        let mut body = Map::new();
        copy_field(&map, "productId", &mut body);
        copy_field(&map, "invitationCode", &mut body);
        copy_field_or_nullish(&map, "imRef", Json::Null, &mut body);
        copy_field_or_nullish(&map, "ticket", Json::Null, &mut body);
        copy_field_or_nullish(&map, "randstr", Json::Null, &mut body);
        copy_field_or_nullish(
            &map,
            "salesChannel",
            Json::String("zcode".to_owned()),
            &mut body,
        );
        let path = if provider_id
            .map(is_zai_coding_plan_provider_id)
            .unwrap_or(false)
        {
            "/pay/zai-preview"
        } else {
            "/pay/preview"
        };
        self.post_biz(provider_id, path, &Json::Object(body)).await
    }

    pub async fn product_info(&self, request: &Json) -> ServiceResult<Json> {
        let map = request_object(request);
        let provider_id = map.get("providerId").and_then(Json::as_str);
        let host = if provider_id
            .map(is_zai_coding_plan_provider_id)
            .unwrap_or(false)
        {
            resolve_zai_business_base_url(&self.inner.env)
        } else {
            resolve_bigmodel_api_origin(&self.inner.env)
        };
        let mut url = url::Url::parse(&format!(
            "{host}{BIGMODEL_CODING_PLAN_API_PREFIX}/product/info"
        ))
        .map_err(|error| ServiceError::new(format!("Invalid product info URL: {error}")))?;
        url.query_pairs_mut()
            .append_pair("productId", &js_param_value(&map, "productId"));
        self.get_url(provider_id, url.as_str()).await
    }

    pub async fn create_sign(&self, request: &Json) -> ServiceResult<Json> {
        let map = request_object(request);
        let provider_id = map.get("providerId").and_then(Json::as_str);
        if provider_id
            .map(is_zai_coding_plan_provider_id)
            .unwrap_or(false)
        {
            return Err(ServiceError::new(CODING_PLAN_ZAI_OVERSEAS_PAYMENT_REQUIRED));
        }
        let mut body = Map::new();
        copy_field(&map, "bizId", &mut body);
        copy_field_or_nullish(&map, "payType", Json::String("ALI".to_owned()), &mut body);
        copy_field(&map, "invitationCode", &mut body);
        copy_field_or_nullish(&map, "renew", Json::Null, &mut body);
        copy_field_or_nullish(&map, "isDelay", json!(0), &mut body);
        copy_field_or_nullish(&map, "effectiveTime", Json::Null, &mut body);
        self.post_biz(provider_id, "/pay/create-sign", &Json::Object(body))
            .await
    }

    pub async fn update_sign(&self, request: &Json) -> ServiceResult<Json> {
        let map = request_object(request);
        let provider_id = map.get("providerId").and_then(Json::as_str);
        if provider_id
            .map(is_zai_coding_plan_provider_id)
            .unwrap_or(false)
        {
            return Err(ServiceError::new(CODING_PLAN_ZAI_OVERSEAS_PAYMENT_REQUIRED));
        }
        let mut body = Map::new();
        copy_field(&map, "bizId", &mut body);
        copy_field_or_nullish(&map, "payType", Json::String("ALI".to_owned()), &mut body);
        self.post_biz(provider_id, "/pay/product/update/sign", &Json::Object(body))
            .await
    }

    pub async fn check_payment(&self, request: &Json) -> ServiceResult<Json> {
        let map = request_object(request);
        let provider_id = map.get("providerId").and_then(Json::as_str);
        let host = if provider_id
            .map(is_zai_coding_plan_provider_id)
            .unwrap_or(false)
        {
            resolve_zai_business_base_url(&self.inner.env)
        } else {
            resolve_bigmodel_api_origin(&self.inner.env)
        };
        let mut url = url::Url::parse(&format!(
            "{host}{BIGMODEL_CODING_PLAN_API_PREFIX}/pay/check"
        ))
        .map_err(|error| ServiceError::new(format!("Invalid payment check URL: {error}")))?;
        url.query_pairs_mut()
            .append_pair("bizId", &js_param_value(&map, "bizId"));
        let status = self.get_url(provider_id, url.as_str()).await?;
        Ok(json!({ "status": status }))
    }

    pub async fn check_pending_orders(&self, request: &Json) -> ServiceResult<Json> {
        let map = request_object(request);
        let provider_id = map.get("providerId").and_then(Json::as_str);
        let host = if provider_id
            .map(is_zai_coding_plan_provider_id)
            .unwrap_or(false)
        {
            resolve_zai_business_base_url(&self.inner.env)
        } else {
            resolve_bigmodel_api_origin(&self.inner.env)
        };
        let url = format!("{host}{BIGMODEL_CODING_PLAN_API_PREFIX}/pay/check-pending-orders");
        self.get_url(provider_id, &url).await
    }

    pub async fn query_stripe_cards(&self, request: &Json) -> ServiceResult<Json> {
        let provider_id = request.get("providerId").and_then(Json::as_str);
        self.get_zai_pay(provider_id, "/stripe/query").await
    }

    pub async fn bind_stripe_card(&self, request: &Json) -> ServiceResult<Json> {
        let map = request_object(request);
        let provider_id = map.get("providerId").and_then(Json::as_str);
        let mut body = Map::new();
        copy_field(&map, "paymentMethodId", &mut body);
        copy_field(&map, "returnUrl", &mut body);
        copy_field(&map, "trackingContext", &mut body);
        self.post_zai_pay(provider_id, "/stripe/bind", &Json::Object(body))
            .await
    }

    pub async fn unbind_stripe_card(&self, request: &Json) -> ServiceResult<Json> {
        let map = request_object(request);
        let provider_id = map.get("providerId").and_then(Json::as_str);
        let mut body = Map::new();
        copy_field(&map, "paymentMethodId", &mut body);
        self.post_zai_pay(provider_id, "/stripe/unbind", &Json::Object(body))
            .await
    }

    pub async fn pay_stripe(&self, request: &Json) -> ServiceResult<Json> {
        let map = request_object(request);
        let provider_id = map.get("providerId").and_then(Json::as_str);
        let mut body = Map::new();
        copy_field(&map, "productId", &mut body);
        copy_field(&map, "paymentMethodId", &mut body);
        copy_field_or_nullish(&map, "isSubscribe", Json::Bool(true), &mut body);
        copy_field(&map, "returnUrl", &mut body);
        copy_field(&map, "channelCode", &mut body);
        copy_field(&map, "estimatePayAmount", &mut body);
        copy_field(&map, "invitationCode", &mut body);
        copy_field(&map, "bizId", &mut body);
        copy_field_or_nullish(&map, "renew", Json::Bool(false), &mut body);
        self.post_zai_pay(provider_id, "/stripe/pay", &Json::Object(body))
            .await
    }

    pub async fn check_paypal_support(&self, request: &Json) -> ServiceResult<Json> {
        let provider_id = request.get("providerId").and_then(Json::as_str);
        self.get_zai_pay(provider_id, "/paypal/isSupport").await
    }

    pub async fn create_paypal_setup_token(&self, request: &Json) -> ServiceResult<Json> {
        let map = request_object(request);
        let provider_id = map.get("providerId").and_then(Json::as_str);
        let mut body = Map::new();
        copy_field(&map, "returnUrl", &mut body);
        copy_field(&map, "cancelUrl", &mut body);
        self.post_zai_pay(provider_id, "/paypal/setupToken", &Json::Object(body))
            .await
    }

    pub async fn subscribe_paypal(&self, request: &Json) -> ServiceResult<Json> {
        let map = request_object(request);
        let provider_id = map.get("providerId").and_then(Json::as_str);
        let mut body = Map::new();
        copy_field(&map, "productId", &mut body);
        copy_field(&map, "productDesc", &mut body);
        copy_field(&map, "setupTokenId", &mut body);
        copy_field(&map, "amount", &mut body);
        copy_field_or_nullish(&map, "isSubscribe", Json::Bool(true), &mut body);
        copy_field(&map, "estimatePayAmount", &mut body);
        copy_field(&map, "invitationCode", &mut body);
        copy_field(&map, "bizId", &mut body);
        copy_field(&map, "channelCode", &mut body);
        self.post_zai_pay(provider_id, "/paypal/subscribe", &Json::Object(body))
            .await
    }

    // ------------------------------------------------------------------
    // Enterprise methods
    // ------------------------------------------------------------------

    fn family_enterprise_host(&self, family: &str) -> String {
        if family == "zai" {
            resolve_zai_business_base_url(&self.inner.env)
        } else {
            resolve_bigmodel_api_origin(&self.inner.env)
        }
    }

    async fn assert_enterprise_account_current(
        &self,
        family: &str,
        expected: &OAuthAccountMaterial,
    ) -> ServiceResult<()> {
        let repo = self.repo()?;
        let current = repo.load_family_material(family).await?;
        if current.as_ref() != Some(expected) {
            return Err(ServiceError::new("oauth_account_changed"));
        }
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    async fn enterprise_request(
        &self,
        family: &str,
        account: &OAuthAccountMaterial,
        method: Method,
        url: &str,
        extra_headers: &[(String, String)],
        body: Option<&Json>,
    ) -> ServiceResult<Json> {
        self.assert_enterprise_account_current(family, account)
            .await?;
        let mut headers = login_auth_headers(&account.access_token);
        headers.extend(extra_headers.iter().cloned());
        let body_bytes = match body {
            Some(body) => Some(serde_json::to_vec(body)?),
            None => None,
        };
        let result = read_coding_plan_api_json(
            self.http_client()?,
            method,
            url,
            &headers,
            body_bytes,
            REQUEST_TIMEOUT,
        )
        .await;
        match result {
            Ok(payload) => {
                self.assert_enterprise_account_current(family, account)
                    .await?;
                Ok(payload)
            }
            Err(error) => {
                if error.status.is_some() {
                    self.assert_enterprise_account_current(family, account)
                        .await?;
                }
                Err(error)
            }
        }
    }

    async fn enterprise_get(
        &self,
        family: &str,
        account: &OAuthAccountMaterial,
        url: &str,
    ) -> ServiceResult<Json> {
        self.enterprise_request(family, account, Method::GET, url, &[], None)
            .await
    }

    pub async fn get_enterprise_pricing(&self, request: &Json) -> ServiceResult<Json> {
        let map = request_object(request);
        let family = if map.get("family").and_then(Json::as_str) == Some("zai") {
            "zai"
        } else {
            "bigmodel"
        };
        let provider_id = if family == "zai" {
            ZAI_INDIVIDUAL_CODING_PLAN
        } else {
            BIGMODEL_INDIVIDUAL_CODING_PLAN
        };
        let host = self.family_enterprise_host(family);
        if map.get("authenticated") == Some(&Json::Bool(false)) {
            let url = format!(
                "{host}{BIGMODEL_CODING_PLAN_API_PREFIX}/campaign/partner/enterprise/pricing"
            );
            let payload = read_coding_plan_api_json(
                self.http_client()?,
                Method::GET,
                &url,
                &[],
                None,
                REQUEST_TIMEOUT,
            )
            .await?;
            return unwrap_envelope(&payload, provider_id);
        }
        let repo = self.repo()?;
        let account = repo.load_family_material(family).await?;
        let requirement = format!("{family}_oauth_required");
        let Some(account) = account else {
            return Err(ServiceError::new(requirement));
        };
        if account.access_token.is_empty()
            || (family == "bigmodel"
                && account.witcode_jwt_token.as_deref() == Some(account.access_token.as_str()))
        {
            return Err(ServiceError::new(requirement));
        }
        let pricing_url =
            format!("{host}{BIGMODEL_CODING_PLAN_API_PREFIX}/subscription/enterprise/v2/pricing");
        let payload = self.enterprise_get(family, &account, &pricing_url).await?;
        let response = unwrap_envelope(&payload, provider_id)?;
        let enriched = self
            .enrich_enterprise_pricing_team_projects(response, family, &account)
            .await?;
        self.assert_enterprise_account_current(family, &account)
            .await?;
        Ok(enriched)
    }

    pub async fn get_enterprise_balance(&self) -> ServiceResult<Json> {
        let host = resolve_bigmodel_api_origin(&self.inner.env);
        let url =
            format!("{host}{BIGMODEL_CODING_PLAN_API_PREFIX}/subscription/enterprise/v2/balance");
        self.get_url(Some(BIGMODEL_INDIVIDUAL_CODING_PLAN), &url)
            .await
    }

    pub async fn calculate_enterprise_order(&self, request: &Json) -> ServiceResult<Json> {
        self.post_biz(
            Some(BIGMODEL_INDIVIDUAL_CODING_PLAN),
            "/subscription/enterprise/v2/order/calculate",
            request,
        )
        .await
    }

    pub async fn create_enterprise_order(&self, request: &Json) -> ServiceResult<Json> {
        self.post_biz(
            Some(BIGMODEL_INDIVIDUAL_CODING_PLAN),
            "/subscription/enterprise/v2/order",
            request,
        )
        .await
    }

    pub async fn get_enterprise_pending_orders(&self) -> ServiceResult<Json> {
        let host = resolve_bigmodel_api_origin(&self.inner.env);
        let url = format!(
            "{host}{BIGMODEL_CODING_PLAN_API_PREFIX}/subscription/enterprise/v2/orders/pending"
        );
        self.get_url(Some(BIGMODEL_INDIVIDUAL_CODING_PLAN), &url)
            .await
    }

    pub async fn cancel_enterprise_order(&self, request: &Json) -> ServiceResult<Json> {
        let map = request_object(request);
        let order_no = encode_uri_component(&js_param_value(&map, "orderNo"));
        let path = format!("/subscription/enterprise/v2/order/{order_no}/cancel");
        self.post_biz(Some(BIGMODEL_INDIVIDUAL_CODING_PLAN), &path, &json!({}))
            .await
    }

    pub async fn continue_enterprise_order_payment(&self, request: &Json) -> ServiceResult<Json> {
        let map = request_object(request);
        let order_no = encode_uri_component(&js_param_value(&map, "orderNo"));
        let path = format!("/subscription/enterprise/v2/order/{order_no}/pay");
        self.post_biz(Some(BIGMODEL_INDIVIDUAL_CODING_PLAN), &path, &json!({}))
            .await
    }

    pub async fn check_enterprise_order_status(&self, request: &Json) -> ServiceResult<Json> {
        let map = request_object(request);
        let order_no = encode_uri_component(&js_param_value(&map, "orderNo"));
        let host = resolve_bigmodel_api_origin(&self.inner.env);
        let url = format!(
            "{host}{BIGMODEL_CODING_PLAN_API_PREFIX}/subscription/enterprise/v2/order/{order_no}/status"
        );
        self.get_url(Some(BIGMODEL_INDIVIDUAL_CODING_PLAN), &url)
            .await
    }

    async fn enrich_enterprise_pricing_team_projects(
        &self,
        response: Json,
        family: &str,
        account: &OAuthAccountMaterial,
    ) -> ServiceResult<Json> {
        let product_list = match response.get("productList").and_then(Json::as_array) {
            Some(products) if !products.is_empty() => products.clone(),
            _ => return Ok(response),
        };
        let has_subscribed_product = product_list
            .iter()
            .any(|product| product.get("subscribed").and_then(Json::as_bool) == Some(true));
        let missing_project_context = product_list.iter().any(|product| {
            product.get("subscribed").and_then(Json::as_bool) == Some(true)
                && (product
                    .get("projectId")
                    .and_then(Json::as_str)
                    .map(str::trim)
                    .unwrap_or("")
                    .is_empty()
                    || product
                        .get("organizationId")
                        .and_then(Json::as_str)
                        .map(str::trim)
                        .unwrap_or("")
                        .is_empty())
        });
        if has_subscribed_product && !missing_project_context {
            let statuses = self
                .ensure_subscribed_team_plan_project_api_keys(&response, family, account)
                .await;
            return Ok(apply_team_plan_project_api_key_statuses(
                response, &statuses,
            ));
        }
        let host = self.family_enterprise_host(family);
        let customer_info_url =
            format!("{host}{BIGMODEL_CODING_PLAN_API_PREFIX}/customer/getCustomerInfo");
        let customer_payload = self
            .enterprise_get(family, account, &customer_info_url)
            .await?;
        let team_projects = resolve_bigmodel_team_projects(customer_payload.get("data"));
        if team_projects.is_empty() {
            return Ok(response);
        }
        let fallback_product_id = if has_subscribed_product {
            None
        } else {
            resolve_fallback_enterprise_team_plan_product(&product_list)
                .and_then(|product| product.get("productId").and_then(Json::as_str))
                .map(ToOwned::to_owned)
        };
        let enriched_products: Vec<Json> = product_list
            .iter()
            .map(|product| {
                let product_id = product.get("productId").and_then(Json::as_str);
                let should_enrich = product.get("subscribed").and_then(Json::as_bool) == Some(true)
                    || (fallback_product_id.is_some()
                        && product_id == fallback_product_id.as_deref());
                if !should_enrich {
                    return product.clone();
                }
                let matched = resolve_product_team_projects(product, &team_projects);
                let Some(primary) = matched.first() else {
                    return product.clone();
                };
                let mut object = product.as_object().cloned().unwrap_or_default();
                let org_id_value = primary
                    .organization_name
                    .as_ref()
                    .filter(|value| !value.is_null())
                    .cloned()
                    .or_else(|| object.get("organizationName").cloned());
                let project_id_value = primary
                    .project_name
                    .as_ref()
                    .filter(|value| !value.is_null())
                    .cloned()
                    .or_else(|| object.get("projectName").cloned());
                set_or_remove(
                    &mut object,
                    "organizationId",
                    Some(Json::String(primary.organization_id.clone())),
                );
                set_or_remove(&mut object, "organizationName", org_id_value);
                set_or_remove(
                    &mut object,
                    "projectId",
                    Some(Json::String(primary.project_id.clone())),
                );
                set_or_remove(&mut object, "projectName", project_id_value);
                object.insert(
                    "teamProjects".to_owned(),
                    Json::Array(matched.iter().map(team_project_to_json).collect()),
                );
                object.insert("subscribed".to_owned(), Json::Bool(true));
                Json::Object(object)
            })
            .collect();
        let mut enriched_object = response.as_object().cloned().unwrap_or_default();
        enriched_object.insert("productList".to_owned(), Json::Array(enriched_products));
        let enriched = Json::Object(enriched_object);
        let statuses = self
            .ensure_subscribed_team_plan_project_api_keys(&enriched, family, account)
            .await;
        Ok(apply_team_plan_project_api_key_statuses(
            enriched, &statuses,
        ))
    }

    async fn ensure_subscribed_team_plan_project_api_keys(
        &self,
        response: &Json,
        family: &str,
        account: &OAuthAccountMaterial,
    ) -> BTreeMap<String, ApiKeyPrewarmStatus> {
        let contexts = collect_subscribed_team_plan_project_contexts(response);
        let mut statuses = BTreeMap::new();
        if contexts.is_empty() {
            return statuses;
        }
        let host = self.family_enterprise_host(family);
        for context in contexts {
            let key = format!("{}:{}", context.organization_id, context.project_id);
            let status = match self
                .ensure_team_plan_project_api_key(family, account, &host, &context)
                .await
            {
                Ok(status) => status,
                Err(error) => ApiKeyPrewarmStatus {
                    status: "unavailable",
                    reason: Some("request_failed"),
                    message: Some(error.message),
                },
            };
            statuses.insert(key, status);
        }
        statuses
    }

    async fn ensure_team_plan_project_api_key(
        &self,
        family: &str,
        account: &OAuthAccountMaterial,
        host: &str,
        context: &TeamPlanContext,
    ) -> ServiceResult<ApiKeyPrewarmStatus> {
        let url = format!(
            "{host}/api/biz/v1/organization/{}/projects/{}/api_keys",
            encode_uri_component(&context.organization_id),
            encode_uri_component(&context.project_id)
        );
        let extra_headers = vec![
            (
                "bigmodel-organization".to_owned(),
                context.organization_id.clone(),
            ),
            ("bigmodel-project".to_owned(), context.project_id.clone()),
        ];
        let list_payload = self
            .enterprise_request(family, account, Method::GET, &url, &extra_headers, None)
            .await?;
        let list_success = is_successful_biz_envelope(&list_payload);
        let list_msg = payload_msg_str(&list_payload).map(ToOwned::to_owned);
        let api_keys: Vec<Json> = if list_success {
            list_payload
                .get("data")
                .and_then(Json::as_array)
                .cloned()
                .unwrap_or_default()
        } else {
            Vec::new()
        };
        if api_keys.iter().any(is_usable_team_plan_api_key) {
            return Ok(ApiKeyPrewarmStatus {
                status: "available",
                reason: None,
                message: None,
            });
        }
        let create_body = json!({
            "name": "witcode-team-api-key",
            "keyType": 2,
            "usageScene": 1,
        });
        let create_payload = self
            .enterprise_request(
                family,
                account,
                Method::POST,
                &url,
                &extra_headers,
                Some(&create_body),
            )
            .await?;
        let create_success = is_successful_biz_envelope(&create_payload);
        let create_msg = payload_msg_str(&create_payload).map(ToOwned::to_owned);
        let created = if create_success {
            create_payload
                .get("data")
                .filter(|value| value.is_object())
                .filter(|value| is_usable_team_plan_api_key(value))
                .cloned()
        } else {
            None
        };
        if created.is_some() {
            return Ok(ApiKeyPrewarmStatus {
                status: "available",
                reason: None,
                message: None,
            });
        }
        let no_authorization = create_msg
            .as_deref()
            .map(|message| message.contains("暂无有效的团队套餐授权记录"))
            .unwrap_or(false);
        Ok(ApiKeyPrewarmStatus {
            status: "unavailable",
            reason: Some(if no_authorization {
                "no_valid_team_plan_authorization"
            } else {
                "request_failed"
            }),
            message: create_msg.or(list_msg),
        })
    }

    fn resolve_off_peak_model_selection_view(&self) -> ServiceResult<Json> {
        match &self.inner.off_peak_model_selection_view {
            Some(provider) => provider.resolve(),
            None => Ok(empty_model_selection_view()),
        }
    }

    fn clear_client_config_cache(&self) {
        let mut cache = lock_cache(&self.inner.client_config_cache);
        cache.snapshot = None;
        cache.expires_at_ms = 0;
    }
}

fn normalize_static_product_provider_ids(mut products: Map<String, Json>) -> Json {
    for (legacy_id, current_id) in [
        (
            "builtin:bigmodel-coding-plan",
            BIGMODEL_INDIVIDUAL_CODING_PLAN,
        ),
        ("builtin:zai-coding-plan", ZAI_INDIVIDUAL_CODING_PLAN),
    ] {
        if let Some(value) = products.remove(legacy_id) {
            products.insert(current_id.to_owned(), value);
        }
    }
    Json::Object(products)
}

fn is_non_empty_string(value: Option<&Json>) -> bool {
    value
        .and_then(Json::as_str)
        .map(|text| !text.trim().is_empty())
        .unwrap_or(false)
}

fn is_valid_card_copy_item(value: &Json) -> bool {
    if let Some(text) = value.as_str() {
        return !text.trim().is_empty();
    }
    let Some(object) = value.as_object() else {
        return false;
    };
    is_non_empty_string(object.get("text"))
        && matches!(object.get("tooltip"), None | Some(Json::String(_)))
}

fn is_valid_card_copy_config(object: &Map<String, Json>, key: &str) -> bool {
    match object.get(key) {
        None => true,
        Some(Json::Array(items)) => items.iter().all(is_valid_card_copy_item),
        Some(_) => false,
    }
}

fn is_coding_plan_static_team_product(value: &Json) -> bool {
    let Some(object) = value.as_object() else {
        return false;
    };
    let tier_ok = matches!(
        object.get("tier").and_then(Json::as_str),
        Some("LITE" | "PRO" | "MAX")
    );
    let mode_ok = matches!(
        object.get("subscribeMode").and_then(Json::as_str),
        Some("CONTINUOUS" | "ONE_TIME")
    );
    let period_ok = matches!(
        object.get("subscribePeriod").and_then(Json::as_str),
        Some("MONTHLY" | "QUARTERLY" | "YEARLY")
    );
    is_non_empty_string(object.get("productId"))
        && is_non_empty_string(object.get("productName"))
        && tier_ok
        && mode_ok
        && period_ok
        && is_non_empty_string(object.get("purchaseMethodName"))
        && object.get("priceCurrency").and_then(Json::as_str) == Some("CNY")
        && is_valid_card_copy_config(object, "equity")
        && is_valid_card_copy_config(object, "description")
}

fn model_selection_view_has_models(view: &Json) -> bool {
    view.get("providers")
        .and_then(Json::as_array)
        .map(|providers| {
            providers.iter().any(|provider| {
                provider
                    .get("models")
                    .and_then(Json::as_array)
                    .map(|models| !models.is_empty())
                    .unwrap_or(false)
            })
        })
        .unwrap_or(false)
}

fn normalize_dynamic_workflow_mode(value: Option<&str>) -> Option<&'static str> {
    match value.map(str::trim) {
        Some("disabled") => Some("disabled"),
        Some("onDemand") => Some("onDemand"),
        Some("alwaysOn") => Some("alwaysOn"),
        _ => None,
    }
}

fn normalize_dynamic_workflow_mode_value(value: &Json) -> Option<&'static str> {
    normalize_dynamic_workflow_mode(value.as_str())
}

struct DynamicWorkflowOffer {
    offered_mode: &'static str,
    source: &'static str,
}

fn create_dynamic_workflow_config(
    offered_mode: &'static str,
    source: &'static str,
) -> DynamicWorkflowOffer {
    DynamicWorkflowOffer {
        offered_mode,
        source,
    }
}

impl DynamicWorkflowOffer {
    fn to_json(&self) -> Json {
        json!({
            "mode": self.offered_mode,
            "enabled": self.offered_mode != "disabled",
            "source": self.source,
            "offeredMode": self.offered_mode,
        })
    }
}

fn json_nullish_copy(value: Option<&Json>) -> Json {
    match value {
        None | Some(Json::Null) => Json::Null,
        Some(value) => value.clone(),
    }
}

fn team_project_to_json(project: &TeamPlanProjectContext) -> Json {
    json!({
        "organizationId": project.organization_id,
        "organizationName": json_nullish_copy(project.organization_name.as_ref()),
        "projectId": project.project_id,
        "projectName": json_nullish_copy(project.project_name.as_ref()),
    })
}

fn resolve_bigmodel_team_projects(customer_info: Option<&Json>) -> Vec<TeamPlanProjectContext> {
    let mut result = Vec::new();
    let Some(organizations) = customer_info
        .and_then(|info| info.get("organizations"))
        .and_then(Json::as_array)
    else {
        return result;
    };
    for organization in organizations {
        let Some(org_object) = organization.as_object() else {
            continue;
        };
        let organization_id = trimmed_field(org_object, "organizationId");
        if organization_id.is_empty() {
            continue;
        }
        let organization_name = org_object.get("organizationName").cloned();
        let Some(projects) = org_object.get("projects").and_then(Json::as_array) else {
            continue;
        };
        for project in projects {
            let Some(project_object) = project.as_object() else {
                continue;
            };
            let project_id = trimmed_field(project_object, "projectId");
            if project_id.is_empty() {
                continue;
            }
            let is_team_project = match project_object.get("projectType") {
                None | Some(Json::Null) => false,
                Some(Json::String(text)) => text.trim() == "2",
                Some(other) => other.as_str() == Some("2") || other.as_i64() == Some(2),
            };
            if !is_team_project {
                continue;
            }
            result.push(TeamPlanProjectContext {
                organization_id: organization_id.clone(),
                organization_name: organization_name.clone(),
                project_id,
                project_name: project_object.get("projectName").cloned(),
            });
        }
    }
    result
}

fn resolve_fallback_enterprise_team_plan_product(products: &[Json]) -> Option<&Json> {
    let mut selected: Option<&Json> = None;
    let mut selected_score = f64::NEG_INFINITY;
    for product in products {
        let tier = product.get("tier").and_then(Json::as_str);
        let mode = product.get("subscribeMode").and_then(Json::as_str);
        let period = product.get("subscribePeriod").and_then(Json::as_str);
        let mut score = 0.0;
        if tier == Some("PRO") {
            score += 100.0;
        }
        if mode == Some("ONE_TIME") {
            score += 20.0;
        }
        if period == Some("MONTHLY") {
            score += 10.0;
        }
        if score > selected_score {
            selected = Some(product);
            selected_score = score;
        }
    }
    selected
}

fn resolve_product_team_projects(
    product: &Json,
    team_projects: &[TeamPlanProjectContext],
) -> Vec<TeamPlanProjectContext> {
    let Some(object) = product.as_object() else {
        return Vec::new();
    };
    let organization_id = trimmed_field(object, "organizationId");
    let project_id = trimmed_field(object, "projectId");
    team_projects
        .iter()
        .filter(|project| {
            if !organization_id.is_empty() && project.organization_id != organization_id {
                return false;
            }
            if !project_id.is_empty() && project.project_id != project_id {
                return false;
            }
            true
        })
        .cloned()
        .collect()
}

fn set_or_remove(object: &mut Map<String, Json>, key: &str, value: Option<Json>) {
    match value {
        Some(value) => {
            object.insert(key.to_owned(), value);
        }
        None => {
            object.remove(key);
        }
    }
}

fn collect_subscribed_team_plan_project_contexts(response: &Json) -> Vec<TeamPlanContext> {
    let mut result: Vec<TeamPlanContext> = Vec::new();
    let mut seen: BTreeSet<String> = BTreeSet::new();
    let Some(products) = response.get("productList").and_then(Json::as_array) else {
        return result;
    };
    for product in products {
        if product.get("subscribed").and_then(Json::as_bool) != Some(true) {
            continue;
        }
        let mut contexts: Vec<(String, String)> = Vec::new();
        if let Some(team_projects) = product
            .get("teamProjects")
            .and_then(Json::as_array)
            .filter(|projects| !projects.is_empty())
        {
            for project in team_projects {
                let Some(object) = project.as_object() else {
                    continue;
                };
                contexts.push((
                    trimmed_field(object, "organizationId"),
                    trimmed_field(object, "projectId"),
                ));
            }
        } else if let Some(object) = product.as_object() {
            contexts.push((
                trimmed_field(object, "organizationId"),
                trimmed_field(object, "projectId"),
            ));
        }
        for (organization_id, project_id) in contexts {
            if organization_id.is_empty() || project_id.is_empty() {
                continue;
            }
            let key = format!("{organization_id}\0{project_id}");
            if seen.insert(key) {
                result.push(TeamPlanContext {
                    organization_id,
                    project_id,
                });
            }
        }
    }
    result
}

fn is_successful_biz_envelope(payload: &Json) -> bool {
    if payload.get("success").and_then(Json::as_bool) == Some(false) {
        return false;
    }
    if let Some(Json::Number(number)) = payload.get("code") {
        let value = number.as_f64().unwrap_or(f64::NAN);
        return value == 0.0 || value == 200.0;
    }
    payload.get("success").and_then(Json::as_bool) == Some(true) || payload.get("data").is_some()
}

fn is_usable_team_plan_api_key(value: &Json) -> bool {
    let Some(object) = value.as_object() else {
        return false;
    };
    object.get("name").and_then(Json::as_str) == Some("witcode-team-api-key")
        && object.get("keyType").and_then(Json::as_f64) == Some(2.0)
        && object
            .get("apiKey")
            .and_then(Json::as_str)
            .map(|text| !text.trim().is_empty())
            .unwrap_or(false)
}

fn apply_team_plan_project_api_key_statuses(
    response: Json,
    statuses: &BTreeMap<String, ApiKeyPrewarmStatus>,
) -> Json {
    if statuses.is_empty() {
        return response;
    }
    let Some(mut root) = response.as_object().cloned() else {
        return response;
    };
    let Some(products) = root.get("productList").and_then(Json::as_array).cloned() else {
        return Json::Object(root);
    };
    let mapped: Vec<Json> = products
        .into_iter()
        .map(|product| apply_product_api_key_status(product, statuses))
        .collect();
    root.insert("productList".to_owned(), Json::Array(mapped));
    Json::Object(root)
}

fn status_fields_json(status: &ApiKeyPrewarmStatus) -> Map<String, Json> {
    let mut fields = Map::new();
    fields.insert(
        "apiKeyStatus".to_owned(),
        Json::String(status.status.to_owned()),
    );
    fields.insert(
        "apiKeyUnavailableReason".to_owned(),
        if status.status == "unavailable" {
            status
                .reason
                .map(|reason| Json::String(reason.to_owned()))
                .unwrap_or(Json::Null)
        } else {
            Json::Null
        },
    );
    fields.insert(
        "apiKeyUnavailableMessage".to_owned(),
        if status.status == "unavailable" {
            status
                .message
                .as_ref()
                .map(|message| Json::String(message.clone()))
                .unwrap_or(Json::Null)
        } else {
            Json::Null
        },
    );
    fields
}

fn lookup_status_for_object<'a>(
    object: &Map<String, Json>,
    statuses: &'a BTreeMap<String, ApiKeyPrewarmStatus>,
) -> Option<&'a ApiKeyPrewarmStatus> {
    let organization_id = trimmed_field(object, "organizationId");
    let project_id = trimmed_field(object, "projectId");
    if organization_id.is_empty() || project_id.is_empty() {
        return None;
    }
    statuses.get(&format!("{organization_id}:{project_id}"))
}

fn apply_product_api_key_status(
    product: Json,
    statuses: &BTreeMap<String, ApiKeyPrewarmStatus>,
) -> Json {
    let Some(mut object) = product.as_object().cloned() else {
        return product;
    };
    if let Some(team_projects) = object.get("teamProjects").and_then(Json::as_array).cloned() {
        let mapped: Vec<Json> = team_projects
            .into_iter()
            .map(|project| {
                let Some(mut project_object) = project.as_object().cloned() else {
                    return project;
                };
                if let Some(status) = lookup_status_for_object(&project_object, statuses) {
                    for (key, value) in status_fields_json(status) {
                        project_object.insert(key, value);
                    }
                }
                Json::Object(project_object)
            })
            .collect();
        object.insert("teamProjects".to_owned(), Json::Array(mapped));
    }
    if let Some(status) = lookup_status_for_object(&object, statuses) {
        for (key, value) in status_fields_json(status) {
            object.insert(key, value);
        }
    }
    Json::Object(object)
}
