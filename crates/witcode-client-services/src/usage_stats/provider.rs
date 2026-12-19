//! Coding Plan / monitor quota provider.
//!
//! Ports the behavior of `bigmodelUsageQuotaProvider.ts`,
//! `bigmodelSubscriptionProvider.ts`, `codingPlanEntitlement.ts`,
//! `zaiStartPlanBilling.ts` and `bigmodelUsageQuotaMapper.ts`.

use std::sync::Arc;
use std::time::Duration;

use reqwest::{Client, Method};
use serde_json::{json, Map, Value as Json};

use crate::error::{ServiceError, ServiceResult};
use crate::http::{
    diagnostic_response_headers, read_api_json, read_response_message, response_header_value,
    send_request, slot_client, HttpClientSlot,
};
use crate::settings::{
    build_bigmodel_api_url, build_runtime_zai_business_url, resolve_runtime_bigmodel_api_origin,
    resolve_runtime_witcode_api_url, resolve_runtime_witcode_endpoint_origin,
    resolve_runtime_zai_business_base_url, SettingsSnapshot, WITCODE_VERSION,
};

use super::monitor::{
    build_coding_plan_usage_snapshot_from_monitor, build_usage_stats_snapshot_from_monitor,
    resolve_coding_plan_usage_time_range, resolve_credit_usage_activity_time_range,
    resolve_model_performance_time_range, resolve_usage_time_range, CodingPlanUsageBuildParams,
};
use super::numbers::{js_num, truthy};
use super::oauth::{
    assert_unchanged_request_access, is_coding_plan_provider_id,
    is_individual_coding_plan_provider_id, is_same_account_material, is_start_plan_provider_id,
    is_zai_coding_plan_provider_id, provider_family_for_id, provider_label,
    resolve_request_account_access, OAuthCredentialRepo, ResolvedAccountAccess,
};
use super::project_token::{ProjectAccessTokenClient, ProjectAccessTokenInput, TeamScopeInput};
use super::UsageRequest;

const QUOTA_PATH: &str = "/api/monitor/usage/quota/limit";
const CODING_PLAN_RESET_BASE_PATH: &str = "/api/v1/coding-plan/reset";
const REQUEST_TIMEOUT_MS: u64 = 15_000;

#[derive(Clone)]
pub(crate) struct ProviderOptions {
    #[allow(dead_code)]
    pub paths: witcode_storage::paths::WitcodePaths,
    pub env: witcode_storage::paths::WitcodeEnv,
    pub http: HttpClientSlot,
    pub settings_loader: Arc<dyn Fn() -> SettingsSnapshot + Send + Sync>,
    pub now: Arc<dyn Fn() -> i64 + Send + Sync>,
}

#[derive(Debug, Clone)]
struct TeamContext {
    organization_id: String,
    project_id: String,
    family: String,
}

#[derive(Debug, Clone)]
struct ResolvedQuotaAuthorization {
    authorization: String,
    quota_url: String,
    team_context: Option<TeamContext>,
    provider_id: String,
    provider_name: String,
}

#[derive(Debug, Clone)]
struct CodingPlanResetAuthorization {
    witcode_authorization: String,
    coding_plan_authorization: String,
    team_context: Option<TeamContext>,
}

pub(crate) struct UsageStatsProvider {
    options: Arc<ProviderOptions>,
    repo: OAuthCredentialRepo,
    project_tokens: ProjectAccessTokenClient,
}

impl UsageStatsProvider {
    pub(crate) fn new(
        options: ProviderOptions,
        credentials: Arc<dyn crate::credentials::CredentialAccess>,
    ) -> Self {
        let repo = OAuthCredentialRepo::new(Arc::clone(&credentials));
        let token_client = ProjectAccessTokenClient::new(options.http.clone(), credentials)
            .with_now(Arc::clone(&options.now));
        Self {
            options: Arc::new(options),
            repo,
            project_tokens: token_client,
        }
    }

    fn timeout(&self) -> Duration {
        Duration::from_millis(REQUEST_TIMEOUT_MS)
    }

    fn http_client(&self) -> ServiceResult<&Client> {
        slot_client(&self.options.http)
    }

    fn settings(&self) -> SettingsSnapshot {
        (self.options.settings_loader)()
    }

    fn now(&self) -> i64 {
        (self.options.now)()
    }

    fn env(&self) -> &witcode_storage::paths::WitcodeEnv {
        &self.options.env
    }

    fn witcode_api_url(&self, path: &str) -> String {
        resolve_runtime_witcode_api_url(self.env(), None, path)
    }

    fn witcode_quota_url_for(&self, provider_id: &str) -> String {
        if is_zai_coding_plan_provider_id(provider_id) {
            format!(
                "{}{}",
                resolve_runtime_zai_business_base_url(self.env()),
                QUOTA_PATH
            )
        } else {
            build_bigmodel_api_url(self.env(), QUOTA_PATH)
        }
    }

    fn resolve_quota_url_env(&self) -> Option<String> {
        self.env()
            .get_trimmed("WITCODE_BIGMODEL_USAGE_QUOTA_URL")
            .or_else(|| self.env().get_trimmed("BIGMODEL_USAGE_QUOTA_URL"))
    }

    // ── Authorization resolution ────────────────────────────────────────────

    async fn resolve_account_request_api_key(
        &self,
        provider_id: &str,
        access: &ResolvedAccountAccess,
    ) -> ServiceResult<String> {
        let unavailable = || {
            ServiceError::new(format!(
                "Account request credential is unavailable: {provider_id}"
            ))
        };
        match access.plan_kind.as_str() {
            "start-plan" => {
                let material = self.repo.load_start_plan_material(&access.family)?;
                let jwt = material
                    .and_then(|material| material.witcode_jwt_token)
                    .map(|token| token.trim().to_owned())
                    .filter(|token| !token.is_empty())
                    .ok_or_else(unavailable)?;
                Ok(jwt)
            }
            "individual-coding-plan" => {
                let account = self
                    .repo
                    .load_account_material(&access.family)?
                    .ok_or_else(unavailable)?;
                if account.account_identity.trim().is_empty()
                    || account.access_token.trim().is_empty()
                {
                    return Err(unavailable());
                }
                let origin = if access.family == "zai" {
                    resolve_runtime_zai_business_base_url(self.env())
                } else {
                    resolve_runtime_bigmodel_api_origin(self.env())
                };
                let token = self
                    .project_tokens
                    .resolve(&ProjectAccessTokenInput {
                        origin,
                        family: access.family.clone(),
                        login_token: account.access_token.clone(),
                        account_id: account.account_identity.clone(),
                        team: None,
                        rejected_project_token_fingerprint: None,
                    })
                    .await?;
                let reloaded = self.repo.load_account_material(&access.family)?;
                if !is_same_account_material(Some(&account), reloaded.as_ref()) {
                    return Err(ServiceError::new("project_token_scope_invalidated"));
                }
                let token = token.token.trim().to_owned();
                if token.is_empty() {
                    return Err(unavailable());
                }
                Ok(token)
            }
            "team-coding-plan" => {
                let account = self
                    .repo
                    .load_account_material(&access.family)?
                    .ok_or_else(unavailable)?;
                if account.account_identity.trim().is_empty()
                    || account.access_token.trim().is_empty()
                {
                    return Err(unavailable());
                }
                if access.family == "bigmodel"
                    && account
                        .witcode_jwt_token
                        .as_deref()
                        .map(|jwt| jwt == account.access_token)
                        .unwrap_or(false)
                {
                    return Err(unavailable());
                }
                let (Some(organization_id), Some(project_id)) =
                    (access.organization_id.clone(), access.project_id.clone())
                else {
                    return Err(unavailable());
                };
                let origin = if access.family == "zai" {
                    resolve_runtime_zai_business_base_url(self.env())
                } else {
                    resolve_runtime_bigmodel_api_origin(self.env())
                };
                let token = self
                    .project_tokens
                    .resolve(&ProjectAccessTokenInput {
                        origin,
                        family: access.family.clone(),
                        login_token: account.access_token.clone(),
                        account_id: account.account_identity.clone(),
                        team: Some(TeamScopeInput {
                            organization_id,
                            project_id,
                        }),
                        rejected_project_token_fingerprint: None,
                    })
                    .await?;
                let reloaded = self.repo.load_account_material(&access.family)?;
                if !is_same_account_material(Some(&account), reloaded.as_ref()) {
                    self.project_tokens.clear();
                    return Err(ServiceError::new("project_token_scope_invalidated"));
                }
                let token = token.token.trim().to_owned();
                if token.is_empty() {
                    return Err(unavailable());
                }
                Ok(token)
            }
            _ => Err(unavailable()),
        }
    }

    async fn resolve_authorization(
        &self,
        request: &UsageRequest,
    ) -> ServiceResult<Option<ResolvedQuotaAuthorization>> {
        self.resolve_authorization_with(
            request,
            request.require_preferred_provider,
            request.allow_env_api_key,
        )
        .await
    }

    async fn resolve_authorization_with(
        &self,
        request: &UsageRequest,
        require_preferred_provider: bool,
        allow_env_api_key: Option<bool>,
    ) -> ServiceResult<Option<ResolvedQuotaAuthorization>> {
        if allow_env_api_key != Some(false) && !require_preferred_provider {
            let env_api_key = self
                .env()
                .get_trimmed("WITCODE_BIGMODEL_USAGE_API_KEY")
                .or_else(|| self.env().get_trimmed("BIGMODEL_USAGE_API_KEY"));
            if let Some(api_key) = env_api_key {
                let quota_url = self
                    .resolve_quota_url_env()
                    .unwrap_or_else(|| build_bigmodel_api_url(self.env(), QUOTA_PATH));
                return Ok(Some(ResolvedQuotaAuthorization {
                    authorization: api_key,
                    quota_url,
                    team_context: None,
                    provider_id: "env:bigmodel-usage".to_owned(),
                    provider_name: "BigModel".to_owned(),
                }));
            }
        }
        let provider_id = request.preferred_provider_id.clone().unwrap_or_default();
        let provider_id = provider_id.trim().to_owned();
        let settings = self.settings();
        let account_access =
            resolve_request_account_access(request.account_access.as_ref(), &settings, &self.repo)?;
        if !provider_id.is_empty() && is_coding_plan_provider_id(&provider_id) {
            let Some(access) = account_access else {
                return Ok(None);
            };
            let authorization = self
                .resolve_account_request_api_key(&provider_id, &access)
                .await?;
            if authorization.is_empty() {
                return Ok(None);
            }
            let quota_url = self
                .resolve_quota_url_env()
                .unwrap_or_else(|| self.witcode_quota_url_for(&provider_id));
            let team_context = if access.is_team() {
                Some(TeamContext {
                    organization_id: access.organization_id.clone().unwrap_or_default(),
                    project_id: access.project_id.clone().unwrap_or_default(),
                    family: access.family.clone(),
                })
            } else {
                None
            };
            return Ok(Some(ResolvedQuotaAuthorization {
                authorization,
                quota_url,
                team_context,
                provider_id: provider_id.clone(),
                provider_name: provider_label(&provider_id).to_owned(),
            }));
        }
        Ok(None)
    }

    fn usage_headers(resolved: &ResolvedQuotaAuthorization) -> Vec<(String, String)> {
        let mut headers = vec![("authorization".to_owned(), resolved.authorization.clone())];
        if let Some(team) = &resolved.team_context {
            headers.push((
                "bigmodel-organization".to_owned(),
                team.organization_id.clone(),
            ));
            headers.push(("bigmodel-project".to_owned(), team.project_id.clone()));
        }
        headers
    }

    // ── Quota / monitor HTTP ────────────────────────────────────────────────

    async fn fetch_quota(&self, resolved: &ResolvedQuotaAuthorization) -> ServiceResult<Json> {
        let url = build_quota_limit_url(resolved)?;
        read_api_json(
            self.http_client()?,
            Method::GET,
            &url,
            &Self::usage_headers(resolved),
            None,
            self.timeout(),
        )
        .await
    }

    async fn fetch_model_usage(
        &self,
        resolved: &ResolvedQuotaAuthorization,
        start_time: &str,
        end_time: &str,
    ) -> ServiceResult<Json> {
        let url = build_usage_monitor_url(resolved, "model-usage", start_time, end_time)?;
        read_api_json(
            self.http_client()?,
            Method::GET,
            &url,
            &Self::usage_headers(resolved),
            None,
            self.timeout(),
        )
        .await
    }

    async fn fetch_tool_usage(
        &self,
        resolved: &ResolvedQuotaAuthorization,
        start_time: &str,
        end_time: &str,
    ) -> ServiceResult<Json> {
        let url = build_usage_monitor_url(resolved, "tool-usage", start_time, end_time)?;
        read_api_json(
            self.http_client()?,
            Method::GET,
            &url,
            &Self::usage_headers(resolved),
            None,
            self.timeout(),
        )
        .await
    }

    async fn fetch_credit_usage_activity(
        &self,
        resolved: &ResolvedQuotaAuthorization,
        time_zone: Option<&str>,
    ) -> ServiceResult<Json> {
        let range = resolve_credit_usage_activity_time_range(time_zone, self.now());
        let url = build_credit_usage_monitor_url(
            resolved,
            "activity",
            &range.start_time,
            &range.end_time,
            None,
        )?;
        read_api_json(
            self.http_client()?,
            Method::GET,
            &url,
            &Self::usage_headers(resolved),
            None,
            self.timeout(),
        )
        .await
    }

    async fn fetch_credit_usage_detail(
        &self,
        resolved: &ResolvedQuotaAuthorization,
        start_time: &str,
        end_time: &str,
        usage_type: &str,
    ) -> ServiceResult<Json> {
        let url = build_credit_usage_monitor_url(
            resolved,
            "usage-detail",
            start_time,
            end_time,
            Some(usage_type),
        )?;
        read_api_json(
            self.http_client()?,
            Method::GET,
            &url,
            &Self::usage_headers(resolved),
            None,
            self.timeout(),
        )
        .await
    }

    async fn fetch_model_performance_day(
        &self,
        resolved: &ResolvedQuotaAuthorization,
        time_zone: Option<&str>,
        range: &str,
    ) -> ServiceResult<Json> {
        let time_range = resolve_model_performance_time_range(time_zone, range, self.now());
        let url = build_model_performance_monitor_url(
            resolved,
            &time_range.start_time,
            &time_range.end_time,
        )?;
        read_api_json(
            self.http_client()?,
            Method::GET,
            &url,
            &Self::usage_headers(resolved),
            None,
            self.timeout(),
        )
        .await
    }

    // ── Coding Plan Credits ─────────────────────────────────────────────────

    pub async fn get_coding_plan_credits(&self, request: &UsageRequest) -> ServiceResult<Json> {
        self.http_client()?;
        let preferred = request.preferred_provider_id.clone().unwrap_or_default();
        let family = provider_family_for_id(&preferred);
        let settings = self.settings();
        let access =
            resolve_request_account_access(request.account_access.as_ref(), &settings, &self.repo)?;
        let Some(access) = access else {
            return Err(ServiceError::new(
                "coding_plan_credits_personal_account_required",
            ));
        };
        if !is_individual_coding_plan_provider_id(&preferred)
            || access.plan_kind != "individual-coding-plan"
            || Some(access.family.as_str()) != family
        {
            return Err(ServiceError::new(
                "coding_plan_credits_personal_account_required",
            ));
        }
        let account = self
            .repo
            .load_account_material(&access.family)?
            .ok_or_else(|| ServiceError::new("coding_plan_credits_business_login_required"))?;
        if account.access_token.trim().is_empty()
            || account.witcode_jwt_token.as_deref() == Some(account.access_token.as_str())
        {
            return Err(ServiceError::new(
                "coding_plan_credits_business_login_required",
            ));
        }
        let url_for = |path: &str| {
            if access.family == "zai" {
                build_runtime_zai_business_url(self.env(), path)
            } else {
                build_bigmodel_api_url(self.env(), path)
            }
        };
        let client = self.http_client()?;
        let timeout = self.timeout();
        let balance_url = url_for("/api/biz/boosterPack/usage/remaining");
        let products_url = url_for("/api/biz/boosterPack/products");
        let auth = account.access_token.clone();
        let balance_future = async {
            let payload = read_api_json(
                client,
                Method::GET,
                &balance_url,
                &[("Authorization".to_owned(), auth.clone())],
                None,
                timeout,
            )
            .await
            .ok()?;
            parse_credits_balance(&payload)
        };
        let products_future = async {
            let payload = read_api_json(
                client,
                Method::GET,
                &products_url,
                &[("Authorization".to_owned(), auth.clone())],
                None,
                timeout,
            )
            .await
            .ok()?;
            parse_credits_products(&payload)
        };
        let (balance, products) = tokio::join!(balance_future, products_future);
        assert_unchanged_request_access(
            request.account_access.as_ref(),
            &access,
            &settings,
            &self.repo,
        )?;
        let reloaded = self.repo.load_account_material(&access.family)?;
        if !is_same_account_material(Some(&account), reloaded.as_ref()) {
            return Err(ServiceError::new("coding_plan_credits_account_changed"));
        }
        if balance.is_none() || products.is_none() {
            tracing::warn!(
                target: "witcode.usage_stats",
                family = %access.family,
                balance_failed = balance.is_none(),
                products_failed = products.is_none(),
                "booster pack read-only query partially failed"
            );
        }
        Ok(json!({
            "generatedAt": self.now(),
            "balance": balance.unwrap_or(Json::Null),
            "purchase": products.unwrap_or(Json::Null),
        }))
    }

    // ── Usage stats snapshot (monitor) ──────────────────────────────────────

    pub async fn get_usage_stats_snapshot(&self, request: &UsageRequest) -> ServiceResult<Json> {
        self.http_client()?;
        let resolved = self.resolve_authorization(request).await?;
        let Some(resolved) = resolved else {
            return Err(ServiceError::new("no_bigmodel_api_key"));
        };
        let now = self.now();
        let range = resolve_usage_time_range(&request.range, now);
        let (model_result, tool_result) = tokio::join!(
            self.fetch_model_usage(&resolved, &range.start_time, &range.end_time),
            self.fetch_tool_usage(&resolved, &range.start_time, &range.end_time)
        );
        let model_payload = model_result?;
        let tool_payload = tool_result?;
        let model_data = read_successful_monitor_data(
            &model_payload,
            "BigModel model usage failed",
            json!({}),
            false,
        )?;
        let tool_data = read_successful_monitor_data(
            &tool_payload,
            "BigModel tool usage failed",
            json!({}),
            true,
        )?;
        let mut snapshot = build_usage_stats_snapshot_from_monitor(
            &request.range,
            request.time_zone.as_deref(),
            now,
            &model_data,
            &tool_data,
        );
        if let Some(object) = snapshot.as_object_mut() {
            object.insert(
                "sourceProvider".to_owned(),
                json!({
                    "id": resolved.provider_id,
                    "name": resolved.provider_name,
                }),
            );
        }
        Ok(snapshot)
    }

    // ── Coding Plan usage snapshot ──────────────────────────────────────────

    pub async fn get_coding_plan_usage_snapshot(
        &self,
        request: &UsageRequest,
    ) -> ServiceResult<Json> {
        self.http_client()?;
        let preferred = request.preferred_provider_id.clone().unwrap_or_default();
        let resolved = self
            .resolve_authorization_with(request, true, Some(false))
            .await?;
        let Some(resolved) = resolved else {
            return Err(ServiceError::new(resolve_coding_plan_api_key_error(
                &preferred,
            )));
        };
        let now = self.now();
        let usage_range = resolve_coding_plan_usage_time_range(
            &request.range,
            request.custom_start_date.as_ref(),
            request.custom_end_date.as_ref(),
            request.time_zone.as_deref(),
            now,
        )?;
        let activity_future = async {
            match self
                .fetch_credit_usage_activity(&resolved, request.time_zone.as_deref())
                .await
            {
                Ok(payload) => read_successful_monitor_data(
                    &payload,
                    "BigModel activity usage failed",
                    json!({}),
                    true,
                ),
                Err(error) => {
                    tracing::warn!(
                        target: "witcode.usage_stats",
                        error = %error,
                        "BigModel activity usage failed; degrading region to empty stats"
                    );
                    Ok(json!({}))
                }
            }
        };
        let model_future = async {
            match self
                .fetch_credit_usage_detail(
                    &resolved,
                    &usage_range.start_time,
                    &usage_range.end_time,
                    "MODEL",
                )
                .await
            {
                Ok(payload) => read_successful_monitor_data(
                    &payload,
                    "BigModel model usage detail failed",
                    json!({}),
                    true,
                ),
                Err(error) => {
                    tracing::warn!(
                        target: "witcode.usage_stats",
                        error = %error,
                        "BigModel model usage detail failed; degrading region to empty stats"
                    );
                    Ok(json!({}))
                }
            }
        };
        let tool_future = async {
            match self
                .fetch_credit_usage_detail(
                    &resolved,
                    &usage_range.start_time,
                    &usage_range.end_time,
                    "MCP",
                )
                .await
            {
                Ok(payload) => read_successful_monitor_data(
                    &payload,
                    "BigModel tool usage detail failed",
                    json!({}),
                    true,
                ),
                Err(error) => {
                    tracing::warn!(
                        target: "witcode.usage_stats",
                        error = %error,
                        "BigModel tool usage detail failed; degrading region to empty stats"
                    );
                    Ok(json!({}))
                }
            }
        };
        let health_future = async {
            match self
                .fetch_model_performance_day(&resolved, request.time_zone.as_deref(), "7d")
                .await
            {
                Ok(payload) => read_successful_monitor_data(
                    &payload,
                    "BigModel model performance failed",
                    json!({}),
                    true,
                ),
                Err(error) => {
                    tracing::warn!(
                        target: "witcode.usage_stats",
                        error = %error,
                        "BigModel model performance failed; degrading region to empty stats"
                    );
                    Ok(json!({}))
                }
            }
        };
        let (quota_result, activity_result, model_result, tool_result, health_result) = tokio::join!(
            self.fetch_quota(&resolved),
            activity_future,
            model_future,
            tool_future,
            health_future
        );
        let quota_payload = quota_result?;
        let activity_data = activity_result?;
        let model_detail_data = model_result?;
        let tool_detail_data = tool_result?;
        let health_data = health_result?;
        let quota = read_quota_snapshot(&quota_payload);
        let params = CodingPlanUsageBuildParams {
            request_range: &request.range,
            provider_id: &resolved.provider_id,
            provider_name: &resolved.provider_name,
            quota,
            granularity: &usage_range.granularity,
            x_time: usage_range.x_time,
            start_date_key: &usage_range.start_date_key,
            end_date_key: &usage_range.end_date_key,
            activity_data: &activity_data,
            model_detail_data: &model_detail_data,
            tool_detail_data: &tool_detail_data,
            health_data: &health_data,
            generated_at: now,
        };
        Ok(build_coding_plan_usage_snapshot_from_monitor(&params))
    }

    // ── Regular TPS ─────────────────────────────────────────────────────────

    pub async fn get_coding_plan_regular_tps(
        &self,
        request: &UsageRequest,
    ) -> ServiceResult<Option<f64>> {
        self.http_client()?;
        let preferred = request.preferred_provider_id.clone().unwrap_or_default();
        let resolved = self
            .resolve_authorization_with(request, true, Some(false))
            .await?;
        let Some(resolved) = resolved else {
            return Err(ServiceError::new(resolve_coding_plan_api_key_error(
                &preferred,
            )));
        };
        let time_range =
            resolve_model_performance_time_range(request.time_zone.as_deref(), "7d", self.now());
        let url = build_model_performance_monitor_url(
            &resolved,
            &time_range.start_time,
            &time_range.end_time,
        )?;
        let response = send_request(
            self.http_client()?,
            Method::GET,
            &url,
            &Self::usage_headers(&resolved),
            None,
            self.timeout(),
        )
        .await?;
        let status = response.status();
        let response_headers = diagnostic_response_headers(response.headers());
        let text = response.text().await.map_err(|error| {
            ServiceError::named("ApiError", format!("Failed to read response body: {error}"))
                .with_status(status.as_u16())
        })?;
        let parsed = serde_json::from_str::<Json>(&text);
        let (payload, parse_error) = match parsed {
            Ok(payload) => (Some(payload), None),
            Err(error) => (None, Some(error.to_string())),
        };
        if !status.is_success() {
            let fallback = format!("HTTP {}", status.as_u16());
            let message = payload
                .as_ref()
                .map(|value| read_bigmodel_api_error_message(value, &fallback))
                .unwrap_or_else(|| fallback.clone());
            return Err(ServiceError::named("ApiError", message)
                .with_status(status.as_u16())
                .with_response_headers(response_headers));
        }
        let Some(payload) = payload else {
            return Err(ServiceError::named(
                "ApiError",
                parse_error.unwrap_or_else(|| "Invalid JSON response".to_owned()),
            )
            .with_status(status.as_u16())
            .with_response_headers(response_headers));
        };
        let data = read_successful_monitor_data(
            &payload,
            "BigModel model performance failed",
            json!({}),
            true,
        )?;
        let speed = data
            .get("proMaxDecodeSpeed")
            .and_then(Json::as_array)
            .and_then(|values| {
                values.iter().rev().find_map(|value| {
                    value
                        .as_f64()
                        .filter(|speed| speed.is_finite() && *speed > 0.0)
                })
            });
        Ok(speed)
    }

    // ── Coding Plan reset flow ──────────────────────────────────────────────

    fn resolve_coding_plan_reset_authorization(
        &self,
        request: &UsageRequest,
    ) -> ServiceResult<CodingPlanResetAuthorization> {
        let settings = self.settings();
        let access =
            resolve_request_account_access(request.account_access.as_ref(), &settings, &self.repo)?;
        let Some(access) = access else {
            return Err(ServiceError::new(
                "coding_plan_reset_account_access_required",
            ));
        };
        let account = self.repo.load_account_material(&access.family)?;
        let witcode_jwt = account
            .as_ref()
            .and_then(|material| material.witcode_jwt_token.clone())
            .filter(|token| !token.is_empty())
            .ok_or_else(|| ServiceError::new("coding_plan_reset_witcode_jwt_required"))?;
        let account = account.expect("account present when jwt present");
        if account.access_token.trim().is_empty() {
            return Err(ServiceError::new("coding_plan_reset_maas_jwt_required"));
        }
        assert_unchanged_request_access(
            request.account_access.as_ref(),
            &access,
            &settings,
            &self.repo,
        )?;
        let reloaded = self.repo.load_account_material(&access.family)?;
        if !is_same_account_material(Some(&account), reloaded.as_ref()) {
            return Err(ServiceError::new("coding_plan_reset_account_changed"));
        }
        let witcode_authorization = if starts_with_bearer(&witcode_jwt) {
            witcode_jwt
        } else {
            format!("Bearer {witcode_jwt}")
        };
        let team_context = if access.is_team() {
            Some(TeamContext {
                organization_id: access.organization_id.clone().unwrap_or_default(),
                project_id: access.project_id.clone().unwrap_or_default(),
                family: access.family.clone(),
            })
        } else {
            None
        };
        Ok(CodingPlanResetAuthorization {
            witcode_authorization,
            coding_plan_authorization: account.access_token.trim().to_owned(),
            team_context,
        })
    }

    pub async fn get_coding_plan_reset_status(
        &self,
        request: &UsageRequest,
    ) -> ServiceResult<Json> {
        self.http_client()?;
        let authorization = self.resolve_coding_plan_reset_authorization(request)?;
        let url = self.witcode_api_url(&format!("{CODING_PLAN_RESET_BASE_PATH}/status"));
        let payload = self
            .read_reset_api_json(
                Method::GET,
                &url,
                create_reset_headers(&authorization, true),
                None,
                &[],
            )
            .await?;
        let data = read_reset_envelope_data(&payload, "status")?;
        let available_five = parse_reset_opportunities(data.get("available_five_hour_resets"))?;
        let available_week = parse_reset_opportunities(data.get("available_week_resets"))?;
        let latest_five = parse_reset_history(data.get("latest_five_hour_reset_history"))?;
        let latest_week = parse_reset_history(data.get("latest_week_reset_history"))?;
        let has_unread = data
            .get("has_unread_history")
            .and_then(Json::as_bool)
            .ok_or_else(invalid_reset_response)?;
        Ok(json!({
            "availableFiveHourResets": available_five,
            "availableWeekResets": available_week,
            "latestFiveHourResetHistory": latest_five,
            "latestWeekResetHistory": latest_week,
            "hasUnreadHistory": has_unread,
        }))
    }

    pub async fn use_coding_plan_reset(&self, request: &UsageRequest) -> ServiceResult<Json> {
        self.http_client()?;
        let idempotency_key = validate_idempotency_key(request)?;
        let reset_type = request.reset_type.clone().unwrap_or_default();
        if reset_type != "FIVE_HOUR" && reset_type != "WEEK" {
            return Err(ServiceError::new("coding_plan_reset_invalid_reset_type"));
        }
        let authorization = self.resolve_coding_plan_reset_authorization(request)?;
        let url = self.witcode_api_url(&format!("{CODING_PLAN_RESET_BASE_PATH}/use"));
        let mut headers = create_reset_headers(&authorization, true);
        headers.push(("content-type".to_owned(), "application/json".to_owned()));
        let body = json!({
            "idempotency_key": idempotency_key,
            "reset_type": reset_type,
        });
        let payload = self
            .read_reset_api_json(
                Method::POST,
                &url,
                headers,
                Some(serde_json::to_vec(&body).unwrap_or_default()),
                &[],
            )
            .await?;
        let data = read_reset_envelope_data(&payload, "use")?;
        if data.get("used") != Some(&Json::Bool(true)) {
            return Err(invalid_reset_response());
        }
        Ok(json!({ "used": true }))
    }

    pub async fn request_coding_plan_reset_opportunity(
        &self,
        request: &UsageRequest,
    ) -> ServiceResult<Json> {
        self.http_client()?;
        let idempotency_key = validate_idempotency_key(request)?;
        let authorization = self.resolve_coding_plan_reset_authorization(request)?;
        let url = self.witcode_api_url(&format!("{CODING_PLAN_RESET_BASE_PATH}/opportunity"));
        let mut headers = create_reset_headers(&authorization, true);
        headers.push(("content-type".to_owned(), "application/json".to_owned()));
        let body = json!({ "idempotency_key": idempotency_key });
        let payload = match self
            .read_reset_api_json(
                Method::POST,
                &url,
                headers,
                Some(serde_json::to_vec(&body).unwrap_or_default()),
                &[3301],
            )
            .await
        {
            Ok(payload) => payload,
            Err(error) => {
                if error.name == "ApiError" && error.status == Some(429) {
                    return Err(ServiceError::new("coding_plan_reset_opportunity_throttled"));
                }
                return Err(error);
            }
        };
        let envelope = try_parse_reset_envelope(&payload).ok_or_else(invalid_reset_response)?;
        let code = envelope.code;
        if code == 3301.0 {
            let data = envelope.data.unwrap_or(Json::Null);
            let Some(object) = data.as_object() else {
                return Err(invalid_reset_response());
            };
            if object.get("granted") != Some(&Json::Bool(false)) {
                return Err(invalid_reset_response());
            }
            let next_try_at = object
                .get("next_try_at")
                .and_then(Json::as_f64)
                .filter(|value| value.is_finite() && value.fract() == 0.0 && *value > 0.0)
                .ok_or_else(invalid_reset_response)?;
            return Ok(json!({
                "granted": false,
                "nextTryAt": js_num(next_try_at),
            }));
        }
        let data = read_reset_envelope_data(&payload, "opportunity")?;
        if data.get("granted") != Some(&Json::Bool(true)) {
            return Err(invalid_reset_response());
        }
        Ok(json!({
            "granted": true,
            "nextTryAt": Json::Null,
        }))
    }

    pub async fn mark_coding_plan_reset_history_read(
        &self,
        request: &UsageRequest,
    ) -> ServiceResult<()> {
        self.http_client()?;
        let authorization = self.resolve_coding_plan_reset_authorization(request)?;
        let url = self.witcode_api_url(&format!("{CODING_PLAN_RESET_BASE_PATH}/history/read"));
        let headers = create_reset_headers(&authorization, false);
        let payload = self
            .read_reset_api_json(Method::POST, &url, headers, None, &[])
            .await?;
        let _ = parse_reset_envelope(&payload)?;
        Ok(())
    }

    async fn read_reset_api_json(
        &self,
        method: Method,
        url: &str,
        headers: Vec<(String, String)>,
        body: Option<Vec<u8>>,
        accepted_business_codes: &[i64],
    ) -> ServiceResult<Json> {
        let response = send_request(
            self.http_client()?,
            method,
            url,
            &headers,
            body,
            self.timeout(),
        )
        .await?;
        let status = response.status();
        let response_headers = diagnostic_response_headers(response.headers());
        let request_id = response_header_value(response.headers(), "x-request-id");
        let text = response.text().await.map_err(|error| {
            ServiceError::named("ApiError", format!("Failed to read response body: {error}"))
                .with_status(status.as_u16())
        })?;
        let parsed = serde_json::from_str::<Json>(&text);
        let (payload, parse_error) = match parsed {
            Ok(payload) => (Some(payload), None),
            Err(error) => (None, Some(error)),
        };
        if let Some(payload) = &payload {
            if let Some(envelope) = try_parse_reset_envelope(payload) {
                if envelope.code != 0.0 {
                    if accepted_business_codes.contains(&(envelope.code as i64))
                        && envelope.code.fract() == 0.0
                    {
                        return Ok(payload.clone());
                    }
                    let suffix = request_id
                        .as_deref()
                        .map(|id| format!(" (x-request-id:{id})"))
                        .unwrap_or_default();
                    return Err(ServiceError::new(format!(
                        "coding_plan_reset_api_error:{}{}",
                        format_js_number(envelope.code),
                        suffix
                    )));
                }
            }
        }
        if !status.is_success() {
            let fallback = format!("HTTP {}", status.as_u16());
            let message = payload
                .as_ref()
                .map(|value| read_bigmodel_api_error_message(value, &fallback))
                .unwrap_or(fallback);
            return Err(ServiceError::named("ApiError", message)
                .with_status(status.as_u16())
                .with_response_headers(response_headers));
        }
        if parse_error.is_some() {
            return Err(invalid_reset_response());
        }
        payload.ok_or_else(invalid_reset_response)
    }

    // ── Entitlement snapshot ────────────────────────────────────────────────

    pub async fn get_snapshot_for_request(&self, request: &UsageRequest) -> ServiceResult<Json> {
        self.http_client()?;
        let settings = self.settings();
        let account_access =
            resolve_request_account_access(request.account_access.as_ref(), &settings, &self.repo)?;
        let preferred = request.preferred_provider_id.clone().unwrap_or_default();
        if is_start_plan_provider_id(&preferred) {
            return self
                .get_start_plan_snapshot(
                    &preferred,
                    account_access.as_ref(),
                    request.invalidate_balance_cache,
                )
                .await;
        }
        let generated_at = self.now();
        let team_context = account_access.as_ref().and_then(|access| {
            if access.is_team() {
                Some(TeamContext {
                    organization_id: access.organization_id.clone().unwrap_or_default(),
                    project_id: access.project_id.clone().unwrap_or_default(),
                    family: access.family.clone(),
                })
            } else {
                None
            }
        });
        let provider_id = preferred.trim().to_owned();
        let account = match &account_access {
            Some(access) => self.repo.load_account_material(&access.family)?,
            None => None,
        };
        if team_context.is_some() && account.is_none() {
            return Err(ServiceError::new("coding_plan_account_required"));
        }
        let team_entitlement = match &team_context {
            Some(team) => {
                let quota_url = self.resolve_quota_url_env().unwrap_or_else(|| {
                    if team.family == "zai" {
                        format!(
                            "{}{}",
                            resolve_runtime_zai_business_base_url(self.env()),
                            QUOTA_PATH
                        )
                    } else {
                        build_bigmodel_api_url(self.env(), QUOTA_PATH)
                    }
                });
                Some(
                    self.fetch_subscription_summary(
                        "",
                        &quota_url,
                        Some(team),
                        account
                            .as_ref()
                            .map(|material| material.access_token.as_str()),
                    )
                    .await,
                )
            }
            None => None,
        };
        let resolved = match self.resolve_authorization(request).await {
            Ok(resolved) => resolved,
            Err(error) => {
                tracing::warn!(
                    target: "witcode.usage_stats",
                    error = %error,
                    preferred_provider_id = %provider_id,
                    "failed to resolve usage credentials; keeping independent subscription check"
                );
                None
            }
        };
        let entitlement = match &team_entitlement {
            Some(entitlement) => clone_entitlement(entitlement),
            None => match &resolved {
                Some(resolved) => {
                    self.fetch_subscription_summary(
                        &resolved.authorization,
                        &resolved.quota_url,
                        None,
                        None,
                    )
                    .await
                }
                None => SubscriptionEntitlement::Unknown,
            },
        };
        if matches!(entitlement, SubscriptionEntitlement::Unknown)
            && (resolved.is_some() || team_context.is_some())
        {
            return Err(ServiceError::new("Coding Plan entitlement refresh failed"));
        }
        let subscription = match &entitlement {
            SubscriptionEntitlement::Available(summary) => {
                Some(build_subscription_snapshot(summary))
            }
            _ => None,
        };
        let (quota_data, mcp_quota): (Option<Json>, Json) = match &resolved {
            Some(resolved) => {
                let quota_payload = self.fetch_quota(resolved).await.ok();
                let quota = quota_payload
                    .as_ref()
                    .filter(|payload| is_successful_bigmodel_envelope(payload))
                    .and_then(|payload| payload.get("data"))
                    .filter(|data| truthy(Some(data)))
                    .cloned();
                // Official MCP quota requires the official MCP credential source
                // (not attached in this crate); upstream defaults it to null.
                (quota, Json::Null)
            }
            None => (None, Json::Null),
        };
        let limits = quota_data
            .as_ref()
            .map(|data| normalize_limits(data.get("limits")))
            .unwrap_or_default();
        let primary_limit = pick_primary_limit(&limits);
        if account_access.is_some() && !provider_id.is_empty() {
            if let Some(access) = &account_access {
                assert_unchanged_request_access(
                    request.account_access.as_ref(),
                    access,
                    &settings,
                    &self.repo,
                )?;
            }
        }
        if let Some(account) = &account {
            let reloaded = self.repo.load_account_material(&account.family)?;
            if !is_same_account_material(Some(account), reloaded.as_ref()) {
                return Err(ServiceError::new("coding_plan_account_changed"));
            }
        }
        let mut output = Map::new();
        output.insert("generatedAt".to_owned(), js_num(generated_at as f64));
        output.insert("authenticated".to_owned(), Json::Bool(true));
        match &entitlement {
            SubscriptionEntitlement::Available(_) => {}
            SubscriptionEntitlement::Unavailable(_) => {
                output.insert(
                    "unavailableReason".to_owned(),
                    Json::String("no_plan".to_owned()),
                );
            }
            SubscriptionEntitlement::Unknown => {
                let reason = if resolved.is_some() || team_context.is_some() {
                    "unavailable"
                } else {
                    "not_configured"
                };
                output.insert(
                    "unavailableReason".to_owned(),
                    Json::String(reason.to_owned()),
                );
            }
        }
        if let Some(SubscriptionEntitlement::Unavailable(Some(reason))) = &team_entitlement {
            output.insert(
                "teamPlanUnavailableReason".to_owned(),
                Json::String(reason.clone()),
            );
        }
        let entitlement_context = match &resolved {
            Some(resolved) => {
                let details = subscription
                    .as_ref()
                    .and_then(|value| value.pointer("/details/0"));
                let product_id = details
                    .and_then(|detail| detail.get("productId"))
                    .and_then(Json::as_str)
                    .filter(|value| !value.is_empty())
                    .map(|value| Json::String(value.to_owned()))
                    .unwrap_or(Json::Null);
                let display_name = details
                    .and_then(|detail| detail.get("productName"))
                    .and_then(Json::as_str)
                    .filter(|value| !value.is_empty())
                    .map(|value| Json::String(value.to_owned()))
                    .unwrap_or(Json::Null);
                match &resolved.team_context {
                    None => json!({
                        "scope": "personal",
                        "productId": product_id,
                        "displayName": display_name,
                    }),
                    Some(team) => json!({
                        "scope": "team",
                        "organizationId": team.organization_id,
                        "projectId": team.project_id,
                        "productId": product_id,
                        "displayName": display_name,
                    }),
                }
            }
            None => {
                let team_request = account_access
                    .as_ref()
                    .filter(|access| access.is_team())
                    .map(|access| {
                        json!({
                            "scope": "team",
                            "organizationId": access.organization_id.clone().unwrap_or_default(),
                            "projectId": access.project_id.clone().unwrap_or_default(),
                        })
                    });
                team_request.unwrap_or_else(|| json!({ "scope": "personal" }))
            }
        };
        output.insert("context".to_owned(), entitlement_context);
        output.insert(
            "provider".to_owned(),
            resolved
                .as_ref()
                .map(|resolved| {
                    json!({
                        "id": resolved.provider_id,
                        "name": resolved.provider_name,
                    })
                })
                .unwrap_or(Json::Null),
        );
        let remaining = primary_limit.map(|limit| {
            let mut object = Map::new();
            let count = limit
                .get("remaining")
                .and_then(Json::as_f64)
                .filter(|value| value.is_finite())
                .unwrap_or(0.0);
            object.insert("count".to_owned(), js_num(count));
            object.insert("isShow".to_owned(), Json::Bool(true));
            if let Some(percentage) = limit
                .get("percentage")
                .and_then(Json::as_f64)
                .filter(|value| value.is_finite())
            {
                object.insert("percentage".to_owned(), js_num(percentage));
            }
            let next_reset = limit
                .get("nextResetTime")
                .and_then(Json::as_f64)
                .filter(|value| value.is_finite())
                .map(js_num)
                .unwrap_or(Json::Null);
            object.insert("nextResetTime".to_owned(), next_reset);
            Json::Object(object)
        });
        output.insert("remaining".to_owned(), remaining.unwrap_or(Json::Null));
        output.insert(
            "subscription".to_owned(),
            subscription.unwrap_or(Json::Null),
        );
        let quota = quota_data
            .as_ref()
            .map(|data| {
                let level = data
                    .get("level")
                    .and_then(Json::as_str)
                    .map(str::trim)
                    .filter(|value| !value.is_empty())
                    .map(|value| Json::String(value.to_owned()))
                    .unwrap_or(Json::Null);
                json!({
                    "level": level,
                    "limits": limits,
                })
            })
            .unwrap_or(Json::Null);
        output.insert("quota".to_owned(), quota);
        output.insert("mcpQuota".to_owned(), mcp_quota);
        Ok(Json::Object(output))
    }

    async fn get_start_plan_snapshot(
        &self,
        provider_id: &str,
        account_access: Option<&ResolvedAccountAccess>,
        _invalidate_balance_cache: bool,
    ) -> ServiceResult<Json> {
        let generated_at = self.now();
        let resolved = self
            .resolve_start_plan_authorization(provider_id, account_access)
            .await;
        let Some(resolved) = resolved else {
            return Ok(json!({
                "generatedAt": js_num(generated_at as f64),
                "authenticated": true,
                "unavailableReason": "not_configured",
                "context": { "scope": "personal" },
                "provider": Json::Null,
                "remaining": Json::Null,
                "subscription": Json::Null,
                "quota": Json::Null,
            }));
        };
        let (mut payload, response_time) = self
            .fetch_start_plan_balance(&resolved.authorization)
            .await?;
        normalize_start_plan_expiry(&mut payload, response_time, self.now());
        let code_value = payload.get("code");
        let code_is_zero =
            matches!(code_value, Some(Json::Number(number)) if number.as_f64() == Some(0.0));
        if !code_is_zero {
            let message = payload
                .get("msg")
                .and_then(Json::as_str)
                .filter(|value| !value.is_empty())
                .map(ToOwned::to_owned)
                .unwrap_or_else(|| {
                    format!(
                        "Start Plan balance failed: {}",
                        format_js_value(code_value.unwrap_or(&Json::Null))
                    )
                });
            return Err(ServiceError::new(message));
        }
        let data = payload.get("data").cloned().unwrap_or(Json::Null);
        let plans = data
            .get("plans")
            .and_then(Json::as_array)
            .cloned()
            .unwrap_or_default();
        let balances = data
            .get("balances")
            .and_then(Json::as_array)
            .cloned()
            .unwrap_or_default();
        let current_plan = plans.iter().find(|plan| {
            let status = plan
                .get("status")
                .and_then(Json::as_str)
                .map(str::trim)
                .unwrap_or("")
                .to_ascii_lowercase();
            if status != "active" {
                return false;
            }
            let plan_id = read_non_empty_string(plan.get("plan_id")).unwrap_or_default();
            let name = read_non_empty_string(plan.get("name")).unwrap_or_default();
            is_start_plan_identity(&plan_id.to_lowercase())
                || is_start_plan_identity(&name.to_lowercase())
        });
        if current_plan.is_none() {
            let expired = plans.iter().any(|plan| {
                plan.get("status")
                    .and_then(Json::as_str)
                    .map(|status| status.eq_ignore_ascii_case("expired"))
                    .unwrap_or(false)
            });
            return Ok(json!({
                "generatedAt": js_num(generated_at as f64),
                "authenticated": true,
                "unavailableReason": "no_plan",
                "startPlanExpired": expired,
                "context": { "scope": "personal" },
                "provider": { "id": resolved.provider_id, "name": resolved.provider_name },
                "remaining": Json::Null,
                "subscription": Json::Null,
                "quota": Json::Null,
            }));
        }
        let limits = normalize_start_plan_balance_limits(&balances, Some(&plans));
        let remaining = build_start_plan_remaining(&limits);
        let quota = if limits.is_empty() {
            Json::Null
        } else {
            json!({
                "level": "Start",
                "limits": limits,
            })
        };
        let subscription = build_start_plan_subscription(&plans);
        let mut output = Map::new();
        output.insert("generatedAt".to_owned(), js_num(generated_at as f64));
        output.insert("authenticated".to_owned(), Json::Bool(true));
        if let Some(server_time) = data
            .get("server_time")
            .and_then(Json::as_f64)
            .filter(|value| value.is_finite() && *value >= 0.0)
        {
            output.insert("serverTime".to_owned(), js_num(server_time * 1000.0));
        }
        output.insert("context".to_owned(), json!({ "scope": "personal" }));
        output.insert(
            "provider".to_owned(),
            json!({ "id": resolved.provider_id, "name": resolved.provider_name }),
        );
        output.insert("remaining".to_owned(), remaining);
        output.insert("subscription".to_owned(), subscription);
        output.insert("quota".to_owned(), quota);
        Ok(Json::Object(output))
    }

    async fn resolve_start_plan_authorization(
        &self,
        provider_id: &str,
        account_access: Option<&ResolvedAccountAccess>,
    ) -> Option<ResolvedStartPlanAuthorization> {
        let access = account_access?;
        if access.plan_kind != "start-plan" {
            return None;
        }
        let jwt = self
            .repo
            .load_start_plan_material(&access.family)
            .ok()
            .flatten()
            .and_then(|material| material.witcode_jwt_token)
            .map(|token| token.trim().to_owned())
            .filter(|token| !token.is_empty())?;
        let authorization = if starts_with_bearer(&jwt) {
            jwt
        } else {
            format!("Bearer {jwt}")
        };
        Some(ResolvedStartPlanAuthorization {
            authorization,
            provider_id: provider_id.to_owned(),
            provider_name: provider_label(provider_id).to_owned(),
        })
    }

    async fn fetch_start_plan_balance(
        &self,
        authorization: &str,
    ) -> ServiceResult<(Json, Option<f64>)> {
        let origin = resolve_runtime_witcode_endpoint_origin(self.env(), None);
        let mut url = url::Url::parse(&format!("{origin}/api/v1/zcode-plan/billing/balance"))
            .map_err(|error| ServiceError::new(error.to_string()))?;
        url.query_pairs_mut()
            .append_pair("app_version", WITCODE_VERSION);
        let response = send_request(
            self.http_client()?,
            Method::GET,
            url.as_str(),
            &[("Authorization".to_owned(), authorization.to_owned())],
            None,
            self.timeout(),
        )
        .await?;
        let status = response.status();
        let response_headers = diagnostic_response_headers(response.headers());
        let date_header = response_header_value(response.headers(), "date");
        let response_time = date_header.as_deref().and_then(parse_http_date_seconds);
        let text = response.text().await.map_err(|error| {
            ServiceError::named("ApiError", format!("Failed to read response body: {error}"))
                .with_status(status.as_u16())
        })?;
        if !status.is_success() {
            let message = read_response_message(&text, status);
            return Err(ServiceError::named("ApiError", message)
                .with_status(status.as_u16())
                .with_response_headers(response_headers));
        }
        let payload: Json = serde_json::from_str(&text).map_err(|error| {
            ServiceError::named("ApiError", error.to_string())
                .with_status(status.as_u16())
                .with_response_headers(response_headers)
        })?;
        Ok((payload, response_time))
    }

    async fn fetch_subscription_summary(
        &self,
        authorization: &str,
        quota_url: &str,
        team_context: Option<&TeamContext>,
        business_token: Option<&str>,
    ) -> SubscriptionEntitlement {
        let http = match self.http_client() {
            Ok(client) => client,
            Err(_) => return SubscriptionEntitlement::Unknown,
        };
        if let Some(team) = team_context {
            let Some(token) = business_token
                .map(str::trim)
                .filter(|token| !token.is_empty())
            else {
                return SubscriptionEntitlement::Unknown;
            };
            let Ok(parsed_url) = url::Url::parse(quota_url) else {
                return SubscriptionEntitlement::Unknown;
            };
            let host = parsed_url.origin().ascii_serialization();
            let url = format!("{host}/api/biz/team/subscribe/product/querySubscribeDetail");
            let auth_header = if team.family == "zai" {
                format!("Bearer {token}")
            } else {
                token.to_owned()
            };
            let headers = vec![
                ("Authorization".to_owned(), auth_header),
                (
                    "bigmodel-organization".to_owned(),
                    team.organization_id.clone(),
                ),
                ("bigmodel-project".to_owned(), team.project_id.clone()),
            ];
            let payload = match read_api_json(
                http,
                Method::GET,
                &url,
                &headers,
                None,
                self.timeout(),
            )
            .await
            {
                Ok(payload) => payload,
                Err(_) => return SubscriptionEntitlement::Unknown,
            };
            let Some(data) = read_successful_data(&payload) else {
                return SubscriptionEntitlement::Unknown;
            };
            let Some(object) = data.as_object() else {
                return SubscriptionEntitlement::Unknown;
            };
            let Some(has_subscription) = object.get("hasSubscription").and_then(Json::as_bool)
            else {
                return SubscriptionEntitlement::Unknown;
            };
            let opt_string = |key: &str| -> Option<Option<String>> {
                match object.get(key) {
                    None | Some(Json::Null) => Some(None),
                    Some(Json::String(text)) => Some(Some(text.clone())),
                    _ => None,
                }
            };
            let (
                Some(status),
                Some(member_status),
                Some(product_id),
                Some(product_name),
                Some(expire_time),
                Some(subscribe_period),
            ) = (
                opt_string("status"),
                opt_string("memberGrantStatus"),
                opt_string("productId"),
                opt_string("productName"),
                opt_string("subscribeEndTime"),
                opt_string("subscribePeriod"),
            )
            else {
                return SubscriptionEntitlement::Unknown;
            };
            if !has_subscription {
                return SubscriptionEntitlement::Unavailable(None);
            }
            if status.as_deref() == Some("EXPIRED") {
                return SubscriptionEntitlement::Unavailable(Some("expired".to_owned()));
            }
            if status.as_deref() == Some("EFFECTIVE")
                && member_status.as_deref() == Some("UNASSIGNED")
            {
                return SubscriptionEntitlement::Unavailable(Some("unassigned".to_owned()));
            }
            if status.as_deref() != Some("EFFECTIVE") || member_status.as_deref() != Some("VALID") {
                return SubscriptionEntitlement::Unknown;
            }
            return SubscriptionEntitlement::Available(SubscriptionSummary {
                product_id: product_id.unwrap_or_default(),
                product_name: product_name.unwrap_or_default(),
                billing_cycle: subscribe_period.map(|value| value.to_lowercase()),
                renew_time: None,
                expire_time,
            });
        }
        if authorization.trim().is_empty() {
            return SubscriptionEntitlement::Unknown;
        }
        let Ok(mut url) = url::Url::parse(quota_url) else {
            return SubscriptionEntitlement::Unknown;
        };
        url.set_path("/api/biz/subscription/list");
        url.set_query(None);
        let headers = vec![("Authorization".to_owned(), authorization.to_owned())];
        let payload = match read_api_json(
            http,
            Method::GET,
            url.as_str(),
            &headers,
            None,
            self.timeout(),
        )
        .await
        {
            Ok(payload) => payload,
            Err(_) => return SubscriptionEntitlement::Unknown,
        };
        let Some(data) = read_successful_data(&payload) else {
            return SubscriptionEntitlement::Unknown;
        };
        let Some(list) = data.as_array() else {
            return SubscriptionEntitlement::Unknown;
        };
        let mut malformed_coding_entry = false;
        for item in list {
            match parse_personal_subscription(item) {
                Some(parsed) if is_active_personal_coding_plan(&parsed) => {
                    return match pick_current_subscription_from_list(&parsed) {
                        Some(summary) => SubscriptionEntitlement::Available(summary),
                        None => SubscriptionEntitlement::Unknown,
                    };
                }
                Some(_) => {}
                None => {
                    if is_coding_plan_product(item) {
                        malformed_coding_entry = true;
                    }
                }
            }
        }
        if malformed_coding_entry {
            SubscriptionEntitlement::Unknown
        } else {
            SubscriptionEntitlement::Unavailable(None)
        }
    }
}

struct ResolvedStartPlanAuthorization {
    authorization: String,
    provider_id: String,
    provider_name: String,
}

#[derive(Debug, Clone)]
struct SubscriptionSummary {
    product_id: String,
    product_name: String,
    billing_cycle: Option<String>,
    renew_time: Option<String>,
    expire_time: Option<String>,
}

enum SubscriptionEntitlement {
    Available(SubscriptionSummary),
    Unavailable(Option<String>),
    Unknown,
}

fn clone_entitlement(entitlement: &SubscriptionEntitlement) -> SubscriptionEntitlement {
    match entitlement {
        SubscriptionEntitlement::Available(summary) => {
            SubscriptionEntitlement::Available(summary.clone())
        }
        SubscriptionEntitlement::Unavailable(reason) => {
            SubscriptionEntitlement::Unavailable(reason.clone())
        }
        SubscriptionEntitlement::Unknown => SubscriptionEntitlement::Unknown,
    }
}

struct ParsedResetEnvelope {
    code: f64,
    data: Option<Json>,
}

fn invalid_reset_response() -> ServiceError {
    ServiceError::new("coding_plan_reset_invalid_response")
}

fn validate_idempotency_key(request: &UsageRequest) -> ServiceResult<String> {
    let key = request
        .idempotency_key
        .clone()
        .unwrap_or_default()
        .trim()
        .to_owned();
    if key.is_empty() || key.chars().count() > 64 {
        return Err(ServiceError::new(
            "coding_plan_reset_invalid_idempotency_key",
        ));
    }
    Ok(key)
}

fn create_reset_headers(
    authorization: &CodingPlanResetAuthorization,
    include_target_scope: bool,
) -> Vec<(String, String)> {
    let mut headers = vec![
        (
            "Authorization".to_owned(),
            authorization.witcode_authorization.clone(),
        ),
        (
            "X-Bigmodel-Authorization".to_owned(),
            authorization.coding_plan_authorization.clone(),
        ),
    ];
    if !include_target_scope {
        return headers;
    }
    headers.push((
        "Bigmodel-Target-Type".to_owned(),
        if authorization.team_context.is_some() {
            "TEAM".to_owned()
        } else {
            "PERSONAL".to_owned()
        },
    ));
    if let Some(team) = &authorization.team_context {
        headers.push((
            "Bigmodel-Organization".to_owned(),
            team.organization_id.clone(),
        ));
        headers.push(("Bigmodel-Project".to_owned(), team.project_id.clone()));
    }
    headers
}

fn starts_with_bearer(value: &str) -> bool {
    let trimmed = value.trim_start();
    trimmed.len() >= 7 && trimmed[..7].eq_ignore_ascii_case("bearer ")
}

fn format_js_number(value: f64) -> String {
    if value.fract() == 0.0 && value.is_finite() {
        format!("{}", value as i64)
    } else {
        format!("{value}")
    }
}

fn format_js_value(value: &Json) -> String {
    match value {
        Json::Null => "null".to_owned(),
        Json::Bool(flag) => flag.to_string(),
        Json::Number(number) => number
            .as_f64()
            .map(format_js_number)
            .unwrap_or_else(|| number.to_string()),
        Json::String(text) => text.clone(),
        other => other.to_string(),
    }
}

fn try_parse_reset_envelope(payload: &Json) -> Option<ParsedResetEnvelope> {
    let object = payload.as_object()?;
    let code = match object.get("code")? {
        Json::Number(number) => number.as_f64()?,
        _ => return None,
    };
    if let Some(msg) = object.get("msg") {
        if !msg.is_string() {
            return None;
        }
    }
    Some(ParsedResetEnvelope {
        code,
        data: object.get("data").cloned(),
    })
}

fn parse_reset_envelope(payload: &Json) -> ServiceResult<ParsedResetEnvelope> {
    let Some(envelope) = try_parse_reset_envelope(payload) else {
        return Err(invalid_reset_response());
    };
    if envelope.code != 0.0 {
        return Err(ServiceError::new(format!(
            "coding_plan_reset_api_error:{}",
            format_js_number(envelope.code)
        )));
    }
    Ok(envelope)
}

fn read_reset_envelope_data(payload: &Json, kind: &str) -> ServiceResult<Json> {
    let envelope = parse_reset_envelope(payload)?;
    let Some(data) = envelope.data.filter(|data| data.is_object()) else {
        return Err(invalid_reset_response());
    };
    match kind {
        "use" => {
            if data.get("used") != Some(&Json::Bool(true)) {
                return Err(invalid_reset_response());
            }
        }
        "status" => {
            if !data
                .get("available_five_hour_resets")
                .is_some_and(Json::is_array)
                || !data
                    .get("available_week_resets")
                    .is_some_and(Json::is_array)
                || !data.get("has_unread_history").is_some_and(Json::is_boolean)
            {
                return Err(invalid_reset_response());
            }
            for key in [
                "latest_five_hour_reset_history",
                "latest_week_reset_history",
            ] {
                let value = data.get(key).ok_or_else(invalid_reset_response)?;
                if !value.is_null() && parse_reset_history_single(value).is_none() {
                    return Err(invalid_reset_response());
                }
            }
            parse_reset_opportunities(data.get("available_five_hour_resets"))?;
            parse_reset_opportunities(data.get("available_week_resets"))?;
        }
        "opportunity" if data.get("granted") != Some(&Json::Bool(true)) => {
            return Err(invalid_reset_response());
        }
        _ => {}
    }
    Ok(data)
}

fn parse_reset_opportunities(value: Option<&Json>) -> ServiceResult<Vec<Json>> {
    let items = value
        .and_then(Json::as_array)
        .ok_or_else(invalid_reset_response)?;
    let mut output = Vec::with_capacity(items.len());
    for item in items {
        let expire_at = item
            .get("expire_at")
            .and_then(Json::as_f64)
            .filter(|value| value.is_finite() && *value > 0.0)
            .ok_or_else(invalid_reset_response)?;
        output.push(json!({ "expireAt": js_num(expire_at) }));
    }
    Ok(output)
}

fn parse_reset_history_single(value: &Json) -> Option<f64> {
    value
        .get("used_at")
        .and_then(Json::as_f64)
        .filter(|value| value.is_finite() && *value > 0.0)
}

fn parse_reset_history(value: Option<&Json>) -> ServiceResult<Json> {
    match value {
        None | Some(Json::Null) => Ok(Json::Null),
        Some(value) => {
            let used_at = parse_reset_history_single(value).ok_or_else(invalid_reset_response)?;
            Ok(json!({ "usedAt": js_num(used_at) }))
        }
    }
}

fn read_bigmodel_api_error_message(payload: &Json, fallback: &str) -> String {
    if let Some(object) = payload.as_object() {
        for key in ["error", "message", "msg", "detail"] {
            if let Some(value) = object
                .get(key)
                .and_then(Json::as_str)
                .map(str::trim)
                .filter(|value| !value.is_empty())
            {
                return value.to_owned();
            }
        }
    }
    fallback.to_owned()
}

fn read_successful_data(payload: &Json) -> Option<Json> {
    let object = payload.as_object()?;
    if let Some(success) = object.get("success") {
        match success {
            Json::Bool(_) => {}
            _ => return None,
        }
    }
    if let Some(code) = object.get("code") {
        match code {
            Json::Number(number) => {
                let value = number.as_f64()?;
                if value != 0.0 && value != 200.0 {
                    return None;
                }
            }
            _ => return None,
        }
    }
    if object.get("success") == Some(&Json::Bool(false)) {
        return None;
    }
    Some(object.get("data").cloned().unwrap_or(Json::Null))
}

fn is_coding_plan_product(value: &Json) -> bool {
    let Some(object) = value.as_object() else {
        return false;
    };
    ["productId", "productName"].iter().any(|key| {
        object
            .get(*key)
            .and_then(Json::as_str)
            .map(|text| text.to_lowercase().contains("coding"))
            .unwrap_or(false)
    })
}

struct PersonalSubscription {
    product_id: Option<String>,
    product_name: Option<String>,
    status: String,
    in_current_period: bool,
    auto_renew: Option<Json>,
    next_renew_time: Option<String>,
    valid: Option<String>,
    billing_cycle: Option<String>,
}

fn parse_personal_subscription(value: &Json) -> Option<PersonalSubscription> {
    let object = value.as_object()?;
    let optional_string = |key: &str| -> Result<Option<String>, ()> {
        match object.get(key) {
            None => Ok(None),
            Some(Json::String(text)) => Ok(Some(text.clone())),
            Some(_) => Err(()),
        }
    };
    let product_id = optional_string("productId").ok()?;
    let product_name = optional_string("productName").ok()?;
    let status = object.get("status")?.as_str()?.to_owned();
    let in_current_period = object.get("inCurrentPeriod")?.as_bool()?;
    let auto_renew = match object.get("autoRenew") {
        None => None,
        Some(Json::Number(_)) => object.get("autoRenew").cloned(),
        Some(Json::Bool(_)) => object.get("autoRenew").cloned(),
        Some(_) => return None,
    };
    let next_renew_time = optional_string("nextRenewTime").ok()?;
    let valid = optional_string("valid").ok()?;
    let billing_cycle = optional_string("billingCycle").ok()?;
    Some(PersonalSubscription {
        product_id,
        product_name,
        status,
        in_current_period,
        auto_renew,
        next_renew_time,
        valid,
        billing_cycle,
    })
}

fn is_active_personal_coding_plan(subscription: &PersonalSubscription) -> bool {
    let is_coding = [&subscription.product_id, &subscription.product_name]
        .iter()
        .any(|field| {
            field
                .as_deref()
                .map(|text| text.to_lowercase().contains("coding"))
                .unwrap_or(false)
        });
    is_coding && subscription.status == "VALID" && subscription.in_current_period
}

fn auto_renew_enabled(value: Option<&Json>) -> bool {
    match value {
        Some(Json::Bool(true)) => true,
        Some(Json::Number(number)) => number.as_f64() == Some(1.0),
        _ => false,
    }
}

fn pick_current_subscription_from_list(
    subscription: &PersonalSubscription,
) -> Option<SubscriptionSummary> {
    if !is_active_personal_coding_plan(subscription) {
        return None;
    }
    let product_id = subscription
        .product_id
        .clone()
        .filter(|value| !value.is_empty())?;
    let product_name = subscription
        .product_name
        .clone()
        .unwrap_or_else(|| product_id.clone());
    let billing_cycle = subscription
        .billing_cycle
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(|value| value.trim().to_owned());
    let next_renew = parse_bigmodel_local_datetime(subscription.next_renew_time.as_deref());
    let renew_time = if auto_renew_enabled(subscription.auto_renew.as_ref()) {
        next_renew.clone()
    } else {
        None
    };
    let expire_time =
        if next_renew.is_some() && !auto_renew_enabled(subscription.auto_renew.as_ref()) {
            next_renew
        } else {
            parse_valid_period_end(subscription.valid.as_deref())
        };
    Some(SubscriptionSummary {
        product_id,
        product_name,
        billing_cycle,
        renew_time,
        expire_time,
    })
}

fn parse_bigmodel_local_datetime(value: Option<&str>) -> Option<String> {
    let trimmed = value?.trim();
    if trimmed.is_empty() {
        return None;
    }
    let normalized = if trimmed.contains('T') || !trimmed.contains(' ') {
        trimmed.to_owned()
    } else {
        trimmed.replacen(' ', "T", 1)
    };
    if let Ok(parsed) = chrono::DateTime::parse_from_rfc3339(&normalized) {
        return format_iso_millis(parsed.timestamp_millis());
    }
    for format in ["%Y-%m-%dT%H:%M:%S%.f%z", "%Y-%m-%dT%H:%M:%S%z"] {
        if let Ok(parsed) = chrono::DateTime::parse_from_str(&normalized, format) {
            return format_iso_millis(parsed.timestamp_millis());
        }
    }
    for format in [
        "%Y-%m-%dT%H:%M:%S%.f",
        "%Y-%m-%dT%H:%M:%S",
        "%Y-%m-%dT%H:%M",
    ] {
        if let Ok(naive) = chrono::NaiveDateTime::parse_from_str(&normalized, format) {
            if let Some(local) = naive.and_local_timezone(chrono::Local).earliest() {
                return format_iso_millis(local.timestamp_millis());
            }
        }
    }
    if let Ok(date) = chrono::NaiveDate::parse_from_str(trimmed, "%Y-%m-%d") {
        let datetime = date.and_hms_opt(0, 0, 0)?;
        let utc = chrono::DateTime::<chrono::Utc>::from_naive_utc_and_offset(datetime, chrono::Utc);
        return format_iso_millis(utc.timestamp_millis());
    }
    None
}

fn format_iso_millis(ms: i64) -> Option<String> {
    let datetime = chrono::DateTime::<chrono::Utc>::from_timestamp_millis(ms)?;
    Some(datetime.format("%Y-%m-%dT%H:%M:%S%.3fZ").to_string())
}

fn parse_valid_period_end(value: Option<&str>) -> Option<String> {
    let value = value?;
    let bytes = value.as_bytes();
    let mut last: Option<(usize, usize)> = None;
    let mut index = 0;
    while index + 10 <= bytes.len() {
        let is_date = bytes[index..index + 4].iter().all(u8::is_ascii_digit)
            && bytes[index + 4] == b'-'
            && bytes[index + 5].is_ascii_digit()
            && bytes[index + 6].is_ascii_digit()
            && bytes[index + 7] == b'-'
            && bytes[index + 8].is_ascii_digit()
            && bytes[index + 9].is_ascii_digit();
        if !is_date {
            index += 1;
            continue;
        }
        let mut end = index + 10;
        let has_time = end + 9 <= bytes.len()
            && (bytes[end] == b' ' || bytes[end] == b'T')
            && bytes[end + 1].is_ascii_digit()
            && bytes[end + 2].is_ascii_digit()
            && bytes[end + 3] == b':'
            && bytes[end + 4].is_ascii_digit()
            && bytes[end + 5].is_ascii_digit()
            && bytes[end + 6] == b':'
            && bytes[end + 7].is_ascii_digit()
            && bytes[end + 8].is_ascii_digit();
        if has_time {
            end += 9;
        }
        last = Some((index, end));
        index = end;
    }
    let (start, end) = last?;
    parse_bigmodel_local_datetime(Some(&value[start..end]))
}

fn build_subscription_snapshot(summary: &SubscriptionSummary) -> Json {
    json!({
        "identityType": "unknown",
        "identityMasked": Json::Null,
        "details": [{
            "productId": summary.product_id,
            "productName": summary.product_name,
            "purchaseTime": Json::Null,
            "beginTime": Json::Null,
            "billingCycle": summary.billing_cycle.clone().map(Json::String).unwrap_or(Json::Null),
            "renewTime": summary.renew_time.clone().map(Json::String).unwrap_or(Json::Null),
            "expireTime": summary.expire_time.clone().map(Json::String).unwrap_or(Json::Null),
        }],
    })
}

// ── Quota parsing helpers ───────────────────────────────────────────────────

fn normalize_usage_details(value: Option<&Json>) -> Vec<Json> {
    let Some(items) = value.and_then(Json::as_array) else {
        return Vec::new();
    };
    let mut output = Vec::new();
    for item in items {
        let Some(object) = item.as_object() else {
            continue;
        };
        let Some(model_code) = object.get("modelCode").and_then(Json::as_str) else {
            continue;
        };
        let display_name = object
            .get("displayName")
            .and_then(Json::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty());
        let usage = object
            .get("usage")
            .and_then(Json::as_f64)
            .filter(|value| !value.is_nan())
            .unwrap_or(0.0);
        let mut detail = Map::new();
        detail.insert("modelCode".to_owned(), Json::String(model_code.to_owned()));
        if let Some(display_name) = display_name {
            detail.insert(
                "displayName".to_owned(),
                Json::String(display_name.to_owned()),
            );
        }
        detail.insert("usage".to_owned(), js_num(usage));
        output.push(Json::Object(detail));
    }
    output
}

fn normalize_limits(value: Option<&Json>) -> Vec<Json> {
    let Some(items) = value.and_then(Json::as_array) else {
        return Vec::new();
    };
    let mut output = Vec::new();
    for item in items {
        let Some(object) = item.as_object() else {
            continue;
        };
        let Some(limit_type) = object
            .get("type")
            .and_then(Json::as_str)
            .filter(|value| !value.is_empty())
        else {
            continue;
        };
        let mut limit = Map::new();
        limit.insert("type".to_owned(), Json::String(limit_type.to_owned()));
        for key in [
            "unit",
            "number",
            "usage",
            "currentValue",
            "remaining",
            "percentage",
            "nextResetTime",
        ] {
            if let Some(number) = object.get(key).and_then(Json::as_f64) {
                limit.insert(key.to_owned(), js_num(number));
            }
        }
        limit.insert(
            "usageDetails".to_owned(),
            Json::Array(normalize_usage_details(object.get("usageDetails"))),
        );
        output.push(Json::Object(limit));
    }
    output
}

fn pick_primary_limit(limits: &[Json]) -> Option<&Json> {
    limits
        .iter()
        .find(|limit| limit.get("type").and_then(Json::as_str) == Some("TIME_LIMIT"))
        .or_else(|| {
            limits
                .iter()
                .find(|limit| limit.get("remaining").map(Json::is_number).unwrap_or(false))
        })
        .or_else(|| limits.first())
}

fn read_quota_snapshot(payload: &Json) -> Option<Json> {
    if !is_successful_bigmodel_envelope(payload) {
        return None;
    }
    let data = payload.get("data")?;
    if !truthy(Some(data)) {
        return None;
    }
    let level = data
        .get("level")
        .and_then(Json::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(|value| Json::String(value.to_owned()))
        .unwrap_or(Json::Null);
    Some(json!({
        "level": level,
        "limits": normalize_limits(data.get("limits")),
    }))
}

fn is_successful_bigmodel_envelope(payload: &Json) -> bool {
    let Some(object) = payload.as_object() else {
        return false;
    };
    if object.get("success") == Some(&Json::Bool(false)) {
        return false;
    }
    match object.get("code") {
        None | Some(Json::Null) => true,
        Some(Json::Number(number)) => {
            let value = number.as_f64().unwrap_or(f64::NAN);
            value == 0.0 || value == 200.0
        }
        Some(_) => false,
    }
}

fn read_bigmodel_envelope_message(payload: &Json) -> String {
    let Some(object) = payload.as_object() else {
        return String::new();
    };
    if let Some(msg) = object
        .get("msg")
        .and_then(Json::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
    {
        return msg.to_owned();
    }
    object
        .get("message")
        .and_then(Json::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(ToOwned::to_owned)
        .unwrap_or_default()
}

fn has_explicit_bigmodel_success_signal(payload: &Json) -> bool {
    let Some(object) = payload.as_object() else {
        return false;
    };
    if object.get("success") == Some(&Json::Bool(true)) {
        return true;
    }
    matches!(
        object.get("code").and_then(Json::as_f64),
        Some(value) if value == 0.0 || value == 200.0
    )
}

fn read_successful_monitor_data(
    payload: &Json,
    fallback: &str,
    empty_data: Json,
    allow_missing_data: bool,
) -> ServiceResult<Json> {
    if !is_successful_bigmodel_envelope(payload) {
        let message = read_bigmodel_envelope_message(payload);
        return Err(ServiceError::new(if message.is_empty() {
            fallback.to_owned()
        } else {
            message
        }));
    }
    if let Some(data) = payload.get("data") {
        if truthy(Some(data)) {
            return Ok(data.clone());
        }
    }
    if allow_missing_data && has_explicit_bigmodel_success_signal(payload) {
        return Ok(empty_data);
    }
    let message = read_bigmodel_envelope_message(payload);
    Err(ServiceError::new(if message.is_empty() {
        fallback.to_owned()
    } else {
        message
    }))
}

// ── URL builders ────────────────────────────────────────────────────────────

fn set_query_params(url_str: &str, params: &[(&str, &str)]) -> ServiceResult<String> {
    let mut url = url::Url::parse(url_str)
        .map_err(|error| ServiceError::new(format!("Invalid URL: {error}")))?;
    let existing: Vec<(String, String)> = url
        .query_pairs()
        .map(|(key, value)| (key.into_owned(), value.into_owned()))
        .collect();
    let mut merged: Vec<(String, String)> = Vec::new();
    for (key, value) in existing {
        if !params.iter().any(|(name, _)| *name == key) {
            merged.push((key, value));
        }
    }
    for (key, value) in params {
        merged.push(((*key).to_owned(), (*value).to_owned()));
    }
    {
        let mut pairs = url.query_pairs_mut();
        pairs.clear();
        for (key, value) in &merged {
            pairs.append_pair(key, value);
        }
    }
    Ok(url.to_string())
}

fn replace_path_suffix(url_str: &str, suffix: &str, replacement: &str) -> ServiceResult<String> {
    let mut parsed = url::Url::parse(url_str)
        .map_err(|error| ServiceError::new(format!("Invalid URL: {error}")))?;
    let path = parsed.path().to_owned();
    if let Some(stripped) = path.strip_suffix(suffix) {
        parsed.set_path(&format!("{stripped}{replacement}"));
    }
    Ok(parsed.to_string())
}

fn build_quota_limit_url(resolved: &ResolvedQuotaAuthorization) -> ServiceResult<String> {
    if resolved.team_context.is_some() {
        set_query_params(&resolved.quota_url, &[("type", "2")])
    } else {
        Ok(resolved.quota_url.clone())
    }
}

fn build_usage_monitor_url(
    resolved: &ResolvedQuotaAuthorization,
    endpoint: &str,
    start_time: &str,
    end_time: &str,
) -> ServiceResult<String> {
    let url = replace_path_suffix(&resolved.quota_url, "/quota/limit", &format!("/{endpoint}"))?;
    let mut params: Vec<(&str, &str)> = Vec::new();
    if resolved.team_context.is_some() {
        params.push(("type", "2"));
    }
    params.push(("startTime", start_time));
    params.push(("endTime", end_time));
    set_query_params(&url, &params)
}

fn build_credit_usage_monitor_url(
    resolved: &ResolvedQuotaAuthorization,
    endpoint: &str,
    start_time: &str,
    end_time: &str,
    usage_type: Option<&str>,
) -> ServiceResult<String> {
    let url = replace_path_suffix(
        &resolved.quota_url,
        "/usage/quota/limit",
        &format!("/credit-usage/{endpoint}"),
    )?;
    let type_value = if resolved.team_context.is_some() {
        "3"
    } else {
        "1"
    };
    let mut params = vec![
        ("type", type_value),
        ("startTime", start_time),
        ("endTime", end_time),
    ];
    if let Some(usage_type) = usage_type {
        params.push(("usageType", usage_type));
    }
    set_query_params(&url, &params)
}

fn build_model_performance_monitor_url(
    resolved: &ResolvedQuotaAuthorization,
    start_time: &str,
    end_time: &str,
) -> ServiceResult<String> {
    let url = replace_path_suffix(
        &resolved.quota_url,
        "/quota/limit",
        "/model-performance-day",
    )?;
    set_query_params(&url, &[("startTime", start_time), ("endTime", end_time)])
}

fn resolve_coding_plan_api_key_error(provider_id: &str) -> &'static str {
    if is_zai_coding_plan_provider_id(provider_id) {
        "zai_coding_plan_api_key_required"
    } else {
        "bigmodel_coding_plan_api_key_required"
    }
}

// ── Credits parsing ─────────────────────────────────────────────────────────

fn parse_credits_balance(payload: &Json) -> Option<Json> {
    let envelope = payload.as_object()?;
    if envelope.get("code").and_then(Json::as_f64) != Some(200.0) {
        return None;
    }
    let data = envelope.get("data")?.as_object()?;
    let remaining_percent = match data.get("remainingPercent") {
        Some(Json::Null) => Json::Null,
        Some(Json::Number(number)) => {
            let value = number.as_f64()?;
            if !value.is_finite() || !(0.0..=100.0).contains(&value) {
                return None;
            }
            js_num(value)
        }
        _ => return None,
    };
    let package_count = data.get("packageCount")?.as_f64()?;
    if !package_count.is_finite() || package_count.fract() != 0.0 || package_count < 0.0 {
        return None;
    }
    let nearest_expire_time = match data.get("nearestExpireTime") {
        None | Some(Json::Null) => Json::Null,
        Some(Json::String(text)) => Json::String(text.clone()),
        _ => return None,
    };
    Some(json!({
        "remainingPercent": remaining_percent,
        "packageCount": js_num(package_count),
        "nearestExpireTime": nearest_expire_time,
    }))
}

fn parse_credits_products(payload: &Json) -> Option<Json> {
    let envelope = payload.as_object()?;
    if envelope.get("code").and_then(Json::as_f64) != Some(200.0) {
        return None;
    }
    let data = envelope.get("data")?.as_object()?;
    let purchasable = data.get("purchasable")?.as_bool()?;
    let max_purchase_num = data.get("maxPurchaseNum")?.as_f64()?;
    if !max_purchase_num.is_finite() || max_purchase_num.fract() != 0.0 || max_purchase_num < 0.0 {
        return None;
    }
    let subscription_version = match data.get("subscriptionVersion")? {
        Json::Null => Json::Null,
        Json::String(text) => Json::String(text.clone()),
        _ => return None,
    };
    let products = data.get("products")?.as_array()?;
    Some(json!({
        "purchasable": purchasable,
        "maxPurchaseNum": js_num(max_purchase_num),
        "subscriptionVersion": subscription_version,
        "hasProducts": !products.is_empty(),
    }))
}

// ── Start Plan helpers ──────────────────────────────────────────────────────

fn read_non_empty_string(value: Option<&Json>) -> Option<String> {
    value
        .and_then(Json::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(ToOwned::to_owned)
}

fn is_start_plan_identity(value: &str) -> bool {
    if value.is_empty() {
        return false;
    }
    value.contains("start-plan") || value.contains("start plan")
}

fn coerce_number(value: Option<&Json>) -> Option<f64> {
    match value? {
        Json::Number(number) => number.as_f64().filter(|value| value.is_finite()),
        Json::String(text) => {
            let trimmed = text.trim();
            if trimmed.is_empty() {
                return None;
            }
            trimmed
                .parse::<f64>()
                .ok()
                .filter(|value| value.is_finite())
        }
        _ => None,
    }
}

fn parse_unix_seconds(value: Option<&Json>) -> Option<f64> {
    let numeric = coerce_number(value)?;
    if numeric > 0.0 {
        Some(numeric)
    } else {
        None
    }
}

fn format_unix_seconds_as_iso(value: Option<&Json>) -> Json {
    match parse_unix_seconds(value) {
        Some(seconds) => {
            let ms = (seconds * 1000.0) as i64;
            format_iso_millis(ms)
                .map(Json::String)
                .unwrap_or(Json::Null)
        }
        None => Json::Null,
    }
}

fn normalize_start_plan_balance_limits(balances: &[Json], plans: Option<&[Json]>) -> Vec<Json> {
    let mut outcome = Vec::new();
    for balance in balances {
        let Some(object) = balance.as_object() else {
            continue;
        };
        let total = coerce_number(object.get("total_units"));
        let used = coerce_number(object.get("used_units"));
        let remaining = coerce_number(object.get("remaining_units"));
        if total.is_none() && used.is_none() && remaining.is_none() {
            continue;
        }
        let next_reset_seconds = parse_unix_seconds(object.get("expires_at"));
        let capability_labels: Vec<String> = object
            .get("capabilities")
            .and_then(Json::as_array)
            .map(|items| {
                items
                    .iter()
                    .filter_map(Json::as_str)
                    .map(|capability| {
                        capability
                            .strip_prefix("model:")
                            .unwrap_or(capability)
                            .to_owned()
                    })
                    .filter(|capability| !capability.trim().is_empty())
                    .collect()
            })
            .unwrap_or_default();
        let capability_type =
            read_non_empty_string(Some(&Json::String(capability_labels.join(", "))));
        let display_name = read_non_empty_string(object.get("show_name"));
        let plan_id = read_non_empty_string(object.get("plan_id"));
        let user_plan_id = read_non_empty_string(object.get("user_plan_id"));
        let plan = plans.and_then(|plans| {
            plans.iter().find(|candidate| {
                let candidate_user_plan = read_non_empty_string(candidate.get("user_plan_id"));
                match (&user_plan_id, candidate_user_plan) {
                    (Some(user_plan_id), Some(candidate_user_plan)) => {
                        &candidate_user_plan == user_plan_id
                    }
                    _ => match (&plan_id, read_non_empty_string(candidate.get("plan_id"))) {
                        (Some(plan_id), Some(candidate_plan_id)) => &candidate_plan_id == plan_id,
                        _ => false,
                    },
                }
            })
        });
        let entitlement_id = read_non_empty_string(object.get("entitlement_id"));
        let period = plan.and_then(|plan| {
            plan.get("entitlements")
                .and_then(Json::as_array)
                .and_then(|entitlements| {
                    entitlements.iter().find(|entry| {
                        read_non_empty_string(entry.get("entitlement_id")) == entitlement_id
                    })
                })
                .and_then(|entry| read_non_empty_string(entry.get("period")))
        });
        let period_start = parse_unix_seconds(object.get("period_start"));
        let period_end = parse_unix_seconds(object.get("period_end"));
        let mut limit = Map::new();
        if let Some(bucket_id) = read_non_empty_string(object.get("bucket_id")) {
            limit.insert("bucketId".to_owned(), Json::String(bucket_id));
        }
        if let Some(user_plan_id) = user_plan_id {
            limit.insert("userPlanId".to_owned(), Json::String(user_plan_id));
        }
        if let Some(period_start) = period_start {
            limit.insert("periodStart".to_owned(), js_num(period_start * 1000.0));
        }
        if let Some(period_end) = period_end {
            limit.insert("periodEnd".to_owned(), js_num(period_end * 1000.0));
        }
        if let Some(period) = period {
            limit.insert("period".to_owned(), Json::String(period));
        }
        if let Some(meter) = read_non_empty_string(object.get("meter")) {
            limit.insert("meter".to_owned(), Json::String(meter));
        }
        if let Some(unit_type) = read_non_empty_string(object.get("unit_type")) {
            limit.insert("unitType".to_owned(), Json::String(unit_type));
        }
        let meter = read_non_empty_string(object.get("meter"));
        let limit_type = entitlement_id
            .or(capability_type)
            .or(meter)
            .unwrap_or_else(|| "model_usage".to_owned());
        limit.insert("type".to_owned(), Json::String(limit_type));
        if let Some(plan_id) = plan_id {
            limit.insert("planId".to_owned(), Json::String(plan_id));
        }
        if let Some(total) = total {
            limit.insert("unit".to_owned(), js_num(total));
            limit.insert("number".to_owned(), js_num(total));
        }
        if let Some(used) = used {
            limit.insert("usage".to_owned(), js_num(used));
            limit.insert("currentValue".to_owned(), js_num(used));
        }
        if let Some(remaining) = remaining {
            limit.insert("remaining".to_owned(), js_num(remaining));
        }
        if let (Some(total), Some(remaining)) = (total, remaining) {
            if total > 0.0 {
                limit.insert("percentage".to_owned(), js_num(remaining / total));
            }
        }
        if let Some(next_reset) = next_reset_seconds {
            limit.insert("nextResetTime".to_owned(), js_num(next_reset * 1000.0));
        }
        let usage_details: Vec<Json> = capability_labels
            .iter()
            .map(|model_code| {
                let mut detail = Map::new();
                detail.insert("modelCode".to_owned(), Json::String(model_code.clone()));
                if let Some(display_name) = &display_name {
                    detail.insert("displayName".to_owned(), Json::String(display_name.clone()));
                }
                detail.insert("usage".to_owned(), js_num(used.unwrap_or(0.0)));
                Json::Object(detail)
            })
            .collect();
        limit.insert("usageDetails".to_owned(), Json::Array(usage_details));
        outcome.push(Json::Object(limit));
    }
    outcome
}

fn build_start_plan_remaining(limits: &[Json]) -> Json {
    if limits.is_empty() {
        return Json::Null;
    }
    let total: f64 = limits
        .iter()
        .map(|limit| limit.get("number").and_then(Json::as_f64).unwrap_or(0.0))
        .sum();
    let remaining: f64 = limits
        .iter()
        .map(|limit| limit.get("remaining").and_then(Json::as_f64).unwrap_or(0.0))
        .sum();
    let mut sorted_times: Vec<f64> = limits
        .iter()
        .filter_map(|limit| limit.get("nextResetTime").and_then(Json::as_f64))
        .filter(|value| value.is_finite())
        .collect();
    sorted_times
        .sort_by(|left, right| left.partial_cmp(right).unwrap_or(std::cmp::Ordering::Equal));
    let next_reset = sorted_times
        .first()
        .map(|value| js_num(*value))
        .unwrap_or(Json::Null);
    let mut object = Map::new();
    object.insert("count".to_owned(), js_num(remaining));
    object.insert("isShow".to_owned(), Json::Bool(true));
    if total > 0.0 {
        object.insert("percentage".to_owned(), js_num(remaining / total));
    }
    object.insert("nextResetTime".to_owned(), next_reset);
    Json::Object(object)
}

fn build_start_plan_subscription(plans: &[Json]) -> Json {
    let active_plans: Vec<&Json> = plans
        .iter()
        .filter(|plan| {
            read_non_empty_string(plan.get("status"))
                .map(|status| status.eq_ignore_ascii_case("active"))
                .unwrap_or(false)
        })
        .collect();
    let details: Vec<Json> = active_plans
        .iter()
        .map(|plan| {
            let product_id = read_non_empty_string(plan.get("plan_id")).unwrap_or_default();
            let product_name =
                read_non_empty_string(plan.get("name")).unwrap_or_else(|| "编程套餐".to_owned());
            let billing_cycle =
                plan.get("entitlements")
                    .and_then(Json::as_array)
                    .and_then(|entitlements| {
                        entitlements
                            .iter()
                            .filter_map(|entry| read_non_empty_string(entry.get("period")))
                            .next()
                    });
            let entitlements: Vec<Json> = plan
                .get("entitlements")
                .and_then(Json::as_array)
                .map(|items| {
                    items
                        .iter()
                        .filter_map(|entitlement| {
                            let entitlement_id =
                                read_non_empty_string(entitlement.get("entitlement_id"))?;
                            Some(json!({
                                "entitlementId": entitlement_id,
                                "showName": read_non_empty_string(entitlement.get("show_name"))
                                    .map(Json::String)
                                    .unwrap_or(Json::Null),
                                "effectiveTime": format_unix_seconds_as_iso(
                                    entitlement.get("effective_at"),
                                ),
                            }))
                        })
                        .collect()
                })
                .unwrap_or_default();
            json!({
                "productId": product_id,
                "productName": product_name,
                "purchaseTime": Json::Null,
                "beginTime": format_unix_seconds_as_iso(plan.get("starts_at")),
                "billingCycle": billing_cycle.map(Json::String).unwrap_or(Json::Null),
                "renewTime": Json::Null,
                "expireTime": format_unix_seconds_as_iso(plan.get("ends_at")),
                "entitlements": entitlements,
            })
        })
        .collect();
    json!({
        "identityType": "unknown",
        "identityMasked": Json::Null,
        "details": details,
    })
}

fn parse_http_date_seconds(value: &str) -> Option<f64> {
    let trimmed = value.trim();
    if trimmed.is_empty() {
        return None;
    }
    let parsed = chrono::DateTime::parse_from_rfc2822(trimmed).ok()?;
    Some(parsed.timestamp_millis() as f64 / 1000.0)
}

fn normalize_start_plan_expiry(
    payload: &mut Json,
    response_time: Option<f64>,
    fallback_now_ms: i64,
) {
    let Some(data) = payload.get_mut("data").and_then(Json::as_object_mut) else {
        return;
    };
    let server_time = data
        .get("server_time")
        .and_then(Json::as_f64)
        .filter(|value| value.is_finite() && *value >= 0.0);
    let now_seconds = response_time
        .or(server_time)
        .unwrap_or(fallback_now_ms as f64 / 1000.0);
    let Some(plans) = data.get_mut("plans").and_then(Json::as_array_mut) else {
        return;
    };
    for plan in plans.iter_mut() {
        let Some(plan_object) = plan.as_object_mut() else {
            continue;
        };
        let is_active = plan_object
            .get("status")
            .and_then(Json::as_str)
            .map(|status| status.trim().eq_ignore_ascii_case("active"))
            .unwrap_or(false);
        let ends_at = coerce_number(plan_object.get("ends_at")).unwrap_or(0.0);
        if is_active && ends_at > 0.0 && ends_at <= now_seconds {
            plan_object.insert("status".to_owned(), Json::String("expired".to_owned()));
        }
    }
    let plans_snapshot = plans.clone();
    if let Some(balances) = data.get_mut("balances").and_then(Json::as_array_mut) {
        balances.retain(|balance| {
            let Some(balance_object) = balance.as_object() else {
                return true;
            };
            let balance_user_plan = read_non_empty_string(balance_object.get("user_plan_id"));
            let balance_plan_id = read_non_empty_string(balance_object.get("plan_id"));
            let owners: Vec<&Json> = plans_snapshot
                .iter()
                .filter(|plan| {
                    let plan_user_plan = read_non_empty_string(plan.get("user_plan_id"));
                    let plan_plan_id = read_non_empty_string(plan.get("plan_id"));
                    match (&balance_user_plan, plan_user_plan) {
                        (Some(balance_id), Some(plan_id)) => balance_id == &plan_id,
                        _ => balance_plan_id.is_some() && balance_plan_id == plan_plan_id,
                    }
                })
                .collect();
            if owners.is_empty() {
                return true;
            }
            owners.iter().any(|plan| {
                read_non_empty_string(plan.get("status"))
                    .map(|status| !status.eq_ignore_ascii_case("expired"))
                    .unwrap_or(true)
            })
        });
    }
}
