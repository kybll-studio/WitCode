//! `marketing-touch` service channel (mirrors upstream `marketingTouchService.ts`
//! and the `marketingTouch.ts` response parser).

pub mod assets;

use std::collections::HashSet;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;

use reqwest::Method;
use serde_json::{json, Map, Number, Value as Json};
use url::Url;
use uuid::Uuid;
use witcode_rpc::{
    BoxFuture, CancellationToken, ChannelServer, Error, EventListener, ServerChannel, Subscription,
    Value,
};
use witcode_shared::channels::service_channels::MARKETING_TOUCH;

use crate::error::{ServiceError, ServiceResult};
use crate::http::{no_redirect_http_client, read_api_json, slot_client, HttpClientSlot};
use crate::util::{is_uuid, lock, StaticFuture};
use crate::wire::{
    args_from_value, event_not_found, json_to_value, method_not_found, required_arg, value_to_json,
};

pub use assets::{MarketingAsset, MarketingAssetRegistry};

/// Upstream `SUPPORTED_LOCALES` (order preserved).
pub const SUPPORTED_LOCALES: [&str; 10] = [
    "zh-CN", "en-US", "ja-JP", "ko-KR", "es-ES", "pt-BR", "ru-RU", "id-ID", "hi-IN", "tr-TR",
];

const TOUCH_PATH: &str = "/api/v1/marketing/touch";
const ACTION_PATH: &str = "/api/v1/marketing/touch/action";
const REQUEST_TIMEOUT: Duration = Duration::from_secs(15);

/// Process-wide boot sequence (upstream `bootRequestSeq` module state).
static BOOT_REQUEST_SEQ: AtomicU64 = AtomicU64::new(0);

fn is_supported_locale(locale: &str) -> bool {
    SUPPORTED_LOCALES.contains(&locale)
}

/// Parsed marketing touch snapshot (`parseMarketingTouchResponse` output).
#[derive(Debug, Clone)]
pub struct MarketingTouchSnapshot {
    /// `server_time * 1000`, kept as a JSON number (integer when exact).
    pub server_time_ms: Json,
    pub language: String,
    pub deliveries: Vec<Json>,
    pub rejected_count: u64,
    /// Assets extracted from every accepted visual (used to feed the registry).
    pub assets: Vec<MarketingAsset>,
}

impl MarketingTouchSnapshot {
    pub fn to_json(&self) -> Json {
        let mut map = Map::new();
        map.insert("serverTime".to_owned(), self.server_time_ms.clone());
        map.insert("language".to_owned(), Json::String(self.language.clone()));
        map.insert(
            "deliveries".to_owned(),
            Json::Array(self.deliveries.clone()),
        );
        map.insert(
            "rejectedCount".to_owned(),
            Json::Number(Number::from(self.rejected_count)),
        );
        Json::Object(map)
    }
}

fn finite_number_json(value: f64) -> Json {
    if value.is_finite() && value.fract() == 0.0 && value.abs() <= 9_007_199_254_740_991.0 {
        return Json::Number(Number::from(value as i64));
    }
    Number::from_f64(value)
        .map(Json::Number)
        .unwrap_or(Json::Null)
}

fn validate_id(value: &Json) -> bool {
    value.as_str().is_some_and(|text| {
        let trimmed = text.trim();
        !trimmed.is_empty() && trimmed.chars().count() <= 128
    })
}

fn validate_url_field(value: &Json) -> bool {
    value.as_str().is_some_and(assets::is_valid_http_url)
}

fn validate_text(value: &Json, allow_empty_format: bool) -> bool {
    let Some(object) = value.as_object() else {
        return false;
    };
    let format_ok = match object.get("format").and_then(Json::as_str) {
        Some("") => allow_empty_format,
        Some("plaintext") => true,
        Some("html") | Some("markdown") => true,
        _ => false,
    };
    let content_ok = object
        .get("content")
        .and_then(Json::as_str)
        .is_some_and(|content| content.chars().count() <= 20_000);
    format_ok && content_ok
}

fn validate_theme(value: &Json) -> bool {
    if value.is_null() {
        return true;
    }
    let Some(object) = value.as_object() else {
        return false;
    };
    if let Some(variant) = object.get("variant") {
        let Some(variant) = variant.as_str() else {
            return false;
        };
        if !matches!(
            variant,
            "" | "default" | "outline" | "secondary" | "ghost" | "destructive" | "warning" | "link"
        ) {
            return false;
        }
    }
    for key in ["class", "style"] {
        if let Some(field) = object.get(key) {
            if !field
                .as_str()
                .is_some_and(|text| text.chars().count() <= 512)
            {
                return false;
            }
        }
    }
    true
}

fn validate_navigation(value: &Json) -> bool {
    let Some(object) = value.as_object() else {
        return false;
    };
    let Some(page) = object.get("page").and_then(Json::as_str) else {
        return false;
    };
    match page {
        "upgrade" | "rewards" => object.len() == 1,
        "settings" => {
            if !object
                .keys()
                .all(|key| matches!(key.as_str(), "page" | "section" | "provider_id"))
            {
                return false;
            }
            if let Some(section) = object.get("section") {
                let Some(section) = section.as_str() else {
                    return false;
                };
                if !matches!(
                    section,
                    "general"
                        | "appearance"
                        | "models"
                        | "browser"
                        | "computer_use"
                        | "memory"
                        | "subagents"
                        | "plugins"
                        | "mcp"
                        | "skills"
                        | "commands"
                        | "hooks"
                        | "usage"
                ) {
                    return false;
                }
            }
            if let Some(provider_id) = object.get("provider_id") {
                if !validate_id(provider_id) {
                    return false;
                }
                if object.get("section").and_then(Json::as_str) != Some("models") {
                    return false;
                }
            }
            true
        }
        "plugin_marketplace" => {
            if !object
                .keys()
                .all(|key| matches!(key.as_str(), "page" | "plugin_id"))
            {
                return false;
            }
            match object.get("plugin_id") {
                None => true,
                Some(plugin_id) => plugin_id.as_str().is_some_and(|text| {
                    text.split_once('@').is_some_and(|(name, version)| {
                        !name.is_empty()
                            && !version.is_empty()
                            && !name.contains('@')
                            && !version.contains('@')
                            && !name.chars().any(char::is_whitespace)
                            && !version.chars().any(char::is_whitespace)
                    })
                }),
            }
        }
        _ => false,
    }
}

fn validate_action(value: &Json) -> bool {
    let Some(object) = value.as_object() else {
        return false;
    };
    let Some(action_type) = object.get("type").and_then(Json::as_str) else {
        return false;
    };
    match action_type {
        "close" => true,
        "open_url" => object
            .get("args")
            .and_then(Json::as_object)
            .and_then(|args| args.get("url"))
            .is_some_and(validate_url_field),
        "claim_witcode_plan" => object
            .get("args")
            .and_then(Json::as_object)
            .and_then(|args| args.get("plan_id"))
            .is_some_and(validate_id),
        "navigate" => object.get("args").is_some_and(validate_navigation),
        "copy_text" => {
            let Some(args) = object.get("args").and_then(Json::as_object) else {
                return false;
            };
            if !args.keys().all(|key| key == "text") {
                return false;
            }
            args.get("text").is_some_and(|text| {
                text.as_str()
                    .is_some_and(|text| text.chars().count() <= 20_000 && !text.trim().is_empty())
            })
        }
        _ => false,
    }
}

fn validate_button(value: &Json, allow_empty_format: bool, allow_theme: bool) -> bool {
    let Some(object) = value.as_object() else {
        return false;
    };
    let text_ok = object
        .get("text")
        .is_some_and(|text| validate_text(text, allow_empty_format));
    let action_ok = object.get("action").is_some_and(validate_action);
    let theme_ok = !allow_theme || object.get("theme").is_none_or(validate_theme);
    text_ok && action_ok && theme_ok
}

fn parse_asset_from_object(object: Option<&Json>, out: &mut Vec<MarketingAsset>) -> bool {
    match object {
        None => true,
        Some(value) => match MarketingAsset::from_json(value) {
            Ok(asset) => {
                out.push(asset);
                true
            }
            Err(_) => false,
        },
    }
}

fn validate_visual(value: &Json, out: &mut Vec<MarketingAsset>) -> bool {
    if value.is_null() {
        return true;
    }
    let Some(object) = value.as_object() else {
        return false;
    };
    if let Some(args) = object.get("args") {
        let Some(args) = args.as_object() else {
            return false;
        };
        if serde_json::to_string(args)
            .map(|text| text.chars().count() > 64_000)
            .unwrap_or(true)
        {
            return false;
        }
    }
    match object.get("type").and_then(Json::as_str) {
        Some("image") => {
            let Some(image) = object.get("image").and_then(Json::as_object) else {
                return false;
            };
            if !parse_asset_from_object(image.get("default"), out) {
                return false;
            }
            if let Some(dark) = image.get("dark") {
                if !dark.is_null() && !parse_asset_from_object(Some(dark), out) {
                    return false;
                }
            }
            true
        }
        Some("video") => {
            let Some(video) = object.get("video").and_then(Json::as_object) else {
                return false;
            };
            parse_asset_from_object(video.get("src"), out)
                && parse_asset_from_object(video.get("fallback"), out)
        }
        Some("bundle") => {
            let Some(bundle) = object.get("bundle").and_then(Json::as_object) else {
                return false;
            };
            let entry_ok = bundle
                .get("entry")
                .and_then(Json::as_str)
                .is_some_and(|entry| {
                    let len = entry.chars().count();
                    (1..=240).contains(&len)
                        && !entry.contains('\\')
                        && entry
                            .split('/')
                            .all(|part| !part.is_empty() && part != "." && part != "..")
                });
            if !entry_ok {
                return false;
            }
            if !parse_asset_from_object(bundle.get("bundle"), out) {
                return false;
            }
            if let Some(fallback) = bundle.get("fallback") {
                if !fallback.is_null() && !parse_asset_from_object(Some(fallback), out) {
                    return false;
                }
            }
            true
        }
        _ => false,
    }
}

fn validate_popup(value: &Json, out: &mut Vec<MarketingAsset>) -> bool {
    let Some(object) = value.as_object() else {
        return false;
    };
    if let Some(layout) = object.get("layout") {
        if !matches!(layout.as_str(), Some("") | Some("v1")) {
            return false;
        }
    }
    if !object
        .get("title")
        .is_some_and(|title| validate_text(title, false))
    {
        return false;
    }
    if !object
        .get("description")
        .is_some_and(|description| validate_text(description, false))
    {
        return false;
    }
    if let Some(hero) = object.get("hero") {
        if !hero.is_null() && !validate_visual(hero, out) {
            return false;
        }
    }
    let Some(buttons) = object.get("buttons").and_then(Json::as_array) else {
        return false;
    };
    if buttons.len() > 4 {
        return false;
    }
    buttons
        .iter()
        .all(|button| validate_button(button, false, true))
}

fn validate_banner(value: &Json, out: &mut Vec<MarketingAsset>) -> bool {
    let Some(object) = value.as_object() else {
        return false;
    };
    if let Some(layout) = object.get("layout") {
        if !matches!(layout.as_str(), Some("") | Some("v1")) {
            return false;
        }
    }
    let Some(background) = object.get("background") else {
        return false;
    };
    if !validate_visual(background, out) {
        return false;
    }
    let Some(buttons) = object.get("buttons").and_then(Json::as_array) else {
        return false;
    };
    if buttons.len() > 2
        || !buttons
            .iter()
            .all(|button| validate_button(button, true, false))
    {
        return false;
    }
    let mut close_count = 0usize;
    let mut action_count = 0usize;
    for button in buttons {
        match button
            .get("action")
            .and_then(|action| action.get("type"))
            .and_then(Json::as_str)
        {
            Some("close") => close_count += 1,
            Some(_) => action_count += 1,
            None => return false,
        }
    }
    if close_count > 1 || action_count > 1 {
        return false;
    }
    if let Some(success_popup) = object.get("success_popup") {
        if !success_popup.is_null() && !validate_popup(success_popup, out) {
            return false;
        }
    }
    true
}

/// Validates a delivery and extracts its published assets. Returns `None` when
/// the delivery does not satisfy the upstream schema.
fn validate_delivery(raw: &Json) -> Option<(Json, Vec<MarketingAsset>)> {
    let object = raw.as_object()?;
    if !object.get("campaign_id").is_some_and(validate_id) {
        return None;
    }
    let priority = object.get("priority")?;
    let priority_value = priority.as_i64()?;
    if !(0..=100).contains(&priority_value) {
        return None;
    }
    let position = object.get("resource_position").and_then(Json::as_str)?;
    let mut assets = Vec::new();
    match position {
        "banner" => {
            if !handle_banner(object.get("banner")?, &mut assets) {
                return None;
            }
        }
        "popup" => {
            if !validate_popup(object.get("popup")?, &mut assets) {
                return None;
            }
        }
        _ => return None,
    }
    Some((raw.clone(), assets))
}

fn handle_banner(banner: &Json, assets: &mut Vec<MarketingAsset>) -> bool {
    validate_banner(banner, assets)
}

/// Parses a marketing-touch API response (upstream
/// `parseMarketingTouchResponse`). Bad deliveries are skipped and counted; an
/// invalid outer envelope is an error.
pub fn parse_marketing_touch_response(input: &Json) -> ServiceResult<MarketingTouchSnapshot> {
    let Some(root) = input.as_object() else {
        return Err(ServiceError::new("Invalid marketing touch response"));
    };
    let code_zero = root
        .get("code")
        .and_then(Json::as_f64)
        .is_some_and(|code| code == 0.0);
    if !code_zero {
        return Err(ServiceError::new("Invalid marketing touch response"));
    }
    let Some(data) = root.get("data").and_then(Json::as_object) else {
        return Err(ServiceError::new("Invalid marketing touch response"));
    };
    let server_time = data
        .get("server_time")
        .and_then(Json::as_f64)
        .filter(|value| value.is_finite())
        .ok_or_else(|| ServiceError::new("Invalid marketing touch response"))?
        * 1000.0;
    let language = data
        .get("language")
        .and_then(Json::as_str)
        .filter(|language| is_supported_locale(language))
        .ok_or_else(|| ServiceError::new("Invalid marketing touch response"))?
        .to_owned();
    let raw_deliveries = data
        .get("deliveries")
        .and_then(Json::as_array)
        .filter(|deliveries| deliveries.len() <= 32)
        .ok_or_else(|| ServiceError::new("Invalid marketing touch response"))?;
    let mut deliveries = Vec::new();
    let mut assets = Vec::new();
    let mut positions = HashSet::new();
    let mut rejected_count = 0u64;
    for raw in raw_deliveries {
        match validate_delivery(raw) {
            Some((value, delivery_assets)) => {
                let position = value
                    .get("resource_position")
                    .and_then(Json::as_str)
                    .unwrap_or_default()
                    .to_owned();
                if !positions.insert(position) {
                    rejected_count += 1;
                    continue;
                }
                deliveries.push(value);
                assets.extend(delivery_assets);
            }
            None => rejected_count += 1,
        }
    }
    Ok(MarketingTouchSnapshot {
        server_time_ms: finite_number_json(server_time),
        language,
        deliveries,
        rejected_count,
        assets,
    })
}

/// Token provider used by the marketing service.
pub type MarketingTokenProvider =
    Arc<dyn Fn() -> StaticFuture<ServiceResult<Option<String>>> + Send + Sync>;
/// Device mid provider (must return a UUID string).
pub type MarketingDeviceMidProvider = Arc<dyn Fn() -> Option<String> + Send + Sync>;
/// Optional snapshot hook (host wiring feeds the asset registry).
pub type MarketingSnapshotHook = Arc<dyn Fn(&MarketingTouchSnapshot) + Send + Sync>;

pub struct MarketingTouchServiceOptions {
    pub base_url: String,
    pub app_version: String,
    pub get_token: MarketingTokenProvider,
    pub get_device_mid: MarketingDeviceMidProvider,
    pub on_snapshot: Option<MarketingSnapshotHook>,
    pub client: Option<reqwest::Client>,
    pub request_timeout: Option<Duration>,
}

impl MarketingTouchServiceOptions {
    pub fn new(
        base_url: impl Into<String>,
        app_version: impl Into<String>,
        get_token: MarketingTokenProvider,
        get_device_mid: MarketingDeviceMidProvider,
    ) -> Self {
        Self {
            base_url: base_url.into(),
            app_version: app_version.into(),
            get_token,
            get_device_mid,
            on_snapshot: None,
            client: None,
            request_timeout: None,
        }
    }

    pub fn with_on_snapshot(mut self, hook: MarketingSnapshotHook) -> Self {
        self.on_snapshot = Some(hook);
        self
    }

    pub fn with_client(mut self, client: reqwest::Client) -> Self {
        self.client = Some(client);
        self
    }

    pub fn with_request_timeout(mut self, timeout: Duration) -> Self {
        self.request_timeout = Some(timeout);
        self
    }
}

struct IdentityState {
    previous_token: Option<String>,
    scope: String,
}

struct Identity {
    scope: String,
    headers: Vec<(String, String)>,
}

struct Inner {
    base_url: String,
    app_version: String,
    get_token: MarketingTokenProvider,
    get_device_mid: MarketingDeviceMidProvider,
    on_snapshot: Option<MarketingSnapshotHook>,
    client: HttpClientSlot,
    request_timeout: Duration,
    identity: std::sync::Mutex<IdentityState>,
}

/// `marketing-touch` service implementation.
pub struct MarketingTouchService {
    inner: Arc<Inner>,
}

impl MarketingTouchService {
    pub fn new(options: MarketingTouchServiceOptions) -> Self {
        Self::with_options(options)
    }

    pub fn with_options(options: MarketingTouchServiceOptions) -> Self {
        let inner = Arc::new(Inner {
            base_url: options.base_url,
            app_version: options.app_version,
            get_token: options.get_token,
            get_device_mid: options.get_device_mid,
            on_snapshot: options.on_snapshot,
            client: options
                .client
                .map(HttpClientSlot::explicit)
                .unwrap_or_else(no_redirect_http_client),
            request_timeout: options.request_timeout.unwrap_or(REQUEST_TIMEOUT),
            identity: std::sync::Mutex::new(IdentityState {
                previous_token: None,
                scope: Uuid::new_v4().to_string(),
            }),
        });
        Self { inner }
    }

    fn endpoint(&self, path: &str) -> ServiceResult<Url> {
        let base = Url::parse(&self.inner.base_url)
            .map_err(|error| ServiceError::new(format!("invalid marketing base url: {error}")))?;
        base.join(path)
            .map_err(|error| ServiceError::new(format!("invalid marketing url: {error}")))
    }

    async fn context(&self, locale: &str) -> ServiceResult<Identity> {
        if !is_supported_locale(locale) {
            return Err(ServiceError::new(format!("Unsupported locale: {locale}")));
        }
        let token = (self.inner.get_token)().await?.unwrap_or_default();
        let token = token.trim().to_owned();
        let device = (self.inner.get_device_mid)()
            .map(|value| value.trim().to_owned())
            .filter(|value| is_uuid(value))
            .ok_or_else(|| ServiceError::new("getDeviceMid must return a valid UUID"))?;
        let scope = {
            let mut state = lock(&self.inner.identity);
            if state.previous_token.as_deref() != Some(token.as_str()) {
                state.previous_token = Some(token.clone());
                state.scope = Uuid::new_v4().to_string();
            }
            state.scope.clone()
        };
        let mut headers = vec![
            ("X-Device-Mid".to_owned(), device),
            ("X-Client-Language".to_owned(), locale.to_owned()),
            (
                "X-WitCode-App-Version".to_owned(),
                self.inner.app_version.clone(),
            ),
        ];
        if !token.is_empty() {
            headers.push(("Authorization".to_owned(), format!("Bearer {token}")));
        }
        Ok(Identity { scope, headers })
    }

    /// Queries the marketing touch snapshot for the given locale.
    pub async fn query(&self, locale: &str) -> ServiceResult<Json> {
        let identity = self.context(locale).await?;
        let mut url = self.endpoint(TOUCH_PATH)?;
        let seq = BOOT_REQUEST_SEQ.fetch_add(1, Ordering::SeqCst);
        url.query_pairs_mut().append_pair("seq", &seq.to_string());
        let client = slot_client(&self.inner.client)?;
        let body = read_api_json(
            client,
            Method::GET,
            url.as_str(),
            &identity.headers,
            None,
            self.inner.request_timeout,
        )
        .await?;
        if self.context(locale).await?.scope != identity.scope {
            return Err(ServiceError::new("marketing_identity_changed"));
        }
        let snapshot = parse_marketing_touch_response(&body)?;
        if let Some(hook) = &self.inner.on_snapshot {
            hook(&snapshot);
        }
        let mut result = snapshot.to_json();
        if let Some(object) = result.as_object_mut() {
            object.insert("scope".to_owned(), Json::String(identity.scope));
        }
        Ok(result)
    }

    /// Reports a user action. The identity scope must still match the scope
    /// returned by `query`.
    pub async fn report(&self, input: &MarketingReportInput) -> ServiceResult<()> {
        if !is_supported_locale(&input.locale) {
            return Err(ServiceError::new(format!(
                "Unsupported locale: {}",
                input.locale
            )));
        }
        if !is_uuid(&input.scope) {
            return Err(ServiceError::new("scope must be a UUID"));
        }
        let identity = self.context(&input.locale).await?;
        if identity.scope != input.scope {
            return Err(ServiceError::new("marketing_identity_changed"));
        }
        let url = self.endpoint(ACTION_PATH)?;
        let mut headers = identity.headers;
        headers.push(("Content-Type".to_owned(), "application/json".to_owned()));
        let body = json!({
            "campaign_id": input.campaign_id,
            "action_type": input.action_type.as_str(),
        });
        let client = slot_client(&self.inner.client)?;
        let response = read_api_json(
            client,
            Method::POST,
            url.as_str(),
            &headers,
            Some(&body),
            self.inner.request_timeout,
        )
        .await?;
        let accepted = response
            .as_object()
            .and_then(|object| object.get("code"))
            .and_then(Json::as_f64)
            .is_some_and(|code| code == 0.0);
        if !accepted {
            return Err(ServiceError::new("Invalid marketing touch report response"));
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MarketingReportAction {
    Confirm,
    Cancel,
}

impl MarketingReportAction {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Confirm => "confirm",
            Self::Cancel => "cancel",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MarketingReportInput {
    pub locale: String,
    pub scope: String,
    pub campaign_id: String,
    pub action_type: MarketingReportAction,
}

impl MarketingReportInput {
    pub fn from_json(value: &Json) -> ServiceResult<Self> {
        let object = value
            .as_object()
            .ok_or_else(|| ServiceError::new("input must be an object"))?;
        let locale = object
            .get("locale")
            .and_then(Json::as_str)
            .filter(|locale| is_supported_locale(locale))
            .ok_or_else(|| ServiceError::new("locale is not supported"))?
            .to_owned();
        let scope = object
            .get("scope")
            .and_then(Json::as_str)
            .filter(|scope| is_uuid(scope))
            .ok_or_else(|| ServiceError::new("scope must be a UUID"))?
            .to_owned();
        let campaign_id = object
            .get("campaignId")
            .and_then(Json::as_str)
            .map(str::trim)
            .filter(|campaign| !campaign.is_empty() && campaign.chars().count() <= 128)
            .ok_or_else(|| ServiceError::new("campaignId is invalid"))?
            .to_owned();
        let action_type = match object.get("actionType").and_then(Json::as_str) {
            Some("confirm") => MarketingReportAction::Confirm,
            Some("cancel") => MarketingReportAction::Cancel,
            _ => return Err(ServiceError::new("actionType must be confirm or cancel")),
        };
        Ok(Self {
            locale,
            scope,
            campaign_id,
            action_type,
        })
    }
}

// ── Channel ───────────────────────────────────────────────────────────────────

pub struct MarketingTouchChannel {
    service: Arc<MarketingTouchService>,
}

impl MarketingTouchChannel {
    pub fn new(service: Arc<MarketingTouchService>) -> Self {
        Self { service }
    }

    pub fn channel_name() -> &'static str {
        MARKETING_TOUCH
    }
}

impl<C: Send + Sync + 'static> ServerChannel<C> for MarketingTouchChannel {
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
                "query" => {
                    let input = required_arg(&args, 0, "input")?;
                    let input = value_to_json(input);
                    let object = input
                        .as_object()
                        .ok_or_else(|| Error::new("input must be an object"))?;
                    let locale = object
                        .get("locale")
                        .and_then(Json::as_str)
                        .ok_or_else(|| Error::new("locale must be a string"))?;
                    let result = self.service.query(locale).await?;
                    Ok(json_to_value(result))
                }
                "report" => {
                    let input = required_arg(&args, 0, "input")?;
                    let input = MarketingReportInput::from_json(&value_to_json(input))?;
                    self.service.report(&input).await?;
                    Ok(Value::Undefined)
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

pub fn register_marketing_touch_channel<C: Send + Sync + 'static>(
    server: &ChannelServer<C>,
    service: Arc<MarketingTouchService>,
) {
    server.register_channel(
        MARKETING_TOUCH,
        Arc::new(MarketingTouchChannel::new(service)),
    );
}
