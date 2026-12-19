//! Native port of the WitCode `usage-stats` channel service.
//!
//! Covers all 10 contract methods. Local `getAppUsageSnapshot` reads the
//! session SQLite database; Coding Plan/entitlement methods talk to the
//! configured WitCode/BigModel endpoints with OAuth credential material and the
//! project access token client.

pub mod app_usage;
pub mod monitor;
pub(crate) mod numbers;
pub(crate) mod oauth;
pub(crate) mod project_token;
pub(crate) mod provider;

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use reqwest::Client;
use serde_json::Value as Json;
use witcode_rpc::{
    BoxFuture, CancellationToken, ChannelServer, Error, EventListener, ServerChannel, Subscription,
    Value,
};
use witcode_shared::channels::service_channels::USAGE_STATS;
use witcode_storage::paths::{WitcodeEnv, WitcodePaths};

use crate::credentials::{create_store, CredentialAccess, StoreCredentialAccess};
use crate::error::{ServiceError, ServiceResult};
use crate::http::default_http_client_slot;
use crate::settings::{load_settings_snapshot, now_ms, SettingsSnapshot};
use crate::wire::{
    args_from_value, event_not_found, json_to_value, method_not_found, optional_arg, required_arg,
    service_error_to_rpc, value_to_json,
};

use self::app_usage::load_app_usage_snapshot;
use self::numbers::js_num;
use self::oauth::{is_coding_plan_provider_id, parse_account_access, AccountAccess};
use self::provider::{ProviderOptions, UsageStatsProvider};

const DEFAULT_REGULAR_TPS_CACHE_MS: i64 = 5 * 60_000;

/// Parsed request shared by the usage-stats provider methods.
#[derive(Debug, Clone)]
pub struct UsageRequest {
    pub preferred_provider_id: Option<String>,
    pub preferred_provider_id_raw: Json,
    pub account_access: Option<AccountAccess>,
    pub account_access_raw: Json,
    pub require_preferred_provider: bool,
    pub allow_env_api_key: Option<bool>,
    pub time_zone: Option<String>,
    pub range: String,
    pub custom_start_date: Option<Json>,
    pub custom_end_date: Option<Json>,
    pub idempotency_key: Option<String>,
    pub reset_type: Option<String>,
    pub invalidate_balance_cache: bool,
}

impl Default for UsageRequest {
    fn default() -> Self {
        Self {
            preferred_provider_id: None,
            preferred_provider_id_raw: Json::Null,
            account_access: None,
            account_access_raw: Json::Null,
            require_preferred_provider: false,
            allow_env_api_key: None,
            time_zone: None,
            range: "all".to_owned(),
            custom_start_date: None,
            custom_end_date: None,
            idempotency_key: None,
            reset_type: None,
            invalidate_balance_cache: false,
        }
    }
}

fn invalid_property(path: &str, expected: &str, value: &Json) -> Error {
    Error::new(format!(
        "Invalid {path}: expected {expected}, received {}",
        crate::wire::json_type_name(value)
    ))
}

fn optional_string_property(
    object: &serde_json::Map<String, Json>,
    key: &str,
) -> Result<Option<String>, Error> {
    match object.get(key) {
        None | Some(Json::Null) => Ok(None),
        Some(Json::String(text)) => Ok(Some(text.clone())),
        Some(other) => Err(invalid_property(key, "string", other)),
    }
}

fn optional_bool_property(
    object: &serde_json::Map<String, Json>,
    key: &str,
) -> Result<Option<bool>, Error> {
    match object.get(key) {
        None | Some(Json::Null) => Ok(None),
        Some(Json::Bool(flag)) => Ok(Some(*flag)),
        Some(other) => Err(invalid_property(key, "boolean", other)),
    }
}

impl UsageRequest {
    #[allow(clippy::field_reassign_with_default)]
    pub(crate) fn from_value(value: Option<&Value>) -> Result<Self, Error> {
        let Some(value) = value else {
            return Ok(Self::default());
        };
        if matches!(value, Value::Undefined | Value::Null) {
            return Ok(Self::default());
        }
        let json = value_to_json(value);
        let Some(object) = json.as_object() else {
            return Err(Error::new(format!(
                "Invalid request: expected object, received {}",
                crate::wire::json_type_name(&json)
            )));
        };
        let mut request = Self::default();
        request.preferred_provider_id = optional_string_property(object, "preferredProviderId")?;
        request.preferred_provider_id_raw = object
            .get("preferredProviderId")
            .cloned()
            .unwrap_or(Json::Null);
        request.require_preferred_provider =
            optional_bool_property(object, "requirePreferredProvider")?.unwrap_or(false);
        request.allow_env_api_key = optional_bool_property(object, "allowEnvApiKey")?;
        request.time_zone = optional_string_property(object, "timeZone")?;
        if let Some(range) = optional_string_property(object, "range")? {
            request.range = range;
        }
        request.custom_start_date = object.get("customStartDate").cloned();
        request.custom_end_date = object.get("customEndDate").cloned();
        request.idempotency_key = optional_string_property(object, "idempotencyKey")?;
        request.reset_type = optional_string_property(object, "resetType")?;
        request.invalidate_balance_cache =
            optional_bool_property(object, "invalidateBalanceCache")?.unwrap_or(false);
        if let Some(account_access) = object.get("accountAccess") {
            if !account_access.is_null() {
                request.account_access_raw = account_access.clone();
                let parsed = parse_account_access(account_access).map_err(service_error_to_rpc)?;
                request.account_access = Some(parsed);
            }
        }
        Ok(request)
    }
}

/// Options for constructing a [`UsageStatsService`].
pub struct UsageStatsServiceOptions {
    pub paths: WitcodePaths,
    pub env: Option<WitcodeEnv>,
    pub http: Option<Client>,
    pub credentials: Option<Arc<dyn CredentialAccess>>,
    pub settings_loader: Option<Arc<dyn Fn() -> SettingsSnapshot + Send + Sync>>,
    pub now: Option<Arc<dyn Fn() -> i64 + Send + Sync>>,
    pub regular_tps_cache_ttl: Duration,
}

impl UsageStatsServiceOptions {
    pub fn new(paths: WitcodePaths) -> Self {
        Self {
            paths,
            env: None,
            http: None,
            credentials: None,
            settings_loader: None,
            now: None,
            regular_tps_cache_ttl: Duration::from_millis(DEFAULT_REGULAR_TPS_CACHE_MS as u64),
        }
    }

    pub fn with_env(mut self, env: WitcodeEnv) -> Self {
        self.env = Some(env);
        self
    }

    pub fn with_http_client(mut self, http: Client) -> Self {
        self.http = Some(http);
        self
    }

    pub fn with_credentials(mut self, credentials: Arc<dyn CredentialAccess>) -> Self {
        self.credentials = Some(credentials);
        self
    }

    pub fn with_settings_loader(
        mut self,
        loader: Arc<dyn Fn() -> SettingsSnapshot + Send + Sync>,
    ) -> Self {
        self.settings_loader = Some(loader);
        self
    }

    pub fn with_now(mut self, now: Arc<dyn Fn() -> i64 + Send + Sync>) -> Self {
        self.now = Some(now);
        self
    }

    pub fn with_regular_tps_cache_ttl(mut self, ttl: Duration) -> Self {
        self.regular_tps_cache_ttl = ttl;
        self
    }
}

struct UnavailableCredentialAccess {
    message: String,
}

impl CredentialAccess for UnavailableCredentialAccess {
    fn load(&self, _key: &str) -> ServiceResult<Option<String>> {
        Err(ServiceError::new(self.message.clone()))
    }

    fn save(&self, _key: &str, _value: &str) -> ServiceResult<()> {
        Err(ServiceError::new(self.message.clone()))
    }

    fn delete(&self, _key: &str) -> ServiceResult<()> {
        Err(ServiceError::new(self.message.clone()))
    }

    fn save_if_absent(&self, _key: &str, _value: &str) -> ServiceResult<String> {
        Err(ServiceError::new(self.message.clone()))
    }

    fn delete_if_value(&self, _key: &str, _expected: &str) -> ServiceResult<bool> {
        Err(ServiceError::new(self.message.clone()))
    }
}

struct TpsCacheEntry {
    expires_at: i64,
    value: Option<f64>,
}

pub struct UsageStatsService {
    paths: WitcodePaths,
    provider: UsageStatsProvider,
    now: Arc<dyn Fn() -> i64 + Send + Sync>,
    tps_cache: Mutex<HashMap<String, TpsCacheEntry>>,
    tps_gates: Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>,
    tps_cache_ttl_ms: i64,
}

impl UsageStatsService {
    pub fn new(options: UsageStatsServiceOptions) -> Self {
        let paths = options.paths;
        let env = options.env.unwrap_or_else(|| paths.env().clone());
        let http = default_http_client_slot(options.http, &paths);
        let credentials: Arc<dyn CredentialAccess> = match options.credentials {
            Some(credentials) => credentials,
            None => match create_store(&paths) {
                Ok(store) => Arc::new(StoreCredentialAccess::new(store)),
                Err(error) => Arc::new(UnavailableCredentialAccess {
                    message: error.message,
                }),
            },
        };
        let paths_for_settings = paths.clone();
        let settings_loader = options
            .settings_loader
            .unwrap_or_else(|| Arc::new(move || load_settings_snapshot(&paths_for_settings)));
        let now: Arc<dyn Fn() -> i64 + Send + Sync> =
            options.now.unwrap_or_else(|| Arc::new(now_ms));
        let provider_options = ProviderOptions {
            paths: paths.clone(),
            env,
            http,
            settings_loader,
            now: Arc::clone(&now),
        };
        let provider = UsageStatsProvider::new(provider_options, credentials);
        let tps_cache_ttl_ms = options.regular_tps_cache_ttl.as_millis() as i64;
        Self {
            paths,
            provider,
            now,
            tps_cache: Mutex::new(HashMap::new()),
            tps_gates: Mutex::new(HashMap::new()),
            tps_cache_ttl_ms,
        }
    }

    pub fn paths(&self) -> &WitcodePaths {
        &self.paths
    }

    /// `getAppUsageSnapshot(request)` reading the local agent database.
    pub async fn get_app_usage_snapshot(&self, request: &UsageRequest) -> ServiceResult<Json> {
        let now = (self.now)();
        let db_path = self.paths.session_db_path();
        load_app_usage_snapshot(&db_path, &request.range, request.time_zone.as_deref(), now)
    }

    pub async fn get_coding_plan_credits(&self, request: &UsageRequest) -> ServiceResult<Json> {
        self.provider.get_coding_plan_credits(request).await
    }

    pub async fn get_snapshot(&self, request: &UsageRequest) -> ServiceResult<Json> {
        self.provider.get_usage_stats_snapshot(request).await
    }

    pub async fn get_entitlement_snapshot(&self, request: &UsageRequest) -> ServiceResult<Json> {
        self.provider.get_snapshot_for_request(request).await
    }

    pub async fn get_coding_plan_usage_snapshot(
        &self,
        request: &UsageRequest,
    ) -> ServiceResult<Json> {
        self.ensure_coding_plan_provider(request)?;
        self.provider.get_coding_plan_usage_snapshot(request).await
    }

    fn ensure_coding_plan_provider(&self, request: &UsageRequest) -> ServiceResult<()> {
        let provider_id = request.preferred_provider_id.as_deref().unwrap_or("");
        if provider_id.is_empty() || !is_coding_plan_provider_id(provider_id) {
            return Err(ServiceError::new("no_bigmodel_api_key"));
        }
        Ok(())
    }

    fn regular_tps_cache_key(request: &UsageRequest) -> String {
        let array = Json::Array(vec![
            request.preferred_provider_id_raw.clone(),
            request.account_access_raw.clone(),
            request
                .time_zone
                .clone()
                .map(Json::String)
                .unwrap_or(Json::Null),
        ]);
        serde_json::to_string(&array).unwrap_or_default()
    }

    fn tps_gate(&self, key: &str) -> Arc<tokio::sync::Mutex<()>> {
        let mut gates = self
            .tps_gates
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        gates
            .entry(key.to_owned())
            .or_insert_with(|| Arc::new(tokio::sync::Mutex::new(())))
            .clone()
    }

    fn cached_tps(&self, key: &str, now: i64) -> Option<Option<f64>> {
        let cache = self
            .tps_cache
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        cache.get(key).and_then(|entry| {
            if entry.expires_at > now {
                Some(entry.value)
            } else {
                None
            }
        })
    }

    pub async fn get_coding_plan_regular_tps(
        &self,
        request: &UsageRequest,
    ) -> ServiceResult<Option<f64>> {
        self.ensure_coding_plan_provider(request)?;
        let key = Self::regular_tps_cache_key(request);
        let now = (self.now)();
        if let Some(value) = self.cached_tps(&key, now) {
            return Ok(value);
        }
        let gate = self.tps_gate(&key);
        let _guard = gate.lock().await;
        let now = (self.now)();
        if let Some(value) = self.cached_tps(&key, now) {
            return Ok(value);
        }
        let value = self.provider.get_coding_plan_regular_tps(request).await?;
        {
            let mut cache = self
                .tps_cache
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            cache.insert(
                key,
                TpsCacheEntry {
                    expires_at: now + self.tps_cache_ttl_ms,
                    value,
                },
            );
        }
        Ok(value)
    }

    pub async fn get_coding_plan_reset_status(
        &self,
        request: &UsageRequest,
    ) -> ServiceResult<Json> {
        self.ensure_coding_plan_provider(request)?;
        self.provider.get_coding_plan_reset_status(request).await
    }

    pub async fn use_coding_plan_reset(&self, request: &UsageRequest) -> ServiceResult<Json> {
        self.ensure_coding_plan_provider(request)?;
        self.provider.use_coding_plan_reset(request).await
    }

    pub async fn request_coding_plan_reset_opportunity(
        &self,
        request: &UsageRequest,
    ) -> ServiceResult<Json> {
        self.ensure_coding_plan_provider(request)?;
        self.provider
            .request_coding_plan_reset_opportunity(request)
            .await
    }

    pub async fn mark_coding_plan_reset_history_read(
        &self,
        request: &UsageRequest,
    ) -> ServiceResult<()> {
        self.ensure_coding_plan_provider(request)?;
        self.provider
            .mark_coding_plan_reset_history_read(request)
            .await
    }
}

// ── Channel adapter ─────────────────────────────────────────────────────────

pub struct UsageStatsChannel {
    service: Arc<UsageStatsService>,
}

impl UsageStatsChannel {
    pub fn new(service: Arc<UsageStatsService>) -> Self {
        Self { service }
    }

    fn parse_request(&self, arg: &Value, required: bool) -> Result<UsageRequest, Error> {
        let args = args_from_value(arg);
        let value = if required {
            Some(required_arg(&args, 0, "request")?)
        } else {
            optional_arg(&args, 0)
        };
        UsageRequest::from_value(value)
    }

    async fn dispatch(&self, command: &str, arg: &Value) -> Result<Value, Error> {
        match command {
            "getAppUsageSnapshot" => {
                let request = self.parse_request(arg, true)?;
                let snapshot = self
                    .service
                    .get_app_usage_snapshot(&request)
                    .await
                    .map_err(service_error_to_rpc)?;
                Ok(json_to_value(snapshot))
            }
            "getCodingPlanCredits" => {
                let request = self.parse_request(arg, true)?;
                let snapshot = self
                    .service
                    .get_coding_plan_credits(&request)
                    .await
                    .map_err(service_error_to_rpc)?;
                Ok(json_to_value(snapshot))
            }
            "getCodingPlanRegularTps" => {
                let request = self.parse_request(arg, true)?;
                let value = self
                    .service
                    .get_coding_plan_regular_tps(&request)
                    .await
                    .map_err(service_error_to_rpc)?;
                Ok(match value {
                    Some(value) => json_to_value(js_num(value)),
                    None => Value::Undefined,
                })
            }
            "getCodingPlanResetStatus" => {
                let request = self.parse_request(arg, true)?;
                let snapshot = self
                    .service
                    .get_coding_plan_reset_status(&request)
                    .await
                    .map_err(service_error_to_rpc)?;
                Ok(json_to_value(snapshot))
            }
            "getCodingPlanUsageSnapshot" => {
                let request = self.parse_request(arg, true)?;
                let snapshot = self
                    .service
                    .get_coding_plan_usage_snapshot(&request)
                    .await
                    .map_err(service_error_to_rpc)?;
                Ok(json_to_value(snapshot))
            }
            "getEntitlementSnapshot" => {
                let request = self.parse_request(arg, false)?;
                let snapshot = self
                    .service
                    .get_entitlement_snapshot(&request)
                    .await
                    .map_err(service_error_to_rpc)?;
                Ok(json_to_value(snapshot))
            }
            "getSnapshot" => {
                let request = self.parse_request(arg, true)?;
                let snapshot = self
                    .service
                    .get_snapshot(&request)
                    .await
                    .map_err(service_error_to_rpc)?;
                Ok(json_to_value(snapshot))
            }
            "markCodingPlanResetHistoryRead" => {
                let request = self.parse_request(arg, true)?;
                self.service
                    .mark_coding_plan_reset_history_read(&request)
                    .await
                    .map_err(service_error_to_rpc)?;
                Ok(Value::Undefined)
            }
            "requestCodingPlanResetOpportunity" => {
                let request = self.parse_request(arg, true)?;
                let result = self
                    .service
                    .request_coding_plan_reset_opportunity(&request)
                    .await
                    .map_err(service_error_to_rpc)?;
                Ok(json_to_value(result))
            }
            "useCodingPlanReset" => {
                let request = self.parse_request(arg, true)?;
                let result = self
                    .service
                    .use_coding_plan_reset(&request)
                    .await
                    .map_err(service_error_to_rpc)?;
                Ok(json_to_value(result))
            }
            other => Err(method_not_found(other)),
        }
    }
}

impl<C: Send + Sync + 'static> ServerChannel<C> for UsageStatsChannel {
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

pub fn register_usage_stats_channel<C: Send + Sync + 'static>(
    server: &ChannelServer<C>,
    service: Arc<UsageStatsService>,
) {
    server.register_channel(USAGE_STATS, Arc::new(UsageStatsChannel::new(service)));
}
