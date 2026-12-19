//! `OAuthService` port of `oauthService.ts`.
//!
//! The service keeps an injectable HTTP client, credential access, clock and
//! provider adapters so tests can run a real OAuth exchange against a local
//! mock HTTP server without touching the OS keyring or the network.

use std::collections::BTreeMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use reqwest::{Client, Method};
use serde_json::{json, Value as Json};
use uuid::Uuid;
use witcode_rpc::{EventListener, Subscription};
use witcode_storage::paths::{WitcodeEnv, WitcodePaths};

use crate::credential::{create_store_access, CredentialAccess};
use crate::endpoints::{build_desktop_oauth_redirect_uri, build_witcode_api_url, is_loopback_host};
use crate::error::{ServiceError, ServiceResult};
use crate::http::{
    default_http_client_slot, read_api_json, slot_client, HttpClientSlot, DEFAULT_OAUTH_TIMEOUT,
};
use crate::jwt::{resolve_jwt_expiration, JwtExpiration};
use crate::oauth::providers::{
    build_builtin_providers_with_client, OAuthProviderAdapter, OAuthProviderContext,
};
use crate::oauth::repo::{OAuthCredentialRepo, OAuthSessionSnapshot};
use crate::oauth::types::{
    access_token_key, attribution_callback_result, duplicate_callback_result,
    is_builtin_oauth_provider, is_zai_oauth_provider, merge_oauth_display_profile,
    read_linked_bigmodel, session_callback_result, with_provider_profile_schema,
    OAuthAccountAvailability, OAuthLoginAttribution, OAuthProviderMeta, OAuthStartResponse,
    OAuthTokenSet, OAuthUserProfile, OAuthWebsiteSession, BIGMODEL_PROVIDER_ID,
    WITCODE_JWT_TOKEN_KEY, ZAI_CN_PROVIDER_ID, ZAI_PROVIDER_ID,
};

const OAUTH_TIMEOUT_MS: i64 = 5 * 60 * 1000;
const OAUTH_PROFILE_TIMEOUT: Duration = Duration::from_secs(10);
const COMPLETED_POLLING_STATE_GRACE_MS: i64 = 30 * 1000;
const BIGMODEL_PROFILE_SCHEMA_VERSION: i64 = 2;
const BIGMODEL_PROFILE_MIGRATION_RETRY_DELAY_MS: i64 = 60 * 60 * 1000;

pub trait OAuthClock: Send + Sync {
    fn now_ms(&self) -> i64;
    fn monotonic_ms(&self) -> i64;
}

pub struct SystemClock {
    start: Instant,
}

impl Default for SystemClock {
    fn default() -> Self {
        Self::new()
    }
}

impl SystemClock {
    pub fn new() -> Self {
        Self {
            start: Instant::now(),
        }
    }
}

pub fn system_now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_millis() as i64)
        .unwrap_or(0)
}

impl OAuthClock for SystemClock {
    fn now_ms(&self) -> i64 {
        system_now_ms()
    }

    fn monotonic_ms(&self) -> i64 {
        self.start.elapsed().as_millis() as i64
    }
}

pub type LogoutFuture<'a> = Pin<Box<dyn Future<Output = ServiceResult<()>> + Send + 'a>>;

/// Optional host hook notified after a provider session is cleared. It is
/// invoked in addition to `onDidChangeSession` and mirrors upstream
/// `onProviderLogout`.
pub trait OAuthProviderLogoutHandler: Send + Sync {
    fn on_provider_logout<'a>(
        &'a self,
        provider: &'a str,
        account_identity: Option<&'a str>,
    ) -> LogoutFuture<'a>;
}

/// Injectable options for [`OAuthService`].
#[derive(Default)]
pub struct OAuthServiceOptions {
    pub paths: Option<WitcodePaths>,
    pub credentials: Option<Arc<dyn CredentialAccess>>,
    pub http_client: Option<Client>,
    pub clock: Option<Arc<dyn OAuthClock>>,
    pub adapters: Vec<Arc<dyn OAuthProviderAdapter>>,
    pub on_provider_logout: Option<Arc<dyn OAuthProviderLogoutHandler>>,
}

impl OAuthServiceOptions {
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

    pub fn adapter(mut self, adapter: Arc<dyn OAuthProviderAdapter>) -> Self {
        self.adapters.push(adapter);
        self
    }

    pub fn on_provider_logout(mut self, handler: Arc<dyn OAuthProviderLogoutHandler>) -> Self {
        self.on_provider_logout = Some(handler);
        self
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PendingPhase {
    AwaitingAttributionOrCode,
    AwaitingCodeAfterAttribution,
}

#[derive(Debug, Clone)]
struct PendingPolling {
    next_poll_at: i64,
    poll_interval_ms: i64,
    poll_token: String,
    poll_url: String,
    expires_at_monotonic: i64,
}

#[derive(Debug, Clone)]
struct PendingState {
    instance_id: u64,
    state: String,
    provider: String,
    expected_session: OAuthSessionSnapshot,
    phase: PendingPhase,
    expires_at_ms: i64,
    flow_start_generation: u64,
    redirect_uri: Option<String>,
    polling: Option<PendingPolling>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct CompletedPollingState {
    state: String,
    generation: u64,
    expires_at_ms: i64,
    provider: String,
}

#[derive(Default)]
struct OAuthRuntimeState {
    pending: Option<PendingState>,
    flow_start_generation: u64,
    flow_start_provider: Option<String>,
    flow_sequence: u64,
    completed_polling: Option<CompletedPollingState>,
    expired_polling_generation: Option<u64>,
    session_generation: u64,
}

struct OAuthInner {
    paths: WitcodePaths,
    env: WitcodeEnv,
    http_client: HttpClientSlot,
    clock: Arc<dyn OAuthClock>,
    credential_override: Option<Arc<dyn CredentialAccess>>,
    lazy_credentials: Mutex<Option<Arc<dyn CredentialAccess>>>,
    adapters: BTreeMap<String, Arc<dyn OAuthProviderAdapter>>,
    on_provider_logout: Option<Arc<dyn OAuthProviderLogoutHandler>>,
    runtime: Mutex<OAuthRuntimeState>,
    session_mutation: tokio::sync::Mutex<()>,
    listeners: Mutex<Vec<(u64, EventListener)>>,
    next_listener_id: AtomicU64,
}

#[derive(Clone)]
pub struct OAuthService {
    inner: Arc<OAuthInner>,
}

#[derive(Debug, Clone, PartialEq)]
pub enum OAuthCachedSessionRestoreResult {
    SignedOut,
    Authenticated { user_info: Json },
    ReauthenticationRequired { reason: &'static str },
}

impl OAuthCachedSessionRestoreResult {
    pub fn to_json(&self) -> Json {
        match self {
            Self::SignedOut => json!({ "status": "signed-out" }),
            Self::Authenticated { user_info } => {
                json!({ "status": "authenticated", "userInfo": user_info })
            }
            Self::ReauthenticationRequired { reason } => {
                json!({ "status": "reauthentication-required", "reason": reason })
            }
        }
    }
}

/// Optional expected session identity for `refreshAccountProfile`.
#[derive(Debug, Clone, Default)]
pub struct OAuthExpectedAvailability {
    pub login_provider: Option<String>,
    pub user_id: Option<String>,
    pub session_revision: Option<String>,
}

impl OAuthExpectedAvailability {
    pub fn from_json(value: &Json) -> Self {
        let read = |key: &str| -> Option<String> {
            match value.get(key) {
                Some(Json::String(text)) => Some(text.clone()),
                Some(Json::Null) => None,
                _ => None,
            }
        };
        Self {
            login_provider: read("loginProvider"),
            user_id: read("userId"),
            session_revision: read("sessionRevision"),
        }
    }
}

fn lock_runtime(mutex: &Mutex<OAuthRuntimeState>) -> std::sync::MutexGuard<'_, OAuthRuntimeState> {
    mutex.lock().unwrap_or_else(|error| error.into_inner())
}

fn is_same_profile(left: &OAuthUserProfile, right: &OAuthUserProfile) -> bool {
    left.id == right.id
        && left.username == right.username
        && left.display_name == right.display_name
        && left.avatar_url == right.avatar_url
        && left.raw_profile == right.raw_profile
}

fn random_hex_32_bytes() -> String {
    format!("{}{}", Uuid::new_v4().simple(), Uuid::new_v4().simple())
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

fn set_query_param(url: &mut url::Url, key: &str, value: &str) {
    let mut pairs: Vec<(String, String)> = url.query_pairs().into_owned().collect();
    let mut replaced = false;
    let mut next = Vec::with_capacity(pairs.len() + 1);
    for (candidate, candidate_value) in pairs.drain(..) {
        if candidate == key {
            if !replaced {
                next.push((candidate, value.to_owned()));
                replaced = true;
            }
        } else {
            next.push((candidate, candidate_value));
        }
    }
    if !replaced {
        next.push((key.to_owned(), value.to_owned()));
    }
    url.query_pairs_mut().clear().extend_pairs(next);
}

fn query_trimmed(pairs: &[(String, String)], key: &str) -> Option<String> {
    pairs
        .iter()
        .find(|(candidate, _)| candidate == key)
        .map(|(_, value)| value.clone())
}

fn has_authorization_code(pairs: &[(String, String)]) -> bool {
    ["code", "authCode"].iter().any(|key| {
        pairs
            .iter()
            .any(|(candidate, value)| candidate == key && !value.is_empty())
    })
}

fn contains_word_status(message: &str, status: &str) -> bool {
    let lower = message.to_lowercase();
    let bytes = lower.as_bytes();
    let needle = status.as_bytes();
    if needle.is_empty() || bytes.len() < needle.len() {
        return false;
    }
    for index in 0..=bytes.len() - needle.len() {
        if &bytes[index..index + needle.len()] != needle {
            continue;
        }
        let before_ok =
            index == 0 || !(bytes[index - 1].is_ascii_alphanumeric() || bytes[index - 1] == b'_');
        let after_index = index + needle.len();
        let after_ok = after_index == bytes.len()
            || !(bytes[after_index].is_ascii_alphanumeric() || bytes[after_index] == b'_');
        if before_ok && after_ok {
            return true;
        }
    }
    false
}

fn is_unauthorized_error(error: &ServiceError) -> bool {
    let lower = error.message.to_lowercase();
    contains_word_status(&lower, "401")
        || contains_word_status(&lower, "403")
        || lower.contains("unauthorized")
        || lower.contains("forbidden")
}

fn migration_schema_version(profile: &OAuthUserProfile) -> Option<i64> {
    let raw = profile.raw_profile.as_ref()?.as_object()?;
    raw.get("witcodeProfileSchemaVersion")
        .and_then(Json::as_f64)
        .map(|value| value as i64)
}

fn migration_retry_after(profile: &OAuthUserProfile) -> Option<i64> {
    let raw = profile.raw_profile.as_ref()?.as_object()?;
    raw.get("witcodeProfileMigrationRetryAfter")
        .and_then(Json::as_f64)
        .map(|value| value as i64)
}

fn with_bigmodel_migration_retry_after(
    profile: &OAuthUserProfile,
    now_ms: i64,
) -> OAuthUserProfile {
    let mut raw = profile
        .raw_profile
        .clone()
        .filter(Json::is_object)
        .unwrap_or_else(|| json!({}));
    if let Some(object) = raw.as_object_mut() {
        object.insert(
            "witcodeProfileMigrationRetryAfter".to_owned(),
            json!(now_ms + BIGMODEL_PROFILE_MIGRATION_RETRY_DELAY_MS),
        );
    }
    OAuthUserProfile {
        raw_profile: Some(raw),
        ..profile.clone()
    }
}

fn json_finite_number(value: Option<&Json>) -> Option<f64> {
    value
        .and_then(Json::as_f64)
        .filter(|number| number.is_finite())
}

fn trimmed_json_string(value: Option<&Json>) -> Option<String> {
    value
        .and_then(Json::as_str)
        .map(str::trim)
        .filter(|text| !text.is_empty())
        .map(ToOwned::to_owned)
}

impl OAuthService {
    pub fn new(paths: WitcodePaths) -> Self {
        Self::with_options(OAuthServiceOptions::new().paths(paths))
    }

    pub fn with_options(options: OAuthServiceOptions) -> Self {
        let paths = options.paths.unwrap_or_else(|| {
            WitcodePaths::from_env().unwrap_or_else(|_| {
                WitcodePaths::with_base_dir(std::env::temp_dir().join("witcode-oauth"))
            })
        });
        let env = paths.env().clone();
        let http_client = default_http_client_slot(options.http_client, &paths);
        let mut adapters: BTreeMap<String, Arc<dyn OAuthProviderAdapter>> = BTreeMap::new();
        for adapter in build_builtin_providers_with_client(&env, http_client.clone()) {
            let id = adapter.meta().id;
            adapters.insert(id, adapter);
        }
        for adapter in options.adapters {
            let id = adapter.meta().id;
            adapters.insert(id, adapter);
        }
        Self {
            inner: Arc::new(OAuthInner {
                paths,
                env,
                http_client,
                clock: options
                    .clock
                    .unwrap_or_else(|| Arc::new(SystemClock::new())),
                credential_override: options.credentials,
                lazy_credentials: Mutex::new(None),
                adapters,
                on_provider_logout: options.on_provider_logout,
                runtime: Mutex::new(OAuthRuntimeState::default()),
                session_mutation: tokio::sync::Mutex::new(()),
                listeners: Mutex::new(Vec::new()),
                next_listener_id: AtomicU64::new(1),
            }),
        }
    }

    pub fn paths(&self) -> &WitcodePaths {
        &self.inner.paths
    }

    pub fn env(&self) -> &WitcodeEnv {
        &self.inner.env
    }

    pub fn http_client(&self) -> ServiceResult<&Client> {
        slot_client(&self.inner.http_client)
    }

    fn now(&self) -> i64 {
        self.inner.clock.now_ms()
    }

    fn monotonic_now(&self) -> i64 {
        self.inner.clock.monotonic_ms()
    }

    fn credentials(&self) -> ServiceResult<Arc<dyn CredentialAccess>> {
        if let Some(credentials) = &self.inner.credential_override {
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
        let credentials = self.credentials()?;
        let provider_ids: Vec<String> = self.inner.adapters.keys().cloned().collect();
        Ok(OAuthCredentialRepo::new(credentials, &provider_ids))
    }

    fn get_adapter(&self, provider: &str) -> ServiceResult<Arc<dyn OAuthProviderAdapter>> {
        self.inner
            .adapters
            .get(provider)
            .cloned()
            .ok_or_else(|| ServiceError::new(format!("不支持的 OAuth provider: {provider}")))
    }

    fn get_enabled_adapter(&self, provider: &str) -> ServiceResult<Arc<dyn OAuthProviderAdapter>> {
        let adapter = self.get_adapter(provider)?;
        if !adapter.meta().enabled {
            return Err(ServiceError::new(format!(
                "OAuth provider 未启用: {provider}"
            )));
        }
        Ok(adapter)
    }

    /// Subscribes to `onDidChangeSession` events (`"signed-in"` / `"signed-out"`).
    pub fn subscribe_session_changes(&self, listener: EventListener) -> Subscription {
        let id = self.inner.next_listener_id.fetch_add(1, Ordering::SeqCst);
        self.inner
            .listeners
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .push((id, listener));
        let inner = Arc::clone(&self.inner);
        Subscription::new(move || {
            inner
                .listeners
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .retain(|(candidate, _)| *candidate != id);
        })
    }

    fn emit_session_change(&self, state: &str) {
        let listeners: Vec<EventListener> = self
            .inner
            .listeners
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .iter()
            .map(|(_, listener)| Arc::clone(listener))
            .collect();
        let payload = witcode_rpc::Value::String(state.to_owned());
        for listener in listeners {
            listener(payload.clone());
        }
    }

    fn clear_pending_state_locked(runtime: &mut OAuthRuntimeState) {
        runtime.pending = None;
    }

    fn pending_matches(runtime: &OAuthRuntimeState, pending: &PendingState) -> bool {
        runtime
            .pending
            .as_ref()
            .map(|current| current.instance_id == pending.instance_id)
            .unwrap_or(false)
    }

    fn completed_matches_locked(runtime: &OAuthRuntimeState, pending: &PendingState) -> bool {
        runtime.pending.is_none()
            && runtime
                .completed_polling
                .as_ref()
                .map(|completed| {
                    completed.state == pending.state
                        && completed.generation == runtime.flow_start_generation
                })
                .unwrap_or(false)
    }

    fn completed_duplicate_result(&self, pending: &PendingState) -> Json {
        let _ = pending;
        duplicate_callback_result(&pending.provider)
    }

    // ------------------------------------------------------------------
    // Simple queries
    // ------------------------------------------------------------------

    pub async fn get_providers(&self) -> Vec<OAuthProviderMeta> {
        let mut metas: Vec<OAuthProviderMeta> = self
            .inner
            .adapters
            .values()
            .map(|adapter| adapter.meta())
            .filter(|meta| meta.enabled)
            .collect();
        metas.sort_by_key(|meta| meta.order);
        metas
    }

    pub async fn get_active_provider(&self) -> ServiceResult<Option<String>> {
        let repo = self.repo()?;
        repo.load_active_provider().await
    }

    pub async fn get_account_availability(&self) -> ServiceResult<OAuthAccountAvailability> {
        let repo = self.repo()?;
        repo.load_account_availability().await
    }

    pub async fn get_website_session(&self) -> ServiceResult<Option<OAuthWebsiteSession>> {
        let repo = self.repo()?;
        repo.load_website_session().await
    }

    // ------------------------------------------------------------------
    // Account profile refresh
    // ------------------------------------------------------------------

    pub async fn refresh_account_profile(
        &self,
        expected: Option<OAuthExpectedAvailability>,
    ) -> ServiceResult<OAuthAccountAvailability> {
        let repo = self.repo()?;
        let snapshot = repo.load_session_snapshot().await?;
        let provider = snapshot.active_provider();
        let profile = provider
            .as_deref()
            .and_then(|provider| repo.profile_from_snapshot(&snapshot, provider));
        let tokens = provider
            .as_deref()
            .and_then(|provider| repo.token_set_from_snapshot(&snapshot, provider));
        let jwt = tokens
            .as_ref()
            .and_then(|tokens| tokens.witcode_jwt_token.clone());
        if let Some(expected) = &expected {
            let provider_matches = expected.login_provider == provider;
            let user_matches =
                expected.user_id == profile.as_ref().map(|profile| profile.id.clone());
            let revision_matches = expected.session_revision == snapshot.session_revision();
            if !provider_matches || !user_matches || !revision_matches {
                return repo.load_account_availability().await;
            }
        }
        let (Some(provider), Some(profile), Some(tokens), Some(jwt)) =
            (provider, profile, tokens, jwt)
        else {
            return repo.load_account_availability().await;
        };
        let url = build_witcode_api_url(&self.inner.env, "/api/v1/oauth/profile");
        let headers = vec![("Authorization".to_owned(), format!("Bearer {jwt}"))];
        let response = read_api_json(
            self.http_client()?,
            Method::GET,
            &url,
            &headers,
            None,
            OAUTH_PROFILE_TIMEOUT,
        )
        .await?;
        let code_ok = response
            .get("code")
            .and_then(Json::as_f64)
            .map(|code| code == 0.0)
            .unwrap_or(false);
        let data = response.get("data");
        let user = data.and_then(|data| data.get("user"));
        let user_id = user
            .and_then(|user| user.get("user_id"))
            .and_then(Json::as_str)
            .map(str::trim);
        if !code_ok
            || data.and_then(Json::as_object).is_none()
            || user.and_then(Json::as_object).is_none()
            || user_id != Some(profile.id.as_str())
        {
            return Err(ServiceError::new("账号关联响应无效或主体不一致"));
        }
        let linked_big_model = read_linked_bigmodel(data.and_then(|data| data.get("bigmodel")))?;
        if let Some(linked) = linked_big_model {
            if tokens.linked_big_model.as_ref() != Some(&linked) {
                let _guard = self.inner.session_mutation.lock().await;
                let blocked = {
                    let runtime = lock_runtime(&self.inner.runtime);
                    runtime.pending.is_some() || runtime.flow_start_provider.is_some()
                };
                if !blocked {
                    let next_tokens = OAuthTokenSet {
                        linked_big_model: Some(linked),
                        ..tokens.clone()
                    };
                    let committed = repo
                        .commit_session(&snapshot, &provider, &next_tokens, &profile)
                        .await?;
                    if committed {
                        lock_runtime(&self.inner.runtime).session_generation += 1;
                    }
                }
            }
        }
        repo.load_account_availability().await
    }

    // ------------------------------------------------------------------
    // Cached restore
    // ------------------------------------------------------------------

    pub async fn restore_cached_session(&self) -> ServiceResult<Option<Json>> {
        let state = self.restore_cached_session_state().await?;
        Ok(match state {
            OAuthCachedSessionRestoreResult::Authenticated { user_info } => Some(user_info),
            _ => None,
        })
    }

    pub async fn restore_cached_session_state(
        &self,
    ) -> ServiceResult<OAuthCachedSessionRestoreResult> {
        let mut attempts = 0;
        loop {
            attempts += 1;
            if attempts > 8 {
                return Ok(OAuthCachedSessionRestoreResult::SignedOut);
            }
            let repo = self.repo()?;
            let restore_generation = lock_runtime(&self.inner.runtime).session_generation;
            let snapshot = repo.load_session_snapshot().await?;
            let Some(active_provider) = snapshot.active_provider() else {
                return Ok(OAuthCachedSessionRestoreResult::SignedOut);
            };
            let adapter = self.inner.adapters.get(&active_provider).cloned();
            let adapter = match adapter {
                Some(adapter) if adapter.meta().enabled => adapter,
                _ => {
                    if !repo.clear_active_session(Some(&snapshot)).await? {
                        continue;
                    }
                    return Ok(OAuthCachedSessionRestoreResult::SignedOut);
                }
            };
            let profile = repo.profile_from_snapshot(&snapshot, &active_provider);
            let Some(profile) = profile else {
                return Ok(OAuthCachedSessionRestoreResult::SignedOut);
            };
            let mut token_entries: Vec<(String, String)> = vec![(
                WITCODE_JWT_TOKEN_KEY.to_owned(),
                snapshot
                    .get(WITCODE_JWT_TOKEN_KEY)
                    .unwrap_or("")
                    .trim()
                    .to_owned(),
            )];
            if active_provider != ZAI_CN_PROVIDER_ID {
                let key = access_token_key(&active_provider);
                token_entries.push((
                    key.clone(),
                    snapshot.get(&key).unwrap_or("").trim().to_owned(),
                ));
            }
            let now = self.now();
            let expired = token_entries.iter().find(|(_, value)| {
                !value.is_empty()
                    && matches!(
                        resolve_jwt_expiration(value, now),
                        JwtExpiration::Expired { .. }
                    )
            });
            let witcode_jwt_token = token_entries
                .first()
                .map(|(_, value)| value.clone())
                .unwrap_or_default();
            if let Some((credential_key, expired_jwt)) = expired {
                let invalidated = self
                    .invalidate_expired_cached_session(
                        restore_generation,
                        &active_provider,
                        &profile,
                        expired_jwt,
                        credential_key,
                        &snapshot,
                    )
                    .await?;
                if !invalidated {
                    continue;
                }
                return Ok(OAuthCachedSessionRestoreResult::ReauthenticationRequired {
                    reason: "jwt-expired",
                });
            }
            if active_provider == BIGMODEL_PROVIDER_ID {
                self.spawn_legacy_bigmodel_profile_migration(
                    restore_generation,
                    Arc::clone(&adapter),
                    profile.clone(),
                    snapshot.clone(),
                );
            }
            if is_zai_oauth_provider(&active_provider) && witcode_jwt_token.is_empty() {
                return Ok(OAuthCachedSessionRestoreResult::SignedOut);
            }
            return Ok(OAuthCachedSessionRestoreResult::Authenticated {
                user_info: profile.to_user_info_json(),
            });
        }
    }

    #[allow(clippy::too_many_arguments)]
    async fn invalidate_expired_cached_session(
        &self,
        expected_generation: u64,
        expected_provider: &str,
        expected_profile: &OAuthUserProfile,
        expected_jwt: &str,
        credential_key: &str,
        expected_snapshot: &OAuthSessionSnapshot,
    ) -> ServiceResult<bool> {
        let repo = self.repo()?;
        let invalidated = {
            let _guard = self.inner.session_mutation.lock().await;
            let snapshot = repo.load_session_snapshot().await?;
            let current_provider = snapshot.active_provider();
            let current_profile = repo.profile_from_snapshot(&snapshot, expected_provider);
            let current_jwt = snapshot.get(credential_key).map(str::trim).unwrap_or("");
            let generation_matches =
                lock_runtime(&self.inner.runtime).session_generation == expected_generation;
            let same = generation_matches
                && current_provider.as_deref() == Some(expected_provider)
                && current_profile
                    .as_ref()
                    .map(|profile| is_same_profile(profile, expected_profile))
                    .unwrap_or(false)
                && current_jwt == expected_jwt.trim();
            if same && repo.clear_active_session(Some(expected_snapshot)).await? {
                lock_runtime(&self.inner.runtime).session_generation += 1;
                true
            } else {
                false
            }
        };
        if !invalidated {
            return Ok(false);
        }
        self.emit_session_change("signed-out");
        self.cancel_pending(Some(expected_provider.to_owned()))
            .await?;
        if let Err(error) = self
            .notify_provider_logout(expected_provider, Some(expected_profile.id.as_str()))
            .await
        {
            tracing::warn!(
                provider = expected_provider,
                error = %error,
                "expired JWT derived provider cleanup failed"
            );
        }
        Ok(true)
    }

    fn spawn_legacy_bigmodel_profile_migration(
        &self,
        expected_generation: u64,
        adapter: Arc<dyn OAuthProviderAdapter>,
        cached_profile: OAuthUserProfile,
        expected_snapshot: OAuthSessionSnapshot,
    ) {
        if (migration_schema_version(&cached_profile).unwrap_or(0))
            >= BIGMODEL_PROFILE_SCHEMA_VERSION
            || migration_retry_after(&cached_profile).unwrap_or(0) > self.now()
            || !adapter.supports_user_info()
        {
            return;
        }
        let Ok(handle) = tokio::runtime::Handle::try_current() else {
            return;
        };
        let service = self.clone();
        handle.spawn(async move {
            if let Err(error) = service
                .run_legacy_bigmodel_profile_migration(
                    expected_generation,
                    adapter,
                    cached_profile,
                    expected_snapshot,
                )
                .await
            {
                tracing::warn!(error = %error, "restoreCachedSession background profile migration failed");
            }
        });
    }

    async fn load_bigmodel_migration_token_set(
        &self,
        expected_generation: u64,
        expected_cached_profile: &OAuthUserProfile,
    ) -> ServiceResult<Option<OAuthTokenSet>> {
        let _guard = self.inner.session_mutation.lock().await;
        if lock_runtime(&self.inner.runtime).session_generation != expected_generation {
            return Ok(None);
        }
        let repo = self.repo()?;
        let active_provider = repo.load_active_provider().await?;
        let current_profile = repo.load_user_profile(BIGMODEL_PROVIDER_ID).await?;
        if active_provider.as_deref() != Some(BIGMODEL_PROVIDER_ID)
            || !current_profile
                .as_ref()
                .map(|profile| is_same_profile(profile, expected_cached_profile))
                .unwrap_or(false)
        {
            return Ok(None);
        }
        repo.load_token_set(BIGMODEL_PROVIDER_ID).await
    }

    async fn save_bigmodel_migration_profile(
        &self,
        expected_generation: u64,
        expected_cached_profile: &OAuthUserProfile,
        next_profile: &OAuthUserProfile,
        expected_snapshot: &OAuthSessionSnapshot,
    ) -> ServiceResult<()> {
        let _guard = self.inner.session_mutation.lock().await;
        if lock_runtime(&self.inner.runtime).session_generation != expected_generation {
            return Ok(());
        }
        let repo = self.repo()?;
        let active_provider = repo.load_active_provider().await?;
        if active_provider.as_deref() != Some(BIGMODEL_PROVIDER_ID) {
            return Ok(());
        }
        let current_profile = repo.load_user_profile(BIGMODEL_PROVIDER_ID).await?;
        if !current_profile
            .as_ref()
            .map(|profile| is_same_profile(profile, expected_cached_profile))
            .unwrap_or(false)
        {
            return Ok(());
        }
        if !repo
            .save_user_profile(BIGMODEL_PROVIDER_ID, next_profile, Some(expected_snapshot))
            .await?
        {
            return Err(ServiceError::new(
                "OAuth session changed during cached profile migration",
            ));
        }
        Ok(())
    }

    async fn run_legacy_bigmodel_profile_migration(
        &self,
        expected_generation: u64,
        adapter: Arc<dyn OAuthProviderAdapter>,
        cached_profile: OAuthUserProfile,
        expected_snapshot: OAuthSessionSnapshot,
    ) -> ServiceResult<()> {
        if (migration_schema_version(&cached_profile).unwrap_or(0))
            >= BIGMODEL_PROFILE_SCHEMA_VERSION
            || migration_retry_after(&cached_profile).unwrap_or(0) > self.now()
            || !adapter.supports_user_info()
        {
            return Ok(());
        }
        let token_set = self
            .load_bigmodel_migration_token_set(expected_generation, &cached_profile)
            .await?;
        let Some(token_set) = token_set else {
            let next = with_provider_profile_schema(BIGMODEL_PROVIDER_ID, &cached_profile);
            return self
                .save_bigmodel_migration_profile(
                    expected_generation,
                    &cached_profile,
                    &next,
                    &expected_snapshot,
                )
                .await;
        };
        let context = OAuthProviderContext {
            provider_id: BIGMODEL_PROVIDER_ID.to_owned(),
            state: String::new(),
            redirect_uri: adapter.redirect_uri(),
            now_ms: self.now(),
        };
        self.http_client()?;
        match adapter.fetch_user_info(&token_set, &context).await {
            Ok(refreshed) => {
                let next = if refreshed.is_fallback_userinfo() {
                    with_provider_profile_schema(BIGMODEL_PROVIDER_ID, &cached_profile)
                } else {
                    let merged = merge_oauth_display_profile(&cached_profile, &refreshed);
                    with_provider_profile_schema(BIGMODEL_PROVIDER_ID, &merged)
                };
                self.save_bigmodel_migration_profile(
                    expected_generation,
                    &cached_profile,
                    &next,
                    &expected_snapshot,
                )
                .await
            }
            Err(error) => {
                let complete = error.status == Some(401) || error.status == Some(403);
                let next = if complete {
                    with_provider_profile_schema(BIGMODEL_PROVIDER_ID, &cached_profile)
                } else {
                    with_bigmodel_migration_retry_after(&cached_profile, self.now())
                };
                self.save_bigmodel_migration_profile(
                    expected_generation,
                    &cached_profile,
                    &next,
                    &expected_snapshot,
                )
                .await
            }
        }
    }

    // ------------------------------------------------------------------
    // Explicit restore (remote validation)
    // ------------------------------------------------------------------

    pub async fn restore_session(&self) -> ServiceResult<Option<Json>> {
        let repo = self.repo()?;
        let snapshot = repo.load_session_snapshot().await?;
        let Some(active_provider) = snapshot.active_provider() else {
            return Ok(None);
        };
        let adapter = self.inner.adapters.get(&active_provider).cloned();
        let adapter = match adapter {
            Some(adapter) if adapter.meta().enabled => adapter,
            _ => {
                repo.clear_active_session(Some(&snapshot)).await?;
                return Ok(None);
            }
        };
        let mut token_set = repo.token_set_from_snapshot(&snapshot, &active_provider);
        if token_set.is_none() {
            let credentials = self.credentials()?;
            token_set = adapter.load_legacy_token_set(credentials.as_ref())?;
        }
        let Some(token_set) = token_set else {
            let _ = self
                .logout_active_session_with_check(Some(snapshot.clone()))
                .await;
            return Ok(None);
        };
        if !adapter.supports_user_info() {
            let _ = self
                .logout_active_session_with_check(Some(snapshot.clone()))
                .await;
            return Ok(None);
        }
        let context = OAuthProviderContext {
            provider_id: active_provider.clone(),
            state: String::new(),
            redirect_uri: adapter.redirect_uri(),
            now_ms: self.now(),
        };
        self.http_client()?;
        let fetched_profile_result = adapter.fetch_user_info(&token_set, &context).await;
        let fetched_profile = match fetched_profile_result {
            Ok(profile) => profile,
            Err(error) => {
                if active_provider != ZAI_CN_PROVIDER_ID && is_unauthorized_error(&error) {
                    let _ = self
                        .logout_active_session_with_check(Some(snapshot.clone()))
                        .await;
                    return Ok(None);
                }
                return Err(error);
            }
        };
        let cached_profile = repo.profile_from_snapshot(&snapshot, &active_provider);
        if (active_provider == BIGMODEL_PROVIDER_ID || active_provider == ZAI_PROVIDER_ID)
            && cached_profile
                .as_ref()
                .map(|profile| profile.id == "unknown")
                .unwrap_or(true)
        {
            return Ok(None);
        }
        let profile =
            if active_provider == BIGMODEL_PROVIDER_ID || active_provider == ZAI_PROVIDER_ID {
                merge_oauth_display_profile(
                    cached_profile.as_ref().expect("checked above"),
                    &fetched_profile,
                )
            } else {
                fetched_profile
            };
        if active_provider == ZAI_CN_PROVIDER_ID
            && cached_profile
                .as_ref()
                .map(|cached| cached.id != profile.id)
                .unwrap_or(true)
        {
            return Err(ServiceError::new("profile 返回的账号与当前会话不一致"));
        }
        let jwt_from_snapshot = snapshot
            .get(WITCODE_JWT_TOKEN_KEY)
            .filter(|value| !value.is_empty())
            .map(ToOwned::to_owned);
        let next_tokens = OAuthTokenSet {
            witcode_jwt_token: token_set.witcode_jwt_token.clone().or(jwt_from_snapshot),
            ..token_set
        };
        let committed = repo
            .commit_session(
                &snapshot,
                &active_provider,
                &next_tokens,
                &with_provider_profile_schema(&active_provider, &profile),
            )
            .await?;
        if !committed {
            return Ok(None);
        }
        Ok(Some(profile.to_user_info_json()))
    }

    async fn logout_active_session_with_check(
        &self,
        expected_snapshot: Option<OAuthSessionSnapshot>,
    ) -> ServiceResult<bool> {
        let repo = self.repo()?;
        let result = {
            let _guard = self.inner.session_mutation.lock().await;
            let snapshot = repo.load_session_snapshot().await?;
            if let Some(expected) = &expected_snapshot {
                if &snapshot != expected {
                    return Ok(false);
                }
            }
            let active_provider = snapshot.active_provider();
            let account_identity = active_provider
                .as_deref()
                .and_then(|provider| repo.profile_from_snapshot(&snapshot, provider))
                .map(|profile| profile.id);
            if !repo.clear_active_session(Some(&snapshot)).await? {
                return Ok(false);
            }
            lock_runtime(&self.inner.runtime).session_generation += 1;
            Some((active_provider, account_identity))
        };
        let Some((active_provider, account_identity)) = result else {
            return Ok(false);
        };
        self.emit_session_change("signed-out");
        if let Some(active_provider) = active_provider {
            self.cancel_pending(Some(active_provider.clone())).await?;
            if let Err(error) = self
                .notify_provider_logout(&active_provider, account_identity.as_deref())
                .await
            {
                if expected_snapshot.is_none() {
                    return Err(error);
                }
                tracing::warn!(error = %error, "Unauthorized session provider cleanup failed");
            }
        }
        Ok(true)
    }

    // ------------------------------------------------------------------
    // Short OAuth flow
    // ------------------------------------------------------------------

    pub async fn start_oauth(&self, provider: &str) -> ServiceResult<OAuthStartResponse> {
        if provider == ZAI_CN_PROVIDER_ID {
            return self.start_oauth_with_polling(provider).await;
        }
        self.start_oauth_internal(provider).await
    }

    async fn start_oauth_internal(&self, provider: &str) -> ServiceResult<OAuthStartResponse> {
        let adapter = self.get_enabled_adapter(provider)?;
        let repo = self.repo()?;
        let (generation, expected_session) = {
            let _guard = self.inner.session_mutation.lock().await;
            let generation = {
                let mut runtime = lock_runtime(&self.inner.runtime);
                runtime.flow_start_generation += 1;
                runtime.flow_start_provider = None;
                Self::clear_pending_state_locked(&mut runtime);
                runtime.flow_start_generation
            };
            let snapshot = repo.load_session_snapshot().await?;
            (generation, snapshot)
        };
        if lock_runtime(&self.inner.runtime).flow_start_generation != generation {
            return Err(ServiceError::new("OAuth flow 已被新的登录请求替换"));
        }
        let state = random_hex_32_bytes();
        let now_ms = self.now();
        let instance_id = {
            let mut runtime = lock_runtime(&self.inner.runtime);
            runtime.flow_sequence += 1;
            runtime.pending = Some(PendingState {
                instance_id: runtime.flow_sequence,
                state: state.clone(),
                provider: provider.to_owned(),
                expected_session,
                phase: PendingPhase::AwaitingAttributionOrCode,
                expires_at_ms: now_ms + OAUTH_TIMEOUT_MS,
                flow_start_generation: generation,
                redirect_uri: None,
                polling: None,
            });
            runtime.flow_sequence
        };
        let _ = instance_id;
        let authorize_url = adapter.build_authorize_url(&OAuthProviderContext {
            provider_id: provider.to_owned(),
            state: state.clone(),
            redirect_uri: adapter.redirect_uri(),
            now_ms,
        })?;
        Ok(OAuthStartResponse {
            provider: provider.to_owned(),
            authorize_url,
            state,
        })
    }

    pub async fn start_oauth_with_polling(
        &self,
        provider: &str,
    ) -> ServiceResult<OAuthStartResponse> {
        if !is_builtin_oauth_provider(provider) {
            return self.start_oauth_internal(provider).await;
        }
        let adapter = self.get_enabled_adapter(provider)?;
        let repo = self.repo()?;
        let (start_generation, expected_session) = {
            let _guard = self.inner.session_mutation.lock().await;
            let start_generation = {
                let mut runtime = lock_runtime(&self.inner.runtime);
                runtime.flow_start_generation += 1;
                runtime.flow_start_provider = Some(provider.to_owned());
                Self::clear_pending_state_locked(&mut runtime);
                runtime.flow_start_generation
            };
            let snapshot = repo.load_session_snapshot().await?;
            (start_generation, snapshot)
        };
        if lock_runtime(&self.inner.runtime).flow_start_generation != start_generation {
            return Err(ServiceError::new("OAuth flow 已被新的登录请求替换"));
        }
        let poll_token = random_hex_32_bytes();
        let init_url = build_witcode_api_url(&self.inner.env, "/api/v1/oauth/cli/init");
        let headers = vec![
            ("Authorization".to_owned(), format!("Bearer {poll_token}")),
            ("Content-Type".to_owned(), "application/json".to_owned()),
        ];
        let body = serde_json::to_vec(&json!({ "provider": provider }))?;
        let envelope = read_api_json(
            self.http_client()?,
            Method::POST,
            &init_url,
            &headers,
            Some(body),
            DEFAULT_OAUTH_TIMEOUT,
        )
        .await?;
        {
            let mut runtime = lock_runtime(&self.inner.runtime);
            if runtime.flow_start_generation != start_generation {
                return Err(ServiceError::new("OAuth flow 已被新的登录请求替换"));
            }
            runtime.flow_start_provider = None;
        }
        let code_ok = envelope
            .get("code")
            .and_then(Json::as_f64)
            .map(|value| value == 0.0)
            .unwrap_or(false);
        let data = envelope.get("data");
        let flow_id = trimmed_json_string(data.and_then(|data| data.get("flow_id")));
        let authorize_url_string =
            trimmed_json_string(data.and_then(|data| data.get("authorize_url")));
        let expires_at_seconds = json_finite_number(data.and_then(|data| data.get("expires_at")));
        let poll_interval_seconds =
            json_finite_number(data.and_then(|data| data.get("poll_interval_sec")));
        let (
            true,
            Some(data),
            Some(flow_id),
            Some(authorize_url_string),
            Some(expires_at_seconds),
            Some(poll_interval_seconds),
        ) = (
            code_ok,
            data,
            flow_id,
            authorize_url_string,
            expires_at_seconds,
            poll_interval_seconds,
        )
        else {
            return Err(ServiceError::new(
                trimmed_json_string(envelope.get("msg"))
                    .unwrap_or_else(|| "OAuth flow 初始化响应无效".to_owned()),
            ));
        };
        let _ = data;
        let expires_at = expires_at_seconds * 1000.0;
        let poll_interval_ms = poll_interval_seconds * 1000.0;
        let mut authorize_url = url::Url::parse(&authorize_url_string)
            .map_err(|_| ServiceError::new("OAuth flow 初始化响应无效"))?;
        if provider == BIGMODEL_PROVIDER_ID {
            set_query_param(
                &mut authorize_url,
                "redirect",
                &build_desktop_oauth_redirect_uri(&self.inner.env),
            );
        } else if is_zai_oauth_provider(provider) {
            let mut redirect_uri =
                url::Url::parse(&build_desktop_oauth_redirect_uri(&self.inner.env))
                    .map_err(|_| ServiceError::new("OAuth flow 初始化响应无效"))?;
            if provider == ZAI_CN_PROVIDER_ID {
                set_query_param(&mut redirect_uri, "provider", provider);
            }
            set_query_param(&mut authorize_url, "redirect_uri", redirect_uri.as_str());
        }
        let state = authorize_url
            .query_pairs()
            .find(|(key, _)| key == "state")
            .map(|(_, value)| value.trim().to_owned())
            .filter(|value| !value.is_empty());
        let server_time = json_finite_number(data.get("server_time"));
        let remaining_lifetime_ms = match server_time {
            Some(server_time) => expires_at - server_time * 1000.0,
            None => expires_at - self.now() as f64,
        };
        let loopback_http =
            authorize_url.scheme() == "http" && is_loopback_host(authorize_url.host_str());
        let valid = (authorize_url.scheme() == "https" || loopback_http)
            && state.is_some()
            && expires_at.is_finite()
            && poll_interval_ms.is_finite()
            && remaining_lifetime_ms > 0.0
            && poll_interval_ms >= 1000.0
            && poll_interval_ms < remaining_lifetime_ms;
        if !valid {
            return Err(ServiceError::new("OAuth flow 初始化响应无效"));
        }
        let state = state.expect("validated state");
        let timeout_ms = OAUTH_TIMEOUT_MS.min(remaining_lifetime_ms as i64);
        let poll_url = build_witcode_api_url(
            &self.inner.env,
            &format!("/api/v1/oauth/cli/poll/{}", encode_uri_component(&flow_id)),
        );
        let redirect_uri = if provider == ZAI_CN_PROVIDER_ID {
            authorize_url
                .query_pairs()
                .find(|(key, _)| key == "redirect_uri")
                .map(|(_, value)| value.into_owned())
        } else {
            None
        };
        let monotonic_now = self.monotonic_now();
        let now_ms = self.now();
        {
            let mut runtime = lock_runtime(&self.inner.runtime);
            if runtime.flow_start_generation != start_generation {
                return Err(ServiceError::new("OAuth flow 已被新的登录请求替换"));
            }
            runtime.flow_sequence += 1;
            let instance_id = runtime.flow_sequence;
            runtime.pending = Some(PendingState {
                instance_id,
                state: state.clone(),
                provider: provider.to_owned(),
                expected_session,
                phase: PendingPhase::AwaitingAttributionOrCode,
                expires_at_ms: now_ms + timeout_ms,
                flow_start_generation: start_generation,
                redirect_uri,
                polling: Some(PendingPolling {
                    next_poll_at: monotonic_now,
                    poll_interval_ms: poll_interval_ms as i64,
                    poll_token,
                    poll_url,
                    expires_at_monotonic: monotonic_now + timeout_ms,
                }),
            });
        }
        let _ = adapter;
        Ok(OAuthStartResponse {
            provider: provider.to_owned(),
            authorize_url: authorize_url.to_string(),
            state,
        })
    }

    // ------------------------------------------------------------------
    // Polling
    // ------------------------------------------------------------------

    pub async fn poll_pending_oauth(&self) -> ServiceResult<Json> {
        let prepared = {
            let mut runtime = lock_runtime(&self.inner.runtime);
            if let Some(pending) = runtime.pending.clone() {
                let expired = match &pending.polling {
                    Some(polling) => self.monotonic_now() >= polling.expires_at_monotonic,
                    None => false,
                };
                if expired {
                    let polling_flow = pending.polling.is_some();
                    let generation = pending.flow_start_generation;
                    runtime.pending = None;
                    if polling_flow {
                        runtime.expired_polling_generation = Some(generation);
                    }
                }
            }
            let pending = runtime.pending.clone();
            let Some(pending) = pending else {
                if runtime.expired_polling_generation == Some(runtime.flow_start_generation) {
                    return Err(ServiceError::new("OAuth flow 已过期"));
                }
                return Ok(Json::Null);
            };
            let Some(polling) = pending.polling.clone() else {
                return Ok(Json::Null);
            };
            let poll_now = self.monotonic_now();
            if poll_now < polling.next_poll_at {
                return Ok(Json::Null);
            }
            if let Some(current) = runtime.pending.as_mut() {
                if let Some(current_polling) = current.polling.as_mut() {
                    current_polling.next_poll_at = poll_now + current_polling.poll_interval_ms;
                }
            }
            (pending, polling)
        };
        let (pending, polling) = prepared;
        let headers = vec![(
            "Authorization".to_owned(),
            format!("Bearer {}", polling.poll_token),
        )];
        let envelope_result = read_api_json(
            self.http_client()?,
            Method::GET,
            &polling.poll_url,
            &headers,
            None,
            DEFAULT_OAUTH_TIMEOUT,
        )
        .await;
        let envelope = match envelope_result {
            Ok(envelope) => envelope,
            Err(error) => {
                let still_same = {
                    let runtime = lock_runtime(&self.inner.runtime);
                    Self::pending_matches(&runtime, &pending)
                };
                if !still_same {
                    return Ok(Json::Null);
                }
                let terminal = error
                    .status
                    .map(|status| (400..500).contains(&status) && status != 408 && status != 429)
                    .unwrap_or(false);
                if terminal {
                    let duplicate = {
                        let mut runtime = lock_runtime(&self.inner.runtime);
                        if Self::pending_matches(&runtime, &pending) {
                            runtime.pending = None;
                            false
                        } else {
                            Self::completed_matches_locked(&runtime, &pending)
                        }
                    };
                    if duplicate {
                        return Ok(self.completed_duplicate_result(&pending));
                    }
                    return Err(error);
                }
                return Ok(Json::Null);
            }
        };
        {
            let runtime = lock_runtime(&self.inner.runtime);
            if !Self::pending_matches(&runtime, &pending) {
                return Ok(Json::Null);
            }
            let code_ok = envelope
                .get("code")
                .and_then(Json::as_f64)
                .map(|value| value == 0.0)
                .unwrap_or(false);
            let pending_status = trimmed_json_string(
                envelope
                    .get("data")
                    .and_then(|value| value.as_object())
                    .and_then(|data| data.get("status")),
            );
            if code_ok && pending_status.as_deref() == Some("pending") {
                return Ok(Json::Null);
            }
        }
        self.http_client()?;
        let adapter = self.get_adapter(&pending.provider)?;
        let envelope_for_completion = envelope.clone();
        let completion_pending = pending.clone();
        let result = self
            .run_pending_session_completion(pending.clone(), None, move || {
                let envelope = envelope_for_completion.clone();
                let adapter = Arc::clone(&adapter);
                let provider = completion_pending.provider.clone();
                async move {
                    let code_ok = envelope
                        .get("code")
                        .and_then(Json::as_f64)
                        .map(|value| value == 0.0)
                        .unwrap_or(false);
                    let poll_data = envelope.get("data").and_then(Json::as_object);
                    if !code_ok || poll_data.is_none() {
                        return Err(ServiceError::new(
                            trimmed_json_string(envelope.get("msg"))
                                .unwrap_or_else(|| "OAuth flow 查询响应无效".to_owned()),
                        ));
                    }
                    let poll_data = poll_data.expect("checked");
                    let status = poll_data
                        .get("status")
                        .and_then(Json::as_str)
                        .map(str::trim);
                    if status == Some("failed") {
                        return Err(ServiceError::new("OAuth flow 授权失败"));
                    }
                    if status != Some("ready") {
                        return Err(ServiceError::new("OAuth flow 查询响应无效"));
                    }
                    let ready = &envelope["data"];
                    let user = ready.get("user").filter(|value| value.is_object());
                    let zai = ready.get("zai").filter(|value| value.is_object());
                    let bigmodel = ready.get("bigmodel").filter(|value| value.is_object());
                    let provider_access_token = if is_zai_oauth_provider(&provider) {
                        trimmed_json_string(zai.and_then(|value| value.get("access_token")))
                    } else {
                        trimmed_json_string(bigmodel.and_then(|value| value.get("access_token")))
                            .or_else(|| {
                                trimmed_json_string(
                                    bigmodel.and_then(|value| value.get("accessToken")),
                                )
                            })
                    };
                    let witcode_jwt_token = trimmed_json_string(ready.get("token"));
                    let user_id = trimmed_json_string(user.and_then(|value| value.get("user_id")));
                    let (Some(provider_access_token), Some(witcode_jwt_token), Some(user_id)) =
                        (provider_access_token, witcode_jwt_token, user_id)
                    else {
                        return Err(ServiceError::new("OAuth flow 查询响应无效"));
                    };
                    let username = trimmed_json_string(user.and_then(|value| value.get("name")))
                        .or_else(|| trimmed_json_string(user.and_then(|value| value.get("email"))))
                        .unwrap_or_else(|| user_id.clone());
                    let avatar_url =
                        trimmed_json_string(user.and_then(|value| value.get("avatar")));
                    let profile = OAuthUserProfile {
                        id: user_id,
                        username: username.clone(),
                        display_name: username,
                        avatar_url,
                        raw_profile: user.cloned(),
                    };
                    let refresh_token = if provider == BIGMODEL_PROVIDER_ID {
                        trimmed_json_string(bigmodel.and_then(|value| value.get("refresh_token")))
                            .or_else(|| {
                                trimmed_json_string(
                                    bigmodel.and_then(|value| value.get("refreshToken")),
                                )
                            })
                    } else {
                        None
                    };
                    let linked_big_model = if is_zai_oauth_provider(&provider) {
                        read_linked_bigmodel(ready.get("bigmodel"))?
                    } else {
                        None
                    };
                    let token_set = OAuthTokenSet {
                        access_token: provider_access_token,
                        refresh_token,
                        expires_at: None,
                        witcode_jwt_token: Some(witcode_jwt_token),
                        linked_big_model,
                    };
                    let token_set = adapter.normalize_polled_token_set(token_set).await?;
                    Ok((token_set, profile))
                }
            })
            .await;
        match result {
            Ok(value) => Ok(value.unwrap_or(Json::Null)),
            Err(error) => {
                let mut runtime = lock_runtime(&self.inner.runtime);
                if Self::pending_matches(&runtime, &pending) {
                    runtime.pending = None;
                }
                drop(runtime);
                Err(error)
            }
        }
    }

    async fn run_pending_session_completion<F, Fut>(
        &self,
        pending: PendingState,
        preserve_attribution: Option<OAuthLoginAttribution>,
        complete: F,
    ) -> ServiceResult<Option<Json>>
    where
        F: FnOnce() -> Fut,
        Fut: Future<Output = ServiceResult<(OAuthTokenSet, OAuthUserProfile)>>,
    {
        let repo = self.repo()?;
        // Admission: only the still-current pending flow may persist attribution.
        {
            let _guard = self.inner.session_mutation.lock().await;
            let (is_current, duplicate) = {
                let runtime = lock_runtime(&self.inner.runtime);
                (
                    Self::pending_matches(&runtime, &pending),
                    Self::completed_matches_locked(&runtime, &pending),
                )
            };
            if !is_current {
                if duplicate {
                    if let Some(attribution) = &preserve_attribution {
                        let _ = repo.save_login_attribution(attribution).await;
                    }
                    return Ok(Some(self.completed_duplicate_result(&pending)));
                }
                return Ok(None);
            }
            if let Some(attribution) = &preserve_attribution {
                repo.save_login_attribution(attribution).await?;
            }
        }
        let completion_result = complete().await;
        let (token_set, profile) = match completion_result {
            Ok(value) => value,
            Err(error) => {
                let runtime = lock_runtime(&self.inner.runtime);
                if !Self::pending_matches(&runtime, &pending) {
                    if runtime.pending.is_none()
                        && runtime
                            .completed_polling
                            .as_ref()
                            .map(|completed| {
                                completed.state == pending.state
                                    && completed.generation == runtime.flow_start_generation
                            })
                            .unwrap_or(false)
                    {
                        return Ok(Some(self.completed_duplicate_result(&pending)));
                    }
                    return Ok(None);
                }
                return Err(error);
            }
        };
        enum CommitOutcome {
            Done,
            Duplicate,
            Stale,
        }
        let outcome = {
            let _guard = self.inner.session_mutation.lock().await;
            let (is_current, duplicate) = {
                let runtime = lock_runtime(&self.inner.runtime);
                (
                    Self::pending_matches(&runtime, &pending),
                    Self::completed_matches_locked(&runtime, &pending),
                )
            };
            if !is_current {
                if duplicate {
                    CommitOutcome::Duplicate
                } else {
                    CommitOutcome::Stale
                }
            } else {
                let provider = pending.provider.clone();
                let profile_with_schema = with_provider_profile_schema(&provider, &profile);
                let committed = repo
                    .commit_session(
                        &pending.expected_session,
                        &provider,
                        &token_set,
                        &profile_with_schema,
                    )
                    .await?;
                if !committed {
                    return Err(ServiceError::new("OAuth 会话已变化，请重新发起登录"));
                }
                {
                    let mut runtime = lock_runtime(&self.inner.runtime);
                    runtime.session_generation += 1;
                    let generation = runtime.flow_start_generation;
                    runtime.pending = None;
                    runtime.completed_polling = Some(CompletedPollingState {
                        state: pending.state.clone(),
                        generation,
                        expires_at_ms: self.now() + COMPLETED_POLLING_STATE_GRACE_MS,
                        provider: pending.provider.clone(),
                    });
                }
                CommitOutcome::Done
            }
        };
        match outcome {
            CommitOutcome::Duplicate => Ok(Some(self.completed_duplicate_result(&pending))),
            CommitOutcome::Stale => Ok(None),
            CommitOutcome::Done => {
                self.emit_session_change("signed-in");
                Ok(Some(session_callback_result(&pending.provider, &profile)))
            }
        }
    }

    // ------------------------------------------------------------------
    // Callback
    // ------------------------------------------------------------------

    pub async fn handle_callback(&self, callback_url: &str) -> ServiceResult<Json> {
        let parsed = url::Url::parse(callback_url)
            .map_err(|error| ServiceError::new(format!("Invalid URL: {error}")))?;
        // Expire stale pending flows (system clock for short flows, monotonic
        // clock for polling flows) before evaluating the callback.
        {
            let mut runtime = lock_runtime(&self.inner.runtime);
            if let Some(pending) = runtime.pending.clone() {
                let expired = match &pending.polling {
                    Some(polling) => self.monotonic_now() >= polling.expires_at_monotonic,
                    None => self.now() >= pending.expires_at_ms,
                };
                if expired {
                    let polling_flow = pending.polling.is_some();
                    let generation = pending.flow_start_generation;
                    runtime.pending = None;
                    if polling_flow {
                        runtime.expired_polling_generation = Some(generation);
                    }
                }
            }
        }
        let pending = lock_runtime(&self.inner.runtime).pending.clone();
        let pairs: Vec<(String, String)> = parsed.query_pairs().into_owned().collect();
        let attribution = crate::oauth::types::parse_oauth_login_attribution(&pairs);
        let Some(pending) = pending else {
            let callback_state = query_trimmed(&pairs, "state")
                .map(|value| value.trim().to_owned())
                .filter(|value| !value.is_empty());
            let completed = lock_runtime(&self.inner.runtime).completed_polling.clone();
            let generation = lock_runtime(&self.inner.runtime).flow_start_generation;
            let matches = callback_state.as_deref().is_some()
                && completed
                    .as_ref()
                    .map(|completed| {
                        Some(completed.state.as_str()) == callback_state.as_deref()
                            && completed.generation == generation
                            && self.now() < completed.expires_at_ms
                    })
                    .unwrap_or(false);
            if matches {
                let completed = completed.expect("matched");
                let repo = self.repo()?;
                let _guard = self.inner.session_mutation.lock().await;
                let still_valid = {
                    let runtime = lock_runtime(&self.inner.runtime);
                    runtime.pending.is_none()
                        && runtime.completed_polling.as_ref() == Some(&completed)
                        && completed.generation == runtime.flow_start_generation
                };
                if still_valid {
                    if let Some(attribution) = &attribution {
                        repo.save_login_attribution(attribution).await?;
                    }
                }
                return Ok(duplicate_callback_result(&completed.provider));
            }
            return Err(ServiceError::new("OAuth state 不匹配或已过期"));
        };
        let callback_state = query_trimmed(&pairs, "state");
        if callback_state.as_deref() != Some(pending.state.as_str()) {
            return Err(ServiceError::new("OAuth state 不匹配或已过期"));
        }
        if attribution.is_some() && !has_authorization_code(&pairs) {
            let repo = self.repo()?;
            {
                let mut runtime = lock_runtime(&self.inner.runtime);
                let current = runtime.pending.as_mut();
                let Some(current) = current else {
                    return Err(ServiceError::new("OAuth state 不匹配或已过期"));
                };
                if current.instance_id != pending.instance_id {
                    return Err(ServiceError::new("OAuth state 不匹配或已过期"));
                }
                if current.phase == PendingPhase::AwaitingCodeAfterAttribution {
                    return Err(ServiceError::new("OAuth 归因回调已处理"));
                }
                current.phase = PendingPhase::AwaitingCodeAfterAttribution;
            }
            if let Some(attribution) = &attribution {
                if let Err(error) = repo.save_login_attribution(attribution).await {
                    let mut runtime = lock_runtime(&self.inner.runtime);
                    if let Some(current) = runtime.pending.as_mut() {
                        if current.instance_id == pending.instance_id {
                            current.phase = PendingPhase::AwaitingAttributionOrCode;
                        }
                    }
                    return Err(error);
                }
                return Ok(attribution_callback_result(&pending.provider, attribution));
            }
        }
        if pending.provider == ZAI_CN_PROVIDER_ID && pending.polling.is_some() {
            let repo = self.repo()?;
            let generation = lock_runtime(&self.inner.runtime).flow_start_generation;
            let _guard = self.inner.session_mutation.lock().await;
            let same_flow = {
                let runtime = lock_runtime(&self.inner.runtime);
                runtime.flow_start_generation == generation
                    && (Self::pending_matches(&runtime, &pending)
                        || (runtime.pending.is_none()
                            && runtime
                                .completed_polling
                                .as_ref()
                                .map(|completed| {
                                    completed.state == pending.state
                                        && completed.generation == generation
                                        && self.now() < completed.expires_at_ms
                                })
                                .unwrap_or(false)))
            };
            if same_flow {
                if let Some(attribution) = &attribution {
                    repo.save_login_attribution(attribution).await?;
                }
            }
            return Ok(Json::Null);
        }
        self.http_client()?;
        let adapter = self.get_adapter(&pending.provider)?;
        let fallback_profile = OAuthUserProfile::fallback();
        let callback_now_ms = self.now();
        let result = self
            .run_pending_session_completion(pending.clone(), attribution, move || {
                let adapter = Arc::clone(&adapter);
                let callback_url = callback_url.to_owned();
                let pending = pending.clone();
                async move {
                    let callback = adapter.parse_callback_params(&callback_url)?;
                    let context = OAuthProviderContext {
                        provider_id: pending.provider.clone(),
                        state: callback.state.clone(),
                        redirect_uri: pending
                            .redirect_uri
                            .clone()
                            .unwrap_or_else(|| adapter.redirect_uri()),
                        now_ms: callback_now_ms,
                    };
                    let token_set = adapter.exchange_token(&callback, &context).await?;
                    let mut profile = fallback_profile;
                    if adapter.supports_user_info() {
                        if let Ok(fetched) = adapter.fetch_user_info(&token_set, &context).await {
                            profile = fetched;
                        }
                    }
                    Ok((token_set, profile))
                }
            })
            .await?;
        Ok(result.unwrap_or(Json::Null))
    }

    // ------------------------------------------------------------------
    // Refresh token
    // ------------------------------------------------------------------

    pub async fn refresh_token(&self, provider: Option<String>) -> ServiceResult<()> {
        let generation = lock_runtime(&self.inner.runtime).session_generation;
        let repo = self.repo()?;
        let target_provider = match provider {
            Some(provider) => provider,
            None => repo.load_active_provider().await?.unwrap_or_default(),
        };
        if target_provider.is_empty() {
            return Err(ServiceError::new("当前没有可用的登录 provider"));
        }
        let adapter = self.get_enabled_adapter(&target_provider)?;
        if !adapter.supports_refresh_token() {
            return Err(ServiceError::new(format!(
                "{} OAuth 暂未提供 refresh token 交换接口，请重新登录",
                adapter.meta().display_name
            )));
        }
        let snapshot = repo.load_session_snapshot().await?;
        if snapshot.active_provider().as_deref() != Some(target_provider.as_str()) {
            return Err(ServiceError::new(
                "只能刷新当前 App 登录 provider，请重新登录",
            ));
        }
        let Some(token_set) = repo.token_set_from_snapshot(&snapshot, &target_provider) else {
            return Err(ServiceError::new("当前账号缺少 refresh_token，请重新登录"));
        };
        if token_set
            .refresh_token
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .is_none()
        {
            return Err(ServiceError::new("当前账号缺少 refresh_token，请重新登录"));
        }
        let context = OAuthProviderContext {
            provider_id: target_provider.clone(),
            state: String::new(),
            redirect_uri: adapter.redirect_uri(),
            now_ms: self.now(),
        };
        self.http_client()?;
        let refreshed = adapter.refresh_token(&token_set, &context).await?;
        let merged = token_set.merge_refreshed(refreshed);
        let _guard = self.inner.session_mutation.lock().await;
        if lock_runtime(&self.inner.runtime).session_generation != generation {
            return Ok(());
        }
        repo.save_token_set(&target_provider, &merged, Some(&snapshot))
            .await?;
        Ok(())
    }

    // ------------------------------------------------------------------
    // Logout and cancellation
    // ------------------------------------------------------------------

    pub async fn logout(&self, provider: Option<String>) -> ServiceResult<()> {
        let repo = self.repo()?;
        let Some(provider) = provider else {
            let logged_out = self.logout_active_session_unguarded(false).await?;
            if !logged_out {
                return Err(ServiceError::new("OAuth 会话已变化，请重新退出"));
            }
            return Ok(());
        };
        let logged_out_identity: Option<Option<String>> = {
            let _guard = self.inner.session_mutation.lock().await;
            let snapshot = repo.load_session_snapshot().await?;
            let active_provider = snapshot.active_provider();
            if active_provider.as_deref() != Some(provider.as_str()) {
                None
            } else {
                let account_identity = repo
                    .profile_from_snapshot(&snapshot, &provider)
                    .map(|profile| profile.id);
                if !repo.clear_active_session(Some(&snapshot)).await? {
                    return Err(ServiceError::new("OAuth 会话已变化，请重新退出"));
                }
                lock_runtime(&self.inner.runtime).session_generation += 1;
                Some(account_identity)
            }
        };
        if let Some(account_identity) = &logged_out_identity {
            self.emit_session_change("signed-out");
            self.notify_provider_logout(&provider, account_identity.as_deref())
                .await?;
        }
        self.cancel_pending(Some(provider)).await?;
        Ok(())
    }

    async fn logout_active_session_unguarded(
        &self,
        ignore_notify_error: bool,
    ) -> ServiceResult<bool> {
        let repo = self.repo()?;
        let result = {
            let _guard = self.inner.session_mutation.lock().await;
            let snapshot = repo.load_session_snapshot().await?;
            let active_provider = snapshot.active_provider();
            let account_identity = active_provider
                .as_deref()
                .and_then(|provider| repo.profile_from_snapshot(&snapshot, provider))
                .map(|profile| profile.id);
            if !repo.clear_active_session(Some(&snapshot)).await? {
                // Upstream returns a "not current" marker for a failed CAS.
                return Err(ServiceError::new("OAuth 会话已变化，请重新退出"));
            }
            lock_runtime(&self.inner.runtime).session_generation += 1;
            (active_provider, account_identity)
        };
        let (active_provider, account_identity) = result;
        self.emit_session_change("signed-out");
        if let Some(active_provider) = active_provider {
            self.cancel_pending(Some(active_provider.clone())).await?;
            if let Err(error) = self
                .notify_provider_logout(&active_provider, account_identity.as_deref())
                .await
            {
                if ignore_notify_error {
                    tracing::warn!(error = %error, "Unauthorized session provider cleanup failed");
                } else {
                    return Err(error);
                }
            }
        }
        Ok(true)
    }

    pub async fn logout_all(&self) -> ServiceResult<()> {
        let repo = self.repo()?;
        let providers: Vec<String> = self.inner.adapters.keys().cloned().collect();
        let identities = {
            let _guard = self.inner.session_mutation.lock().await;
            let snapshot = repo.load_session_snapshot().await?;
            let mut identities: BTreeMap<String, Option<String>> = BTreeMap::new();
            for provider in &providers {
                identities.insert(
                    provider.clone(),
                    repo.profile_from_snapshot(&snapshot, provider)
                        .map(|profile| profile.id),
                );
            }
            if !repo.clear_session(&snapshot).await? {
                return Err(ServiceError::new("OAuth 会话已变化，请重新退出"));
            }
            lock_runtime(&self.inner.runtime).session_generation += 1;
            identities
        };
        self.emit_session_change("signed-out");
        self.cancel_pending(None).await?;
        for provider in &providers {
            let identity = identities.get(provider).cloned().flatten();
            self.notify_provider_logout(provider, identity.as_deref())
                .await?;
        }
        Ok(())
    }

    pub async fn cancel_pending(&self, provider: Option<String>) -> ServiceResult<()> {
        let _guard = self.inner.session_mutation.lock().await;
        let mut runtime = lock_runtime(&self.inner.runtime);
        if let Some(provider) = provider.as_deref() {
            if runtime.pending.is_none() {
                if let Some(flow_provider) = runtime.flow_start_provider.as_deref() {
                    if flow_provider != provider {
                        return Ok(());
                    }
                }
            } else if runtime
                .pending
                .as_ref()
                .map(|pending| pending.provider.as_str())
                != Some(provider)
            {
                return Ok(());
            }
        }
        runtime.flow_start_generation += 1;
        runtime.flow_start_provider = None;
        Self::clear_pending_state_locked(&mut runtime);
        Ok(())
    }

    async fn notify_provider_logout(
        &self,
        provider: &str,
        account_identity: Option<&str>,
    ) -> ServiceResult<()> {
        if let Some(handler) = &self.inner.on_provider_logout {
            handler
                .on_provider_logout(provider, account_identity)
                .await?;
        }
        Ok(())
    }
}
