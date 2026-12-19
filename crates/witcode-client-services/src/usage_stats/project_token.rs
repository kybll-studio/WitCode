//! Project Access Token (PAT) issuance client and persisted project-location
//! cache. Ports `packages/shared/src/project-access-token-client.ts` and
//! `packages/shared/src/project-access-token.ts` behavior needed by the
//! Coding Plan usage/entitlement flows.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use reqwest::header::{HeaderMap, HeaderName, HeaderValue};
use reqwest::Method;
use serde_json::{json, Value as Json};
use sha2::{Digest, Sha256};

use crate::credentials::CredentialAccess;
use crate::error::{ServiceError, ServiceResult};
use crate::http::{slot_client, HttpClientSlot};
use crate::settings::WITCODE_VERSION;

const API_KEY_USAGE_SCENE_CODING_PLAN: i64 = 1;
const REQUEST_TIMEOUT: Duration = Duration::from_secs(15);
const REFRESH_LEAD_MS: i64 = 120_000;
const REFRESH_JITTER_MS: i64 = 60_000;
const REFRESH_RETRY_BACKOFF_MS: i64 = 5_000;
const SECOND_MS: i64 = 1_000;
const DEFAULT_ORG_NAME: &str = "默认机构";
const DEFAULT_PROJECT_NAME: &str = "默认项目";

#[derive(Debug, Clone)]
pub struct TeamScopeInput {
    pub organization_id: String,
    pub project_id: String,
}

#[derive(Debug, Clone)]
pub struct ProjectAccessTokenInput {
    pub origin: String,
    pub family: String,
    pub login_token: String,
    pub account_id: String,
    pub team: Option<TeamScopeInput>,
    pub rejected_project_token_fingerprint: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProjectAccessTokenMaterial {
    pub token: String,
    pub api_key_id: String,
    pub organization_id: String,
    pub project_id: String,
}

#[derive(Debug, Clone)]
struct CachedToken {
    token: String,
    fingerprint: String,
    expires_at: i64,
    refresh_at: i64,
}

#[derive(Debug, Default)]
struct SessionState {
    login_token: String,
    generation: u64,
    cache: HashMap<String, CachedToken>,
}

#[derive(Default)]
struct State {
    next_generation: u64,
    sessions: HashMap<String, SessionState>,
}

pub struct ProjectAccessTokenClient {
    http: HttpClientSlot,
    credentials: Arc<dyn CredentialAccess>,
    state: Mutex<State>,
    now: Arc<dyn Fn() -> i64 + Send + Sync>,
    timeout: Duration,
}

#[derive(Debug)]
#[allow(dead_code)]
enum PatRequestError {
    Transient(Option<u16>, Option<Duration>),
    HttpStatus(u16),
    InvalidResponse,
    Failed(String),
}

fn success_code(value: Option<&Json>) -> bool {
    match value {
        Some(Json::Number(number)) => {
            number.as_i64() == Some(200)
                || number.as_i64() == Some(0)
                || number.as_f64() == Some(0.0)
        }
        Some(Json::String(text)) => text == "200" || text == "0",
        _ => false,
    }
}

fn encode_uri_component(input: &str) -> String {
    let mut output = String::with_capacity(input.len());
    for byte in input.bytes() {
        let keep = byte.is_ascii_alphanumeric()
            || matches!(
                byte,
                b'-' | b'_' | b'.' | b'!' | b'~' | b'*' | b'\'' | b'(' | b')'
            );
        if keep {
            output.push(byte as char);
        } else {
            output.push_str(&format!("%{byte:02X}"));
        }
    }
    output
}

fn sha256_hex(input: &str) -> String {
    let digest = Sha256::digest(input.as_bytes());
    digest.iter().map(|byte| format!("{byte:02x}")).collect()
}

fn headers_map(entries: &[(&str, String)]) -> HeaderMap {
    let mut map = HeaderMap::new();
    for (name, value) in entries {
        if let (Ok(name), Ok(value)) = (
            HeaderName::from_bytes(name.as_bytes()),
            HeaderValue::from_str(value),
        ) {
            map.insert(name, value);
        }
    }
    map
}

impl ProjectAccessTokenClient {
    pub fn new(http: HttpClientSlot, credentials: Arc<dyn CredentialAccess>) -> Self {
        Self {
            http,
            credentials,
            state: Mutex::new(State::default()),
            now: Arc::new(|| chrono::Utc::now().timestamp_millis()),
            timeout: REQUEST_TIMEOUT,
        }
    }

    pub fn with_now(mut self, now: Arc<dyn Fn() -> i64 + Send + Sync>) -> Self {
        self.now = now;
        self
    }

    pub fn clear(&self) {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        state.sessions.clear();
    }

    fn session_key(origin: &str, family: &str) -> String {
        format!("{origin}\u{0}{family}")
    }

    fn current_generation(
        &self,
        session_key: &str,
        login_token: &str,
    ) -> (u64, Option<CachedToken>, String) {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let needs_new_session = match state.sessions.get(session_key) {
            Some(session) => session.login_token != login_token,
            None => true,
        };
        if needs_new_session {
            state.next_generation += 1;
            let generation = state.next_generation;
            state.sessions.insert(
                session_key.to_owned(),
                SessionState {
                    login_token: login_token.to_owned(),
                    generation,
                    cache: HashMap::new(),
                },
            );
        }
        let session = state
            .sessions
            .get(session_key)
            .expect("session inserted above");
        (session.generation, None, session.login_token.clone())
    }

    fn assert_generation(&self, session_key: &str, generation: u64) -> ServiceResult<()> {
        let state = self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let matches = state
            .sessions
            .get(session_key)
            .map(|session| session.generation == generation)
            .unwrap_or(false);
        if matches {
            Ok(())
        } else {
            Err(
                ServiceError::new("project_token_scope_invalidated").with_code(
                    witcode_rpc::Value::String("project_token_scope_invalidated".to_owned()),
                ),
            )
        }
    }

    fn cached_token(&self, session_key: &str, scope_key: &str) -> Option<CachedToken> {
        let state = self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        state
            .sessions
            .get(session_key)
            .and_then(|session| session.cache.get(scope_key))
            .cloned()
    }

    fn clear_rejected_fingerprint(&self, session_key: &str, scope_key: &str, fingerprint: &str) {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some(session) = state.sessions.get_mut(session_key) {
            if let Some(cached) = session.cache.get(scope_key) {
                if cached.fingerprint == fingerprint {
                    session.cache.remove(scope_key);
                }
            }
        }
    }

    fn store_token(
        &self,
        session_key: &str,
        generation: u64,
        scope_key: &str,
        token: CachedToken,
    ) -> ServiceResult<()> {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let Some(session) = state.sessions.get_mut(session_key) else {
            return Err(ServiceError::new("project_token_scope_invalidated"));
        };
        if session.generation != generation {
            return Err(ServiceError::new("project_token_scope_invalidated"));
        }
        session.cache.insert(scope_key.to_owned(), token);
        Ok(())
    }

    async fn request_json(
        &self,
        method: Method,
        url: &str,
        headers: &[(&str, String)],
        body: Option<Json>,
    ) -> Result<Json, PatRequestError> {
        let http = match slot_client(&self.http) {
            Ok(client) => client,
            Err(error) => return Err(PatRequestError::Failed(error.to_string())),
        };
        let mut builder = http
            .request(method, url)
            .timeout(self.timeout)
            .headers(headers_map(headers));
        if let Some(body) = body {
            let text =
                serde_json::to_string(&body).map_err(|_| PatRequestError::InvalidResponse)?;
            builder = builder.body(text);
        }
        let response = match builder.send().await {
            Ok(response) => response,
            Err(error) => {
                if error.is_timeout() {
                    return Err(PatRequestError::Transient(None, None));
                }
                return Err(PatRequestError::Transient(None, None));
            }
        };
        let status = response.status();
        let retry_after = response
            .headers()
            .get("retry-after")
            .and_then(|value| value.to_str().ok())
            .and_then(parse_retry_after);
        let text = response
            .text()
            .await
            .map_err(|_| PatRequestError::Transient(None, None))?;
        if status.as_u16() == 404 {
            return Ok(json!({ "code": 404 }));
        }
        if !status.is_success() {
            if status.as_u16() == 429 || (status.as_u16() >= 500 && status.as_u16() < 600) {
                return Err(PatRequestError::Transient(
                    Some(status.as_u16()),
                    retry_after,
                ));
            }
            if status.as_u16() >= 200 && status.as_u16() < 300 {
                return Err(PatRequestError::InvalidResponse);
            }
            return Err(PatRequestError::HttpStatus(status.as_u16()));
        }
        serde_json::from_str::<Json>(&text).map_err(|_| PatRequestError::InvalidResponse)
    }

    async fn read_envelope_data(
        &self,
        method: Method,
        url: &str,
        headers: &[(&str, String)],
        body: Option<Json>,
    ) -> ServiceResult<Json> {
        let raw = self
            .request_json(method, url, headers, body)
            .await
            .map_err(map_pat_error)?;
        let Some(object) = raw.as_object() else {
            return Err(ServiceError::new("project_token_invalid_response"));
        };
        if !success_code(object.get("code")) {
            return Err(ServiceError::new("project_token_invalid_response"));
        }
        Ok(object.get("data").cloned().unwrap_or(Json::Null))
    }

    pub async fn resolve(
        &self,
        input: &ProjectAccessTokenInput,
    ) -> ServiceResult<ProjectAccessTokenMaterial> {
        slot_client(&self.http)?;
        let origin_url = url::Url::parse(input.origin.trim())
            .map_err(|_| ServiceError::new("project_token_request_failed"))?;
        let origin = origin_url.origin().ascii_serialization();
        let trimmed_login = input.login_token.trim();
        let login_token =
            if trimmed_login.len() >= 7 && trimmed_login[..7].eq_ignore_ascii_case("bearer ") {
                trimmed_login[7..].trim().to_owned()
            } else {
                trimmed_login.to_owned()
            };
        if login_token.is_empty() || input.account_id.trim().is_empty() {
            return Err(ServiceError::new("project_token_login_required"));
        }
        let session_key = Self::session_key(&origin, &input.family);
        let (generation, _unused, _token_copy) =
            self.current_generation(&session_key, &login_token);
        let selection = if input.team.is_some() {
            None
        } else {
            Some("non-team")
        };
        let team_json = match &input.team {
            Some(team) => json!({
                "organizationId": team.organization_id,
                "projectId": team.project_id
            }),
            None => Json::Null,
        };
        let selection_json = match selection {
            Some(value) => Json::String(value.to_owned()),
            None => Json::Null,
        };
        let storage_payload = json!([
            origin,
            input.family,
            input.account_id.trim(),
            team_json,
            API_KEY_USAGE_SCENE_CODING_PLAN,
            selection_json
        ]);
        let storage_key = format!(
            "project-key-location:v1:{}",
            encode_uri_component(&serde_json::to_string(&storage_payload).unwrap_or_default())
        );
        let result = self
            .resolve_inner(
                input,
                &origin,
                &login_token,
                &storage_key,
                session_key.clone(),
                generation,
            )
            .await;
        self.assert_generation(&session_key, generation)?;
        result
    }

    async fn resolve_inner(
        &self,
        input: &ProjectAccessTokenInput,
        origin: &str,
        login_token: &str,
        storage_key: &str,
        session_key: String,
        generation: u64,
    ) -> ServiceResult<ProjectAccessTokenMaterial> {
        let account_id = input.account_id.trim();
        let mut location: Option<Location> = None;
        if let Ok(Some(saved)) = self.credentials.load(storage_key) {
            if let Ok(parsed) = serde_json::from_str::<Json>(&saved) {
                if let Some(parsed_location) = parse_location(&parsed) {
                    let team_ok = match &input.team {
                        Some(team) => {
                            parsed_location.organization_id == team.organization_id.trim()
                                && parsed_location.project_id == team.project_id.trim()
                        }
                        None => true,
                    };
                    if team_ok {
                        location = Some(parsed_location);
                    }
                }
            }
        }
        let location = match location {
            Some(location) => location,
            None => {
                let resolved = self.resolve_location(input, origin, login_token).await?;
                self.assert_generation(&session_key, generation)?;
                let serialized = serde_json::to_string(&json!({
                    "organizationId": resolved.organization_id,
                    "projectId": resolved.project_id,
                    "apiKeyId": resolved.api_key_id,
                }))
                .unwrap_or_default();
                if let Err(error) = self.credentials.save(storage_key, &serialized) {
                    tracing::warn!(
                        target: "witcode.usage_stats",
                        error = %error,
                        "failed to persist project key location cache"
                    );
                }
                self.assert_generation(&session_key, generation)?;
                resolved
            }
        };
        let scope_payload = json!([
            origin,
            input.family,
            account_id,
            location.organization_id,
            location.project_id,
            location.api_key_id,
            API_KEY_USAGE_SCENE_CODING_PLAN,
            generation
        ]);
        let scope_key = serde_json::to_string(&scope_payload).unwrap_or_default();
        if let Some(rejected) = &input.rejected_project_token_fingerprint {
            self.clear_rejected_fingerprint(&session_key, &scope_key, rejected);
        }
        let cached = self.cached_token(&session_key, &scope_key);
        let now = (self.now)();
        if let Some(cached) = &cached {
            if now < cached.refresh_at.min(cached.expires_at) {
                return Ok(ProjectAccessTokenMaterial {
                    token: cached.token.clone(),
                    api_key_id: location.api_key_id,
                    organization_id: location.organization_id,
                    project_id: location.project_id,
                });
            }
        }
        let issue_result = self
            .issue_access_token(
                input,
                origin,
                login_token,
                &location,
                &session_key,
                generation,
            )
            .await;
        self.assert_generation(&session_key, generation)?;
        match issue_result {
            Ok(value) => Ok(ProjectAccessTokenMaterial {
                token: value.token,
                api_key_id: location.api_key_id,
                organization_id: location.organization_id,
                project_id: location.project_id,
            }),
            Err(error) => {
                if let Some(cached) = &cached {
                    if now < cached.expires_at && error.is_transient() {
                        let new_refresh = (now + REFRESH_RETRY_BACKOFF_MS).min(cached.expires_at);
                        let mut updated = cached.clone();
                        updated.refresh_at = new_refresh;
                        let _ = self.store_token(&session_key, generation, &scope_key, updated);
                        return Ok(ProjectAccessTokenMaterial {
                            token: cached.token.clone(),
                            api_key_id: location.api_key_id,
                            organization_id: location.organization_id,
                            project_id: location.project_id,
                        });
                    }
                }
                {
                    let mut state = self
                        .state
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner());
                    if let Some(session) = state.sessions.get_mut(&session_key) {
                        if session.generation == generation {
                            session.cache.remove(&scope_key);
                        }
                    }
                }
                Err(error.into_service_error())
            }
        }
    }

    async fn resolve_location(
        &self,
        input: &ProjectAccessTokenInput,
        origin: &str,
        login_token: &str,
    ) -> ServiceResult<Location> {
        let mut headers: Vec<(&str, String)> = vec![
            ("Authorization", login_token.to_owned()),
            ("Content-Type", "application/json".to_owned()),
        ];
        let customer = self
            .read_envelope_data(
                Method::GET,
                &format!("{origin}/api/biz/customer/getCustomerInfo"),
                &headers,
                None,
            )
            .await?;
        let organizations = parse_customer_info(&customer)?;
        let (organization_id, project_id) = if let Some(team) = &input.team {
            let wanted_org = team.organization_id.trim();
            let wanted_project = team.project_id.trim();
            let found = organizations.iter().any(|org| {
                org.organization_id.trim() == wanted_org
                    && org
                        .projects
                        .iter()
                        .any(|project| project.project_id.trim() == wanted_project)
            });
            if !found {
                return Err(ServiceError::new("project_token_project_unavailable"));
            }
            (
                team.organization_id.trim().to_owned(),
                team.project_id.trim().to_owned(),
            )
        } else {
            let mut personal: Vec<(&OrganizationInfo, Vec<&ProjectInfo>)> = Vec::new();
            for org in &organizations {
                let projects: Vec<&ProjectInfo> = org
                    .projects
                    .iter()
                    .filter(|project| project.project_type.as_deref() != Some("2"))
                    .collect();
                if !org.organization_id.is_empty() && !projects.is_empty() {
                    personal.push((org, projects));
                }
            }
            let selected = personal
                .iter()
                .find(|(org, _)| {
                    org.organization_name
                        .as_deref()
                        .map(|name| name.contains(DEFAULT_ORG_NAME))
                        .unwrap_or(false)
                })
                .or_else(|| personal.first());
            let Some((org, projects)) = selected else {
                return Err(ServiceError::new("project_token_project_unavailable"));
            };
            let project = projects
                .iter()
                .find(|project| {
                    project
                        .project_name
                        .as_deref()
                        .map(|name| name.contains(DEFAULT_PROJECT_NAME))
                        .unwrap_or(false)
                })
                .or_else(|| projects.first());
            let Some(project) = project else {
                return Err(ServiceError::new("project_token_project_unavailable"));
            };
            if org.organization_id.is_empty() || project.project_id.is_empty() {
                return Err(ServiceError::new("project_token_project_unavailable"));
            }
            (org.organization_id.clone(), project.project_id.clone())
        };
        let url = format!(
            "{origin}/api/biz/v1/organization/{}/projects/{}/api_keys",
            encode_uri_component(&organization_id),
            encode_uri_component(&project_id)
        );
        let name = if input.team.is_some() {
            "witcode-team-api-key"
        } else {
            "witcode-api-key"
        };
        let mut key_headers: Vec<(&str, String)> = headers.clone();
        if input.team.is_some() {
            key_headers = vec![
                ("Authorization", login_token.to_owned()),
                ("Content-Type", "application/json".to_owned()),
                ("bigmodel-organization", organization_id.clone()),
                ("bigmodel-project", project_id.clone()),
            ];
        } else {
            let auth = if input.family == "zai" {
                format!("Bearer {login_token}")
            } else {
                login_token.to_owned()
            };
            key_headers[0] = ("Authorization", auth);
        }
        headers = key_headers.clone();
        let list_data = self
            .read_envelope_data(Method::GET, &url, &headers, None)
            .await?;
        let Some(list) = list_data.as_array() else {
            return Err(ServiceError::new("project_token_invalid_response"));
        };
        let candidate = list.iter().find(|entry| {
            let Some(object) = entry.as_object() else {
                return false;
            };
            if object.get("name").and_then(Json::as_str) != Some(name) {
                return false;
            }
            if input.team.is_some() {
                match parse_key(entry) {
                    Some(key) => key.key_type == Some(2.0),
                    None => false,
                }
            } else {
                true
            }
        });
        let raw_key = match candidate {
            Some(candidate) => candidate.clone(),
            None => {
                let mut body = serde_json::Map::new();
                body.insert("name".to_owned(), Json::String(name.to_owned()));
                if input.team.is_some() {
                    body.insert("keyType".to_owned(), Json::Number(2.into()));
                }
                body.insert(
                    "usageScene".to_owned(),
                    Json::Number(API_KEY_USAGE_SCENE_CODING_PLAN.into()),
                );
                self.read_envelope_data(Method::POST, &url, &headers, Some(Json::Object(body)))
                    .await?
            }
        };
        let Some(key) = parse_key(&raw_key) else {
            return Err(ServiceError::new("project_token_invalid_response"));
        };
        if input.team.is_some() && (key.name.as_deref() != Some(name) || key.key_type != Some(2.0))
        {
            return Err(ServiceError::new("project_token_invalid_response"));
        }
        Ok(Location {
            organization_id,
            project_id,
            api_key_id: key.api_key,
        })
    }

    async fn issue_access_token(
        &self,
        input: &ProjectAccessTokenInput,
        origin: &str,
        login_token: &str,
        location: &Location,
        session_key: &str,
        generation: u64,
    ) -> Result<AccessTokenValue, PatServiceError> {
        let url = format!(
            "{origin}/api/biz/v1/organization/{}/projects/{}/api_keys/{}/access_tokens",
            encode_uri_component(&location.organization_id),
            encode_uri_component(&location.project_id),
            encode_uri_component(&location.api_key_id)
        );
        let headers = vec![
            ("Authorization", format!("Bearer {login_token}")),
            ("Content-Type", "application/json".to_owned()),
        ];
        let body = json!({
            "clientType": "zcode",
            "clientVersion": WITCODE_VERSION
        });
        let started_at = (self.now)();
        let mut attempt = 1;
        let raw = loop {
            match self
                .request_json(Method::POST, &url, &headers, Some(body.clone()))
                .await
            {
                Ok(raw) => break raw,
                Err(error) => {
                    let retryable = matches!(error, PatRequestError::Transient(_, _));
                    if attempt >= 2 || !retryable {
                        return Err(convert_request_error(error));
                    }
                    if matches!(error, PatRequestError::Transient(Some(429), _)) {
                        tokio::time::sleep(Duration::from_millis(250)).await;
                    }
                    attempt += 1;
                }
            }
        };
        if raw
            .as_object()
            .and_then(|object| object.get("code"))
            .and_then(Json::as_i64)
            == Some(404)
        {
            let _ = self.credentials.delete(&format!(
                "project-key-location:v1:{}",
                encode_uri_component(&serde_json::to_string(&json!([
                    origin,
                    input.family,
                    input.account_id.trim(),
                    match &input.team {
                        Some(team) => json!({"organizationId": team.organization_id, "projectId": team.project_id}),
                        None => Json::Null,
                    },
                    API_KEY_USAGE_SCENE_CODING_PLAN,
                    if input.team.is_some() { Json::Null } else { Json::String("non-team".to_owned()) }
                ])).unwrap_or_default())
            ));
            return Err(PatServiceError::Fatal(
                "project_token_invalid_response".to_owned(),
            ));
        }
        let Some(object) = raw.as_object() else {
            return Err(PatServiceError::Fatal(
                "project_token_invalid_response".to_owned(),
            ));
        };
        if !success_code(object.get("code")) {
            return Err(PatServiceError::Fatal(
                "project_token_invalid_response".to_owned(),
            ));
        }
        let Some(mut data) = object.get("data").and_then(Json::as_object).cloned() else {
            return Err(PatServiceError::Fatal(
                "project_token_invalid_response".to_owned(),
            ));
        };
        if !data.contains_key("enable") {
            data.insert("enable".to_owned(), Json::Bool(true));
        }
        let enable = data.get("enable").and_then(Json::as_bool);
        match enable {
            Some(false) => Err(PatServiceError::Fatal("project_token_disabled".to_owned())),
            Some(true) => {
                let access_token = data
                    .get("accessToken")
                    .and_then(Json::as_str)
                    .map(str::trim)
                    .filter(|value| !value.is_empty())
                    .ok_or_else(|| {
                        PatServiceError::Fatal("project_token_invalid_response".to_owned())
                    })?
                    .to_owned();
                let token_type = data.get("tokenType").and_then(Json::as_str);
                if token_type != Some("Bearer") {
                    return Err(PatServiceError::Fatal(
                        "project_token_invalid_response".to_owned(),
                    ));
                }
                let expires_in = data
                    .get("expiresIn")
                    .and_then(Json::as_f64)
                    .filter(|value| value.is_finite() && *value > 0.0)
                    .ok_or_else(|| {
                        PatServiceError::Fatal("project_token_invalid_response".to_owned())
                    })?;
                let expires_at_field = data
                    .get("expiresAt")
                    .and_then(Json::as_f64)
                    .filter(|value| value.is_finite() && *value > 0.0);
                if expires_at_field.is_none() {
                    return Err(PatServiceError::Fatal(
                        "project_token_invalid_response".to_owned(),
                    ));
                }
                let expires_at = started_at + (expires_in * SECOND_MS as f64) as i64;
                let now = (self.now)();
                if expires_at <= now {
                    return Err(PatServiceError::Fatal(
                        "project_token_invalid_response".to_owned(),
                    ));
                }
                let jitter = (self.random_fraction() * REFRESH_JITTER_MS as f64) as i64;
                let fingerprint = sha256_hex(&access_token);
                let cached = CachedToken {
                    token: access_token.clone(),
                    fingerprint,
                    expires_at,
                    refresh_at: expires_at - REFRESH_LEAD_MS - jitter,
                };
                let scope_payload = json!([
                    origin,
                    input.family,
                    input.account_id.trim(),
                    location.organization_id,
                    location.project_id,
                    location.api_key_id,
                    API_KEY_USAGE_SCENE_CODING_PLAN,
                    generation
                ]);
                let scope_key = serde_json::to_string(&scope_payload).unwrap_or_default();
                self.store_token(session_key, generation, &scope_key, cached)
                    .map_err(|error| PatServiceError::Fatal(error.message))?;
                Ok(AccessTokenValue {
                    token: access_token,
                })
            }
            None => Err(PatServiceError::Fatal(
                "project_token_invalid_response".to_owned(),
            )),
        }
    }

    fn random_fraction(&self) -> f64 {
        let bytes = uuid::Uuid::new_v4().into_bytes();
        let value = u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]);
        f64::from(value) / 4_294_967_295.0
    }
}

struct Location {
    organization_id: String,
    project_id: String,
    api_key_id: String,
}

struct AccessTokenValue {
    token: String,
}

#[derive(Debug)]
#[allow(dead_code)]
enum PatServiceError {
    Fatal(String),
    Transient(Option<u16>, Option<Duration>),
}

impl PatServiceError {
    fn is_transient(&self) -> bool {
        matches!(self, Self::Transient(_, _))
    }

    fn into_service_error(self) -> ServiceError {
        match self {
            Self::Fatal(code) => ServiceError::new(code),
            Self::Transient(status, _) => {
                let code = match status {
                    Some(429) => "project_token_http_429".to_owned(),
                    Some(value) if (500..600).contains(&value) => {
                        format!("project_token_http_{value}")
                    }
                    _ => "project_token_network_error".to_owned(),
                };
                ServiceError::new(code)
            }
        }
    }
}

fn convert_request_error(error: PatRequestError) -> PatServiceError {
    match error {
        PatRequestError::Transient(status, retry_after) => {
            PatServiceError::Transient(status, retry_after)
        }
        PatRequestError::HttpStatus(status) => {
            PatServiceError::Fatal(format!("project_token_http_{status}"))
        }
        PatRequestError::InvalidResponse => {
            PatServiceError::Fatal("project_token_invalid_response".to_owned())
        }
        PatRequestError::Failed(_) => {
            PatServiceError::Fatal("project_token_request_failed".to_owned())
        }
    }
}

fn map_pat_error(error: PatRequestError) -> ServiceError {
    convert_request_error(error).into_service_error()
}

fn parse_retry_after(value: &str) -> Option<Duration> {
    let trimmed = value.trim();
    if trimmed.is_empty() {
        return None;
    }
    if let Ok(seconds) = trimmed.parse::<f64>() {
        if seconds.is_finite() && seconds >= 0.0 {
            return Some(Duration::from_secs_f64(seconds));
        }
    }
    None
}

fn parse_location(value: &Json) -> Option<Location> {
    let object = value.as_object()?;
    let non_empty = |key: &str| -> Option<String> {
        object
            .get(key)
            .and_then(Json::as_str)
            .filter(|text| !text.is_empty())
            .map(ToOwned::to_owned)
    };
    Some(Location {
        organization_id: non_empty("organizationId")?,
        project_id: non_empty("projectId")?,
        api_key_id: non_empty("apiKeyId")?,
    })
}

struct ProjectInfo {
    project_id: String,
    project_name: Option<String>,
    project_type: Option<String>,
}

struct OrganizationInfo {
    organization_id: String,
    organization_name: Option<String>,
    projects: Vec<ProjectInfo>,
}

fn parse_customer_info(data: &Json) -> ServiceResult<Vec<OrganizationInfo>> {
    let Some(object) = data.as_object() else {
        return Err(ServiceError::new("project_token_invalid_response"));
    };
    let organizations = match object.get("organizations") {
        None | Some(Json::Null) => Vec::new(),
        Some(Json::Array(items)) => items.clone(),
        Some(_) => return Err(ServiceError::new("project_token_invalid_response")),
    };
    let mut result = Vec::new();
    for org_value in organizations {
        let Some(org) = org_value.as_object() else {
            return Err(ServiceError::new("project_token_invalid_response"));
        };
        let Some(organization_id) = org.get("organizationId").and_then(Json::as_str) else {
            return Err(ServiceError::new("project_token_invalid_response"));
        };
        let organization_name = match org.get("organizationName") {
            None | Some(Json::Null) => None,
            Some(Json::String(name)) => Some(name.clone()),
            Some(_) => return Err(ServiceError::new("project_token_invalid_response")),
        };
        let projects_values = match org.get("projects") {
            None => Vec::new(),
            Some(Json::Array(items)) => items.clone(),
            Some(_) => return Err(ServiceError::new("project_token_invalid_response")),
        };
        let mut projects = Vec::new();
        for project_value in projects_values {
            let Some(project) = project_value.as_object() else {
                return Err(ServiceError::new("project_token_invalid_response"));
            };
            let Some(project_id) = project.get("projectId").and_then(Json::as_str) else {
                return Err(ServiceError::new("project_token_invalid_response"));
            };
            let project_name = match project.get("projectName") {
                None | Some(Json::Null) => None,
                Some(Json::String(name)) => Some(name.clone()),
                Some(_) => return Err(ServiceError::new("project_token_invalid_response")),
            };
            let project_type = match project.get("projectType") {
                None | Some(Json::Null) => None,
                Some(Json::String(text)) => Some(text.clone()),
                Some(Json::Number(number)) => Some(number.to_string()),
                Some(_) => return Err(ServiceError::new("project_token_invalid_response")),
            };
            projects.push(ProjectInfo {
                project_id: project_id.to_owned(),
                project_name,
                project_type,
            });
        }
        result.push(OrganizationInfo {
            organization_id: organization_id.to_owned(),
            organization_name,
            projects,
        });
    }
    Ok(result)
}

struct ApiKeyInfo {
    api_key: String,
    name: Option<String>,
    key_type: Option<f64>,
}

fn parse_key(value: &Json) -> Option<ApiKeyInfo> {
    let object = value.as_object()?;
    let api_key = object
        .get("apiKey")
        .and_then(Json::as_str)
        .map(str::trim)
        .filter(|text| !text.is_empty())?
        .to_owned();
    let name = match object.get("name") {
        None | Some(Json::Null) => None,
        Some(Json::String(text)) => Some(text.clone()),
        Some(_) => return None,
    };
    let key_type = match object.get("keyType") {
        None | Some(Json::Null) => None,
        Some(Json::Number(number)) => number.as_f64(),
        Some(_) => return None,
    };
    Some(ApiKeyInfo {
        api_key,
        name,
        key_type,
    })
}
