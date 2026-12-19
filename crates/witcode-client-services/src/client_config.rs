//! Native port of the WitCode `client-config` channel service.
//!
//! GET `/api/v1/client/configs?app_version=&platform=`, 15s request timeout,
//! 3s stale-read wait, 60s failure retry backoff, cache keyed by
//! `[url.toString(), authorization]`, and strict snapshot parsing matching
//! upstream `parseClientConfigResponse`.

use std::collections::{BTreeMap, HashMap};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use reqwest::Client;
use serde_json::{json, Map, Value as Json};
use tokio::sync::watch;
use witcode_rpc::{
    BoxFuture, CancellationToken, ChannelServer, Error, EventListener, ServerChannel, Subscription,
    Value,
};
use witcode_shared::channels::service_channels::CLIENT_CONFIG;
use witcode_storage::paths::{WitcodeEnv, WitcodePaths};

use crate::credentials::{create_store, CredentialAccess, StoreCredentialAccess};
use crate::error::{ServiceError, ServiceResult};
use crate::http::{default_http_client_slot, slot_client};
use crate::settings::{
    load_settings_snapshot, resolve_runtime_witcode_endpoint_origin, resolve_witcode_env,
    SettingsSnapshot, WITCODE_VERSION,
};
use crate::wire::{args_from_value, event_not_found, json_to_value, method_not_found};

const REQUEST_TIMEOUT_MS: u64 = 15_000;
const STALE_READ_WAIT_MS: u64 = 3_000;
const FAILURE_RETRY_MS: i64 = 60_000;
const DEFAULT_REFRESH_SECONDS: i64 = 3600;
const MIN_REFRESH_SECONDS: i64 = 60;
const MAX_REFRESH_SECONDS: i64 = 3600;
const WITCODE_JWT_TOKEN_KEY: &str = "witcodejwt";

#[derive(Debug, Clone, PartialEq)]
pub struct ClientConfigSnapshot {
    pub plugin_store_order: Option<Json>,
    pub zsrc_url: Option<String>,
    pub ui_plugin_recommendations: Vec<(String, String)>,
    pub draft_model_migration: Option<Json>,
    pub coding_plan_booster_pack: BTreeMap<&'static str, bool>,
}

impl ClientConfigSnapshot {
    pub fn to_json(&self) -> Json {
        let mut booster = Map::new();
        for (key, value) in &self.coding_plan_booster_pack {
            booster.insert((*key).to_owned(), Json::Bool(*value));
        }
        json!({
            "pluginStoreOrder": self.plugin_store_order.clone().unwrap_or(Json::Null),
            "zsrcUrl": self.zsrc_url.clone().map(Json::String).unwrap_or(Json::Null),
            "uiPluginRecommendations": self
                .ui_plugin_recommendations
                .iter()
                .map(|(plugin_id, surface_id)| json!({ "pluginId": plugin_id, "surfaceId": surface_id }))
                .collect::<Vec<_>>(),
            "draftModelMigration": self.draft_model_migration.clone().unwrap_or(Json::Null),
            "codingPlanBoosterPack": Json::Object(booster),
        })
    }
}

#[derive(Debug, Clone)]
pub struct ClientConfigResponse {
    pub snapshot: ClientConfigSnapshot,
    pub refresh_interval_ms: i64,
}

#[derive(Debug, Clone)]
pub struct ClientConfigRequestContext {
    pub endpoint_origin: String,
    pub app_version: String,
    pub platform: String,
}

pub struct ClientConfigServiceOptions {
    pub paths: WitcodePaths,
    pub env: WitcodeEnv,
    pub credentials: Option<Arc<dyn CredentialAccess>>,
    pub http: Option<Client>,
    pub endpoint_origin: Option<String>,
    pub app_version: String,
    pub platform: String,
    pub request_timeout: Duration,
    pub stale_read_wait: Duration,
    pub failure_retry_ms: i64,
    pub settings_loader: Option<Arc<dyn Fn() -> SettingsSnapshot + Send + Sync>>,
    pub now: Option<Arc<dyn Fn() -> i64 + Send + Sync>>,
}

impl ClientConfigServiceOptions {
    pub fn new(paths: WitcodePaths) -> Self {
        let env = paths.env().clone();
        let platform = default_client_platform();
        Self {
            paths,
            env,
            credentials: None,
            http: None,
            endpoint_origin: None,
            app_version: WITCODE_VERSION.to_owned(),
            platform,
            request_timeout: Duration::from_millis(REQUEST_TIMEOUT_MS),
            stale_read_wait: Duration::from_millis(STALE_READ_WAIT_MS),
            failure_retry_ms: FAILURE_RETRY_MS,
            settings_loader: None,
            now: None,
        }
    }

    pub fn with_env(mut self, env: WitcodeEnv) -> Self {
        self.env = env;
        self
    }

    pub fn with_credentials(mut self, credentials: Arc<dyn CredentialAccess>) -> Self {
        self.credentials = Some(credentials);
        self
    }

    pub fn with_http_client(mut self, http: Client) -> Self {
        self.http = Some(http);
        self
    }

    pub fn with_endpoint_origin(mut self, origin: impl Into<String>) -> Self {
        self.endpoint_origin = Some(origin.into());
        self
    }

    pub fn with_platform(mut self, platform: impl Into<String>) -> Self {
        self.platform = platform.into();
        self
    }

    pub fn with_app_version(mut self, version: impl Into<String>) -> Self {
        self.app_version = version.into();
        self
    }

    pub fn with_request_timeout(mut self, timeout: Duration) -> Self {
        self.request_timeout = timeout;
        self
    }

    pub fn with_stale_read_wait(mut self, wait: Duration) -> Self {
        self.stale_read_wait = wait;
        self
    }

    pub fn with_failure_retry_ms(mut self, retry_ms: i64) -> Self {
        self.failure_retry_ms = retry_ms;
        self
    }

    pub fn with_now(mut self, now: Arc<dyn Fn() -> i64 + Send + Sync>) -> Self {
        self.now = Some(now);
        self
    }
}

fn node_platform() -> &'static str {
    if cfg!(target_os = "windows") {
        "win32"
    } else if cfg!(target_os = "macos") {
        "darwin"
    } else {
        "linux"
    }
}

fn node_arch() -> &'static str {
    match std::env::consts::ARCH {
        "x86_64" => "x64",
        "aarch64" => "arm64",
        "x86" => "ia32",
        "arm" => "arm",
        other => other,
    }
}

pub fn default_client_platform() -> String {
    format!("{}-{}", node_platform(), node_arch())
}

struct PendingRefresh {
    result: watch::Sender<Option<Result<ClientConfigSnapshot, ServiceError>>>,
}

impl PendingRefresh {
    fn new() -> Self {
        let (sender, _receiver) = watch::channel(None);
        Self { result: sender }
    }

    fn complete(&self, outcome: Result<ClientConfigSnapshot, ServiceError>) {
        let _ = self.result.send(Some(outcome));
    }

    async fn wait(&self) -> Result<ClientConfigSnapshot, ServiceError> {
        let mut receiver = self.result.subscribe();
        loop {
            if let Some(outcome) = receiver.borrow().clone() {
                return outcome;
            }
            if receiver.changed().await.is_err() {
                return Err(ServiceError::new("Client config refresh dropped"));
            }
        }
    }
}

#[derive(Default)]
struct EntryState {
    snapshot: Option<ClientConfigSnapshot>,
    fresh_until: i64,
    retry_after: i64,
    pending: Option<Arc<PendingRefresh>>,
    failing: bool,
}

struct CacheEntry {
    state: Mutex<EntryState>,
}

struct Inner {
    #[allow(dead_code)]
    paths: WitcodePaths,
    env: WitcodeEnv,
    credentials: Arc<dyn CredentialAccess>,
    http: crate::http::HttpClientSlot,
    endpoint_origin: Option<String>,
    app_version: String,
    platform: String,
    request_timeout: Duration,
    stale_read_wait: Duration,
    failure_retry_ms: i64,
    settings_loader: Arc<dyn Fn() -> SettingsSnapshot + Send + Sync>,
    now: Arc<dyn Fn() -> i64 + Send + Sync>,
    entries: Mutex<HashMap<String, Arc<CacheEntry>>>,
}

/// Native `client-config` service (`IClientConfigService`).
pub struct ClientConfigService {
    inner: Arc<Inner>,
}

impl ClientConfigService {
    pub fn new(options: ClientConfigServiceOptions) -> Self {
        let credentials: Arc<dyn CredentialAccess> = match options.credentials {
            Some(credentials) => credentials,
            None => Arc::new(StoreCredentialAccess::new(
                create_store(&options.paths).unwrap_or_else(|_| {
                    // Fall back to an in-memory store only when the credential
                    // file cannot be resolved; the service remains anonymous.
                    witcode_storage::credentials::CredentialStore::new(
                        options.paths.app_config_dir().join("credentials.json"),
                        Arc::new(witcode_storage::credentials::SystemCredentialCipher::new(
                            witcode_storage::credentials::SystemCredentialCipherOptions::new(
                                options.paths.app_config_dir().join("credentials.json"),
                                witcode_storage::credentials::CredentialEnv::empty(),
                            ),
                        )),
                    )
                }),
            )),
        };
        let settings_paths = options.paths.clone();
        let settings_loader = options
            .settings_loader
            .unwrap_or_else(|| Arc::new(move || load_settings_snapshot(&settings_paths)));
        let now = options
            .now
            .unwrap_or_else(|| Arc::new(|| chrono::Utc::now().timestamp_millis()));
        let http = default_http_client_slot(options.http, &options.paths);
        Self {
            inner: Arc::new(Inner {
                paths: options.paths,
                env: options.env,
                credentials,
                http,
                endpoint_origin: options.endpoint_origin,
                app_version: options.app_version,
                platform: options.platform,
                request_timeout: options.request_timeout,
                stale_read_wait: options.stale_read_wait,
                failure_retry_ms: options.failure_retry_ms,
                settings_loader,
                now,
                entries: Mutex::new(HashMap::new()),
            }),
        }
    }

    pub fn request_context(&self) -> ClientConfigRequestContext {
        let settings = (self.inner.settings_loader)();
        let endpoint_origin = if let Some(origin) = &self.inner.endpoint_origin {
            origin.clone()
        } else {
            let override_origin = if resolve_witcode_env(&self.inner.env) == "test" {
                settings.witcode_endpoint_origin.as_deref()
            } else {
                None
            };
            resolve_runtime_witcode_endpoint_origin(&self.inner.env, override_origin)
        };
        ClientConfigRequestContext {
            endpoint_origin,
            app_version: self.inner.app_version.clone(),
            platform: self.inner.platform.clone(),
        }
    }

    fn authorization(&self) -> Option<String> {
        let token = self
            .inner
            .credentials
            .load(WITCODE_JWT_TOKEN_KEY)
            .ok()
            .flatten()?;
        to_bearer_authorization(&token)
    }

    fn cache_key(
        &self,
        context: &ClientConfigRequestContext,
        authorization: Option<&str>,
    ) -> (String, String) {
        let mut url = url::Url::parse(&context.endpoint_origin)
            .unwrap_or_else(|_| url::Url::parse("https://zcode.z.ai").expect("valid default url"));
        url.set_path("/api/v1/client/configs");
        url.set_query(None);
        url.query_pairs_mut()
            .append_pair("app_version", &context.app_version)
            .append_pair("platform", &context.platform);
        let url_string = url.to_string();
        let auth_json = match authorization {
            Some(auth) => Json::String(auth.to_owned()),
            None => Json::Null,
        };
        let key = serde_json::to_string(&Json::Array(vec![
            Json::String(url_string.clone()),
            auth_json,
        ]))
        .unwrap_or_default();
        (key, url_string)
    }

    /// `getSnapshot(options?: { forceRefresh?: boolean })`.
    pub async fn get_snapshot(&self, force_refresh: bool) -> ServiceResult<ClientConfigSnapshot> {
        let context = self.request_context();
        let authorization = self.authorization();
        let (key, url) = self.cache_key(&context, authorization.as_deref());
        let now = (self.inner.now)();
        let entries_lock = |inner: &Inner| {
            let mut map = inner
                .entries
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            map.retain(|candidate_key, cached| {
                if candidate_key == &key {
                    return true;
                }
                let state = cached
                    .state
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                state.pending.is_some() || state.fresh_until > now
            });
            Arc::clone(map.entry(key.clone()).or_insert_with(|| {
                Arc::new(CacheEntry {
                    state: Mutex::new(EntryState::default()),
                })
            }))
        };
        let entry = entries_lock(&self.inner);
        let (stale, fresh, retry_after, existing_pending) = {
            let state = entry
                .state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            (
                state.snapshot.clone(),
                state.fresh_until > now,
                state.retry_after > now,
                state.pending.clone(),
            )
        };
        if !force_refresh {
            if let Some(snapshot) = &stale {
                if fresh || retry_after {
                    return Ok(snapshot.clone());
                }
            }
        }
        let pending = match existing_pending {
            Some(pending) => pending,
            None => self.start_refresh(&entry, &url, authorization.clone()),
        };
        if force_refresh || stale.is_none() {
            return pending.wait().await;
        }
        let stale_snapshot = stale.expect("checked above");
        let refreshed = tokio::time::timeout(self.inner.stale_read_wait, pending.wait())
            .await
            .ok()
            .and_then(Result::ok);
        if let Some(snapshot) = refreshed {
            return Ok(snapshot);
        }
        let latest = entry
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .snapshot
            .clone();
        Ok(latest.unwrap_or(stale_snapshot))
    }

    fn start_refresh(
        &self,
        entry: &Arc<CacheEntry>,
        url: &str,
        authorization: Option<String>,
    ) -> Arc<PendingRefresh> {
        let pending = Arc::new(PendingRefresh::new());
        {
            let mut state = entry
                .state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if let Some(existing) = &state.pending {
                return Arc::clone(existing);
            }
            state.pending = Some(Arc::clone(&pending));
        }
        let inner = Arc::clone(&self.inner);
        let entry = Arc::clone(entry);
        let pending_task = Arc::clone(&pending);
        let url = url.to_owned();
        tokio::spawn(async move {
            let outcome = fetch_client_config(&inner, &url, authorization.as_deref()).await;
            {
                let mut state = entry
                    .state
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                match &outcome {
                    Ok(response) => {
                        state.snapshot = Some(response.snapshot.clone());
                        state.fresh_until = (inner.now)() + response.refresh_interval_ms;
                        state.retry_after = 0;
                        if state.failing {
                            state.failing = false;
                            tracing::info!(
                                target: "witcode.client_config",
                                refresh_interval_ms = response.refresh_interval_ms,
                                "public client config refresh recovered"
                            );
                        }
                    }
                    Err(error) => {
                        if state.snapshot.is_some() {
                            state.retry_after = (inner.now)() + inner.failure_retry_ms;
                        }
                        let has_snapshot = state.snapshot.is_some();
                        if state.failing {
                            tracing::debug!(
                                target: "witcode.client_config",
                                error = %error,
                                has_snapshot,
                                "public client config refresh still failing"
                            );
                        } else {
                            state.failing = true;
                            tracing::warn!(
                                target: "witcode.client_config",
                                error = %error,
                                has_snapshot,
                                "public client config refresh failed; keeping stale snapshot when available"
                            );
                        }
                    }
                }
                let final_snapshot_state = match &outcome {
                    Ok(response) => Ok(response.snapshot.clone()),
                    Err(error) => Err(error.clone()),
                };
                // Clear pending before waking waiters so a subsequent call can
                // start a fresh refresh.
                state.pending = None;
                drop(state);
                pending_task.complete(final_snapshot_state);
            }
        });
        pending
    }
}

async fn fetch_client_config(
    inner: &Inner,
    url: &str,
    authorization: Option<&str>,
) -> ServiceResult<ClientConfigResponse> {
    let mut headers: Vec<(String, String)> =
        vec![("Accept".to_owned(), "application/json".to_owned())];
    if let Some(auth) = authorization {
        headers.push(("Authorization".to_owned(), auth.to_owned()));
    }
    let http = slot_client(&inner.http)?;
    let request = http
        .get(url)
        .timeout(inner.request_timeout)
        .headers(headers_to_map(&headers));
    let response = tokio::time::timeout(inner.request_timeout, async { request.send().await })
        .await
        .map_err(|_| ServiceError::new("Public client config request timed out"))?
        .map_err(|error| {
            if error.is_timeout() {
                ServiceError::new("Public client config request timed out")
            } else {
                ServiceError::new(error.to_string())
            }
        })?;
    let final_url = response.url().to_string();
    let status = response.status();
    if final_url != url {
        return Err(ServiceError::new(
            "Public client config request context changed",
        ));
    }
    if !status.is_success() {
        return Err(ServiceError::new(format!(
            "Public client config HTTP {}",
            status.as_u16()
        )));
    }
    let text = response.text().await.map_err(|error| {
        if error.is_timeout() {
            ServiceError::new("Public client config request timed out")
        } else {
            ServiceError::new(error.to_string())
        }
    })?;
    let payload: Json = serde_json::from_str(&text)
        .map_err(|_| ServiceError::new("Invalid public client config response"))?;
    parse_client_config_response(&payload)
}

fn headers_to_map(headers: &[(String, String)]) -> reqwest::header::HeaderMap {
    let mut map = reqwest::header::HeaderMap::new();
    for (name, value) in headers {
        if let (Ok(name), Ok(value)) = (
            reqwest::header::HeaderName::from_bytes(name.as_bytes()),
            reqwest::header::HeaderValue::from_str(value),
        ) {
            map.insert(name, value);
        }
    }
    map
}

pub fn to_bearer_authorization(token: &str) -> Option<String> {
    let value = token.trim();
    if value.is_empty() {
        return None;
    }
    if value.bytes().all(|byte| (0x21..=0x7e).contains(&byte)) {
        Some(format!("Bearer {value}"))
    } else {
        None
    }
}

pub fn resolve_client_config_refresh_interval_ms(configs: Option<&Json>) -> i64 {
    let seconds = configs
        .and_then(Json::as_object)
        .and_then(|object| object.get("clientConfigRefreshIntervalSeconds"))
        .and_then(Json::as_f64)
        .filter(|value| value.is_finite() && *value > 0.0)
        .map(|value| {
            let floored = value.floor() as i64;
            floored.clamp(MIN_REFRESH_SECONDS, MAX_REFRESH_SECONDS)
        })
        .unwrap_or(DEFAULT_REFRESH_SECONDS);
    seconds * 1000
}

fn parse_plugin_store_order(value: Option<&Json>) -> Option<Json> {
    let object = value?.as_object()?;
    let parse_order_list = |value: &Json| -> Option<Vec<Json>> {
        let array = value.as_array()?;
        let mut seen = std::collections::HashSet::new();
        let mut items = Vec::new();
        for item in array {
            let text = item.as_str()?.trim();
            if text.is_empty() {
                return None;
            }
            if seen.insert(text.to_owned()) {
                items.push(Json::String(text.to_owned()));
            }
        }
        Some(items)
    };
    let parse_mode = |value: &Json| -> Option<Map<String, Json>> {
        let mode = value.as_object()?;
        let mut output = Map::new();
        if let Some(category_order) = mode.get("categoryOrder") {
            let list = parse_order_list(category_order)?;
            output.insert("categoryOrder".to_owned(), Json::Array(list));
        }
        if let Some(plugin_order) = mode.get("pluginOrder") {
            let entries = plugin_order.as_object()?;
            let mut map = Map::new();
            for (key, value) in entries {
                let list = parse_order_list(value)?;
                map.insert(key.clone(), Json::Array(list));
            }
            output.insert("pluginOrder".to_owned(), Json::Object(map));
        }
        Some(output)
    };
    let mut result = Map::new();
    for mode_key in ["code", "work"] {
        if let Some(mode_value) = object.get(mode_key) {
            if let Some(parsed) = parse_mode(mode_value) {
                result.insert(mode_key.to_owned(), Json::Object(parsed));
            }
        }
    }
    Some(Json::Object(result))
}

fn parse_ui_plugin_recommendations(value: Option<&Json>) -> Vec<(String, String)> {
    let Some(array) = value.and_then(Json::as_array) else {
        return Vec::new();
    };
    let mut output = Vec::with_capacity(array.len());
    for item in array {
        let Some(object) = item.as_object() else {
            return Vec::new();
        };
        let plugin_id = object
            .get("pluginId")
            .and_then(Json::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty());
        let surface_id = object
            .get("surfaceId")
            .and_then(Json::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty());
        let (Some(plugin_id), Some(surface_id)) = (plugin_id, surface_id) else {
            return Vec::new();
        };
        output.push((plugin_id.to_owned(), surface_id.to_owned()));
    }
    output
}

fn parse_draft_model_migration_notice(value: Option<&Json>) -> Option<Json> {
    let object = value?.as_object()?;
    let mut output = Map::new();
    for (locale, text) in object {
        if !valid_notice_locale(locale) {
            continue;
        }
        let Some(text) = text.as_str() else {
            continue;
        };
        let trimmed = text.trim();
        if trimmed.is_empty() || trimmed.chars().count() > 256 {
            continue;
        }
        if trimmed
            .chars()
            .any(|character| matches!(character, '\r' | '\n' | '\u{2028}' | '\u{2029}'))
        {
            continue;
        }
        output.insert(locale.clone(), Json::String(trimmed.to_owned()));
    }
    if output.is_empty() {
        None
    } else {
        Some(Json::Object(output))
    }
}

fn valid_notice_locale(locale: &str) -> bool {
    let mut parts = locale.split('-');
    let Some(first) = parts.next() else {
        return false;
    };
    if !(2..=3).contains(&first.len()) || !first.bytes().all(|byte| byte.is_ascii_alphabetic()) {
        return false;
    }
    for part in parts {
        if part.is_empty() || part.len() > 8 {
            return false;
        }
        if !part.bytes().all(|byte| byte.is_ascii_alphanumeric()) {
            return false;
        }
    }
    true
}

fn valid_non_empty_string(value: Option<&Json>) -> Option<String> {
    value
        .and_then(Json::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(ToOwned::to_owned)
}

fn parse_draft_model_migration(value: Option<&Json>) -> Option<Json> {
    let object = value?.as_object()?;
    let revision_number = object.get("revision")?.as_f64()?;
    if !revision_number.is_finite()
        || revision_number.fract() != 0.0
        || revision_number <= 0.0
        || revision_number > 9_007_199_254_740_991.0
    {
        return None;
    }
    let revision = revision_number as i64;
    let target_model_id = valid_non_empty_string(object.get("targetModelId"))?;
    let mut parsed = Map::new();
    parsed.insert("revision".to_owned(), Json::Number(revision.into()));
    parsed.insert("targetModelId".to_owned(), Json::String(target_model_id));
    if let Some(source_value) = object.get("sourceModelIds") {
        let array = source_value.as_array()?;
        if array.is_empty() {
            return None;
        }
        let mut source_ids = Vec::with_capacity(array.len());
        for item in array {
            let id = item
                .as_str()
                .map(str::trim)
                .filter(|value| !value.is_empty())?;
            source_ids.push(Json::String(id.to_owned()));
        }
        parsed.insert("sourceModelIds".to_owned(), Json::Array(source_ids));
    }
    if let Some(notice) = parse_draft_model_migration_notice(object.get("notice")) {
        parsed.insert("notice".to_owned(), notice);
    }
    Some(Json::Object(parsed))
}

fn parse_zsrc_url(value: Option<&Json>) -> Option<String> {
    let object = value?.as_object()?;
    let url = valid_non_empty_string(object.get("url"))?;
    let lower = url.to_ascii_lowercase();
    if !lower.starts_with("http://") && !lower.starts_with("https://") {
        return None;
    }
    url::Url::parse(&url).ok()?;
    Some(url)
}

/// Port of upstream `parseClientConfigResponse`.
pub fn parse_client_config_response(payload: &Json) -> ServiceResult<ClientConfigResponse> {
    let Some(envelope) = payload.as_object() else {
        return Err(ServiceError::new("Invalid public client config response"));
    };
    let code = envelope.get("code").and_then(Json::as_f64);
    if code != Some(0.0) || !matches!(envelope.get("code"), Some(Json::Number(_))) {
        return Err(ServiceError::new("Invalid public client config response"));
    }
    let configs: Option<&Json> = match envelope.get("data") {
        None | Some(Json::Null) => None,
        Some(Json::Object(data)) => match data.get("configs") {
            None | Some(Json::Null) => None,
            Some(configs @ Json::Object(_)) => Some(configs),
            Some(_) => return Err(ServiceError::new("Invalid public client config response")),
        },
        Some(_) => return Err(ServiceError::new("Invalid public client config response")),
    };
    let configs_object = configs.and_then(Json::as_object);
    let get = |key: &str| configs_object.and_then(|object| object.get(key));

    let plugin_store_order = parse_plugin_store_order(get("pluginStoreOrder"));
    let ui_plugin_recommendations = parse_ui_plugin_recommendations(get("uiPluginRecommendations"));
    let zsrc_url = parse_zsrc_url(get("zsrc"));
    let draft_model_migration = parse_draft_model_migration(get("draftModelMigration"));
    let booster = get("codingPlanBoosterPack")
        .and_then(Json::as_object)
        .map(|object| {
            let is_true = |key: &str| object.get(key) == Some(&Json::Bool(true));
            (is_true("bigmodel"), is_true("zai"), is_true("zai_cn"))
        })
        .unwrap_or((false, false, false));
    let mut coding_plan_booster_pack = BTreeMap::new();
    coding_plan_booster_pack.insert("bigmodel", booster.0);
    coding_plan_booster_pack.insert("zai", booster.1);
    coding_plan_booster_pack.insert("zai_cn", booster.2);

    Ok(ClientConfigResponse {
        snapshot: ClientConfigSnapshot {
            plugin_store_order,
            zsrc_url,
            ui_plugin_recommendations,
            draft_model_migration,
            coding_plan_booster_pack,
        },
        refresh_interval_ms: resolve_client_config_refresh_interval_ms(configs),
    })
}

pub fn parse_client_config_snapshot(payload: &Json) -> ServiceResult<ClientConfigSnapshot> {
    Ok(parse_client_config_response(payload)?.snapshot)
}

// ── Channel adapter ──────────────────────────────────────────────────────────

pub struct ClientConfigChannel {
    service: Arc<ClientConfigService>,
}

impl ClientConfigChannel {
    pub fn new(service: Arc<ClientConfigService>) -> Self {
        Self { service }
    }

    async fn dispatch(&self, command: &str, arg: &Value) -> Result<Value, Error> {
        let args = args_from_value(arg);
        match command {
            "getSnapshot" => {
                let force_refresh = match args.first() {
                    None | Some(Value::Undefined) | Some(Value::Null) => false,
                    Some(value) => match value {
                        Value::Object(_) => {
                            let json = crate::wire::value_to_json(value);
                            match json.get("forceRefresh") {
                                None | Some(Json::Null) => false,
                                Some(Json::Bool(flag)) => *flag,
                                Some(other) => {
                                    return Err(Error::new(format!(
                                    "Invalid options.forceRefresh: expected boolean, received {}",
                                    crate::wire::json_type_name(other)
                                )))
                                }
                            }
                        }
                        other => {
                            return Err(Error::new(format!(
                                "Invalid options: expected object, received {}",
                                crate::wire::json_type_name(&crate::wire::value_to_json(other))
                            )))
                        }
                    },
                };
                let snapshot = self
                    .service
                    .get_snapshot(force_refresh)
                    .await
                    .map_err(crate::wire::service_error_to_rpc)?;
                Ok(json_to_value(snapshot.to_json()))
            }
            other => Err(method_not_found(other)),
        }
    }
}

impl<C: Send + Sync + 'static> ServerChannel<C> for ClientConfigChannel {
    fn call<'a>(
        &'a self,
        _ctx: Arc<C>,
        command: &'a str,
        arg: Value,
        _cancellation_token: CancellationToken,
    ) -> BoxFuture<'a, Result<Value, Error>> {
        Box::pin(async move { self.dispatch(command, &arg).await })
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

pub fn register_client_config_channel<C: Send + Sync + 'static>(
    server: &ChannelServer<C>,
    service: Arc<ClientConfigService>,
) {
    server.register_channel(CLIENT_CONFIG, Arc::new(ClientConfigChannel::new(service)));
}

#[allow(dead_code)]
fn _ensure_paths_used(_paths: &WitcodePaths) {}
