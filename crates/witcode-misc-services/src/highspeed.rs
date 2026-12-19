//! `highspeed-card` service channel (mirrors upstream `highspeedCardService.ts`,
//! `highspeedHttpTransport.ts` and the shared highspeed schemas).

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use reqwest::{Client, Method};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value as Json};
use tokio::sync::watch;
use url::Url;
use uuid::Uuid;
use witcode_rpc::{
    BoxFuture, CancellationToken, ChannelServer, Error, EventListener, ServerChannel, Subscription,
    Value,
};
use witcode_shared::channels::service_channels::HIGHSPEED_CARD;

use crate::error::{ServiceError, ServiceResult};
use crate::http::{apply_headers, no_redirect_http_client, slot_client, HttpClientSlot};
use crate::model_selection::ModelSelection;
use crate::util::{lock, now_ms, StaticFuture};
use crate::wire::{
    args_from_value, event_not_found, json_f64, json_integer, json_to_value, method_not_found,
    optional_arg, required_arg, required_string_arg, value_to_json,
};

/// Provider error code returned when a highspeed card expires mid-turn.
pub const HIGHSPEED_CARD_EXPIRED_PROVIDER_ERROR_CODE: &str = "3402";
/// Hidden built-in highspeed providers per account family.
pub const HIGHSPEED_PROVIDER_ID_ZAI: &str = "account:zai-highspeed-card";
pub const HIGHSPEED_PROVIDER_ID_BIGMODEL: &str = "account:bigmodel-highspeed-card";
/// Draw body provider whitelist values.
pub const HIGHSPEED_DRAW_PROVIDER_ID_ZAI: &str = "builtin:zai-coding-plan";
pub const HIGHSPEED_DRAW_PROVIDER_ID_BIGMODEL: &str = "builtin:bigmodel-coding-plan";

const DEFAULT_WAIT_BUDGET_MS: u64 = 1000;
pub const HIGHSPEED_REQUEST_TIMEOUT_MS: u64 = 20_000;

pub fn resolve_highspeed_provider_id(family: &str) -> Option<&'static str> {
    match family {
        "zai" => Some(HIGHSPEED_PROVIDER_ID_ZAI),
        "bigmodel" => Some(HIGHSPEED_PROVIDER_ID_BIGMODEL),
        _ => None,
    }
}

/// Resolves the session provider id to the draw-body whitelist value.
pub fn resolve_highspeed_draw_provider_id(provider_id: &str) -> Option<&'static str> {
    match provider_id {
        "account:zai-individual-coding-plan" | "account:zai-team-coding-plan" => {
            Some(HIGHSPEED_DRAW_PROVIDER_ID_ZAI)
        }
        "account:bigmodel-individual-coding-plan" | "account:bigmodel-team-coding-plan" => {
            Some(HIGHSPEED_DRAW_PROVIDER_ID_BIGMODEL)
        }
        _ => None,
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HighspeedInferenceAuth {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub account_scope: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub owner_key: Option<String>,
    pub witcode_jwt: String,
    pub family: String,
    pub coding_plan_authorization: String,
    pub target_type: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub organization_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub project_id: Option<String>,
}

fn has_bearer_prefix(value: &str) -> bool {
    let bytes = value.as_bytes();
    bytes.len() >= 7 && bytes[..6].eq_ignore_ascii_case(b"bearer") && bytes[6].is_ascii_whitespace()
}

fn strip_bearer_prefix(value: &str) -> &str {
    if has_bearer_prefix(value) {
        value[7..].trim_start()
    } else {
        value
    }
}

/// Builds the Coding Plan double-JWT + team identity headers shared by draw
/// and accelerated inference requests.
pub fn build_highspeed_coding_plan_auth_headers(
    auth: &HighspeedInferenceAuth,
) -> ServiceResult<Vec<(String, String)>> {
    let witcode_jwt = auth.witcode_jwt.trim();
    let coding_plan_authorization = auth.coding_plan_authorization.trim();
    if witcode_jwt.is_empty() {
        return Err(ServiceError::new("highspeed request requires WitCode JWT"));
    }
    if coding_plan_authorization.is_empty() {
        return Err(ServiceError::new(
            "highspeed request requires Coding Plan jwt",
        ));
    }
    let organization_id = auth
        .organization_id
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty());
    let project_id = auth
        .project_id
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty());
    if auth.target_type == "TEAM" && (organization_id.is_none() || project_id.is_none()) {
        return Err(ServiceError::new(
            "highspeed team request requires organization and project",
        ));
    }
    let mut headers = Vec::with_capacity(6);
    headers.push((
        "Authorization".to_owned(),
        if has_bearer_prefix(witcode_jwt) {
            witcode_jwt.to_owned()
        } else {
            format!("Bearer {witcode_jwt}")
        },
    ));
    headers.push((
        "X-Bigmodel-Authorization".to_owned(),
        if has_bearer_prefix(coding_plan_authorization) {
            coding_plan_authorization.to_owned()
        } else {
            format!("Bearer {coding_plan_authorization}")
        },
    ));
    headers.push(("Bigmodel-Target-Type".to_owned(), auth.target_type.clone()));
    if auth.target_type == "TEAM" {
        headers.push((
            "Bigmodel-Organization".to_owned(),
            organization_id.unwrap_or_default().to_owned(),
        ));
        headers.push((
            "Bigmodel-Project".to_owned(),
            project_id.unwrap_or_default().to_owned(),
        ));
    }
    Ok(headers)
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HighspeedCardSnapshot {
    pub card_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub owner_key: Option<String>,
    pub task_id: String,
    pub provider: String,
    pub model: String,
    pub issued_at: i64,
    pub expires_at: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub regular_tps: Option<f64>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HighspeedCardUsage {
    pub card_id: String,
    pub prompt_tokens: i64,
    pub completion_tokens: i64,
    pub duration_seconds: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum HighspeedPrepareFallbackReason {
    Automation,
    Cooldown,
    DrawMiss,
    DrawTimeout,
    Expired,
    ForeignCard,
    NoCodingPlan,
    Unavailable,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HighspeedRequestAuth {
    pub api_key: String,
    pub headers: BTreeMap<String, String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HighspeedFallbackRule {
    pub reason: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub provider_error_code: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HighspeedSelectionFallback {
    pub provider_id: String,
    pub rules: Vec<HighspeedFallbackRule>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub target: Option<ModelSelection>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HighspeedTurnExecution {
    pub model_selection: ModelSelection,
    pub request_auth: HighspeedRequestAuth,
    pub selection_fallback: HighspeedSelectionFallback,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(
    tag = "kind",
    rename_all = "camelCase",
    rename_all_fields = "camelCase"
)]
pub enum HighspeedPrepareTurnResult {
    #[serde(rename = "accelerated")]
    Accelerated {
        card: Box<HighspeedCardSnapshot>,
        next_draw_at: i64,
        #[serde(skip_serializing_if = "Option::is_none")]
        execution: Option<Box<HighspeedTurnExecution>>,
    },
    #[serde(rename = "fallback")]
    Fallback {
        reason: HighspeedPrepareFallbackReason,
        #[serde(skip_serializing_if = "Option::is_none")]
        card: Option<Box<HighspeedCardSnapshot>>,
        next_draw_at: Option<i64>,
    },
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HighspeedServiceSnapshot {
    pub card: Option<HighspeedCardSnapshot>,
    pub next_draw_at: Option<i64>,
    pub drawing: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HighspeedPrepareTurnParams {
    pub task_id: String,
    pub provider_id: String,
    pub model: String,
    pub reasoning_level: Option<String>,
    pub automation_id: Option<String>,
    pub wait_budget_ms: Option<u64>,
}

impl HighspeedPrepareTurnParams {
    pub fn from_json(value: &Json) -> Result<Self, String> {
        let object = value
            .as_object()
            .ok_or_else(|| "params must be an object".to_owned())?;
        let task_id = object
            .get("taskId")
            .and_then(Json::as_str)
            .ok_or_else(|| "taskId must be a string".to_owned())?
            .to_owned();
        let provider_id = object
            .get("providerId")
            .and_then(Json::as_str)
            .ok_or_else(|| "providerId must be a string".to_owned())?
            .to_owned();
        let model = object
            .get("model")
            .and_then(Json::as_str)
            .ok_or_else(|| "model must be a string".to_owned())?
            .to_owned();
        let reasoning_level = match object.get("reasoningLevel") {
            None | Some(Json::Null) => None,
            Some(value) => Some(
                value
                    .as_str()
                    .ok_or_else(|| "reasoningLevel must be a string".to_owned())?
                    .to_owned(),
            ),
        };
        let automation_id = match object.get("automationId") {
            None | Some(Json::Null) => None,
            Some(value) => Some(
                value
                    .as_str()
                    .ok_or_else(|| "automationId must be a string".to_owned())?
                    .to_owned(),
            ),
        };
        let wait_budget_ms = match object.get("waitBudgetMs") {
            None | Some(Json::Null) => None,
            Some(value) => {
                let number = json_f64(value)
                    .filter(|number| number.is_finite())
                    .ok_or_else(|| "waitBudgetMs must be a number".to_owned())?;
                Some(if number <= 0.0 { 0 } else { number as u64 })
            }
        };
        Ok(Self {
            task_id,
            provider_id,
            model,
            reasoning_level,
            automation_id,
            wait_budget_ms,
        })
    }
}

/// Builds the per-turn accelerated execution material.
pub fn build_highspeed_turn_execution(
    card: &HighspeedCardSnapshot,
    auth: &HighspeedInferenceAuth,
    session_selection: ModelSelection,
) -> ServiceResult<HighspeedTurnExecution> {
    let provider_id = resolve_highspeed_provider_id(&auth.family)
        .ok_or_else(|| ServiceError::new("highspeed request requires known account family"))?;
    let reasoning_level = session_selection.reasoning_level().map(str::to_owned);
    let mut headers = BTreeMap::new();
    for (key, value) in build_highspeed_coding_plan_auth_headers(auth)? {
        headers.insert(key, value);
    }
    headers.insert("X-Highspeed-Card-ID".to_owned(), card.card_id.clone());
    Ok(HighspeedTurnExecution {
        model_selection: ModelSelection::with_reasoning(
            provider_id,
            card.model.clone(),
            reasoning_level,
        ),
        request_auth: HighspeedRequestAuth {
            api_key: auth.witcode_jwt.clone(),
            headers,
        },
        selection_fallback: HighspeedSelectionFallback {
            provider_id: provider_id.to_owned(),
            rules: vec![
                HighspeedFallbackRule {
                    reason: "highspeed_card_expired".to_owned(),
                    provider_error_code: Some(
                        HIGHSPEED_CARD_EXPIRED_PROVIDER_ERROR_CODE.to_owned(),
                    ),
                },
                HighspeedFallbackRule {
                    reason: "highspeed_request_failed".to_owned(),
                    provider_error_code: None,
                },
            ],
            target: Some(session_selection),
        },
    })
}

// ── Wire payloads ─────────────────────────────────────────────────────────────

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct HighspeedDrawRequest {
    pub task_id: String,
    pub provider: String,
    pub model: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HighspeedCardApi {
    pub card_id: String,
    pub task_id: String,
    pub provider: String,
    pub model: String,
    pub issued_at: i64,
    pub expires_at: i64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HighspeedDrawData {
    pub card: Option<HighspeedCardApi>,
    pub next_draw_at: i64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HighspeedDrawResponse {
    pub code: i64,
    pub msg: String,
    pub data: HighspeedDrawData,
}

fn invalid_response(operation: &str, reason: &str) -> ServiceError {
    ServiceError::named(
        "HighspeedInvalidResponse",
        format!("highspeed {operation} failed: invalid response ({reason})"),
    )
}

fn nonempty_string<'a>(
    object: &'a serde_json::Map<String, Json>,
    key: &str,
    operation: &str,
) -> ServiceResult<&'a str> {
    object
        .get(key)
        .and_then(Json::as_str)
        .filter(|value| !value.is_empty())
        .ok_or_else(|| invalid_response(operation, &format!("{key} must be a non-empty string")))
}

fn nonnegative_integer(
    object: &serde_json::Map<String, Json>,
    key: &str,
    operation: &str,
) -> ServiceResult<i64> {
    let value = object
        .get(key)
        .and_then(json_integer)
        .ok_or_else(|| invalid_response(operation, &format!("{key} must be an integer")))?;
    if value < 0 {
        return Err(invalid_response(
            operation,
            &format!("{key} must be non-negative"),
        ));
    }
    Ok(value)
}

fn parse_card_api(value: &Json) -> ServiceResult<HighspeedCardApi> {
    let object = value
        .as_object()
        .ok_or_else(|| invalid_response("draw", "card must be an object or null"))?;
    Ok(HighspeedCardApi {
        card_id: nonempty_string(object, "card_id", "draw")?.to_owned(),
        task_id: nonempty_string(object, "task_id", "draw")?.to_owned(),
        provider: nonempty_string(object, "provider", "draw")?.to_owned(),
        model: nonempty_string(object, "model", "draw")?.to_owned(),
        issued_at: nonnegative_integer(object, "issued_at", "draw")?,
        expires_at: nonnegative_integer(object, "expires_at", "draw")?,
    })
}

pub fn parse_highspeed_draw_response(value: &Json) -> ServiceResult<HighspeedDrawResponse> {
    let object = value
        .as_object()
        .ok_or_else(|| invalid_response("draw", "response must be an object"))?;
    let code = object
        .get("code")
        .and_then(json_integer)
        .ok_or_else(|| invalid_response("draw", "code must be an integer"))?;
    let msg = object
        .get("msg")
        .and_then(Json::as_str)
        .ok_or_else(|| invalid_response("draw", "msg must be a string"))?
        .to_owned();
    let data = object
        .get("data")
        .and_then(Json::as_object)
        .ok_or_else(|| invalid_response("draw", "data must be an object"))?;
    let card = match data.get("card") {
        None => return Err(invalid_response("draw", "card is required")),
        Some(Json::Null) => None,
        Some(card) => Some(parse_card_api(card)?),
    };
    let next_draw_at = nonnegative_integer(data, "next_draw_at", "draw")?;
    Ok(HighspeedDrawResponse {
        code,
        msg,
        data: HighspeedDrawData { card, next_draw_at },
    })
}

pub fn parse_highspeed_healthy_response(value: &Json) -> ServiceResult<(i64, HighspeedCardUsage)> {
    let object = value
        .as_object()
        .ok_or_else(|| invalid_response("healthy", "response must be an object"))?;
    let code = object
        .get("code")
        .and_then(json_integer)
        .ok_or_else(|| invalid_response("healthy", "code must be an integer"))?;
    object
        .get("msg")
        .and_then(Json::as_str)
        .ok_or_else(|| invalid_response("healthy", "msg must be a string"))?;
    let data = object
        .get("data")
        .and_then(Json::as_object)
        .ok_or_else(|| invalid_response("healthy", "data must be an object"))?;
    let usage = HighspeedCardUsage {
        card_id: nonempty_string(data, "card_id", "healthy")?.to_owned(),
        prompt_tokens: nonnegative_integer(data, "prompt_tokens", "healthy")?,
        completion_tokens: nonnegative_integer(data, "completion_tokens", "healthy")?,
        duration_seconds: nonnegative_integer(data, "duration_seconds", "healthy")?,
    };
    Ok((code, usage))
}

// ── Transport trait + HTTP implementation ────────────────────────────────────

pub trait HighspeedServiceTransport: Send + Sync + 'static {
    fn draw(
        &self,
        request: HighspeedDrawRequest,
        headers: Option<Vec<(String, String)>>,
    ) -> StaticFuture<ServiceResult<HighspeedDrawResponse>>;

    fn healthy(
        &self,
        card_id: String,
        headers: Option<Vec<(String, String)>>,
    ) -> StaticFuture<ServiceResult<HighspeedCardUsage>>;
}

pub type HighspeedHeaderProvider =
    Arc<dyn Fn() -> StaticFuture<ServiceResult<Vec<(String, String)>>> + Send + Sync>;

pub struct HttpHighspeedTransportOptions {
    pub draw_url: String,
    pub healthy_base_url: String,
    pub draw_headers: HighspeedHeaderProvider,
    pub healthy_headers: HighspeedHeaderProvider,
    pub client: Option<Client>,
    pub request_timeout: Option<Duration>,
}

impl HttpHighspeedTransportOptions {
    pub fn new(
        draw_url: impl Into<String>,
        healthy_base_url: impl Into<String>,
        draw_headers: HighspeedHeaderProvider,
        healthy_headers: HighspeedHeaderProvider,
    ) -> Self {
        Self {
            draw_url: draw_url.into(),
            healthy_base_url: healthy_base_url.into(),
            draw_headers,
            healthy_headers,
            client: None,
            request_timeout: None,
        }
    }
}

pub struct HttpHighspeedTransport {
    draw_url: String,
    healthy_base_url: String,
    draw_headers: HighspeedHeaderProvider,
    healthy_headers: HighspeedHeaderProvider,
    client: HttpClientSlot,
    request_timeout: Duration,
}

impl HttpHighspeedTransport {
    pub fn new(options: HttpHighspeedTransportOptions) -> Self {
        Self {
            draw_url: options.draw_url,
            healthy_base_url: options.healthy_base_url,
            draw_headers: options.draw_headers,
            healthy_headers: options.healthy_headers,
            client: options
                .client
                .map(HttpClientSlot::explicit)
                .unwrap_or_else(no_redirect_http_client),
            request_timeout: options
                .request_timeout
                .unwrap_or(Duration::from_millis(HIGHSPEED_REQUEST_TIMEOUT_MS)),
        }
    }

    pub fn with_options(options: HttpHighspeedTransportOptions) -> Self {
        Self::new(options)
    }

    async fn request_json(
        &self,
        operation: &'static str,
        method: Method,
        url: &str,
        body: Option<Json>,
        headers_override: Option<Vec<(String, String)>>,
        header_provider: &HighspeedHeaderProvider,
    ) -> ServiceResult<Json> {
        let mut headers: Vec<(String, String)> = Vec::new();
        if body.is_some() {
            headers.push(("content-type".to_owned(), "application/json".to_owned()));
        }
        let resolved = match headers_override {
            Some(headers) => headers,
            None => header_provider().await?,
        };
        headers.extend(resolved);
        if !headers
            .iter()
            .any(|(key, _)| key.eq_ignore_ascii_case("x-request-id"))
        {
            headers.push(("x-request-id".to_owned(), Uuid::new_v4().to_string()));
        }
        let client = slot_client(&self.client)?.clone();
        let url = url.to_owned();
        let timeout = self.request_timeout;
        let response = tokio::time::timeout(timeout, async move {
            let mut request = client.request(method, &url).timeout(timeout);
            request = apply_headers(request, &headers);
            if let Some(body) = &body {
                request = request.json(body);
            }
            let response = request
                .send()
                .await
                .map_err(|error| ServiceError::new(error.to_string()))?;
            let status = response.status();
            let text = response
                .text()
                .await
                .map_err(|error| ServiceError::new(error.to_string()))?;
            let payload = serde_json::from_str::<Json>(&text);
            if !status.is_success() {
                return Err(ServiceError::new(format!(
                    "highspeed {operation} failed: {}",
                    status.as_u16()
                )));
            }
            match payload {
                Ok(value) => Ok(value),
                Err(error) => Err(ServiceError::new(error.to_string())),
            }
        })
        .await
        .map_err(|_| {
            ServiceError::new(format!(
                "highspeed {operation} request timed out after {}ms",
                timeout.as_millis()
            ))
        })??;
        Ok(response)
    }
}

impl HighspeedServiceTransport for HttpHighspeedTransport {
    fn draw(
        &self,
        request: HighspeedDrawRequest,
        headers: Option<Vec<(String, String)>>,
    ) -> StaticFuture<ServiceResult<HighspeedDrawResponse>> {
        let draw_url = self.draw_url.clone();
        let header_provider = Arc::clone(&self.draw_headers);
        let body = json!({
            "task_id": request.task_id,
            "provider": request.provider,
            "model": request.model,
        });
        // Run on a cloned self-like state: HttpHighspeedTransport is not Clone,
        // so capture the pieces needed through a small owned context.
        let client = self.client.clone();
        let timeout = self.request_timeout;
        Box::pin(async move {
            let transport = HttpHighspeedTransport {
                draw_url: draw_url.clone(),
                healthy_base_url: String::new(),
                draw_headers: Arc::clone(&header_provider),
                healthy_headers: Arc::clone(&header_provider),
                client,
                request_timeout: timeout,
            };
            let payload = transport
                .request_json(
                    "draw",
                    Method::POST,
                    &draw_url,
                    Some(body),
                    headers,
                    &transport.draw_headers,
                )
                .await?;
            let response = parse_highspeed_draw_response(&payload)?;
            if response.code != 0 {
                return Err(ServiceError::named(
                    "HighspeedBusinessResponseError",
                    format!("highspeed draw failed: business code {}", response.code),
                ));
            }
            Ok(response)
        })
    }

    fn healthy(
        &self,
        card_id: String,
        headers: Option<Vec<(String, String)>>,
    ) -> StaticFuture<ServiceResult<HighspeedCardUsage>> {
        let base = self.healthy_base_url.clone();
        let client = self.client.clone();
        let timeout = self.request_timeout;
        let healthy_headers = Arc::clone(&self.healthy_headers);
        Box::pin(async move {
            let base_url = Url::parse(&base).map_err(|error| {
                ServiceError::new(format!("invalid highspeed base url: {error}"))
            })?;
            let url = base_url
                .join(&format!(
                    "{}/healthy",
                    crate::cloud_content::cache::encode_uri_component(&card_id)
                ))
                .map_err(|error| ServiceError::new(format!("invalid highspeed url: {error}")))?;
            let transport = HttpHighspeedTransport {
                draw_url: String::new(),
                healthy_base_url: base,
                draw_headers: Arc::clone(&healthy_headers),
                healthy_headers: Arc::clone(&healthy_headers),
                client,
                request_timeout: timeout,
            };
            let payload = transport
                .request_json(
                    "healthy",
                    Method::GET,
                    url.as_str(),
                    None,
                    headers,
                    &transport.healthy_headers,
                )
                .await?;
            let (code, usage) = parse_highspeed_healthy_response(&payload)?;
            if code != 0 {
                return Err(ServiceError::named(
                    "HighspeedBusinessResponseError",
                    format!("highspeed healthy failed: business code {code}"),
                ));
            }
            Ok(usage)
        })
    }
}

// ── Service ───────────────────────────────────────────────────────────────────

pub type HealthyIdentityResolver =
    Arc<dyn Fn() -> StaticFuture<ServiceResult<Option<HighspeedHealthyIdentity>>> + Send + Sync>;
pub type InferenceAuthResolver =
    Arc<dyn Fn() -> StaticFuture<ServiceResult<HighspeedInferenceAuth>> + Send + Sync>;
pub type BoolResolver = Arc<dyn Fn() -> StaticFuture<Result<bool, String>> + Send + Sync>;
pub type ModelCoveredResolver =
    Arc<dyn Fn(String, String) -> StaticFuture<Result<bool, String>> + Send + Sync>;
pub type HighspeedNowFn = Arc<dyn Fn() -> i64 + Send + Sync>;
pub type HighspeedWaitFn = Arc<dyn Fn(u64) -> StaticFuture<()> + Send + Sync>;

#[derive(Debug, Clone)]
pub struct HighspeedHealthyIdentity {
    pub owner_key: String,
    pub session_scope: String,
    pub witcode_jwt: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HighspeedInferenceMode {
    Highspeed,
    SessionDefault,
}

pub struct HighspeedCardServiceOptions {
    pub transport: Arc<dyn HighspeedServiceTransport>,
    pub resolve_healthy_identity: Option<HealthyIdentityResolver>,
    pub now: Option<HighspeedNowFn>,
    pub wait: Option<HighspeedWaitFn>,
    pub resolve_inference_auth: Option<InferenceAuthResolver>,
    pub inference_mode: HighspeedInferenceMode,
    pub resolve_coding_plan_supported: Option<BoolResolver>,
    pub resolve_model_covered: Option<ModelCoveredResolver>,
}

impl HighspeedCardServiceOptions {
    pub fn new(transport: Arc<dyn HighspeedServiceTransport>) -> Self {
        Self {
            transport,
            resolve_healthy_identity: None,
            now: None,
            wait: None,
            resolve_inference_auth: None,
            inference_mode: HighspeedInferenceMode::Highspeed,
            resolve_coding_plan_supported: None,
            resolve_model_covered: None,
        }
    }

    pub fn with_resolve_healthy_identity(mut self, resolver: HealthyIdentityResolver) -> Self {
        self.resolve_healthy_identity = Some(resolver);
        self
    }

    pub fn with_now(mut self, now: HighspeedNowFn) -> Self {
        self.now = Some(now);
        self
    }

    pub fn with_wait(mut self, wait: HighspeedWaitFn) -> Self {
        self.wait = Some(wait);
        self
    }

    pub fn with_resolve_inference_auth(mut self, resolver: InferenceAuthResolver) -> Self {
        self.resolve_inference_auth = Some(resolver);
        self
    }

    pub fn with_inference_mode(mut self, mode: HighspeedInferenceMode) -> Self {
        self.inference_mode = mode;
        self
    }

    pub fn with_resolve_coding_plan_supported(mut self, resolver: BoolResolver) -> Self {
        self.resolve_coding_plan_supported = Some(resolver);
        self
    }

    pub fn with_resolve_model_covered(mut self, resolver: ModelCoveredResolver) -> Self {
        self.resolve_model_covered = Some(resolver);
        self
    }
}

struct InFlightDraw {
    id: u64,
    rx: watch::Receiver<Option<DrawOutcome>>,
}

type DrawOutcome = Result<Option<HighspeedDrawResponse>, ServiceError>;

struct State {
    card: Option<HighspeedCardSnapshot>,
    next_draw_at: Option<i64>,
    credential_scope: Option<String>,
    in_flight: Option<InFlightDraw>,
    draw_seq: u64,
}

struct Inner {
    transport: Arc<dyn HighspeedServiceTransport>,
    resolve_healthy_identity: Option<HealthyIdentityResolver>,
    now: HighspeedNowFn,
    wait: HighspeedWaitFn,
    resolve_inference_auth: Option<InferenceAuthResolver>,
    inference_mode: HighspeedInferenceMode,
    resolve_coding_plan_supported: BoolResolver,
    resolve_model_covered: ModelCoveredResolver,
    state: std::sync::Mutex<State>,
}

fn auth_scope(auth: &HighspeedInferenceAuth) -> String {
    serde_json::to_string(&json!([
        auth.account_scope,
        auth.witcode_jwt,
        auth.family,
        auth.coding_plan_authorization,
        auth.target_type,
        auth.organization_id,
        auth.project_id,
    ]))
    .unwrap_or_default()
}

impl Inner {
    fn expire_card(&self, now: i64) {
        let mut state = lock(&self.state);
        if state
            .card
            .as_ref()
            .is_some_and(|card| card.expires_at <= now)
        {
            state.card = None;
        }
    }

    fn clear_credential_state(&self) {
        let mut state = lock(&self.state);
        state.card = None;
        state.next_draw_at = None;
        state.credential_scope = None;
    }

    async fn resolve_auth(&self) -> ServiceResult<HighspeedInferenceAuth> {
        match &self.resolve_inference_auth {
            Some(resolver) => resolver().await,
            None => Err(ServiceError::named(
                "HighspeedUnavailable",
                "highspeed inference auth resolver is not configured",
            )),
        }
    }

    async fn owner_key_for(
        &self,
        auth: Option<&HighspeedInferenceAuth>,
    ) -> ServiceResult<Option<String>> {
        if let Some(owner_key) = auth.and_then(|auth| auth.owner_key.clone()) {
            return Ok(Some(owner_key));
        }
        match &self.resolve_healthy_identity {
            Some(resolver) => Ok(resolver().await?.map(|identity| identity.owner_key)),
            None => Ok(None),
        }
    }

    fn apply_draw_response(
        &self,
        response: &HighspeedDrawResponse,
        scope: Option<String>,
        owner_key: Option<String>,
    ) -> ServiceResult<()> {
        if response.code != 0 {
            return Err(ServiceError::named(
                "HighspeedBusinessResponseError",
                format!("highspeed draw failed: business code {}", response.code),
            ));
        }
        let card = response
            .data
            .card
            .as_ref()
            .map(|card| HighspeedCardSnapshot {
                card_id: card.card_id.clone(),
                owner_key: owner_key.clone(),
                task_id: card.task_id.clone(),
                provider: card.provider.clone(),
                model: card.model.clone(),
                issued_at: card.issued_at,
                expires_at: card.expires_at,
                regular_tps: None,
            });
        {
            let mut state = lock(&self.state);
            state.next_draw_at = Some(response.data.next_draw_at);
            state.card = card;
            state.credential_scope = scope;
        }
        self.expire_card((self.now)());
        Ok(())
    }

    async fn execute_draw(
        &self,
        params: &HighspeedPrepareTurnParams,
        draw_provider_id: &str,
    ) -> DrawOutcome {
        let auth = if self.inference_mode == HighspeedInferenceMode::Highspeed {
            Some(self.resolve_auth().await?)
        } else {
            None
        };
        let scope = auth.as_ref().map(auth_scope);
        let owner_key = self.owner_key_for(auth.as_ref()).await?;
        let headers = match &auth {
            Some(auth) => Some(build_highspeed_coding_plan_auth_headers(auth)?),
            None => None,
        };
        let response = self
            .transport
            .draw(
                HighspeedDrawRequest {
                    task_id: params.task_id.clone(),
                    provider: draw_provider_id.to_owned(),
                    model: params.model.clone(),
                },
                headers,
            )
            .await?;
        if let Some(scope) = &scope {
            let latest = self.resolve_auth().await?;
            if auth_scope(&latest) != *scope {
                return Ok(None);
            }
        }
        self.apply_draw_response(&response, scope, owner_key)?;
        Ok(Some(response))
    }

    async fn check_draw_gates(
        &self,
        provider_id: &str,
        model_id: &str,
    ) -> Option<HighspeedPrepareFallbackReason> {
        let covered = (self.resolve_model_covered)(provider_id.to_owned(), model_id.to_owned())
            .await
            .unwrap_or_default();
        if !covered {
            return Some(HighspeedPrepareFallbackReason::Unavailable);
        }
        let supported = (self.resolve_coding_plan_supported)()
            .await
            .unwrap_or_default();
        if !supported {
            return Some(HighspeedPrepareFallbackReason::NoCodingPlan);
        }
        None
    }

    fn get_or_start_draw(
        self: &Arc<Self>,
        params: &HighspeedPrepareTurnParams,
        draw_provider_id: String,
    ) -> watch::Receiver<Option<DrawOutcome>> {
        let mut state = lock(&self.state);
        if let Some(in_flight) = &state.in_flight {
            return in_flight.rx.clone();
        }
        state.draw_seq += 1;
        let id = state.draw_seq;
        let (tx, rx) = watch::channel(None);
        state.in_flight = Some(InFlightDraw { id, rx: rx.clone() });
        drop(state);
        let inner = Arc::clone(self);
        let task_params = params.clone();
        tokio::spawn(async move {
            let outcome = inner.execute_draw(&task_params, &draw_provider_id).await;
            {
                let mut state = lock(&inner.state);
                if state
                    .in_flight
                    .as_ref()
                    .is_some_and(|in_flight| in_flight.id == id)
                {
                    state.in_flight = None;
                }
            }
            let _ = tx.send(Some(outcome));
        });
        rx
    }
}

enum BudgetOutcome<T> {
    Settled(T),
    Timeout,
}

struct SendBudget {
    deadline: i64,
    timer: Option<StaticFuture<()>>,
    expired: bool,
}

impl SendBudget {
    fn new(started_at: i64, budget_ms: u64) -> Self {
        Self {
            deadline: started_at.saturating_add(budget_ms as i64),
            timer: None,
            expired: false,
        }
    }

    async fn run<T>(
        &mut self,
        inner: &Inner,
        task: impl std::future::Future<Output = T>,
    ) -> BudgetOutcome<T> {
        if self.expired {
            return BudgetOutcome::Timeout;
        }
        if self.timer.is_none() {
            let delay = (self.deadline - (inner.now)()).max(0) as u64;
            self.timer = Some((inner.wait)(delay));
        }
        let mut task = Box::pin(task);
        let timer = self.timer.as_mut().expect("budget timer initialized");
        tokio::select! {
            value = task.as_mut() => BudgetOutcome::Settled(value),
            _ = timer.as_mut() => {
                self.expired = true;
                BudgetOutcome::Timeout
            }
        }
    }
}

/// `highspeed-card` service implementation.
pub struct HighspeedCardService {
    inner: Arc<Inner>,
}

impl HighspeedCardService {
    pub fn new(options: HighspeedCardServiceOptions) -> Self {
        Self::with_options(options)
    }

    pub fn with_options(options: HighspeedCardServiceOptions) -> Self {
        let now: HighspeedNowFn = options.now.unwrap_or_else(|| Arc::new(now_ms));
        let wait: HighspeedWaitFn = options.wait.unwrap_or_else(|| {
            Arc::new(|milliseconds: u64| {
                Box::pin(async move {
                    tokio::time::sleep(Duration::from_millis(milliseconds)).await;
                })
            })
        });
        let resolve_coding_plan_supported: BoolResolver = options
            .resolve_coding_plan_supported
            .unwrap_or_else(|| Arc::new(|| Box::pin(async { Ok(true) })));
        let resolve_model_covered: ModelCoveredResolver = options
            .resolve_model_covered
            .unwrap_or_else(|| Arc::new(|_, _| Box::pin(async { Ok(true) })));
        let inner = Arc::new(Inner {
            transport: options.transport,
            resolve_healthy_identity: options.resolve_healthy_identity,
            now,
            wait,
            resolve_inference_auth: options.resolve_inference_auth,
            inference_mode: options.inference_mode,
            resolve_coding_plan_supported,
            resolve_model_covered,
            state: std::sync::Mutex::new(State {
                card: None,
                next_draw_at: None,
                credential_scope: None,
                in_flight: None,
                draw_seq: 0,
            }),
        });
        Self { inner }
    }

    fn next_draw_at(&self) -> Option<i64> {
        lock(&self.inner.state).next_draw_at
    }

    /// Attempts to prepare an accelerated turn within the send budget.
    pub async fn prepare_turn(
        &self,
        params: HighspeedPrepareTurnParams,
    ) -> ServiceResult<HighspeedPrepareTurnResult> {
        if params
            .automation_id
            .as_deref()
            .map(str::trim)
            .is_some_and(|value| !value.is_empty())
        {
            return Ok(HighspeedPrepareTurnResult::Fallback {
                reason: HighspeedPrepareFallbackReason::Automation,
                card: None,
                next_draw_at: self.next_draw_at(),
            });
        }
        let now = (self.inner.now)();
        self.inner.expire_card(now);
        let mut budget =
            SendBudget::new(now, params.wait_budget_ms.unwrap_or(DEFAULT_WAIT_BUDGET_MS));

        if self.inner.inference_mode == HighspeedInferenceMode::Highspeed {
            let scope = lock(&self.inner.state).credential_scope.clone();
            if let Some(scope) = scope {
                let auth = match budget.run(&self.inner, self.inner.resolve_auth()).await {
                    BudgetOutcome::Timeout => {
                        return Ok(HighspeedPrepareTurnResult::Fallback {
                            reason: HighspeedPrepareFallbackReason::DrawTimeout,
                            card: None,
                            next_draw_at: self.next_draw_at(),
                        });
                    }
                    BudgetOutcome::Settled(auth) => auth?,
                };
                if auth_scope(&auth) != scope {
                    let matched =
                        lock(&self.inner.state).credential_scope.as_deref() == Some(scope.as_str());
                    if matched {
                        self.inner.clear_credential_state();
                    }
                    return Ok(HighspeedPrepareTurnResult::Fallback {
                        reason: HighspeedPrepareFallbackReason::Unavailable,
                        card: None,
                        next_draw_at: self.next_draw_at(),
                    });
                }
            }
        }

        let existing_card = lock(&self.inner.state).card.clone();
        if let Some(card) = existing_card {
            return self.prepare_with_card(&card, &params, &mut budget).await;
        }
        let next_draw_at = self.next_draw_at();
        if let Some(next_draw_at) = next_draw_at {
            if now < next_draw_at {
                return Ok(HighspeedPrepareTurnResult::Fallback {
                    reason: HighspeedPrepareFallbackReason::Cooldown,
                    card: None,
                    next_draw_at: Some(next_draw_at),
                });
            }
        }
        let Some(draw_provider_id) = resolve_highspeed_draw_provider_id(&params.provider_id) else {
            return Ok(HighspeedPrepareTurnResult::Fallback {
                reason: HighspeedPrepareFallbackReason::Unavailable,
                card: None,
                next_draw_at: self.next_draw_at(),
            });
        };
        let has_in_flight = lock(&self.inner.state).in_flight.is_some();
        if !has_in_flight {
            let gate = budget
                .run(
                    &self.inner,
                    self.inner
                        .check_draw_gates(&params.provider_id, &params.model),
                )
                .await;
            match gate {
                BudgetOutcome::Timeout => {
                    return Ok(HighspeedPrepareTurnResult::Fallback {
                        reason: HighspeedPrepareFallbackReason::Unavailable,
                        card: None,
                        next_draw_at: self.next_draw_at(),
                    });
                }
                BudgetOutcome::Settled(Some(reason)) => {
                    return Ok(HighspeedPrepareTurnResult::Fallback {
                        reason,
                        card: None,
                        next_draw_at: self.next_draw_at(),
                    });
                }
                BudgetOutcome::Settled(None) => {}
            }
        }
        let draw_rx = self
            .inner
            .get_or_start_draw(&params, draw_provider_id.to_owned());
        let outcome = match budget.run(&self.inner, wait_draw_outcome(draw_rx)).await {
            BudgetOutcome::Timeout => {
                return Ok(HighspeedPrepareTurnResult::Fallback {
                    reason: HighspeedPrepareFallbackReason::DrawTimeout,
                    card: None,
                    next_draw_at: self.next_draw_at(),
                });
            }
            BudgetOutcome::Settled(outcome) => outcome,
        };
        match outcome {
            Err(error) => return Err(error),
            Ok(None) => {
                return Ok(HighspeedPrepareTurnResult::Fallback {
                    reason: HighspeedPrepareFallbackReason::Unavailable,
                    card: None,
                    next_draw_at: self.next_draw_at(),
                });
            }
            Ok(Some(_)) => {}
        }
        let card = lock(&self.inner.state).card.clone();
        let Some(card) = card else {
            return Ok(HighspeedPrepareTurnResult::Fallback {
                reason: HighspeedPrepareFallbackReason::DrawMiss,
                card: None,
                next_draw_at: self.next_draw_at(),
            });
        };
        self.prepare_with_card(&card, &params, &mut budget).await
    }

    async fn prepare_with_card(
        &self,
        card: &HighspeedCardSnapshot,
        params: &HighspeedPrepareTurnParams,
        budget: &mut SendBudget,
    ) -> ServiceResult<HighspeedPrepareTurnResult> {
        if card.task_id != params.task_id {
            return Ok(HighspeedPrepareTurnResult::Fallback {
                reason: HighspeedPrepareFallbackReason::ForeignCard,
                card: Some(Box::new(card.clone())),
                next_draw_at: self.next_draw_at(),
            });
        }
        if self.inner.inference_mode == HighspeedInferenceMode::SessionDefault {
            return Ok(HighspeedPrepareTurnResult::Accelerated {
                card: Box::new(card.clone()),
                next_draw_at: card
                    .expires_at
                    .max(self.next_draw_at().unwrap_or(card.expires_at)),
                execution: None,
            });
        }
        let auth = match budget.run(&self.inner, self.inner.resolve_auth()).await {
            BudgetOutcome::Timeout => {
                return Ok(HighspeedPrepareTurnResult::Fallback {
                    reason: HighspeedPrepareFallbackReason::DrawTimeout,
                    card: Some(Box::new(card.clone())),
                    next_draw_at: self.next_draw_at(),
                });
            }
            BudgetOutcome::Settled(auth) => auth?,
        };
        let state_matches = {
            let state = lock(&self.inner.state);
            state.credential_scope.as_deref() == Some(auth_scope(&auth).as_str())
                && state.card.as_ref() == Some(card)
        };
        if !state_matches {
            if lock(&self.inner.state).card.as_ref() == Some(card) {
                self.inner.clear_credential_state();
            }
            return Ok(HighspeedPrepareTurnResult::Fallback {
                reason: HighspeedPrepareFallbackReason::Unavailable,
                card: None,
                next_draw_at: self.next_draw_at(),
            });
        }
        let session_selection = ModelSelection::with_reasoning(
            params.provider_id.clone(),
            params.model.clone(),
            params.reasoning_level.clone(),
        );
        let execution = build_highspeed_turn_execution(card, &auth, session_selection)?;
        Ok(HighspeedPrepareTurnResult::Accelerated {
            card: Box::new(card.clone()),
            next_draw_at: self.next_draw_at().unwrap_or(card.expires_at),
            execution: Some(Box::new(execution)),
        })
    }

    pub async fn get_snapshot(&self) -> HighspeedServiceSnapshot {
        self.inner.expire_card((self.inner.now)());
        let state = lock(&self.inner.state);
        HighspeedServiceSnapshot {
            card: state.card.clone(),
            next_draw_at: state.next_draw_at,
            drawing: state.in_flight.is_some(),
        }
    }

    pub async fn invalidate_card(&self, card_id: &str) -> bool {
        self.inner.expire_card((self.inner.now)());
        let mut state = lock(&self.inner.state);
        if state
            .card
            .as_ref()
            .is_some_and(|card| card.card_id == card_id)
        {
            state.card = None;
            true
        } else {
            false
        }
    }

    pub async fn get_current_owner_key(&self) -> ServiceResult<Option<String>> {
        match &self.inner.resolve_healthy_identity {
            Some(resolver) => Ok(resolver().await?.map(|identity| identity.owner_key)),
            None => Ok(None),
        }
    }

    pub async fn healthy(
        &self,
        card_id: &str,
        owner_key: Option<&str>,
    ) -> ServiceResult<Option<HighspeedCardUsage>> {
        let Some(owner_key) = owner_key.filter(|key| !key.is_empty()) else {
            return Ok(None);
        };
        let Some(resolver) = &self.inner.resolve_healthy_identity else {
            return Ok(None);
        };
        let Some(identity) = resolver().await? else {
            return Ok(None);
        };
        if identity.owner_key != owner_key {
            return Ok(None);
        }
        let headers = vec![(
            "Authorization".to_owned(),
            format!("Bearer {}", strip_bearer_prefix(&identity.witcode_jwt)),
        )];
        let usage = self
            .inner
            .transport
            .healthy(card_id.to_owned(), Some(headers))
            .await?;
        let current = resolver().await?;
        let same_identity = current
            .as_ref()
            .is_some_and(|current| current.session_scope == identity.session_scope);
        Ok((same_identity && usage.card_id == card_id).then_some(usage))
    }
}

async fn wait_draw_outcome(mut rx: watch::Receiver<Option<DrawOutcome>>) -> DrawOutcome {
    loop {
        if let Some(outcome) = rx.borrow().clone() {
            return outcome;
        }
        if rx.changed().await.is_err() {
            return Ok(None);
        }
    }
}

// ── Channel ───────────────────────────────────────────────────────────────────

pub struct HighspeedCardChannel {
    service: Arc<HighspeedCardService>,
}

impl HighspeedCardChannel {
    pub fn new(service: Arc<HighspeedCardService>) -> Self {
        Self { service }
    }

    pub fn channel_name() -> &'static str {
        HIGHSPEED_CARD
    }
}

impl<C: Send + Sync + 'static> ServerChannel<C> for HighspeedCardChannel {
    fn call<'a>(
        &'a self,
        _ctx: Arc<C>,
        command: &'a str,
        arg: Value,
        _cancellation_token: CancellationToken,
    ) -> BoxFuture<'a, Result<Value, Error>> {
        Box::pin(async move {
            let args = args_from_value(&arg);
            match command {
                "prepareTurn" => {
                    let params_value = required_arg(&args, 0, "params")?;
                    let params =
                        HighspeedPrepareTurnParams::from_json(&value_to_json(params_value))
                            .map_err(Error::new)?;
                    let result = self.service.prepare_turn(params).await?;
                    Ok(json_to_value(serde_json::to_value(result)?))
                }
                "getSnapshot" => {
                    let snapshot = self.service.get_snapshot().await;
                    Ok(json_to_value(serde_json::to_value(snapshot)?))
                }
                "invalidateCard" => {
                    let card_id = required_string_arg(&args, 0, "cardId")?;
                    let invalidated = self.service.invalidate_card(&card_id).await;
                    Ok(Value::Bool(invalidated))
                }
                "getCurrentOwnerKey" => {
                    let owner_key = self.service.get_current_owner_key().await?;
                    Ok(match owner_key {
                        Some(key) => Value::String(key),
                        None => Value::Null,
                    })
                }
                "healthy" => {
                    let card_id = required_string_arg(&args, 0, "cardId")?;
                    let owner_key = match optional_arg(&args, 1) {
                        None | Some(Value::Null) => None,
                        Some(value) => Some(crate::wire::string_arg(value, "ownerKey")?),
                    };
                    let usage = self.service.healthy(&card_id, owner_key.as_deref()).await?;
                    Ok(match usage {
                        Some(usage) => json_to_value(serde_json::to_value(usage)?),
                        None => Value::Null,
                    })
                }
                other => Err(method_not_found(other)),
            }
        })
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

pub fn register_highspeed_card_channel<C: Send + Sync + 'static>(
    server: &ChannelServer<C>,
    service: Arc<HighspeedCardService>,
) {
    server.register_channel(HIGHSPEED_CARD, Arc::new(HighspeedCardChannel::new(service)));
}
