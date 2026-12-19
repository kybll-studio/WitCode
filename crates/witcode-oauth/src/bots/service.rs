//! Native `BotsService`: configuration CRUD with secure secrets, provider
//! registration & callbacks, inbound command routing, channel reply and topic
//! resource authorization.

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use base64::Engine;
use reqwest::Client;
use serde_json::{json, Map, Value as Json};
use sha2::{Digest, Sha256};
use tokio::sync::Mutex as AsyncMutex;
use uuid::Uuid;
use witcode_storage::paths::{WitcodePaths, TASKS_INDEX_FILE};

use crate::bots::providers::feishu as feishu_provider;
use crate::bots::providers::weixin as weixin_provider;
use crate::bots::providers::{
    download_attachment, get_group_info, get_group_member_names, parse_callback,
    read_topic_resource_message, resolve_actor_display_name, resolve_name, send_outbound,
    send_typing, test_bot, BotEndpoints,
};
use crate::bots::storage::{BotsRepository, BotsStorageIssue};
use crate::bots::types::{
    actor_str, build_bot_credential_key, build_bot_webhook_secret_key, default_state, find_bot,
    get_bot_conversation_key, get_workspace_key, get_workspace_label, help_text,
    is_feishu_provider, is_workspace_allowed, locale_from_str, msg, msg_task_unavailable,
    new_authorization_id, normalize_allowed_workspaces, normalize_bot_config, parse_bot_command,
    validate_bot_config, BotCommand, Locale, ALL_BOT_WORKSPACES, BOT_BIND_CODE_TTL_MS,
    PROTOCOL_ATTACHMENT_MAX_BYTES, SUPPORTED_BOT_PROVIDERS,
};
use crate::credential::{create_store_access, CredentialAccess};
use crate::error::{ServiceError, ServiceResult};
use crate::http::{default_http_client_slot, slot_client, HttpClientSlot};
use crate::oauth::service::{OAuthClock, SystemClock};
use witcode_rpc::BoxFuture;

const INBOUND_DEDUPE_TTL_MS: i64 = 2 * 60_000;
const CONVERSATION_REPLY_MAX_CHARS: usize = 2000;

fn sha256_hex(text: &str) -> String {
    let digest = Sha256::digest(text.as_bytes());
    digest.iter().map(|byte| format!("{byte:02x}")).collect()
}

fn compact_json(value: &Json) -> String {
    serde_json::to_string(value).unwrap_or_else(|_| "null".to_owned())
}

fn random_code() -> String {
    let uuid = Uuid::new_v4();
    let bytes = uuid.as_bytes();
    format!("{:02X}{:02X}{:02X}", bytes[0], bytes[1], bytes[2])
}

fn record_str(map: &Map<String, Json>, key: &str) -> Option<String> {
    map.get(key)
        .and_then(Json::as_str)
        .map(str::trim)
        .filter(|text| !text.is_empty())
        .map(ToOwned::to_owned)
}

fn map_str(value: &Json, key: &str) -> Option<String> {
    value
        .get(key)
        .and_then(Json::as_str)
        .map(str::trim)
        .filter(|text| !text.is_empty())
        .map(ToOwned::to_owned)
}

fn optional_text(value: &Json, key: &str) -> Option<String> {
    value.get(key).and_then(Json::as_str).map(ToOwned::to_owned)
}

/// Injectable workspace reference provider used by `/workspace`, `/project`
/// and private context initialization.
pub trait BotWorkspaceRefsProvider: Send + Sync {
    fn list_workspace_refs(&self) -> ServiceResult<Vec<Json>>;
}

/// Optional bridge to the WitCode Agent task runtime for free-text prompts.
pub trait BotPromptHandler: Send + Sync {
    fn handle_prompt<'a>(
        &'a self,
        bot: Json,
        message: Json,
        context: Json,
    ) -> BoxFuture<'a, ServiceResult<Vec<Json>>>;
}

/// Optional task-service bridge used by `/task`, `/stop`, approvals and
/// elicitation responses.
pub trait BotTaskServiceProvider: Send + Sync {
    fn list_tasks<'a>(
        &'a self,
        workspace_path: String,
        workspace_identity: Option<String>,
    ) -> BoxFuture<'a, ServiceResult<Vec<Json>>>;
    fn stop_task<'a>(
        &'a self,
        task_id: String,
        workspace_path: String,
        workspace_identity: Option<String>,
    ) -> BoxFuture<'a, ServiceResult<()>>;
    fn respond_permission<'a>(
        &'a self,
        task_id: String,
        request_id: String,
        option_id: String,
        response: Json,
    ) -> BoxFuture<'a, ServiceResult<bool>>;
    fn submit_elicitation<'a>(
        &'a self,
        task_id: String,
        request_id: String,
        action: String,
        content: Option<Json>,
    ) -> BoxFuture<'a, ServiceResult<bool>>;
}

/// Optional bridge for `/topic` summaries (`getTopicDetails.summaries`).
pub trait BotTopicSummaryProvider: Send + Sync {
    fn read_summaries<'a>(
        &'a self,
        task_id: String,
        workspace_path: String,
        workspace_identity: Option<String>,
    ) -> BoxFuture<'a, ServiceResult<Vec<Json>>>;
}

/// Optional bridge for `watchAutomationRun`.
pub trait BotAutomationWatcher: Send + Sync {
    fn watch<'a>(&'a self, params: Json) -> BoxFuture<'a, ServiceResult<()>>;
}

pub struct BotsServiceOptions {
    pub paths: WitcodePaths,
    pub credentials: Option<Arc<dyn CredentialAccess>>,
    pub http_client: Option<Client>,
    pub clock: Option<Arc<dyn OAuthClock>>,
    pub endpoints: BotEndpoints,
    pub workspace_refs_provider: Option<Arc<dyn BotWorkspaceRefsProvider>>,
    pub prompt_handler: Option<Arc<dyn BotPromptHandler>>,
    pub task_service: Option<Arc<dyn BotTaskServiceProvider>>,
    pub topic_summary_provider: Option<Arc<dyn BotTopicSummaryProvider>>,
    pub automation_watcher: Option<Arc<dyn BotAutomationWatcher>>,
}

impl BotsServiceOptions {
    pub fn new(paths: WitcodePaths) -> Self {
        Self {
            paths,
            credentials: None,
            http_client: None,
            clock: None,
            endpoints: BotEndpoints::default(),
            workspace_refs_provider: None,
            prompt_handler: None,
            task_service: None,
            topic_summary_provider: None,
            automation_watcher: None,
        }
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

    pub fn endpoints(mut self, endpoints: BotEndpoints) -> Self {
        self.endpoints = endpoints;
        self
    }

    pub fn workspace_refs_provider(mut self, provider: Arc<dyn BotWorkspaceRefsProvider>) -> Self {
        self.workspace_refs_provider = Some(provider);
        self
    }

    pub fn prompt_handler(mut self, handler: Arc<dyn BotPromptHandler>) -> Self {
        self.prompt_handler = Some(handler);
        self
    }

    pub fn task_service(mut self, service: Arc<dyn BotTaskServiceProvider>) -> Self {
        self.task_service = Some(service);
        self
    }

    pub fn topic_summary_provider(mut self, provider: Arc<dyn BotTopicSummaryProvider>) -> Self {
        self.topic_summary_provider = Some(provider);
        self
    }

    pub fn automation_watcher(mut self, watcher: Arc<dyn BotAutomationWatcher>) -> Self {
        self.automation_watcher = Some(watcher);
        self
    }
}

#[derive(Clone)]
struct BindCodeRecord {
    bot_id: String,
    code: String,
    allowed_workspaces: Vec<String>,
    expires_at: i64,
}

#[derive(Clone)]
struct FailedPrivateDelivery {
    id: String,
    message: Json,
    binding_id: Option<String>,
    task_id: String,
    sending: bool,
}

struct BotsInner {
    paths: WitcodePaths,
    repo: BotsRepository,
    credentials: Option<Arc<dyn CredentialAccess>>,
    lazy_credentials: Mutex<Option<Arc<dyn CredentialAccess>>>,
    client: HttpClientSlot,
    clock: Arc<dyn OAuthClock>,
    endpoints: BotEndpoints,
    workspace_refs_provider: Option<Arc<dyn BotWorkspaceRefsProvider>>,
    prompt_handler: Option<Arc<dyn BotPromptHandler>>,
    task_service: Option<Arc<dyn BotTaskServiceProvider>>,
    topic_summary_provider: Option<Arc<dyn BotTopicSummaryProvider>>,
    automation_watcher: Option<Arc<dyn BotAutomationWatcher>>,
    bind_codes: Mutex<HashMap<String, BindCodeRecord>>,
    pending_selections: Mutex<HashMap<String, Json>>,
    failed_private_deliveries: Mutex<HashMap<String, FailedPrivateDelivery>>,
    inbound_dedupe: Mutex<HashMap<String, i64>>,
    in_flight_deliveries: Mutex<HashSet<String>>,
    config_lock: AsyncMutex<()>,
    state_write_lock: AsyncMutex<()>,
}

#[derive(Clone)]
pub struct BotsService {
    inner: Arc<BotsInner>,
}

struct AuthContext {
    bot: Json,
    #[allow(dead_code)]
    user: Json,
    context: Json,
    locale: Locale,
    key: String,
}

struct ResourceAuthorization {
    bot: Json,
    target: Json,
    identity: String,
    #[allow(dead_code)]
    key: String,
}

impl BotsService {
    pub fn new(paths: WitcodePaths) -> Self {
        Self::with_options(BotsServiceOptions::new(paths))
    }

    pub fn with_options(options: BotsServiceOptions) -> Self {
        let clock = options
            .clock
            .unwrap_or_else(|| Arc::new(SystemClock::new()));
        let client = default_http_client_slot(options.http_client, &options.paths);
        let repo = BotsRepository::new(&options.paths);
        Self {
            inner: Arc::new(BotsInner {
                paths: options.paths,
                repo,
                credentials: options.credentials,
                lazy_credentials: Mutex::new(None),
                client,
                clock,
                endpoints: options.endpoints,
                workspace_refs_provider: options.workspace_refs_provider,
                prompt_handler: options.prompt_handler,
                task_service: options.task_service,
                topic_summary_provider: options.topic_summary_provider,
                automation_watcher: options.automation_watcher,
                bind_codes: Mutex::new(HashMap::new()),
                pending_selections: Mutex::new(HashMap::new()),
                failed_private_deliveries: Mutex::new(HashMap::new()),
                inbound_dedupe: Mutex::new(HashMap::new()),
                in_flight_deliveries: Mutex::new(HashSet::new()),
                config_lock: AsyncMutex::new(()),
                state_write_lock: AsyncMutex::new(()),
            }),
        }
    }

    pub fn repository(&self) -> &BotsRepository {
        &self.inner.repo
    }

    fn now(&self) -> i64 {
        self.inner.clock.now_ms()
    }

    fn http_client(&self) -> ServiceResult<&Client> {
        slot_client(&self.inner.client)
    }

    fn credentials(&self) -> ServiceResult<Arc<dyn CredentialAccess>> {
        if let Some(credentials) = &self.inner.credentials {
            return Ok(Arc::clone(credentials));
        }
        let mut guard = self
            .inner
            .lazy_credentials
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some(credentials) = guard.as_ref() {
            return Ok(Arc::clone(credentials));
        }
        let created = create_store_access(&self.inner.paths)?;
        *guard = Some(Arc::clone(&created));
        Ok(created)
    }

    // -----------------------------------------------------------------------
    // Registration & config CRUD
    // -----------------------------------------------------------------------

    pub async fn begin_feishu_registration(&self, params: Option<&Json>) -> ServiceResult<Json> {
        let domain = params
            .and_then(|value| value.get("domain"))
            .and_then(Json::as_str)
            .map(|value| feishu_provider::normalize_domain(Some(value)))
            .unwrap_or_else(|| "feishu".to_owned());
        feishu_provider::begin_registration(
            self.http_client()?,
            &self.inner.endpoints,
            &domain,
            self.now(),
        )
        .await
    }

    pub async fn poll_feishu_registration(&self, params: &Json) -> ServiceResult<Json> {
        feishu_provider::poll_registration(self.http_client()?, &self.inner.endpoints, params).await
    }

    pub async fn begin_weixin_registration(&self) -> ServiceResult<Json> {
        weixin_provider::begin_registration(self.http_client()?, &self.inner.endpoints, self.now())
            .await
    }

    pub async fn poll_weixin_registration(&self, params: &Json) -> ServiceResult<Json> {
        weixin_provider::poll_registration(self.http_client()?, &self.inner.endpoints, params).await
    }

    pub fn get_config(&self) -> ServiceResult<Json> {
        self.inner.repo.read_config()
    }

    pub async fn save_config(&self, config: &Json) -> ServiceResult<Json> {
        let _guard = self.inner.config_lock.lock().await;
        if !config.is_object() {
            return Err(ServiceError::new("Bot config must be an object."));
        }
        let normalized = normalize_bot_config_file(config);
        self.inner.repo.write_config(&normalized)?;
        Ok(normalized)
    }

    pub fn list_bots(&self) -> ServiceResult<Json> {
        let config = self.inner.repo.read_config()?;
        Ok(config.get("bots").cloned().unwrap_or_else(|| json!([])))
    }

    pub async fn save_bot(&self, params: &Json) -> ServiceResult<Json> {
        let input_bot = params
            .get("bot")
            .filter(|value| value.is_object())
            .ok_or_else(|| ServiceError::new("Bot config is required."))?;
        let credential_value = params
            .get("credentialValue")
            .and_then(Json::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(ToOwned::to_owned);
        let webhook_secret_value = params
            .get("webhookSecretValue")
            .and_then(Json::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(ToOwned::to_owned);
        let credentials = self.credentials()?;
        let _guard = self.inner.config_lock.lock().await;
        let config = self.inner.repo.read_config()?;
        let mut bot = input_bot.as_object().cloned().unwrap_or_default();
        let raw_id = bot
            .get("id")
            .and_then(Json::as_str)
            .unwrap_or("")
            .trim()
            .to_owned();
        bot.insert("id".to_owned(), Json::String(raw_id));
        let raw_name = bot
            .get("name")
            .and_then(Json::as_str)
            .unwrap_or("")
            .trim()
            .to_owned();
        bot.insert("name".to_owned(), Json::String(raw_name.clone()));
        let bot_json = Json::Object(bot.clone());
        let normalized = normalize_bot_config(&bot_json);
        let mut candidate = normalized.as_object().cloned().unwrap_or_default();
        let bot_id = candidate
            .get("id")
            .and_then(Json::as_str)
            .unwrap_or("")
            .to_owned();
        if bot_id.is_empty() {
            return Err(ServiceError::new("Bot id is required."));
        }
        let has_credential_value = credential_value.is_some();
        if let Some(credential_value) = credential_value {
            let key = build_bot_credential_key(&bot_id);
            credentials.save(&key, &credential_value)?;
            candidate.insert("credentialRef".to_owned(), Json::String(key));
        } else if let Some(Json::String(existing_ref)) = bot.get("credentialRef") {
            // Preserve explicit credentialRef updates.
            candidate.insert(
                "credentialRef".to_owned(),
                Json::String(existing_ref.clone()),
            );
        }
        if let Some(webhook_secret_value) = webhook_secret_value {
            let key = build_bot_webhook_secret_key(&bot_id);
            credentials.save(&key, &webhook_secret_value)?;
            candidate.insert("webhookSecretRef".to_owned(), Json::String(key));
        }
        if has_credential_value || raw_name.is_empty() {
            let resolve_input = Json::Object(candidate.clone());
            let resolved = resolve_name(
                self.http_client()?,
                &self.inner.endpoints,
                credentials.as_ref(),
                &resolve_input,
            )
            .await
            .ok()
            .flatten();
            if let Some(name) = resolved.map(|value| value.trim().to_owned()) {
                if !name.is_empty() {
                    candidate.insert("name".to_owned(), Json::String(name));
                }
            }
        }
        let candidate_json = normalize_bot_config(&Json::Object(candidate));
        validate_bot_config(&config, &candidate_json).map_err(ServiceError::new)?;
        let mut bots: Vec<Json> = config
            .get("bots")
            .and_then(Json::as_array)
            .cloned()
            .unwrap_or_default();
        bots.retain(|existing| actor_str(existing, "id").as_deref() != Some(bot_id.as_str()));
        bots.push(candidate_json.clone());
        let next_config = json!({ "version": 3, "bots": bots });
        self.inner.repo.write_config(&next_config)?;
        Ok(candidate_json)
    }

    pub async fn remove_bot_secret(&self, bot_id: &str) -> ServiceResult<Json> {
        let credentials = self.credentials()?;
        let _guard = self.inner.config_lock.lock().await;
        let config = self.inner.repo.read_config()?;
        let Some(bot) = find_bot(&config, bot_id).cloned() else {
            return Err(ServiceError::new(format!("Bot not found: {bot_id}")));
        };
        let old_credential = actor_str(&bot, "credentialRef");
        let old_webhook = actor_str(&bot, "webhookSecretRef");
        let mut next = bot.as_object().cloned().unwrap_or_default();
        for key in [
            "credentialRef",
            "webhookSecretRef",
            "providerUserId",
            "displayName",
        ] {
            next.remove(key);
        }
        let provider = next
            .get("provider")
            .and_then(Json::as_str)
            .unwrap_or("")
            .to_owned();
        if is_feishu_provider(&provider) {
            next.remove("feishuAppId");
        }
        let next_bot = normalize_bot_config(&Json::Object(next));
        let mut bots = config
            .get("bots")
            .and_then(Json::as_array)
            .cloned()
            .unwrap_or_default();
        for entry in &mut bots {
            if actor_str(entry, "id").as_deref() == Some(bot_id) {
                *entry = next_bot.clone();
            }
        }
        self.inner
            .repo
            .write_config(&json!({ "version": 3, "bots": bots }))?;
        self.inner.repo.update_context(bot_id, |_| None)?;
        if let Some(key) = old_credential {
            credentials.delete(&key)?;
        }
        if let Some(key) = old_webhook {
            credentials.delete(&key)?;
        }
        Ok(next_bot)
    }

    pub async fn delete_bot(&self, bot_id: &str) -> ServiceResult<()> {
        let credentials = self.credentials()?;
        let _guard = self.inner.config_lock.lock().await;
        let config = self.inner.repo.read_config()?;
        let bot = find_bot(&config, bot_id).cloned();
        let bots: Vec<Json> = config
            .get("bots")
            .and_then(Json::as_array)
            .cloned()
            .unwrap_or_default()
            .into_iter()
            .filter(|entry| actor_str(entry, "id").as_deref() != Some(bot_id))
            .collect();
        self.inner
            .repo
            .write_config(&json!({ "version": 3, "bots": bots }))?;
        self.inner.repo.update_context(bot_id, |_| None)?;
        if let Some(bot) = bot {
            if let Some(key) = actor_str(&bot, "credentialRef") {
                credentials.delete(&key)?;
            }
            if let Some(key) = actor_str(&bot, "webhookSecretRef") {
                credentials.delete(&key)?;
            }
        }
        Ok(())
    }

    pub async fn test_bot(&self, bot_id: &str) -> ServiceResult<Json> {
        let config = self.inner.repo.read_config()?;
        let Some(bot) = find_bot(&config, bot_id).cloned() else {
            return Ok(json!({ "ok": false, "message": "Bot not found." }));
        };
        let provider = actor_str(&bot, "provider").unwrap_or_default();
        if !SUPPORTED_BOT_PROVIDERS.contains(&provider.as_str()) {
            return Ok(json!({
                "ok": false,
                "message": format!("{provider} is reserved for a future version."),
                "provider": provider,
            }));
        }
        let credentials = self.credentials()?;
        test_bot(
            self.http_client()?,
            &self.inner.endpoints,
            credentials.as_ref(),
            &bot,
        )
        .await
    }

    pub async fn create_bind_code(&self, params: &Json) -> ServiceResult<Json> {
        let config = self.inner.repo.read_config()?;
        let bot_id = actor_str(params, "botId").unwrap_or_default();
        if bot_id.is_empty() {
            return Err(ServiceError::new("Bot id is required."));
        }
        if find_bot(&config, &bot_id).is_none() {
            return Err(ServiceError::new(format!("Bot not found: {bot_id}")));
        }
        let code = random_code();
        let ttl = params
            .get("ttlMs")
            .and_then(Json::as_f64)
            .filter(|value| value.is_finite())
            .map(|value| value as i64)
            .unwrap_or(BOT_BIND_CODE_TTL_MS);
        let expires_at = self.now() + ttl;
        let allowed_workspaces = params
            .get("allowedWorkspaces")
            .and_then(Json::as_array)
            .map(|items| {
                items
                    .iter()
                    .filter_map(Json::as_str)
                    .map(ToOwned::to_owned)
                    .collect::<Vec<_>>()
            })
            .unwrap_or_else(|| vec![ALL_BOT_WORKSPACES.to_owned()]);
        let allowed_workspaces = normalize_allowed_workspaces(&allowed_workspaces);
        let record = BindCodeRecord {
            bot_id,
            code: code.clone(),
            allowed_workspaces,
            expires_at,
        };
        self.inner
            .bind_codes
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .insert(code.clone(), record);
        Ok(json!({ "code": code, "expiresAt": expires_at }))
    }

    pub fn get_storage_issues(&self) -> ServiceResult<Json> {
        let issues = self.inner.repo.get_storage_issues()?;
        Ok(Json::Array(issues))
    }

    pub async fn recover_storage(&self, issues: &Json) -> ServiceResult<()> {
        let invalid = || ServiceError::new("Invalid Bot recovery request.");
        let Some(array) = issues.as_array() else {
            return Err(invalid());
        };
        if array.is_empty() || array.len() > 2 {
            return Err(invalid());
        }
        let mut requests = Vec::new();
        for entry in array {
            let Some(object) = entry.as_object() else {
                return Err(invalid());
            };
            let kind = object
                .get("kind")
                .and_then(Json::as_str)
                .unwrap_or("")
                .to_owned();
            let filename = object
                .get("filename")
                .and_then(Json::as_str)
                .unwrap_or("")
                .to_owned();
            let fingerprint = object
                .get("fingerprint")
                .and_then(Json::as_str)
                .unwrap_or("")
                .to_owned();
            if !matches!(kind.as_str(), "config" | "state")
                || filename.trim().is_empty()
                || fingerprint.trim().is_empty()
            {
                return Err(invalid());
            }
            requests.push(BotsStorageIssue {
                kind,
                filename,
                fingerprint,
            });
        }
        let _guard = self.inner.state_write_lock.lock().await;
        self.inner.repo.recover_storage(&requests)?;
        self.inner
            .bind_codes
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clear();
        self.inner
            .pending_selections
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clear();
        self.inner
            .failed_private_deliveries
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clear();
        Ok(())
    }

    pub fn get_bot_states(&self) -> ServiceResult<Json> {
        let state = self.inner.repo.read_state()?;
        let bots = state
            .get("bots")
            .and_then(Json::as_object)
            .cloned()
            .unwrap_or_default();
        let in_flight = self
            .inner
            .in_flight_deliveries
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone();
        let mut states = Vec::new();
        for (_key, mut context) in bots {
            if let Some(group) = context.get_mut("group").and_then(Json::as_object_mut) {
                if let Some(deliveries) = group.get_mut("deliveries").and_then(Json::as_object_mut)
                {
                    for (delivery_id, delivery) in deliveries.iter_mut() {
                        if in_flight.contains(delivery_id) {
                            if let Some(entry) = delivery.as_object_mut() {
                                entry.insert(
                                    "status".to_owned(),
                                    Json::String("pending".to_owned()),
                                );
                            }
                        }
                    }
                }
            }
            states.push(context);
        }
        Ok(Json::Array(states))
    }

    pub fn reset_bot_state(&self, context_key: &str) -> ServiceResult<()> {
        self.inner.repo.update_context(context_key, |_| None)?;
        Ok(())
    }

    pub fn get_status(&self) -> ServiceResult<Json> {
        let config = self.inner.repo.read_config()?;
        let state = self.inner.repo.read_state()?;
        let bots = config
            .get("bots")
            .and_then(Json::as_array)
            .cloned()
            .unwrap_or_default();
        let enabled_count = bots
            .iter()
            .filter(|bot| bot.get("enabled").and_then(Json::as_bool) == Some(true))
            .count();
        let contexts = state
            .get("bots")
            .and_then(Json::as_object)
            .map(|map| map.len())
            .unwrap_or(0);
        let state_bots = state
            .get("bots")
            .and_then(Json::as_object)
            .cloned()
            .unwrap_or_default();
        let runtime: Vec<Json> = bots
            .iter()
            .map(|bot| {
                let bot_id = actor_str(bot, "id").unwrap_or_default();
                let enabled = bot.get("enabled").and_then(Json::as_bool) == Some(true);
                let provider = actor_str(bot, "provider").unwrap_or_default();
                let mut entry = Map::new();
                entry.insert("botId".to_owned(), Json::String(bot_id.clone()));
                entry.insert("provider".to_owned(), Json::String(provider));
                entry.insert(
                    "status".to_owned(),
                    Json::String(if enabled { "idle" } else { "disabled" }.to_owned()),
                );
                entry.insert(
                    "message".to_owned(),
                    Json::String(
                        if enabled {
                            "Bot is configured."
                        } else {
                            "Bot is disabled."
                        }
                        .to_owned(),
                    ),
                );
                if let Some(offset) = state_bots.get(&bot_id).and_then(|context| {
                    context
                        .get("telegramOffset")
                        .filter(|value| !value.is_null())
                }) {
                    entry.insert("offset".to_owned(), offset.clone());
                }
                Json::Object(entry)
            })
            .collect();
        Ok(json!({
            "botsCount": bots.len(),
            "enabledBotsCount": enabled_count,
            "contextsCount": contexts,
            "botRuntime": runtime,
        }))
    }

    pub fn get_user_config_options(&self) -> ServiceResult<Json> {
        Ok(json!([]))
    }

    pub async fn sync_app_runtime_preferences(&self, _preferences: &Json) -> ServiceResult<()> {
        Ok(())
    }

    pub async fn watch_automation_run(&self, params: &Json) -> ServiceResult<()> {
        if !params.is_object() || !params.get("target").map(Json::is_object).unwrap_or(false) {
            return Err(ServiceError::new(
                "Invalid automation run watch parameters.",
            ));
        }
        match &self.inner.automation_watcher {
            Some(watcher) => watcher.watch(params.clone()).await,
            None => Err(ServiceError::new(
                "Bot automation watcher is unavailable in this host.",
            )),
        }
    }

    // -----------------------------------------------------------------------
    // Workspace references
    // -----------------------------------------------------------------------

    pub fn list_workspace_refs(&self, _params: Option<&Json>) -> ServiceResult<Json> {
        if let Some(provider) = &self.inner.workspace_refs_provider {
            return Ok(Json::Array(provider.list_workspace_refs()?));
        }
        Ok(Json::Array(self.read_tasks_index_workspace_refs()))
    }

    fn read_tasks_index_workspace_refs(&self) -> Vec<Json> {
        let db_path = self.inner.paths.app_config_dir().join(TASKS_INDEX_FILE);
        if !db_path.exists() {
            return Vec::new();
        }
        let Ok(connection) = rusqlite::Connection::open_with_flags(
            &db_path,
            rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX,
        ) else {
            return Vec::new();
        };
        let mut statement = match connection.prepare(
            "SELECT project_id, host_id, name FROM projects WHERE deleted=0 ORDER BY position, created_at",
        ) {
            Ok(statement) => statement,
            Err(_) => return Vec::new(),
        };
        let rows: Vec<(String, String, String)> = match statement.query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, Option<String>>(1)?
                    .unwrap_or_else(|| "local".to_owned()),
                row.get::<_, String>(2)?,
            ))
        }) {
            Ok(iter) => iter.filter_map(Result::ok).collect(),
            Err(_) => return Vec::new(),
        };
        let mut refs = Vec::new();
        for (project_id, host_id, name) in rows {
            let mut roots: Vec<String> = Vec::new();
            let mut primary: Option<String> = None;
            if let Ok(mut root_statement) = connection.prepare(
                "SELECT root_path, is_primary FROM project_roots WHERE project_id=? ORDER BY position, rowid",
            ) {
                if let Ok(iter) = root_statement.query_map([&project_id], |row| {
                    Ok((row.get::<_, String>(0)?, row.get::<_, Option<i64>>(1)?))
                }) {
                    for item in iter.filter_map(Result::ok) {
                        let (root_path, is_primary) = item;
                        if primary.is_none() && is_primary == Some(1) {
                            primary = Some(root_path.clone());
                        }
                        roots.push(root_path);
                    }
                }
            }
            let workspace_path = primary
                .or_else(|| roots.first().cloned())
                .unwrap_or_else(|| name.clone());
            let id = json!([host_id, project_id]).to_string();
            let mut object = Map::new();
            object.insert("id".to_owned(), Json::String(id));
            object.insert("label".to_owned(), Json::String(name));
            object.insert("workspacePath".to_owned(), Json::String(workspace_path));
            object.insert("projectId".to_owned(), Json::String(project_id));
            object.insert("hostId".to_owned(), Json::String(host_id));
            object.insert(
                "rootPaths".to_owned(),
                Json::Array(roots.into_iter().map(Json::String).collect()),
            );
            refs.push(Json::Object(object));
        }
        refs
    }

    fn workspace_refs_for_context(&self) -> ServiceResult<Vec<Json>> {
        if let Some(provider) = &self.inner.workspace_refs_provider {
            return provider.list_workspace_refs();
        }
        let mut refs = self.read_tasks_index_workspace_refs();
        if refs.is_empty() {
            // Standalone host without a project catalog: expose one default
            // workspace so bot settings and command flows remain usable.
            refs.push(json!({
                "id": "default",
                "label": "workspace",
                "workspacePath": "",
                "rootPaths": [],
            }));
        }
        Ok(refs)
    }

    fn filter_allowed_workspaces(&self, refs: &[Json], bot: &Json) -> Vec<Json> {
        let allowed: Vec<String> = bot
            .get("allowedWorkspaces")
            .and_then(Json::as_array)
            .map(|items| {
                items
                    .iter()
                    .filter_map(Json::as_str)
                    .map(ToOwned::to_owned)
                    .collect()
            })
            .unwrap_or_default();
        let allowed = normalize_allowed_workspaces(&allowed);
        refs.iter()
            .filter(|item| {
                let id = actor_str(item, "id").unwrap_or_default();
                let workspace_path = actor_str(item, "workspacePath").unwrap_or_default();
                let workspace_identity = actor_str(item, "workspaceIdentity");
                let key = get_workspace_key(workspace_path.as_str(), workspace_identity.as_deref());
                is_workspace_allowed(&id, &allowed)
                    || is_workspace_allowed(&key, &allowed)
                    || is_workspace_allowed(&workspace_path, &allowed)
            })
            .cloned()
            .collect()
    }

    // -----------------------------------------------------------------------
    // Outbound helpers
    // -----------------------------------------------------------------------

    fn create_outbound(
        &self,
        actor: &Json,
        text: &str,
        selection: Option<Json>,
        extras: Option<&Map<String, Json>>,
    ) -> Json {
        let mut message = Map::new();
        let provider = actor_str(actor, "provider").unwrap_or_default();
        let chat_type = actor_str(actor, "chatType").unwrap_or_default();
        let chat_id = actor_str(actor, "chatId");
        let provider_user_id = actor_str(actor, "providerUserId").unwrap_or_default();
        message.insert(
            "botId".to_owned(),
            Json::String(actor_str(actor, "botId").unwrap_or_default()),
        );
        message.insert("provider".to_owned(), Json::String(provider.clone()));
        message.insert(
            "providerUserId".to_owned(),
            Json::String(chat_id.clone().unwrap_or(provider_user_id.clone())),
        );
        if is_feishu_provider(&provider) && chat_type == "group" {
            if let Some(provider_message_id) = actor_str(actor, "providerMessageId") {
                message.insert(
                    "replyToMessageId".to_owned(),
                    Json::String(provider_message_id),
                );
                let thread_id = actor_str(actor, "threadId");
                let mentioned = actor.get("mentionedBot").and_then(Json::as_bool) == Some(true);
                if thread_id.is_none() || mentioned {
                    message.insert("mentionedUserIds".to_owned(), json!([provider_user_id]));
                }
            }
        }
        if let Some(thread_id) = actor_str(actor, "threadId") {
            message.insert("threadId".to_owned(), Json::String(thread_id));
            if let Some(root_message_id) = actor_str(actor, "rootMessageId") {
                message.insert("rootMessageId".to_owned(), Json::String(root_message_id));
            }
        }
        if let Some(conversation_thread_id) = actor.get("conversationThreadId") {
            if !conversation_thread_id.is_null() {
                message.insert(
                    "conversationThreadId".to_owned(),
                    conversation_thread_id.clone(),
                );
            }
        }
        message.insert("text".to_owned(), Json::String(text.to_owned()));
        if let Some(selection) = selection {
            message.insert("selection".to_owned(), selection);
        }
        if let Some(extras) = extras {
            for (key, value) in extras {
                message.insert(key.clone(), value.clone());
            }
        }
        if let Some(context_token) = actor_str(actor, "providerContextToken") {
            message.insert(
                "providerContextToken".to_owned(),
                Json::String(context_token),
            );
        }
        Json::Object(message)
    }

    fn create_selection_reply(&self, actor: &Json, selection: Json, locale: Locale) -> Json {
        let provider = actor_str(actor, "provider").unwrap_or_default();
        let actor_key = actor_context_key(actor);
        let supports_structured = provider != "weixin";
        let marked = mark_selection(&selection);
        let mut extras = Map::new();
        extras.insert(
            "locale".to_owned(),
            Json::String(match locale {
                Locale::ZhCn => "zh-CN".to_owned(),
                Locale::EnUs => "en-US".to_owned(),
            }),
        );
        if supports_structured {
            self.inner
                .pending_selections
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .insert(actor_key, marked.clone());
            let title = marked
                .get("title")
                .and_then(Json::as_str)
                .unwrap_or("")
                .to_owned();
            self.create_outbound(actor, &title, Some(marked), Some(&extras))
        } else {
            self.inner
                .pending_selections
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .insert(actor_key, marked.clone());
            let text = format_selection_fallback(&marked, locale);
            self.create_outbound(actor, &text, None, Some(&extras))
        }
    }

    // -----------------------------------------------------------------------
    // Context & authorization helpers
    // -----------------------------------------------------------------------

    fn read_state(&self) -> ServiceResult<Json> {
        self.inner.repo.read_state()
    }

    fn default_private_context(&self, bot: &Json) -> ServiceResult<Option<Json>> {
        let refs = self.workspace_refs_for_context()?;
        let allowed = self.filter_allowed_workspaces(&refs, bot);
        let Some(workspace) = allowed.first() else {
            return Ok(None);
        };
        let workspace_path = optional_text(workspace, "workspacePath").unwrap_or_default();
        let mut context = Map::new();
        context.insert(
            "botId".to_owned(),
            Json::String(actor_str(bot, "id").unwrap_or_default()),
        );
        for key in ["projectId", "hostId", "workspaceIdentity"] {
            if let Some(value) = workspace.get(key).filter(|value| !value.is_null()) {
                context.insert(key.to_owned(), value.clone());
            }
        }
        context.insert("workspacePath".to_owned(), Json::String(workspace_path));
        context.insert(
            "workspaceId".to_owned(),
            Json::String(actor_str(workspace, "id").unwrap_or_default()),
        );
        context.insert("mode".to_owned(), Json::String("draft".to_owned()));
        context.insert("activeTaskId".to_owned(), Json::Null);
        let mut draft_options = Map::new();
        draft_options.insert("provider".to_owned(), Json::String("glm".to_owned()));
        draft_options.insert("mode".to_owned(), Json::String("default".to_owned()));
        if let Some(selection) = bot
            .pointer("/currentOptions/modelSelection")
            .filter(|value| value.is_object())
        {
            draft_options.insert("modelSelection".to_owned(), selection.clone());
        }
        context.insert("draftOptions".to_owned(), Json::Object(draft_options));
        context.insert("updatedAt".to_owned(), json!(self.now()));
        Ok(Some(Json::Object(context)))
    }

    fn read_or_create_private_context(&self, bot: &Json) -> ServiceResult<Option<Json>> {
        let bot_id = actor_str(bot, "id").unwrap_or_default();
        let state = self.read_state()?;
        if let Some(existing) = state
            .get("bots")
            .and_then(Json::as_object)
            .and_then(|bots| bots.get(&bot_id))
            .filter(|context| context.get("group").map(Json::is_null).unwrap_or(true))
        {
            return Ok(Some(existing.clone()));
        }
        let Some(created) = self.default_private_context(bot)? else {
            return Ok(None);
        };
        let created_for_update = created.clone();
        let updated = self
            .inner
            .repo
            .update_context(&bot_id, move |current| match current {
                Some(existing) if existing.get("group").map(Json::is_null).unwrap_or(true) => {
                    Some(existing)
                }
                _ => Some(created_for_update),
            })?;
        Ok(updated.or(Some(created)))
    }

    fn group_parent_context(&self, state: &Json, bot_id: &str, chat_id: &str) -> Option<Json> {
        let key = get_bot_conversation_key(bot_id, "group", Some(chat_id), None, None).ok()?;
        state
            .get("bots")
            .and_then(Json::as_object)
            .and_then(|bots| bots.get(&key))
            .cloned()
    }

    fn read_group_context(&self, actor: &Json, bot: &Json) -> ServiceResult<Option<Json>> {
        let bot_id = actor_str(bot, "id").unwrap_or_default();
        let chat_id = actor_str(actor, "chatId").unwrap_or_default();
        if chat_id.is_empty() {
            return Ok(None);
        }
        let key = match conversation_key_from_actor(actor) {
            Ok(key) => key,
            Err(_) => return Ok(None),
        };
        let state = self.read_state()?;
        if let Some(existing) = state
            .get("bots")
            .and_then(Json::as_object)
            .and_then(|bots| bots.get(&key))
        {
            return Ok(Some(existing.clone()));
        }
        let Some(thread_id) = actor_str(actor, "threadId") else {
            return Ok(None);
        };
        let Some(parent) = self.group_parent_context(&state, &bot_id, &chat_id) else {
            return Ok(None);
        };
        let parent_group = parent.get("group").cloned().unwrap_or(Json::Null);
        let enabled = parent_group.get("enabled").and_then(Json::as_bool) == Some(true);
        let owner_matches = actor_str(&parent_group, "ownerId") == actor_str(bot, "providerUserId");
        if !enabled || !owner_matches {
            return Ok(None);
        }
        let mut group = parent_group.as_object().cloned().unwrap_or_default();
        group.remove("deliveries");
        group.remove("inputs");
        group.remove("taskWorkspaces");
        group.insert("enabled".to_owned(), Json::Bool(true));
        group.insert("threadId".to_owned(), Json::String(thread_id));
        group.insert("taskIds".to_owned(), json!([]));
        if let Some(root_message_id) = actor_str(actor, "rootMessageId") {
            group.insert("rootMessageId".to_owned(), Json::String(root_message_id));
        }
        if let Some(topic_title) = actor_str(actor, "topicTitle") {
            group.insert("topicTitle".to_owned(), Json::String(topic_title));
        }
        if let Some(topic_url) = actor_str(actor, "topicUrl") {
            group.insert("topicUrl".to_owned(), Json::String(topic_url));
        }
        let mut draft_options = Map::new();
        draft_options.insert("provider".to_owned(), Json::String("glm".to_owned()));
        draft_options.insert("mode".to_owned(), Json::String("default".to_owned()));
        if let Some(selection) = parent
            .pointer("/group/currentOptions/modelSelection")
            .filter(|value| value.is_object())
        {
            draft_options.insert("modelSelection".to_owned(), selection.clone());
        }
        let mut topic = Map::new();
        for field in [
            "botId",
            "workspacePath",
            "workspaceIdentity",
            "workspaceId",
            "projectId",
            "hostId",
            "additionalDirectories",
        ] {
            if let Some(value) = parent.get(field) {
                topic.insert(field.to_owned(), value.clone());
            }
        }
        topic.insert("mode".to_owned(), Json::String("draft".to_owned()));
        topic.insert("activeTaskId".to_owned(), Json::Null);
        topic.insert("updatedAt".to_owned(), json!(self.now()));
        topic.insert("draftOptions".to_owned(), Json::Object(draft_options));
        topic.insert("group".to_owned(), Json::Object(group));
        let topic_json = Json::Object(topic);
        let topic_clone = topic_json.clone();
        let updated = self
            .inner
            .repo
            .update_context(&key, move |current| match current {
                Some(existing) => Some(existing),
                None => Some(topic_clone),
            })?;
        Ok(updated)
    }

    async fn authorize(
        &self,
        message: &Json,
        requested_command: &str,
    ) -> ServiceResult<Result<AuthContext, Vec<Json>>> {
        let locale = message_locale(message);
        let actor = message.get("actor").cloned().unwrap_or_else(|| json!({}));
        let message_bot_id = actor_str(message, "botId").unwrap_or_default();
        let config = self.inner.repo.read_config()?;
        let Some(bot) = find_bot(&config, &message_bot_id).cloned() else {
            return Ok(Err(vec![self.create_outbound(
                &actor,
                msg(locale, "botDisabled"),
                None,
                None,
            )]));
        };
        let provider = actor_str(&bot, "provider").unwrap_or_default();
        let actor_provider = actor_str(&actor, "provider").unwrap_or_default();
        let chat_type = actor_str(&actor, "chatType").unwrap_or_else(|| "private".to_owned());
        let enabled = bot.get("enabled").and_then(Json::as_bool) == Some(true);
        let bot_owner = actor_str(&bot, "providerUserId");

        if !enabled || actor_provider != provider {
            return Ok(Err(vec![self.create_outbound(
                &actor,
                msg(locale, "botDisabled"),
                None,
                None,
            )]));
        }
        let group_mode = chat_type == "group";
        let mut group_context: Option<(String, Json)> = None;
        if group_mode && is_feishu_provider(&provider) {
            let key = match conversation_key_from_actor(&actor) {
                Ok(key) => key,
                Err(_) => {
                    return Ok(Err(vec![self.create_outbound(
                        &actor,
                        msg(locale, "groupNotEnabled"),
                        None,
                        None,
                    )]));
                }
            };
            let context = self.read_group_context(&actor, &bot)?;
            let authorized = context
                .as_ref()
                .map(|context| {
                    let group = context.get("group").cloned().unwrap_or(Json::Null);
                    group.get("enabled").and_then(Json::as_bool) == Some(true)
                        && actor_str(&group, "ownerId").as_deref() == bot_owner.as_deref()
                })
                .unwrap_or(false);
            let Some(context) = context.filter(|_| authorized) else {
                let mut reply =
                    self.create_outbound(&actor, msg(locale, "groupNotEnabled"), None, None);
                if let Some(object) = reply.as_object_mut() {
                    object.insert("callbackToastOnly".to_owned(), Json::Bool(true));
                }
                return Ok(Err(vec![reply]));
            };
            if let Some(group) = context.get("group") {
                if let Some(card) = message.get("groupCard").filter(|value| value.is_object()) {
                    let card_chat = actor_str(card, "chatId");
                    let card_thread = actor_str(card, "threadId");
                    let context_thread = actor_str(group, "threadId");
                    let card_key = get_bot_conversation_key(
                        &message_bot_id,
                        "group",
                        card_chat.as_deref(),
                        card_thread.as_deref(),
                        None,
                    );
                    let card_task = card
                        .get("taskId")
                        .filter(|value| !value.is_null())
                        .and_then(Json::as_str)
                        .map(ToOwned::to_owned);
                    let active_task = actor_str(&context, "activeTaskId");
                    let card_authorization = actor_str(card, "authorizationId");
                    let group_authorization = actor_str(group, "authorizationId");
                    let actor_thread = actor_str(&actor, "threadId");
                    let matches = card_chat == actor_str(group, "chatId")
                        && card_thread == actor_thread
                        && card_thread == context_thread
                        && card_key.as_deref() == Ok(key.as_str())
                        && card_task == active_task
                        && card_authorization == group_authorization;
                    if !matches {
                        let mut reply = self.create_outbound(
                            &actor,
                            msg(locale, "elicitationExpired"),
                            None,
                            None,
                        );
                        if let Some(object) = reply.as_object_mut() {
                            object.insert("callbackToastOnly".to_owned(), Json::Bool(true));
                        }
                        return Ok(Err(vec![reply]));
                    }
                }
            }
            let is_owner = actor_str(&actor, "providerUserId").as_deref() == bot_owner.as_deref();
            if requested_command == "reply"
                || (is_group_owner_command(requested_command) && !is_owner)
            {
                let mut reply =
                    self.create_outbound(&actor, msg(locale, "groupOwnerOnly"), None, None);
                if let Some(object) = reply.as_object_mut() {
                    object.insert("callbackToastOnly".to_owned(), Json::Bool(true));
                }
                return Ok(Err(vec![reply]));
            }
            group_context = Some((key, context));
        } else if provider == "weixin" {
            // Weixin authenticates via the bot token; the actual recipient is
            // learned from the first inbound message.
        } else if chat_type == "private" {
            if bot_owner.as_deref() != actor_str(&actor, "providerUserId").as_deref() {
                return Ok(Err(vec![self.create_outbound(
                    &actor,
                    msg(locale, "userNotBound"),
                    None,
                    None,
                )]));
            }
        } else if !is_feishu_provider(&provider) {
            return Ok(Err(vec![self.create_outbound(
                &actor,
                msg(locale, "privateChatOnly"),
                None,
                None,
            )]));
        }

        if !is_user_command_allowed(&bot, requested_command) {
            return Ok(Err(vec![self.create_outbound(
                &actor,
                msg(locale, "commandNotAllowed"),
                None,
                None,
            )]));
        }

        let (key, context) = if let Some((key, context)) = group_context {
            (key, context)
        } else {
            let Some(context) = self.read_or_create_private_context(&bot)? else {
                return Ok(Err(vec![self.create_outbound(
                    &actor,
                    msg(locale, "noWorkspaceAllowed"),
                    None,
                    None,
                )]));
            };
            (message_bot_id.clone(), context)
        };

        if requested_command == "message" && !group_mode && provider != "weixin" {
            let _ = send_typing(
                self.http_client()?,
                &self.inner.endpoints,
                self.credentials()?.as_ref(),
                &bot,
                &self.create_outbound(&actor, "", None, None),
            )
            .await;
        }

        Ok(Ok(AuthContext {
            bot: bot.clone(),
            user: bot,
            context,
            locale,
            key,
        }))
    }

    fn status_text(&self, context: &Json, locale: Locale) -> String {
        let refs = self.workspace_refs_for_context().unwrap_or_default();
        let workspace_id = actor_str(context, "workspaceId");
        let workspace_path = actor_str(context, "workspacePath").unwrap_or_default();
        let label = refs
            .iter()
            .find(|item| actor_str(item, "id") == workspace_id)
            .and_then(|item| actor_str(item, "label"))
            .unwrap_or_else(|| get_workspace_label(&workspace_path));
        let label = if label.is_empty() {
            "-".to_owned()
        } else {
            label
        };
        let model = context
            .pointer("/draftOptions/modelSelection")
            .or_else(|| context.pointer("/group/currentOptions/modelSelection"))
            .and_then(format_model_selection)
            .unwrap_or_else(|| "-".to_owned());
        let active_task = actor_str(context, "activeTaskId");
        let mode = actor_str(context, "mode").unwrap_or_default();
        let is_draft = mode == "draft" || active_task.is_none();
        let task_line = active_task
            .clone()
            .unwrap_or_else(|| msg(locale, "statusDraft").to_owned());
        let state_label = if is_draft {
            msg(locale, "statusDraft").to_owned()
        } else {
            match locale {
                Locale::ZhCn => "⏳ 运行中".to_owned(),
                Locale::EnUs => "running".to_owned(),
            }
        };
        let mut text = format!(
            "{}: {}\n{}: {}\n------\n{}: {}\n{}: {}",
            msg(locale, "statusWorkspace"),
            label,
            msg(locale, "statusModel"),
            model,
            msg(locale, "statusTask"),
            task_line,
            msg(locale, "statusState"),
            state_label
        );
        if let Some(group) = context.get("group").filter(|value| value.is_object()) {
            let _ = group;
            if !workspace_path.is_empty() {
                text = text.replace(&workspace_path, &label);
            }
        }
        text
    }

    fn status_reply(&self, actor: &Json, context: &Json, locale: Locale) -> Vec<Json> {
        let text = self.status_text(context, locale);
        let mut extras = Map::new();
        extras.insert(
            "locale".to_owned(),
            Json::String(locale_code(locale).to_owned()),
        );
        vec![self.create_outbound(actor, &text, None, Some(&extras))]
    }

    // -----------------------------------------------------------------------
    // Group activation
    // -----------------------------------------------------------------------

    async fn handle_group_activation(
        &self,
        actor: &Json,
        bot: &Json,
        enabled: bool,
        locale: Locale,
    ) -> ServiceResult<Vec<Json>> {
        let bot_id = actor_str(bot, "id").unwrap_or_default();
        let provider = actor_str(bot, "provider").unwrap_or_default();
        let bot_enabled = bot.get("enabled").and_then(Json::as_bool) == Some(true);
        let chat_type = actor_str(actor, "chatType").unwrap_or_default();
        let chat_id = actor_str(actor, "chatId").unwrap_or_default();
        if !bot_enabled
            || !is_feishu_provider(&provider)
            || chat_type != "group"
            || chat_id.is_empty()
        {
            return Ok(vec![self.create_outbound(
                actor,
                msg(locale, "privateChatOnly"),
                None,
                None,
            )]);
        }
        let Some(owner_id) = actor_str(bot, "providerUserId") else {
            return Ok(vec![self.create_outbound(
                actor,
                msg(locale, "privateChatOnly"),
                None,
                None,
            )]);
        };
        if actor_str(actor, "providerUserId").as_deref() != Some(owner_id.as_str()) {
            let mut reply = self.create_outbound(actor, msg(locale, "groupOwnerOnly"), None, None);
            if let Some(object) = reply.as_object_mut() {
                object.insert("callbackToastOnly".to_owned(), Json::Bool(true));
            }
            return Ok(vec![reply]);
        }
        let key = get_bot_conversation_key(&bot_id, "group", Some(&chat_id), None, Some(None))
            .map_err(ServiceError::new)?;
        let state = self.read_state()?;
        let existing = state
            .get("bots")
            .and_then(Json::as_object)
            .and_then(|bots| bots.get(&key))
            .cloned();
        if let Some(existing) = existing {
            let existing_group = existing.get("group").cloned().unwrap_or(Json::Null);
            if actor_str(&existing_group, "ownerId").as_deref() == Some(owner_id.as_str()) {
                let current_enabled =
                    existing_group.get("enabled").and_then(Json::as_bool) == Some(true);
                if current_enabled != enabled {
                    let mut updated = existing.clone();
                    if let Some(group) = updated.get_mut("group").and_then(Json::as_object_mut) {
                        group.insert("enabled".to_owned(), Json::Bool(enabled));
                        group.insert(
                            "authorizationId".to_owned(),
                            Json::String(new_authorization_id()),
                        );
                        if !enabled {
                            if let Some(inputs) =
                                group.get_mut("inputs").and_then(Json::as_object_mut)
                            {
                                for input in inputs.values_mut() {
                                    if let Some(progress) = input
                                        .as_object_mut()
                                        .and_then(|obj| obj.get_mut("progress"))
                                        .and_then(Json::as_object_mut)
                                    {
                                        progress.insert(
                                            "status".to_owned(),
                                            Json::String("cancelled".to_owned()),
                                        );
                                    }
                                }
                            }
                        }
                    }
                    if let Some(object) = updated.as_object_mut() {
                        object.insert("updatedAt".to_owned(), json!(self.now()));
                    }
                    let updated_clone = updated.clone();
                    self.inner
                        .repo
                        .update_context(&key, move |_| Some(updated_clone))?;
                }
                return Ok(vec![self.create_outbound(
                    actor,
                    msg(
                        locale,
                        if enabled {
                            "groupEnabled"
                        } else {
                            "groupDisabled"
                        },
                    ),
                    None,
                    None,
                )]);
            }
        }
        if !enabled {
            return Ok(vec![self.create_outbound(
                actor,
                msg(locale, "groupDisabled"),
                None,
                None,
            )]);
        }
        let state = self.read_state()?;
        let private_context = state
            .get("bots")
            .and_then(Json::as_object)
            .and_then(|bots| bots.get(&bot_id))
            .filter(|context| context.get("group").map(Json::is_null).unwrap_or(true))
            .cloned()
            .or(self.default_private_context(bot)?);
        let Some(private_context) = private_context else {
            return Ok(vec![self.create_outbound(
                actor,
                msg(locale, "noWorkspaceAllowed"),
                None,
                None,
            )]);
        };
        let credentials = self.credentials()?;
        let info = get_group_info(
            self.http_client()?,
            &self.inner.endpoints,
            credentials.as_ref(),
            bot,
            &chat_id,
        )
        .await
        .ok()
        .flatten();
        let chat_mode = info
            .as_ref()
            .and_then(|item| actor_str(item, "chatMode"))
            .unwrap_or_else(|| "group".to_owned());
        let name = info
            .as_ref()
            .and_then(|item| actor_str(item, "name"))
            .unwrap_or_else(|| chat_id.clone());
        let mut draft_options = Map::new();
        draft_options.insert("provider".to_owned(), Json::String("glm".to_owned()));
        draft_options.insert("mode".to_owned(), Json::String("default".to_owned()));
        if let Some(selection) = private_context
            .pointer("/draftOptions/modelSelection")
            .or_else(|| private_context.pointer("/group/currentOptions/modelSelection"))
            .or_else(|| bot.pointer("/currentOptions/modelSelection"))
            .filter(|value| value.is_object())
        {
            draft_options.insert("modelSelection".to_owned(), selection.clone());
        }
        let mut current_options = Map::new();
        if let Some(selection) = bot
            .pointer("/currentOptions/modelSelection")
            .filter(|value| value.is_object())
        {
            current_options.insert("modelSelection".to_owned(), selection.clone());
        }
        current_options.insert("mode".to_owned(), Json::String("default".to_owned()));
        let mut group = Map::new();
        group.insert("chatId".to_owned(), Json::String(chat_id));
        group.insert("chatMode".to_owned(), Json::String(chat_mode));
        group.insert("name".to_owned(), Json::String(name));
        group.insert("ownerId".to_owned(), Json::String(owner_id));
        group.insert("enabled".to_owned(), Json::Bool(true));
        group.insert(
            "authorizationId".to_owned(),
            Json::String(new_authorization_id()),
        );
        group.insert("taskIds".to_owned(), json!([]));
        group.insert("currentOptions".to_owned(), Json::Object(current_options));
        let mut context = Map::new();
        context.insert("botId".to_owned(), Json::String(bot_id));
        for field in [
            "workspacePath",
            "workspaceIdentity",
            "workspaceId",
            "projectId",
            "hostId",
            "additionalDirectories",
        ] {
            if let Some(value) = private_context.get(field) {
                context.insert(field.to_owned(), value.clone());
            }
        }
        context.insert("mode".to_owned(), Json::String("draft".to_owned()));
        context.insert("activeTaskId".to_owned(), Json::Null);
        context.insert("updatedAt".to_owned(), json!(self.now()));
        context.insert("draftOptions".to_owned(), Json::Object(draft_options));
        context.insert("group".to_owned(), Json::Object(group));
        let context_json = Json::Object(context);
        let context_clone = context_json.clone();
        self.inner
            .repo
            .update_context(&key, move |_| Some(context_clone))?;
        Ok(vec![self.create_outbound(
            actor,
            msg(locale, "groupEnabled"),
            None,
            None,
        )])
    }

    pub async fn set_group_enabled(&self, params: &Json) -> ServiceResult<()> {
        let config = self.inner.repo.read_config()?;
        let bot_id = actor_str(params, "botId").unwrap_or_default();
        let Some(bot) = find_bot(&config, &bot_id).cloned() else {
            return Err(ServiceError::new("Bot owner unavailable"));
        };
        let Some(owner_id) = actor_str(&bot, "providerUserId") else {
            return Err(ServiceError::new("Bot owner unavailable"));
        };
        let chat_id = actor_str(params, "chatId").unwrap_or_default();
        let enabled = params
            .get("enabled")
            .and_then(Json::as_bool)
            .unwrap_or(false);
        let provider = actor_str(&bot, "provider").unwrap_or_default();
        let actor = json!({
            "provider": provider,
            "botId": bot_id,
            "chatType": "group",
            "chatId": chat_id,
            "providerUserId": owner_id,
        });
        let locale = locale_from_str(params.get("locale").and_then(Json::as_str));
        let _ = self
            .handle_group_activation(&actor, &bot, enabled, locale)
            .await?;
        Ok(())
    }

    // -----------------------------------------------------------------------
    // Group member names
    // -----------------------------------------------------------------------

    pub async fn get_group_member_names(&self, params: &Json) -> ServiceResult<Json> {
        let bot_id = actor_str(params, "botId").unwrap_or_default();
        let chat_id = actor_str(params, "chatId").unwrap_or_default();
        let key = get_bot_conversation_key(&bot_id, "group", Some(&chat_id), None, None)
            .map_err(ServiceError::new)?;
        let credentials = self.credentials()?;
        let authorize = |service: &Self| -> ServiceResult<(Json, Json)> {
            let config = service.inner.repo.read_config()?;
            let state = service.read_state()?;
            let bot = find_bot(&config, &bot_id).cloned();
            let group = state
                .get("bots")
                .and_then(Json::as_object)
                .and_then(|bots| bots.get(&key))
                .and_then(|context| context.get("group"))
                .cloned()
                .unwrap_or(Json::Null);
            let bot_enabled = bot
                .as_ref()
                .map(|bot| bot.get("enabled").and_then(Json::as_bool) == Some(true))
                .unwrap_or(false);
            let owner_matches = bot
                .as_ref()
                .and_then(|bot| actor_str(bot, "providerUserId"))
                .is_some()
                && actor_str(&group, "ownerId")
                    == bot
                        .as_ref()
                        .and_then(|item| actor_str(item, "providerUserId"));
            if !bot_enabled
                || !owner_matches
                || group.get("enabled").and_then(Json::as_bool) != Some(true)
            {
                return Err(ServiceError::new(
                    "Group member names are unavailable for this group",
                ));
            }
            Ok((bot.unwrap_or(Json::Null), group))
        };
        let (before_bot, before_group) = authorize(self)?;
        let names = get_group_member_names(
            self.http_client()?,
            &self.inner.endpoints,
            credentials.as_ref(),
            &before_bot,
            &chat_id,
        )
        .await?;
        let (after_bot, after_group) = authorize(self)?;
        if actor_str(&before_group, "authorizationId") != actor_str(&after_group, "authorizationId")
            || actor_str(&before_bot, "providerUserId") != actor_str(&after_bot, "providerUserId")
            || actor_str(&before_bot, "credentialRef") != actor_str(&after_bot, "credentialRef")
            || actor_str(&before_bot, "feishuAppId") != actor_str(&after_bot, "feishuAppId")
            || actor_str(&before_bot, "provider") != actor_str(&after_bot, "provider")
        {
            return Err(ServiceError::new(
                "Group authorization changed while resolving names",
            ));
        }
        Ok(names)
    }

    // -----------------------------------------------------------------------
    // Inbound message handling & commands
    // -----------------------------------------------------------------------

    pub async fn handle_inbound_message(&self, message: &Json) -> ServiceResult<Vec<Json>> {
        if !message.is_object() {
            return Err(ServiceError::new("Inbound message must be an object."));
        }
        let mut message = message.clone();
        let actor = message
            .get("actor")
            .filter(|value| value.is_object())
            .cloned()
            .ok_or_else(|| ServiceError::new("Inbound message actor is required."))?;
        let locale = message_locale(&message);
        let bot_id = actor_str(&message, "botId").unwrap_or_default();
        let chat_type = actor_str(&actor, "chatType").unwrap_or_else(|| "private".to_owned());

        if actor_str(&message, "senderType").as_deref() == Some("app") {
            if chat_type != "group"
                || message.get("groupCardAction").and_then(Json::as_bool) == Some(true)
                || message.get("elicitationResponse").is_some()
            {
                return Ok(Vec::new());
            }
            let state = self.read_state()?;
            let key = conversation_key_without_thread(&actor);
            let topic = key
                .and_then(|key| {
                    state
                        .get("bots")
                        .and_then(Json::as_object)
                        .and_then(|bots| bots.get(&key))
                        .cloned()
                })
                .unwrap_or(Json::Null);
            let group = topic.get("group").cloned().unwrap_or(Json::Null);
            if group.get("enabled").and_then(Json::as_bool) != Some(true) {
                return Ok(Vec::new());
            }
            if actor_str(&actor, "threadId").is_some() {
                if group.get("topicActive").and_then(Json::as_bool) != Some(true) {
                    return Ok(Vec::new());
                }
            } else if message.get("mentionedBot").and_then(Json::as_bool) != Some(true)
                || actor_str(&group, "chatMode").as_deref() == Some("topic")
            {
                return Ok(Vec::new());
            }
        }
        // Normalize mentionedBot to a strict boolean.
        let mentioned = message.get("mentionedBot").and_then(Json::as_bool) == Some(true);
        if let Some(actor_object) = message.get_mut("actor").and_then(Json::as_object_mut) {
            actor_object.insert("mentionedBot".to_owned(), Json::Bool(mentioned));
        }
        let group_card_action =
            message.get("groupCardAction").and_then(Json::as_bool) == Some(true);
        if chat_type == "group" && !mentioned && !group_card_action {
            let state = self.read_state()?;
            let topic = conversation_key_without_thread(&actor)
                .and_then(|key| {
                    state
                        .get("bots")
                        .and_then(Json::as_object)
                        .and_then(|bots| bots.get(&key))
                        .cloned()
                })
                .unwrap_or(Json::Null);
            let group = topic.get("group").cloned().unwrap_or(Json::Null);
            let topic_active = group.get("topicActive").and_then(Json::as_bool);
            let root_is_current =
                message.get("topicRootIsCurrentBot").and_then(Json::as_bool) == Some(true);
            if actor_str(&actor, "threadId").is_none()
                || topic_active == Some(false)
                || (topic_active.is_none() && !root_is_current)
            {
                return Ok(Vec::new());
            }
        }
        if chat_type == "group"
            && !group_card_action
            && message.get("elicitationResponse").is_none()
            && !mentioned
        {
            let has_mention = message
                .get("contentParts")
                .and_then(Json::as_array)
                .map(|parts| {
                    parts.iter().any(|part| {
                        part.get("type").and_then(Json::as_str) == Some("channelMention")
                    })
                })
                .unwrap_or(false);
            if has_mention {
                if actor_str(&actor, "threadId").is_some() {
                    let _guard = self.inner.state_write_lock.lock().await;
                    let state = self.read_state()?;
                    if let Ok(key) = conversation_key_from_actor(&actor) {
                        if let Some(current) = state
                            .get("bots")
                            .and_then(Json::as_object)
                            .and_then(|bots| bots.get(&key))
                            .cloned()
                        {
                            let group = current.get("group").cloned().unwrap_or(Json::Null);
                            if group.get("enabled").and_then(Json::as_bool) == Some(true)
                                && group.get("topicActive").and_then(Json::as_bool) == Some(true)
                            {
                                let accepted: Vec<&Json> = group
                                    .get("inputs")
                                    .and_then(Json::as_object)
                                    .map(|inputs| {
                                        inputs
                                            .values()
                                            .filter(|input| {
                                                actor_str(input, "admission").as_deref()
                                                    == Some("accepted")
                                            })
                                            .collect()
                                    })
                                    .unwrap_or_default();
                                let existing_checkpoint = group
                                    .pointer("/backgroundHistory/checkpoint")
                                    .cloned()
                                    .unwrap_or(Json::Null);
                                let checkpoint = if existing_checkpoint.is_null() {
                                    accepted
                                        .last()
                                        .and_then(|input| {
                                            input
                                                .pointer("/source/messageId")
                                                .and_then(Json::as_str)
                                                .map(|text| Json::String(text.to_owned()))
                                        })
                                        .unwrap_or(Json::Null)
                                } else {
                                    existing_checkpoint
                                };
                                let mut updated = current.clone();
                                if let Some(group_object) =
                                    updated.get_mut("group").and_then(Json::as_object_mut)
                                {
                                    group_object.insert(
                                        "backgroundHistory".to_owned(),
                                        json!({
                                            "revision": Uuid::new_v4().to_string(),
                                            "checkpoint": checkpoint,
                                        }),
                                    );
                                }
                                self.inner
                                    .repo
                                    .update_context(&key, move |_| Some(updated))?;
                            }
                        }
                    }
                }
                return Ok(Vec::new());
            }
        }
        if chat_type == "group" {
            if let Some(actor_object) = message.get_mut("actor").and_then(Json::as_object_mut) {
                actor_object.remove("conversationThreadId");
            }
        }

        let sender_is_app = actor_str(&message, "senderType").as_deref() == Some("app");
        let raw_command_text = message
            .get("commandText")
            .and_then(Json::as_str)
            .or_else(|| message.get("text").and_then(Json::as_str))
            .unwrap_or("")
            .to_owned();
        let mut command = if sender_is_app {
            BotCommand::Message(
                message
                    .get("text")
                    .and_then(Json::as_str)
                    .unwrap_or("")
                    .to_owned(),
            )
        } else {
            resolve_pending_selection_command(self, &actor, &raw_command_text)
                .unwrap_or_else(|| parse_bot_command(&raw_command_text))
        };
        if sender_is_app {
            command = BotCommand::Message(
                message
                    .get("text")
                    .and_then(Json::as_str)
                    .unwrap_or("")
                    .to_owned(),
            );
        }
        if matches!(command, BotCommand::SelectionCancel)
            && actor_str(&actor, "provider").as_deref() != Some("weixin")
            && raw_command_text.trim() == "0"
        {
            clear_pending_selection(self, &actor);
            command = BotCommand::Message(
                message
                    .get("text")
                    .and_then(Json::as_str)
                    .unwrap_or("")
                    .to_owned(),
            );
        }

        // Weixin first activation captures the recipient and returns welcome help.
        if actor_str(&actor, "provider").as_deref() == Some("weixin")
            && matches!(command, BotCommand::Message(_))
        {
            if let Some(reply) = self
                .handle_weixin_first_activation(&message, &actor, locale)
                .await?
            {
                return Ok(reply);
            }
        }

        if sender_is_app {
            return self.handle_free_message(&message, &actor, locale).await;
        }
        if let Some(elicitation_response) = message
            .get("elicitationResponse")
            .filter(|value| value.is_object())
        {
            return self
                .handle_structured_elicitation_response(
                    &message,
                    &actor,
                    locale,
                    elicitation_response,
                )
                .await;
        }

        match command {
            BotCommand::QueueCancel { command_id } => {
                self.cancel_group_input(&message, &actor, &command_id, locale)
                    .await
            }
            BotCommand::GroupEnable => {
                let config = self.inner.repo.read_config()?;
                let bot = find_bot(&config, &bot_id).cloned().unwrap_or(Json::Null);
                self.handle_group_activation(&actor, &bot, true, locale)
                    .await
            }
            BotCommand::GroupDisable => {
                let config = self.inner.repo.read_config()?;
                let bot = find_bot(&config, &bot_id).cloned().unwrap_or(Json::Null);
                self.handle_group_activation(&actor, &bot, false, locale)
                    .await
            }
            BotCommand::GroupHistory { enabled } => {
                self.handle_group_history(&message, &actor, enabled, locale)
                    .await
            }
            BotCommand::SelectionCancel => {
                self.handle_selection_cancel(&message, &actor, locale).await
            }
            BotCommand::Bind { code } => self.handle_bind(&message, &actor, &code, locale).await,
            BotCommand::Help => self.handle_help(&message, &actor, locale).await,
            BotCommand::Status => self.handle_status(&message, &actor, locale).await,
            BotCommand::New => self.handle_new(&message, &actor, locale).await,
            BotCommand::Reconnect => self.handle_reconnect(&message, &actor, locale).await,
            BotCommand::WorkspaceList => self.handle_workspace_list(&message, &actor, locale).await,
            BotCommand::WorkspaceSet { value } => {
                self.handle_workspace_set(&message, &actor, &value, locale)
                    .await
            }
            BotCommand::ModelList
            | BotCommand::ModelProviderSet { .. }
            | BotCommand::ModelSet { .. } => {
                self.handle_model_command(&message, &actor, &command, locale)
                    .await
            }
            BotCommand::ModeList => self.handle_mode_list(&message, &actor, locale).await,
            BotCommand::ModeSet { value } => {
                self.handle_mode_set(&message, &actor, &value, locale).await
            }
            BotCommand::ThoughtLevelList | BotCommand::ThoughtLevelSet { .. } => {
                self.handle_thought_level(&message, &actor, locale).await
            }
            BotCommand::TaskList => self.handle_task_list(&message, &actor, locale).await,
            BotCommand::TaskSet { value } => {
                self.handle_task_set(&message, &actor, &value, locale).await
            }
            BotCommand::ReplyList => self.handle_reply_list(&message, &actor, locale).await,
            BotCommand::ReplySet { value } => {
                self.handle_reply_set(&message, &actor, &value, locale)
                    .await
            }
            BotCommand::Stop => self.handle_stop(&message, &actor, locale).await,
            BotCommand::PermissionRespond { value } => {
                self.handle_permission_respond(&message, &actor, &value, locale)
                    .await
            }
            BotCommand::ElicitationSubmit | BotCommand::ElicitationRespond { .. } => {
                self.handle_elicitation_command(&message, &actor, &command, locale)
                    .await
            }
            BotCommand::Approve {
                request_id,
                option_id,
            } => {
                self.handle_approve_or_deny(&message, &actor, &request_id, Some(&option_id), locale)
                    .await
            }
            BotCommand::Deny { request_id } => {
                self.handle_approve_or_deny(&message, &actor, &request_id, None, locale)
                    .await
            }
            BotCommand::TopicLeave => self.handle_topic_leave(&message, &actor, locale).await,
            BotCommand::Unknown { name, .. } => Ok(vec![self.create_outbound(
                &actor,
                &format!("未知命令：**/{name}**",),
                None,
                None,
            )]),
            BotCommand::Message(text) => {
                let _ = text;
                self.handle_free_message(&message, &actor, locale).await
            }
        }
    }

    async fn handle_weixin_first_activation(
        &self,
        message: &Json,
        actor: &Json,
        _locale: Locale,
    ) -> ServiceResult<Option<Vec<Json>>> {
        let bot_id = actor_str(message, "botId").unwrap_or_default();
        let state = self.read_state()?;
        if let Some(existing) = state
            .get("bots")
            .and_then(Json::as_object)
            .and_then(|bots| bots.get(&bot_id))
        {
            if existing
                .get("weixinActivatedAt")
                .map(|value| !value.is_null())
                .unwrap_or(false)
                || existing
                    .get("draftOptions")
                    .map(|value| !value.is_null())
                    .unwrap_or(false)
                || existing
                    .get("activeTaskId")
                    .map(|value| !value.is_null())
                    .unwrap_or(false)
                || existing
                    .get("pendingPermissionOptions")
                    .map(|value| !value.is_null())
                    .unwrap_or(false)
                || existing
                    .get("pendingElicitation")
                    .map(|value| !value.is_null())
                    .unwrap_or(false)
            {
                return Ok(None);
            }
        }
        let auth = match self.authorize(message, "help").await? {
            Ok(auth) => auth,
            Err(reply) => return Ok(Some(reply)),
        };
        if auth
            .context
            .get("weixinActivatedAt")
            .map(|value| !value.is_null())
            .unwrap_or(false)
        {
            return Ok(None);
        }
        let mut updated = auth.context.clone();
        if let Some(object) = updated.as_object_mut() {
            object.insert("weixinActivatedAt".to_owned(), json!(self.now()));
            object.insert("botId".to_owned(), Json::String(bot_id.clone()));
        }
        self.inner
            .repo
            .update_context(&auth.key, move |_| Some(updated))?;
        let text = format!(
            "{}\n\n{}",
            msg(auth.locale, "weixinActivatedWelcome"),
            help_text(auth.locale, &auth.bot, None)
        );
        Ok(Some(vec![self.create_outbound(actor, &text, None, None)]))
    }

    async fn handle_bind(
        &self,
        message: &Json,
        actor: &Json,
        code: &str,
        locale: Locale,
    ) -> ServiceResult<Vec<Json>> {
        if actor_str(actor, "chatType").as_deref() != Some("private") {
            return Ok(vec![self.create_outbound(
                actor,
                msg(locale, "bindPrivateOnly"),
                None,
                None,
            )]);
        }
        let normalized_code = code.trim().to_uppercase();
        let record = self
            .inner
            .bind_codes
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .get(&normalized_code)
            .cloned();
        let bot_id = actor_str(message, "botId").unwrap_or_default();
        let Some(record) =
            record.filter(|record| record.expires_at > self.now() && record.bot_id == bot_id)
        else {
            return Ok(vec![self.create_outbound(
                actor,
                msg(locale, "bindCodeInvalid"),
                None,
                None,
            )]);
        };
        let _guard = self.inner.config_lock.lock().await;
        let config = self.inner.repo.read_config()?;
        let Some(bot) = find_bot(&config, &record.bot_id).cloned() else {
            return Ok(vec![self.create_outbound(
                actor,
                msg(locale, "bindBotMissing"),
                None,
                None,
            )]);
        };
        let mut next = bot.as_object().cloned().unwrap_or_default();
        next.insert(
            "providerUserId".to_owned(),
            Json::String(actor_str(actor, "providerUserId").unwrap_or_default()),
        );
        if let Some(display_name) = actor_str(actor, "displayName") {
            next.insert("displayName".to_owned(), Json::String(display_name));
        }
        next.insert(
            "allowedWorkspaces".to_owned(),
            json!(record.allowed_workspaces),
        );
        let next_bot = normalize_bot_config(&Json::Object(next));
        validate_bot_config(&config, &next_bot).map_err(ServiceError::new)?;
        let mut bots = config
            .get("bots")
            .and_then(Json::as_array)
            .cloned()
            .unwrap_or_default();
        for entry in &mut bots {
            if actor_str(entry, "id").as_deref() == Some(record.bot_id.as_str()) {
                *entry = next_bot.clone();
            }
        }
        self.inner
            .repo
            .write_config(&json!({ "version": 3, "bots": bots }))?;
        self.inner
            .bind_codes
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .remove(&record.code);
        let text = format!(
            "{}\n\n{}",
            msg(locale, "bindSuccess"),
            help_text(locale, &next_bot, None)
        );
        Ok(vec![self.create_outbound(actor, &text, None, None)])
    }

    async fn handle_help(
        &self,
        message: &Json,
        actor: &Json,
        locale: Locale,
    ) -> ServiceResult<Vec<Json>> {
        let bot_id = actor_str(message, "botId").unwrap_or_default();
        let config = self.inner.repo.read_config()?;
        let Some(bot) = find_bot(&config, &bot_id).cloned() else {
            return Ok(vec![self.create_outbound(
                actor,
                msg(locale, "botDisabled"),
                None,
                None,
            )]);
        };
        let provider = actor_str(&bot, "provider").unwrap_or_default();
        let chat_type = actor_str(actor, "chatType").unwrap_or_else(|| "private".to_owned());
        let group_role = if chat_type == "group" {
            let owner = actor_str(&bot, "providerUserId");
            let actor_id = actor_str(actor, "providerUserId");
            if owner.is_some() && owner == actor_id {
                Some("owner")
            } else {
                Some("member")
            }
        } else {
            None
        };
        let _ = provider;
        let text = help_text(locale, &bot, group_role);
        Ok(vec![self.create_outbound(actor, &text, None, None)])
    }

    async fn handle_status(
        &self,
        message: &Json,
        actor: &Json,
        _locale: Locale,
    ) -> ServiceResult<Vec<Json>> {
        match self.authorize(message, "status").await? {
            Ok(auth) => Ok(self.status_reply(actor, &auth.context, auth.locale)),
            Err(reply) => Ok(reply),
        }
    }

    async fn handle_new(
        &self,
        message: &Json,
        actor: &Json,
        _locale: Locale,
    ) -> ServiceResult<Vec<Json>> {
        let auth = match self.authorize(message, "new").await? {
            Ok(auth) => auth,
            Err(reply) => return Ok(reply),
        };
        if actor_str(actor, "threadId").is_some() {
            return Ok(vec![self.create_outbound(
                actor,
                match auth.locale {
                    Locale::ZhCn => "请另开一个话题开始新任务。",
                    Locale::EnUs => "Open another topic to start a new task.",
                },
                None,
                None,
            )]);
        }
        let mut context = auth.context.clone();
        let inherited_selection = context
            .pointer("/draftOptions/modelSelection")
            .or_else(|| context.pointer("/group/currentOptions/modelSelection"))
            .or_else(|| auth.bot.pointer("/currentOptions/modelSelection"))
            .filter(|value| value.is_object())
            .cloned();
        let inherited_mode = context
            .pointer("/draftOptions/mode")
            .and_then(Json::as_str)
            .unwrap_or("default")
            .to_owned();
        if let Some(object) = context.as_object_mut() {
            object.insert("mode".to_owned(), Json::String("draft".to_owned()));
            object.insert("activeTaskId".to_owned(), Json::Null);
            object.remove("pendingPermissionOptions");
            object.remove("pendingElicitation");
            object.insert("updatedAt".to_owned(), json!(self.now()));
            let mut draft = Map::new();
            draft.insert("provider".to_owned(), Json::String("glm".to_owned()));
            if let Some(selection) = inherited_selection {
                draft.insert("modelSelection".to_owned(), selection);
            }
            draft.insert("mode".to_owned(), Json::String(inherited_mode));
            object.insert("draftOptions".to_owned(), Json::Object(draft));
        }
        let context_clone = context.clone();
        let updated = self
            .inner
            .repo
            .update_context(&auth.key, move |_| Some(context_clone))?;
        let context = updated.unwrap_or(context);
        Ok(self.status_reply(actor, &context, auth.locale))
    }

    async fn handle_reconnect(
        &self,
        message: &Json,
        actor: &Json,
        _locale: Locale,
    ) -> ServiceResult<Vec<Json>> {
        let auth = match self.authorize(message, "workspace").await? {
            Ok(auth) => auth,
            Err(reply) => return Ok(reply),
        };
        let workspace_path = actor_str(&auth.context, "workspacePath").unwrap_or_default();
        if actor_str(&auth.context, "workspaceIdentity").is_none() {
            return Ok(vec![self.create_outbound(
                actor,
                msg(auth.locale, "remoteReconnectLocal"),
                None,
                None,
            )]);
        }
        let text = match auth.locale {
            Locale::ZhCn => format!(
                "当前远端项目 {workspace_path} 未连接，但机器人无法访问远端重连服务。请先在 WitCode 打开该远端项目后重试。"
            ),
            Locale::EnUs => format!(
                "The remote project {workspace_path} is disconnected, but the bot cannot reach the remote reconnect service. Open the remote project in WitCode and try again."
            ),
        };
        Ok(vec![self.create_outbound(actor, &text, None, None)])
    }

    async fn handle_workspace_list(
        &self,
        message: &Json,
        actor: &Json,
        _locale: Locale,
    ) -> ServiceResult<Vec<Json>> {
        let auth = match self.authorize(message, "workspace").await? {
            Ok(auth) => auth,
            Err(reply) => return Ok(reply),
        };
        let refs = self.workspace_refs_for_context()?;
        let visible = self.filter_allowed_workspaces(&refs, &auth.bot);
        if visible.is_empty() {
            return Ok(vec![self.create_outbound(
                actor,
                msg(auth.locale, "workspaceMissing"),
                None,
                None,
            )]);
        }
        let current_label = visible
            .iter()
            .find(|item| actor_str(item, "id") == actor_str(&auth.context, "workspaceId"))
            .and_then(|item| actor_str(item, "label"))
            .unwrap_or_else(|| {
                let path = actor_str(&auth.context, "workspacePath").unwrap_or_default();
                get_workspace_label(&path)
            });
        let options: Vec<Json> = visible
            .iter()
            .map(|item| {
                let id = actor_str(item, "id").unwrap_or_default();
                let label = actor_str(item, "label").unwrap_or_else(|| id.clone());
                let mut option = Map::new();
                option.insert("id".to_owned(), Json::String(id));
                option.insert("label".to_owned(), Json::String(label));
                if let Some(workspace_path) = actor_str(item, "workspacePath") {
                    option.insert("workspacePath".to_owned(), Json::String(workspace_path));
                }
                if let Some(identity) = actor_str(item, "workspaceIdentity") {
                    option.insert("workspaceIdentity".to_owned(), Json::String(identity));
                }
                Json::Object(option)
            })
            .collect();
        let title = match auth.locale {
            Locale::ZhCn => format!("当前 workspace {current_label}\n选择 workspace"),
            Locale::EnUs => format!("Current workspace {current_label}\nSelect workspace"),
        };
        let selection = json!({
            "id": format!("workspace-{}", self.now()),
            "title": title,
            "currentId": actor_str(&auth.context, "workspaceId"),
            "action": "workspace.set",
            "options": options,
        });
        Ok(vec![self.create_selection_reply(
            actor,
            selection,
            auth.locale,
        )])
    }

    async fn handle_workspace_set(
        &self,
        message: &Json,
        actor: &Json,
        value: &str,
        _locale: Locale,
    ) -> ServiceResult<Vec<Json>> {
        let auth = match self.authorize(message, "workspace").await? {
            Ok(auth) => auth,
            Err(reply) => return Ok(reply),
        };
        let refs = self.workspace_refs_for_context()?;
        let visible = self.filter_allowed_workspaces(&refs, &auth.bot);
        let Some(workspace) = resolve_workspace_by_value(&visible, value) else {
            return Ok(vec![self.create_outbound(
                actor,
                msg(auth.locale, "workspaceMissing"),
                None,
                None,
            )]);
        };
        let allowed: Vec<String> = auth
            .bot
            .get("allowedWorkspaces")
            .and_then(Json::as_array)
            .map(|items| {
                items
                    .iter()
                    .filter_map(Json::as_str)
                    .map(ToOwned::to_owned)
                    .collect()
            })
            .unwrap_or_default();
        let workspace_id = actor_str(&workspace, "id").unwrap_or_default();
        if !is_workspace_allowed(&workspace_id, &allowed) {
            return Ok(vec![self.create_outbound(
                actor,
                msg(auth.locale, "workspaceOutOfScope"),
                None,
                None,
            )]);
        }
        let mut context = auth.context.clone();
        let inherited_selection = auth
            .bot
            .pointer("/currentOptions/modelSelection")
            .filter(|value| value.is_object())
            .cloned();
        if let Some(object) = context.as_object_mut() {
            for key in ["projectId", "hostId", "workspaceIdentity"] {
                if let Some(found) = actor_str(&workspace, key) {
                    object.insert(key.to_owned(), Json::String(found));
                } else {
                    object.remove(key);
                }
            }
            object.insert(
                "workspacePath".to_owned(),
                Json::String(actor_str(&workspace, "workspacePath").unwrap_or_default()),
            );
            object.insert("workspaceId".to_owned(), Json::String(workspace_id));
            object.insert("mode".to_owned(), Json::String("draft".to_owned()));
            object.insert("activeTaskId".to_owned(), Json::Null);
            object.remove("pendingPermissionOptions");
            object.remove("pendingElicitation");
            object.insert("updatedAt".to_owned(), json!(self.now()));
            let mut draft = Map::new();
            draft.insert("provider".to_owned(), Json::String("glm".to_owned()));
            if let Some(selection) = inherited_selection {
                draft.insert("modelSelection".to_owned(), selection);
            }
            draft.insert("mode".to_owned(), Json::String("default".to_owned()));
            object.insert("draftOptions".to_owned(), Json::Object(draft));
        }
        clear_pending_selection(self, actor);
        let context_clone = context.clone();
        let updated = self
            .inner
            .repo
            .update_context(&auth.key, move |_| Some(context_clone))?;
        let context = updated.unwrap_or(context);
        Ok(self.status_reply(actor, &context, auth.locale))
    }

    async fn handle_model_command(
        &self,
        message: &Json,
        actor: &Json,
        command: &BotCommand,
        _locale: Locale,
    ) -> ServiceResult<Vec<Json>> {
        let auth = match self.authorize(message, "model").await? {
            Ok(auth) => auth,
            Err(reply) => return Ok(reply),
        };
        let text = match command {
            BotCommand::ModelSet { .. } | BotCommand::ModelProviderSet { .. } => {
                msg(auth.locale, "modelMissing")
            }
            _ => msg(auth.locale, "modelProviderMissing"),
        };
        Ok(vec![self.create_outbound(actor, text, None, None)])
    }

    async fn handle_mode_list(
        &self,
        message: &Json,
        actor: &Json,
        _locale: Locale,
    ) -> ServiceResult<Vec<Json>> {
        let auth = match self.authorize(message, "mode").await? {
            Ok(auth) => auth,
            Err(reply) => return Ok(reply),
        };
        if !auth
            .context
            .get("group")
            .map(Json::is_object)
            .unwrap_or(false)
        {
            return Ok(vec![self.create_outbound(
                actor,
                msg(auth.locale, "modeLocked"),
                None,
                None,
            )]);
        }
        let current_mode = auth
            .context
            .pointer("/draftOptions/mode")
            .and_then(Json::as_str)
            .unwrap_or("default")
            .to_owned();
        let options = vec![
            json!({ "id": "default", "label": "default" }),
            json!({ "id": "plan", "label": "plan" }),
            json!({ "id": "yolo", "label": "yolo" }),
        ];
        let title = match auth.locale {
            Locale::ZhCn => format!("当前模式 {current_mode}\n选择模式"),
            Locale::EnUs => format!("Current mode {current_mode}\nSelect mode"),
        };
        let selection = json!({
            "id": format!("mode-{}", self.now()),
            "title": title,
            "currentId": current_mode,
            "action": "mode.set",
            "options": options,
        });
        Ok(vec![self.create_selection_reply(
            actor,
            selection,
            auth.locale,
        )])
    }

    async fn handle_mode_set(
        &self,
        message: &Json,
        actor: &Json,
        value: &str,
        _locale: Locale,
    ) -> ServiceResult<Vec<Json>> {
        let auth = match self.authorize(message, "mode").await? {
            Ok(auth) => auth,
            Err(reply) => return Ok(reply),
        };
        if !auth
            .context
            .get("group")
            .map(Json::is_object)
            .unwrap_or(false)
        {
            return Ok(vec![self.create_outbound(
                actor,
                msg(auth.locale, "modeLocked"),
                None,
                None,
            )]);
        }
        let normalized = value.trim().to_lowercase();
        let Some(mode_id) = ["default", "plan", "yolo"]
            .iter()
            .find(|candidate| **candidate == normalized)
            .copied()
            .or_else(|| {
                if normalized.contains("计划") {
                    Some("plan")
                } else if normalized.contains("默认") {
                    Some("default")
                } else {
                    None
                }
            })
        else {
            return Ok(vec![self.create_outbound(
                actor,
                msg(auth.locale, "modeMissing"),
                None,
                None,
            )]);
        };
        clear_pending_selection(self, actor);
        let mut context = auth.context.clone();
        if let Some(object) = context.as_object_mut() {
            object.insert("mode".to_owned(), Json::String("draft".to_owned()));
            object.insert("activeTaskId".to_owned(), Json::Null);
            object.insert("updatedAt".to_owned(), json!(self.now()));
            let mut draft = object
                .get("draftOptions")
                .and_then(Json::as_object)
                .cloned()
                .unwrap_or_default();
            draft
                .entry("provider".to_owned())
                .or_insert_with(|| Json::String("glm".to_owned()));
            draft.insert("mode".to_owned(), Json::String(mode_id.to_owned()));
            object.insert("draftOptions".to_owned(), Json::Object(draft));
        }
        let context_clone = context.clone();
        let updated = self
            .inner
            .repo
            .update_context(&auth.key, move |_| Some(context_clone))?;
        let context = updated.unwrap_or(context);
        Ok(self.status_reply(actor, &context, auth.locale))
    }

    async fn handle_thought_level(
        &self,
        message: &Json,
        actor: &Json,
        _locale: Locale,
    ) -> ServiceResult<Vec<Json>> {
        let auth = match self.authorize(message, "thoughtLevel").await? {
            Ok(auth) => auth,
            Err(reply) => return Ok(reply),
        };
        Ok(vec![self.create_outbound(
            actor,
            msg(auth.locale, "thoughtLevelMissing"),
            None,
            None,
        )])
    }

    async fn handle_task_list(
        &self,
        message: &Json,
        actor: &Json,
        _locale: Locale,
    ) -> ServiceResult<Vec<Json>> {
        let auth = match self.authorize(message, "task").await? {
            Ok(auth) => auth,
            Err(reply) => return Ok(reply),
        };
        let workspace_path = actor_str(&auth.context, "workspacePath").unwrap_or_default();
        let workspace_identity = actor_str(&auth.context, "workspaceIdentity");
        let tasks = match &self.inner.task_service {
            Some(provider) => {
                provider
                    .list_tasks(workspace_path.clone(), workspace_identity)
                    .await?
            }
            None => Vec::new(),
        };
        if tasks.is_empty() {
            return Ok(vec![self.create_outbound(
                actor,
                msg(auth.locale, "noHistoryTasks"),
                None,
                None,
            )]);
        }
        let current = actor_str(&auth.context, "activeTaskId");
        let options: Vec<Json> = tasks
            .iter()
            .filter_map(|task| {
                let task_id = actor_str(task, "taskId")?;
                let title = actor_str(task, "title").unwrap_or_else(|| task_id.clone());
                Some(json!({ "id": task_id, "label": title }))
            })
            .collect();
        if options.is_empty() {
            return Ok(vec![self.create_outbound(
                actor,
                msg(auth.locale, "noHistoryTasks"),
                None,
                None,
            )]);
        }
        let title = match auth.locale {
            Locale::ZhCn => format!(
                "当前任务 {}\n选择任务",
                current.clone().unwrap_or_else(|| "-".to_owned())
            ),
            Locale::EnUs => format!(
                "Current task {}\nSelect task",
                current.clone().unwrap_or_else(|| "-".to_owned())
            ),
        };
        let selection = json!({
            "id": format!("task-{}", self.now()),
            "title": title,
            "currentId": current,
            "action": "task.set",
            "options": options,
            "showCancel": true,
        });
        let marked = self.create_selection_reply(actor, selection, auth.locale);
        // Task selection is transient; keep it in pending selections.
        Ok(vec![marked])
    }

    async fn handle_task_set(
        &self,
        message: &Json,
        actor: &Json,
        value: &str,
        _locale: Locale,
    ) -> ServiceResult<Vec<Json>> {
        let auth = match self.authorize(message, "task").await? {
            Ok(auth) => auth,
            Err(reply) => return Ok(reply),
        };
        let workspace_path = actor_str(&auth.context, "workspacePath").unwrap_or_default();
        let workspace_identity = actor_str(&auth.context, "workspaceIdentity");
        let tasks = match &self.inner.task_service {
            Some(provider) => {
                provider
                    .list_tasks(workspace_path, workspace_identity)
                    .await?
            }
            None => Vec::new(),
        };
        let resolved = tasks.iter().find_map(|task| {
            let task_id = actor_str(task, "taskId")?;
            if task_id == value.trim() {
                let title = actor_str(task, "title").unwrap_or_else(|| task_id.clone());
                Some((task_id, title))
            } else {
                None
            }
        });
        let Some((task_id, title)) = resolved else {
            return Ok(vec![self.create_outbound(
                actor,
                msg(auth.locale, "taskMissing"),
                None,
                None,
            )]);
        };
        clear_pending_selection(self, actor);
        let mut context = auth.context.clone();
        if let Some(object) = context.as_object_mut() {
            object.insert("activeTaskId".to_owned(), Json::String(task_id));
            object.insert("mode".to_owned(), Json::String("task".to_owned()));
            object.insert("updatedAt".to_owned(), json!(self.now()));
        }
        let context_clone = context.clone();
        let updated = self
            .inner
            .repo
            .update_context(&auth.key, move |_| Some(context_clone))?;
        let context = updated.unwrap_or(context);
        let text = match auth.locale {
            Locale::ZhCn => format!("已切换到任务：{title}"),
            Locale::EnUs => format!("Switched to task: {title}"),
        };
        let _ = context;
        Ok(vec![self.create_outbound(actor, &text, None, None)])
    }

    async fn handle_reply_list(
        &self,
        message: &Json,
        actor: &Json,
        _locale: Locale,
    ) -> ServiceResult<Vec<Json>> {
        let auth = match self.authorize(message, "reply").await? {
            Ok(auth) => auth,
            Err(reply) => return Ok(reply),
        };
        let provider = actor_str(&auth.bot, "provider").unwrap_or_default();
        let current = crate::bots::types::normalize_reply_mode(
            &provider,
            auth.bot.get("replyMode").and_then(Json::as_str),
        );
        let options = reply_options(&provider, auth.locale);
        let current_label = options
            .iter()
            .find(|option| option.get("id").and_then(Json::as_str) == Some(current.as_str()))
            .and_then(|option| option.get("label").and_then(Json::as_str))
            .unwrap_or(&current)
            .to_owned();
        let title = match auth.locale {
            Locale::ZhCn => format!("当前第三方回复颗粒度 {current_label}\n选择第三方回复颗粒度"),
            Locale::EnUs => format!("Current reply detail {current_label}\nSelect reply detail"),
        };
        let selection = json!({
            "id": format!("reply-{}", self.now()),
            "title": title,
            "currentId": current,
            "action": "reply.set",
            "options": options,
        });
        Ok(vec![self.create_selection_reply(
            actor,
            selection,
            auth.locale,
        )])
    }

    async fn handle_reply_set(
        &self,
        message: &Json,
        actor: &Json,
        value: &str,
        _locale: Locale,
    ) -> ServiceResult<Vec<Json>> {
        let auth = match self.authorize(message, "reply").await? {
            Ok(auth) => auth,
            Err(reply) => return Ok(reply),
        };
        let provider = actor_str(&auth.bot, "provider").unwrap_or_default();
        let options = reply_options(&provider, auth.locale);
        let lowered = value.trim().to_lowercase();
        let resolved = options.iter().find_map(|option| {
            let id = option.get("id").and_then(Json::as_str)?.to_owned();
            let label = option
                .get("label")
                .and_then(Json::as_str)
                .unwrap_or("")
                .to_lowercase();
            if id.to_lowercase() == lowered || label == lowered {
                Some(id)
            } else {
                None
            }
        });
        let Some(reply_mode) = resolved else {
            return Ok(vec![self.create_outbound(
                actor,
                msg(auth.locale, "replyMissing"),
                None,
                None,
            )]);
        };
        clear_pending_selection(self, actor);
        let params = json!({
            "bot": {
                // Preserve existing fields by merging below.
            }
        });
        let _ = params;
        let mut bot = auth.bot.clone();
        if let Some(object) = bot.as_object_mut() {
            object.insert("replyMode".to_owned(), Json::String(reply_mode));
        }
        let saved = self.save_bot(&json!({ "bot": bot })).await?;
        let _ = saved;
        Ok(self.status_reply(actor, &auth.context, auth.locale))
    }

    async fn handle_stop(
        &self,
        message: &Json,
        actor: &Json,
        _locale: Locale,
    ) -> ServiceResult<Vec<Json>> {
        let auth = match self.authorize(message, "stop").await? {
            Ok(auth) => auth,
            Err(reply) => return Ok(reply),
        };
        let Some(task_id) = actor_str(&auth.context, "activeTaskId") else {
            return Ok(vec![self.create_outbound(
                actor,
                if auth.locale == Locale::EnUs {
                    "There is no active task."
                } else {
                    "当前没有 active task。"
                },
                None,
                None,
            )]);
        };
        let workspace_path = actor_str(&auth.context, "workspacePath").unwrap_or_default();
        let workspace_identity = actor_str(&auth.context, "workspaceIdentity");
        match &self.inner.task_service {
            Some(provider) => {
                provider
                    .stop_task(task_id, workspace_path, workspace_identity)
                    .await?;
                Ok(vec![self.create_outbound(
                    actor,
                    msg(auth.locale, "stopSubmitted"),
                    None,
                    None,
                )])
            }
            None => Ok(vec![self.create_outbound(
                actor,
                &msg_task_unavailable(auth.locale),
                None,
                None,
            )]),
        }
    }

    async fn handle_permission_respond(
        &self,
        message: &Json,
        actor: &Json,
        value: &str,
        _locale: Locale,
    ) -> ServiceResult<Vec<Json>> {
        let auth = match self.authorize(message, "message").await? {
            Ok(auth) => auth,
            Err(reply) => return Ok(reply),
        };
        let options = auth
            .context
            .get("pendingPermissionOptions")
            .and_then(Json::as_array)
            .cloned()
            .unwrap_or_default();
        if options.is_empty() || actor_str(&auth.context, "activeTaskId").is_none() {
            return Ok(vec![self.create_outbound(
                actor,
                msg(auth.locale, "permissionExpired"),
                None,
                None,
            )]);
        }
        let index = value
            .trim()
            .parse::<usize>()
            .ok()
            .and_then(|index| index.checked_sub(1));
        let Some(option) = index.and_then(|index| options.get(index)) else {
            return Ok(vec![self.create_outbound(
                actor,
                msg(auth.locale, "permissionExpired"),
                None,
                None,
            )]);
        };
        if option
            .get("handledAt")
            .map(|value| !value.is_null())
            .unwrap_or(false)
        {
            return Ok(vec![self.create_outbound(
                actor,
                msg(auth.locale, "permissionHandled"),
                None,
                None,
            )]);
        }
        let Some(provider) = &self.inner.task_service else {
            return Ok(vec![self.create_outbound(
                actor,
                &msg_task_unavailable(auth.locale),
                None,
                None,
            )]);
        };
        let task_id = actor_str(&auth.context, "activeTaskId").unwrap_or_default();
        let request_id = actor_str(option, "requestId").unwrap_or_default();
        let option_id = actor_str(option, "optionId").unwrap_or_default();
        let response = option.get("response").cloned().unwrap_or(Json::Null);
        let submitted = provider
            .respond_permission(task_id, request_id.clone(), option_id, response)
            .await?;
        if !submitted {
            return Ok(vec![self.create_outbound(
                actor,
                msg(auth.locale, "permissionHandled"),
                None,
                None,
            )]);
        }
        let mut context = auth.context.clone();
        if let Some(list) = context
            .get_mut("pendingPermissionOptions")
            .and_then(Json::as_array_mut)
        {
            for item in list.iter_mut() {
                if actor_str(item, "requestId").as_deref() == Some(request_id.as_str()) {
                    if let Some(object) = item.as_object_mut() {
                        object.insert("handledAt".to_owned(), json!(self.now()));
                    }
                }
            }
        }
        self.inner
            .repo
            .update_context(&auth.key, move |_| Some(context))?;
        let text = if actor_str(option, "command").as_deref() == Some("deny") {
            match auth.locale {
                Locale::ZhCn => "已拒绝权限请求。",
                Locale::EnUs => "Permission request denied.",
            }
        } else {
            match auth.locale {
                Locale::ZhCn => "已提交权限响应。",
                Locale::EnUs => "Permission response submitted.",
            }
        };
        Ok(vec![self.create_outbound(actor, text, None, None)])
    }

    async fn handle_approve_or_deny(
        &self,
        message: &Json,
        actor: &Json,
        request_id: &str,
        option_id: Option<&str>,
        _locale: Locale,
    ) -> ServiceResult<Vec<Json>> {
        let auth = match self.authorize(message, "approve").await? {
            Ok(auth) => auth,
            Err(reply) => return Ok(reply),
        };
        if actor_str(&auth.context, "activeTaskId").is_none() {
            return Ok(vec![self.create_outbound(
                actor,
                match auth.locale {
                    Locale::ZhCn => "当前没有 active task。",
                    Locale::EnUs => "There is no active task.",
                },
                None,
                None,
            )]);
        }
        let options = auth
            .context
            .get("pendingPermissionOptions")
            .and_then(Json::as_array)
            .cloned()
            .unwrap_or_default();
        let pending = options.iter().find(|option| {
            if actor_str(option, "requestId").as_deref() != Some(request_id) {
                return false;
            }
            match option_id {
                Some(id) => actor_str(option, "optionId").as_deref() == Some(id),
                None => actor_str(option, "command").as_deref() == Some("deny"),
            }
        });
        let Some(pending_option) = pending else {
            return Ok(vec![self.create_outbound(
                actor,
                msg(auth.locale, "permissionHandled"),
                None,
                None,
            )]);
        };
        let Some(provider) = &self.inner.task_service else {
            return Ok(vec![self.create_outbound(
                actor,
                &msg_task_unavailable(auth.locale),
                None,
                None,
            )]);
        };
        let task_id = actor_str(&auth.context, "activeTaskId").unwrap_or_default();
        let selected_option_id = option_id
            .map(ToOwned::to_owned)
            .unwrap_or_else(|| "deny".to_owned());
        let response = match option_id {
            Some(_) => pending_option
                .get("response")
                .cloned()
                .unwrap_or(Json::Null),
            None => json!({ "decision": "deny", "reason": "Denied by bot command" }),
        };
        let submitted = provider
            .respond_permission(task_id, request_id.to_owned(), selected_option_id, response)
            .await?;
        if !submitted {
            return Ok(vec![self.create_outbound(
                actor,
                msg(auth.locale, "permissionHandled"),
                None,
                None,
            )]);
        }
        let text = if option_id.is_some() {
            match auth.locale {
                Locale::ZhCn => "已提交权限响应。",
                Locale::EnUs => "Permission response submitted.",
            }
        } else {
            match auth.locale {
                Locale::ZhCn => "已拒绝权限请求。",
                Locale::EnUs => "Permission request denied.",
            }
        };
        Ok(vec![self.create_outbound(actor, text, None, None)])
    }

    async fn handle_elicitation_command(
        &self,
        message: &Json,
        actor: &Json,
        command: &BotCommand,
        _locale: Locale,
    ) -> ServiceResult<Vec<Json>> {
        let auth = match self.authorize(message, "message").await? {
            Ok(auth) => auth,
            Err(reply) => return Ok(reply),
        };
        let pending = auth
            .context
            .get("pendingElicitation")
            .filter(|value| value.is_object())
            .cloned();
        let Some(pending) = pending else {
            return Ok(vec![self.create_outbound(
                actor,
                msg(auth.locale, "elicitationExpired"),
                None,
                None,
            )]);
        };
        if let BotCommand::ElicitationSubmit = command {
            if actor_str(actor, "provider").as_deref() != Some("weixin") {
                return Ok(vec![self.create_outbound(
                    actor,
                    msg(auth.locale, "elicitationExpired"),
                    None,
                    None,
                )]);
            }
        }
        let Some(provider) = &self.inner.task_service else {
            return Ok(vec![self.create_outbound(
                actor,
                &msg_task_unavailable(auth.locale),
                None,
                None,
            )]);
        };
        let task_id = actor_str(&auth.context, "activeTaskId").unwrap_or_default();
        let request_id = actor_str(&pending, "requestId").unwrap_or_default();
        let action = if matches!(command, BotCommand::ElicitationSubmit) {
            "accept".to_owned()
        } else {
            let value = match command {
                BotCommand::ElicitationRespond { value } => value.as_str(),
                _ => "",
            };
            let mut parts = value.split_whitespace();
            let first = parts.next().unwrap_or("");
            if first == "cancel" || first == "decline" {
                first.to_owned()
            } else {
                "accept".to_owned()
            }
        };
        let content = match command {
            BotCommand::ElicitationRespond { value } => {
                let mut parts = value.split_whitespace();
                let first = parts.next().unwrap_or("");
                let rest: Vec<&str> = parts.collect();
                if !rest.is_empty() {
                    Some(json!({ "answer": rest.join(" ") }))
                } else if first == "cancel" || first == "decline" {
                    None
                } else {
                    Some(json!({ "answer": first }))
                }
            }
            _ => None,
        };
        let submitted = provider
            .submit_elicitation(task_id, request_id, action, content)
            .await?;
        if submitted {
            let mut context = auth.context.clone();
            if let Some(object) = context.as_object_mut() {
                object.remove("pendingElicitation");
            }
            self.inner
                .repo
                .update_context(&auth.key, move |_| Some(context))?;
        }
        let text = match auth.locale {
            Locale::ZhCn => "已提交问答响应。",
            Locale::EnUs => "Question response submitted.",
        };
        Ok(vec![self.create_outbound(actor, text, None, None)])
    }

    async fn handle_structured_elicitation_response(
        &self,
        message: &Json,
        actor: &Json,
        locale: Locale,
        response: &Json,
    ) -> ServiceResult<Vec<Json>> {
        let auth = match self.authorize(message, "message").await? {
            Ok(auth) => auth,
            Err(reply) => return Ok(reply),
        };
        let pending = auth
            .context
            .get("pendingElicitation")
            .filter(|value| value.is_object())
            .cloned();
        let Some(pending) = pending else {
            return Ok(vec![self.create_outbound(
                actor,
                msg(locale, "elicitationExpired"),
                None,
                None,
            )]);
        };
        let request_id = actor_str(&pending, "requestId").unwrap_or_default();
        let response_request_id = actor_str(response, "requestId").unwrap_or_default();
        if request_id != response_request_id {
            return Ok(vec![self.create_outbound(
                actor,
                msg(locale, "elicitationExpired"),
                None,
                None,
            )]);
        }
        let Some(provider) = &self.inner.task_service else {
            return Ok(vec![self.create_outbound(
                actor,
                &msg_task_unavailable(locale),
                None,
                None,
            )]);
        };
        let task_id = actor_str(&auth.context, "activeTaskId").unwrap_or_default();
        let action = actor_str(response, "action").unwrap_or_default();
        let content = response.get("content").cloned();
        let submitted = provider
            .submit_elicitation(task_id, request_id, action, content)
            .await?;
        if submitted {
            let mut context = auth.context.clone();
            if let Some(object) = context.as_object_mut() {
                object.remove("pendingElicitation");
            }
            self.inner
                .repo
                .update_context(&auth.key, move |_| Some(context))?;
        }
        let text = match locale {
            Locale::ZhCn => "已提交问答响应。",
            Locale::EnUs => "Question response submitted.",
        };
        Ok(vec![self.create_outbound(actor, text, None, None)])
    }

    async fn handle_free_message(
        &self,
        message: &Json,
        actor: &Json,
        _locale: Locale,
    ) -> ServiceResult<Vec<Json>> {
        let auth = match self.authorize(message, "message").await? {
            Ok(auth) => auth,
            Err(reply) => return Ok(reply),
        };
        if let Some(handler) = &self.inner.prompt_handler {
            let messages = handler
                .handle_prompt(auth.bot.clone(), message.clone(), auth.context.clone())
                .await?;
            let outbound: Vec<Json> = messages
                .into_iter()
                .map(|outbound| {
                    if outbound.get("providerUserId").is_some() {
                        outbound
                    } else {
                        let text = outbound.get("text").and_then(Json::as_str).unwrap_or("");
                        self.create_outbound(actor, text, outbound.get("selection").cloned(), None)
                    }
                })
                .collect();
            return Ok(outbound);
        }
        Ok(vec![self.create_outbound(
            actor,
            &msg_task_unavailable(auth.locale),
            None,
            None,
        )])
    }

    async fn handle_group_history(
        &self,
        message: &Json,
        actor: &Json,
        enabled: Option<bool>,
        _locale: Locale,
    ) -> ServiceResult<Vec<Json>> {
        let auth = match self.authorize(message, "workspace").await? {
            Ok(auth) => auth,
            Err(reply) => return Ok(reply),
        };
        if !auth
            .context
            .get("group")
            .map(Json::is_object)
            .unwrap_or(false)
        {
            return Ok(vec![self.create_outbound(
                actor,
                match auth.locale {
                    Locale::EnUs => "Topic history is configured in a group.",
                    Locale::ZhCn => "请在群里配置话题历史读取。",
                },
                None,
                None,
            )]);
        }
        let bot_id = actor_str(&auth.bot, "id").unwrap_or_default();
        let chat_id = actor_str(actor, "chatId").unwrap_or_default();
        let key = get_bot_conversation_key(&bot_id, "group", Some(&chat_id), None, Some(None))
            .map_err(ServiceError::new)?;
        let actor_id = actor_str(actor, "providerUserId");
        let _guard = self.inner.state_write_lock.lock().await;
        let state = self.read_state()?;
        let parent = state
            .get("bots")
            .and_then(Json::as_object)
            .and_then(|bots| bots.get(&key))
            .cloned();
        let Some(mut parent) = parent else {
            return Err(ServiceError::new("Group authorization changed"));
        };
        let group = parent.get("group").cloned().unwrap_or(Json::Null);
        if group.get("enabled").and_then(Json::as_bool) != Some(true)
            || actor_str(&group, "ownerId") != actor_id
        {
            return Err(ServiceError::new("Group authorization changed"));
        }
        if let Some(enabled) = enabled {
            if let Some(group_object) = parent.get_mut("group").and_then(Json::as_object_mut) {
                group_object.insert("historyEnabled".to_owned(), Json::Bool(enabled));
            }
            self.inner
                .repo
                .update_context(&key, move |_| Some(parent))?;
        }
        let active = enabled
            .unwrap_or_else(|| group.get("historyEnabled").and_then(Json::as_bool) != Some(false));
        let text = match auth.locale {
            Locale::EnUs => {
                if active {
                    "Topic history enabled. The next topic input reconciles discussion history."
                } else {
                    "Topic history is off. Topic input is paused."
                }
            }
            Locale::ZhCn => {
                if active {
                    "已开启话题历史读取。下次话题输入会补齐讨论历史。"
                } else {
                    "话题历史读取已关闭，话题输入已暂停。"
                }
            }
        };
        Ok(vec![self.create_outbound(actor, text, None, None)])
    }

    async fn handle_topic_leave(
        &self,
        message: &Json,
        actor: &Json,
        _locale: Locale,
    ) -> ServiceResult<Vec<Json>> {
        let auth = match self.authorize(message, "workspace").await? {
            Ok(auth) => auth,
            Err(reply) => return Ok(reply),
        };
        let has_thread = auth
            .context
            .pointer("/group/threadId")
            .and_then(Json::as_str)
            .is_some();
        if !has_thread {
            return Ok(vec![self.create_outbound(
                actor,
                match auth.locale {
                    Locale::EnUs => "Use /leave inside a topic.",
                    Locale::ZhCn => "请在话题中使用 /leave。",
                },
                None,
                None,
            )]);
        }
        let mut context = auth.context.clone();
        if let Some(group) = context.get_mut("group").and_then(Json::as_object_mut) {
            group.insert("topicActive".to_owned(), Json::Bool(false));
        }
        self.inner
            .repo
            .update_context(&auth.key, move |_| Some(context))?;
        let text = match auth.locale {
            Locale::EnUs => "Left this topic. Mention me to resume the same task.",
            Locale::ZhCn => "已退出话题。再次 @我可继续原任务。",
        };
        Ok(vec![self.create_outbound(actor, text, None, None)])
    }

    async fn cancel_group_input(
        &self,
        message: &Json,
        actor: &Json,
        command_id: &str,
        locale: Locale,
    ) -> ServiceResult<Vec<Json>> {
        let auth = match self.authorize(message, "message").await? {
            Ok(auth) => auth,
            Err(reply) => return Ok(reply),
        };
        let _guard = self.inner.state_write_lock.lock().await;
        let state = self.read_state()?;
        let key = auth.key.clone();
        let Some(mut context) = state
            .get("bots")
            .and_then(Json::as_object)
            .and_then(|bots| bots.get(&key))
            .cloned()
        else {
            return Ok(vec![self.create_outbound(
                actor,
                "未知命令：**/queue-cancel**",
                None,
                None,
            )]);
        };
        let found = context
            .pointer(&format!("/group/inputs/{command_id}"))
            .map(Json::is_object)
            .unwrap_or(false);
        if !found {
            let text = match locale {
                Locale::EnUs => "Queued input was not found.",
                Locale::ZhCn => "未找到排队输入。",
            };
            return Ok(vec![self.create_outbound(actor, text, None, None)]);
        }
        if let Some(group) = context.get_mut("group").and_then(Json::as_object_mut) {
            if let Some(inputs) = group.get_mut("inputs").and_then(Json::as_object_mut) {
                if let Some(input) = inputs.get_mut(command_id).and_then(Json::as_object_mut) {
                    let progress = input
                        .entry("progress".to_owned())
                        .or_insert_with(|| json!({}));
                    if let Some(progress) = progress.as_object_mut() {
                        progress.insert("status".to_owned(), Json::String("cancelled".to_owned()));
                    }
                }
            }
        }
        self.inner
            .repo
            .update_context(&key, move |_| Some(context))?;
        let text = match locale {
            Locale::EnUs => "Queued input cancelled.",
            Locale::ZhCn => "已取消排队输入。",
        };
        Ok(vec![self.create_outbound(actor, text, None, None)])
    }

    async fn handle_selection_cancel(
        &self,
        message: &Json,
        actor: &Json,
        locale: Locale,
    ) -> ServiceResult<Vec<Json>> {
        let actor_key = actor_context_key(actor);
        let pending_selection = self
            .inner
            .pending_selections
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .get(&actor_key)
            .cloned();
        if actor_str(actor, "chatType").as_deref() == Some("group") {
            let auth = match self.authorize(message, "message").await? {
                Ok(auth) => auth,
                Err(reply) => return Ok(reply),
            };
            clear_pending_selection(self, actor);
            return Ok(self.status_reply(actor, &auth.context, auth.locale));
        }
        if pending_selection
            .as_ref()
            .and_then(|selection| selection.get("action"))
            .and_then(Json::as_str)
            == Some("elicitation.respond")
        {
            let auth = match self.authorize(message, "message").await? {
                Ok(auth) => auth,
                Err(reply) => return Ok(reply),
            };
            clear_pending_selection(self, actor);
            if auth
                .context
                .get("pendingElicitation")
                .map(|value| !value.is_null())
                .unwrap_or(false)
            {
                let provider = self.inner.task_service.as_ref();
                if let Some(provider) = provider {
                    let task_id = actor_str(&auth.context, "activeTaskId").unwrap_or_default();
                    let request_id = auth
                        .context
                        .pointer("/pendingElicitation/requestId")
                        .and_then(Json::as_str)
                        .unwrap_or("")
                        .to_owned();
                    let _ = provider
                        .submit_elicitation(task_id, request_id, "cancel".to_owned(), None)
                        .await;
                    return Ok(vec![self.create_outbound(
                        actor,
                        match auth.locale {
                            Locale::ZhCn => "已取消问答请求。",
                            Locale::EnUs => "Question request cancelled.",
                        },
                        None,
                        None,
                    )]);
                }
                return Ok(vec![self.create_outbound(
                    actor,
                    &msg_task_unavailable(auth.locale),
                    None,
                    None,
                )]);
            }
            return Ok(vec![self.create_outbound(
                actor,
                msg(auth.locale, "elicitationExpired"),
                None,
                None,
            )]);
        }
        if pending_selection.is_none() {
            let auth = match self.authorize(message, "message").await? {
                Ok(auth) => auth,
                Err(reply) => return Ok(reply),
            };
            if auth
                .context
                .get("pendingElicitation")
                .map(|value| !value.is_null())
                .unwrap_or(false)
            {
                if let Some(provider) = &self.inner.task_service {
                    let task_id = actor_str(&auth.context, "activeTaskId").unwrap_or_default();
                    let request_id = auth
                        .context
                        .pointer("/pendingElicitation/requestId")
                        .and_then(Json::as_str)
                        .unwrap_or("")
                        .to_owned();
                    let _ = provider
                        .submit_elicitation(task_id, request_id, "cancel".to_owned(), None)
                        .await;
                    return Ok(vec![self.create_outbound(
                        actor,
                        match auth.locale {
                            Locale::ZhCn => "已取消问答请求。",
                            Locale::EnUs => "Question request cancelled.",
                        },
                        None,
                        None,
                    )]);
                }
            }
            let command = if actor_str(actor, "provider").as_deref() == Some("weixin") {
                "cancel"
            } else {
                "0"
            };
            let text = match locale {
                Locale::ZhCn => format!("未知命令：**/{command}**"),
                Locale::EnUs => format!("Unknown command: **/{command}**"),
            };
            return Ok(vec![self.create_outbound(actor, &text, None, None)]);
        }
        clear_pending_selection(self, actor);
        let auth = match self.authorize(message, "message").await? {
            Ok(auth) => auth,
            Err(reply) => return Ok(reply),
        };
        Ok(self.status_reply(actor, &auth.context, auth.locale))
    }

    // -----------------------------------------------------------------------
    // Provider callbacks
    // -----------------------------------------------------------------------

    pub async fn handle_provider_callback_response(
        &self,
        provider: &str,
        payload: &Json,
    ) -> ServiceResult<Json> {
        if !SUPPORTED_BOT_PROVIDERS.contains(&provider) {
            return Ok(json!({ "ok": false, "replies": [], "status": 400 }));
        }
        let credentials = self.credentials()?;
        let locale = Locale::ZhCn;
        let config = self.inner.repo.read_config()?;
        let callback_bot = find_callback_bot(&config, provider, payload);
        if let Some(callback_bot) = &callback_bot {
            if is_feishu_provider(provider) && actor_str(callback_bot, "webhookSecretRef").is_some()
            {
                let expected_token = credentials.load(
                    actor_str(callback_bot, "webhookSecretRef")
                        .unwrap_or_default()
                        .as_str(),
                )?;
                let header = payload.get("header").filter(|value| value.is_object());
                let inbound_token = payload
                    .get("token")
                    .and_then(Json::as_str)
                    .map(|value| value.trim().to_owned())
                    .or_else(|| {
                        header
                            .and_then(|header| header.get("token"))
                            .and_then(Json::as_str)
                            .map(|value| value.trim().to_owned())
                    });
                let expected_ok = expected_token
                    .as_deref()
                    .map(str::trim)
                    .filter(|value| !value.is_empty());
                if expected_ok.is_none() || expected_ok != inbound_token.as_deref() {
                    return Ok(json!({
                        "ok": false,
                        "replies": [],
                        "status": 401,
                        "responseBody": { "error": msg(locale, "webhookSecretInvalid") },
                    }));
                }
            }
        }
        let mut material_payload = payload.clone();
        if let Some(callback_bot) = &callback_bot {
            if is_feishu_provider(provider) && payload.is_object() {
                let event = payload
                    .get("event")
                    .filter(|value| value.is_object())
                    .unwrap_or(payload);
                let native = event.get("message").cloned().unwrap_or(Json::Null);
                let chat_id = actor_str(&native, "chat_id");
                let thread_id = actor_str(&native, "thread_id");
                let topic = match (chat_id, thread_id) {
                    (Some(chat_id), Some(thread_id)) => {
                        let state = self.read_state()?;
                        get_bot_conversation_key(
                            actor_str(callback_bot, "id").unwrap_or_default().as_str(),
                            "group",
                            Some(&chat_id),
                            Some(&thread_id),
                            None,
                        )
                        .ok()
                        .and_then(|key| {
                            state
                                .get("bots")
                                .and_then(Json::as_object)
                                .and_then(|bots| bots.get(&key))
                                .cloned()
                        })
                    }
                    _ => None,
                };
                let has_accepted = topic
                    .as_ref()
                    .and_then(|topic| topic.pointer("/group/inputs"))
                    .and_then(Json::as_object)
                    .map(|inputs| {
                        inputs.values().any(|input| {
                            actor_str(input, "admission").as_deref() == Some("accepted")
                        })
                    })
                    .unwrap_or(false);
                if let Some(object) = material_payload.as_object_mut() {
                    object.insert(
                        "witcodeTopicHasAcceptedInput".to_owned(),
                        Json::Bool(has_accepted),
                    );
                }
            }
        }
        let mut prepared_payload = material_payload.clone();
        if let Some(callback_bot) = &callback_bot {
            if is_feishu_provider(provider) && payload.is_object() {
                let event = payload
                    .get("event")
                    .filter(|value| value.is_object())
                    .unwrap_or(payload);
                let message = event.get("message").cloned().unwrap_or(Json::Null);
                let chat_type = actor_str(&message, "chat_type");
                let needs_open_id = chat_type.as_deref() == Some("group")
                    && actor_str(payload, "witcodeBotOpenId").is_none()
                    && actor_str(payload, "witcodeProvider").is_none();
                if needs_open_id {
                    match feishu_provider::fetch_bot_open_id(
                        self.http_client()?,
                        &self.inner.endpoints,
                        credentials.as_ref(),
                        callback_bot,
                    )
                    .await
                    {
                        Ok(open_id) => {
                            if let Some(object) = prepared_payload.as_object_mut() {
                                object.insert("witcodeBotOpenId".to_owned(), Json::String(open_id));
                            }
                        }
                        Err(error) => {
                            return Ok(json!({
                                "ok": false,
                                "replies": [],
                                "status": 401,
                                "responseBody": { "error": error.message },
                            }));
                        }
                    }
                }
            }
        }
        if let Some(callback_bot) = &callback_bot {
            if is_feishu_provider(provider)
                && prepared_payload
                    .get("witcodeBotRemoved")
                    .and_then(Json::as_bool)
                    == Some(true)
            {
                let event = prepared_payload
                    .get("event")
                    .filter(|value| value.is_object())
                    .unwrap_or(&prepared_payload);
                let chat_id = actor_str(event, "chat_id")
                    .or_else(|| actor_str(event.get("message").unwrap_or(&Json::Null), "chat_id"));
                if let Some(chat_id) = chat_id {
                    let state = self.read_state()?;
                    let bot_id = actor_str(callback_bot, "id").unwrap_or_default();
                    let key = get_bot_conversation_key(
                        &bot_id,
                        "group",
                        Some(&chat_id),
                        None,
                        Some(None),
                    )
                    .map_err(ServiceError::new)?;
                    if let Some(mut context) = state
                        .get("bots")
                        .and_then(Json::as_object)
                        .and_then(|bots| bots.get(&key))
                        .cloned()
                    {
                        if context.get("group").map(Json::is_object).unwrap_or(false) {
                            if let Some(group) =
                                context.get_mut("group").and_then(Json::as_object_mut)
                            {
                                group.insert("enabled".to_owned(), Json::Bool(false));
                                group.insert(
                                    "authorizationId".to_owned(),
                                    Json::String(new_authorization_id()),
                                );
                                if let Some(inputs) =
                                    group.get_mut("inputs").and_then(Json::as_object_mut)
                                {
                                    for input in inputs.values_mut() {
                                        if let Some(progress) = input
                                            .as_object_mut()
                                            .and_then(|obj| obj.get_mut("progress"))
                                            .and_then(Json::as_object_mut)
                                        {
                                            progress.insert(
                                                "status".to_owned(),
                                                Json::String("cancelled".to_owned()),
                                            );
                                        }
                                    }
                                }
                            }
                            self.inner
                                .repo
                                .update_context(&key, move |_| Some(context))?;
                        }
                    }
                }
                return Ok(json!({ "ok": true, "replies": [] }));
            }
        }
        let mut parse_payload = prepared_payload.clone();
        if let Some(callback_bot) = &callback_bot {
            if is_feishu_provider(provider) && parse_payload.is_object() {
                let event = parse_payload
                    .get("event")
                    .filter(|value| value.is_object())
                    .cloned()
                    .unwrap_or_else(|| parse_payload.clone());
                let card_chat_id = event
                    .pointer("/context/open_chat_id")
                    .and_then(Json::as_str)
                    .or_else(|| event.pointer("/context/chat_id").and_then(Json::as_str))
                    .map(ToOwned::to_owned);
                if let Some(card_chat_id) = card_chat_id {
                    let state = self.read_state()?;
                    let bot_id = actor_str(callback_bot, "id").unwrap_or_default();
                    let group_key = get_bot_conversation_key(
                        &bot_id,
                        "group",
                        Some(&card_chat_id),
                        None,
                        Some(None),
                    )
                    .ok();
                    let has_group = group_key
                        .and_then(|key| {
                            state
                                .get("bots")
                                .and_then(Json::as_object)
                                .and_then(|bots| bots.get(&key))
                                .cloned()
                        })
                        .map(|context| context.get("group").map(Json::is_object).unwrap_or(false))
                        .unwrap_or(false);
                    if has_group {
                        if let Some(object) = parse_payload.as_object_mut() {
                            object.insert(
                                "witcodeChatType".to_owned(),
                                Json::String("group".to_owned()),
                            );
                        }
                    }
                }
            }
        }
        if is_feishu_provider(provider) {
            if let Some(object) = parse_payload.as_object_mut() {
                object.insert(
                    "witcodeProvider".to_owned(),
                    Json::String(provider.to_owned()),
                );
            }
        }
        let parsed = parse_callback(provider, &parse_payload);
        let mut replies: Vec<Json> = Vec::new();
        let mut had_business_failure = false;
        let inbound_secret = prepared_payload
            .get("webhookSecret")
            .and_then(Json::as_str)
            .map(ToOwned::to_owned);
        for inbound in parsed {
            let bot_id = actor_str(&inbound, "botId").unwrap_or_default();
            let bot = find_bot(&config, &bot_id).cloned();
            if let Some(bot) = &bot {
                let bot_provider = actor_str(bot, "provider").unwrap_or_default();
                if bot_provider == "webhook" && actor_str(bot, "webhookSecretRef").is_some() {
                    let expected = credentials.load(
                        actor_str(bot, "webhookSecretRef")
                            .unwrap_or_default()
                            .as_str(),
                    )?;
                    if let Some(expected) = expected.filter(|value| !value.is_empty()) {
                        if Some(&expected) != inbound_secret.as_ref() {
                            replies.push(self.create_outbound(
                                inbound.get("actor").unwrap_or(&Json::Null),
                                msg(locale, "webhookSecretInvalid"),
                                None,
                                None,
                            ));
                            continue;
                        }
                    }
                }
                if is_feishu_provider(&bot_provider) && actor_str(bot, "webhookSecretRef").is_some()
                {
                    let expected = credentials.load(
                        actor_str(bot, "webhookSecretRef")
                            .unwrap_or_default()
                            .as_str(),
                    )?;
                    if let Some(expected) = expected.filter(|value| !value.is_empty()) {
                        let payload_header = prepared_payload
                            .get("header")
                            .filter(|value| value.is_object());
                        let inbound_token = prepared_payload
                            .get("token")
                            .and_then(Json::as_str)
                            .or_else(|| {
                                payload_header
                                    .and_then(|header| header.get("token"))
                                    .and_then(Json::as_str)
                            });
                        if Some(expected.as_str()) != inbound_token {
                            replies.push(self.create_outbound(
                                inbound.get("actor").unwrap_or(&Json::Null),
                                msg(locale, "webhookSecretInvalid"),
                                None,
                                None,
                            ));
                            continue;
                        }
                    }
                }
            }
            let mut inbound_message = inbound;
            if let Some(bot) = &bot {
                let actor = inbound_message
                    .get("actor")
                    .cloned()
                    .unwrap_or_else(|| json!({}));
                let bot_provider = actor_str(bot, "provider").unwrap_or_default();
                if actor_str(&actor, "displayName").is_none() && is_feishu_provider(&bot_provider) {
                    if let Ok(Some(display_name)) = resolve_actor_display_name(
                        self.http_client()?,
                        &self.inner.endpoints,
                        credentials.as_ref(),
                        bot,
                        &actor,
                    )
                    .await
                    {
                        if !display_name.trim().is_empty() {
                            if let Some(actor_object) = inbound_message
                                .get_mut("actor")
                                .and_then(Json::as_object_mut)
                            {
                                actor_object.insert(
                                    "displayName".to_owned(),
                                    Json::String(display_name.trim().to_owned()),
                                );
                            }
                        }
                    }
                }
            }
            let dedupe_key = build_inbound_delivery_key(&inbound_message);
            if let Some(key) = &dedupe_key {
                if !self.mark_inbound_delivery(key) {
                    continue;
                }
            }
            let mentioned =
                inbound_message.get("mentionedBot").and_then(Json::as_bool) == Some(true);
            if let Some(actor_object) = inbound_message
                .get_mut("actor")
                .and_then(Json::as_object_mut)
            {
                actor_object.insert("mentionedBot".to_owned(), Json::Bool(mentioned));
            }
            let actor = inbound_message
                .get("actor")
                .cloned()
                .unwrap_or_else(|| json!({}));
            let mut inbound_failed = false;
            let outbound = match self.handle_inbound_message(&inbound_message).await {
                Ok(outbound) => outbound,
                Err(error) => {
                    if let Some(key) = &dedupe_key {
                        self.release_inbound_delivery(key);
                    }
                    had_business_failure = true;
                    inbound_failed = true;
                    let text = format!("处理机器人回调失败：{}", error.message);
                    let failed = vec![self.create_outbound(&actor, &text, None, None)];
                    if let Some(bot) = &bot {
                        for message in &failed {
                            let _ = send_outbound(
                                self.http_client()?,
                                &self.inner.endpoints,
                                credentials.as_ref(),
                                bot,
                                message,
                                None,
                            )
                            .await;
                        }
                    }
                    failed
                }
            };
            replies.extend(outbound.iter().cloned());
            if inbound_failed {
                continue;
            }
            if let Some(bot) = &bot {
                for message in &outbound {
                    if let Err(error) = send_outbound(
                        self.http_client()?,
                        &self.inner.endpoints,
                        credentials.as_ref(),
                        bot,
                        message,
                        None,
                    )
                    .await
                    {
                        if let Some(key) = &dedupe_key {
                            self.release_inbound_delivery(key);
                        }
                        return Err(error);
                    }
                }
            }
        }
        if had_business_failure {
            Ok(json!({ "ok": false, "replies": replies, "status": 503 }))
        } else {
            Ok(json!({ "ok": true, "replies": replies }))
        }
    }

    pub async fn handle_provider_callback(
        &self,
        provider: &str,
        payload: &Json,
    ) -> ServiceResult<Json> {
        let response = self
            .handle_provider_callback_response(provider, payload)
            .await?;
        Ok(response
            .get("replies")
            .cloned()
            .unwrap_or_else(|| json!([])))
    }

    fn mark_inbound_delivery(&self, key: &str) -> bool {
        let now = self.now();
        let mut map = self
            .inner
            .inbound_dedupe
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        map.retain(|_, at| now - *at < INBOUND_DEDUPE_TTL_MS);
        if map.contains_key(key) {
            return false;
        }
        map.insert(key.to_owned(), now);
        true
    }

    fn release_inbound_delivery(&self, key: &str) {
        self.inner
            .inbound_dedupe
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .remove(key);
    }

    // -----------------------------------------------------------------------
    // Group result delivery helpers
    // -----------------------------------------------------------------------

    fn build_delivery_outbound(&self, bot: &Json, context: &Json, delivery: &Json) -> Json {
        let group = context.get("group").cloned().unwrap_or(Json::Null);
        let mut message = Map::new();
        let provider = actor_str(bot, "provider").unwrap_or_default();
        message.insert(
            "botId".to_owned(),
            Json::String(actor_str(bot, "id").unwrap_or_default()),
        );
        message.insert("provider".to_owned(), Json::String(provider));
        message.insert(
            "providerUserId".to_owned(),
            Json::String(actor_str(&group, "chatId").unwrap_or_default()),
        );
        message.insert(
            "text".to_owned(),
            Json::String(actor_str(delivery, "text").unwrap_or_default()),
        );
        for key in [
            "contentParts",
            "replyToMessageId",
            "mentionedUserIds",
            "trace",
            "groupCard",
        ] {
            if let Some(value) = delivery.get(key).filter(|value| !value.is_null()) {
                message.insert(key.to_owned(), value.clone());
            }
        }
        if let Some(thread_id) = actor_str(&group, "threadId") {
            message.insert("threadId".to_owned(), Json::String(thread_id));
            if let Some(root) = delivery
                .get("rootMessageId")
                .and_then(Json::as_str)
                .map(ToOwned::to_owned)
                .or_else(|| actor_str(&group, "rootMessageId"))
            {
                message.insert("rootMessageId".to_owned(), Json::String(root));
            }
        }
        message.insert(
            "deliveryId".to_owned(),
            Json::String(actor_str(delivery, "id").unwrap_or_default()),
        );
        if let Some(task_id) = actor_str(context, "activeTaskId") {
            message.insert("groupTaskId".to_owned(), Json::String(task_id));
        }
        if let Some(source) = actor_str(delivery, "sourceCommandId") {
            message.insert("groupSourceCommandId".to_owned(), Json::String(source));
        }
        Json::Object(message)
    }

    async fn deliver_group_result(
        &self,
        bot: &Json,
        key: &str,
        delivery: &Json,
        retry: bool,
    ) -> ServiceResult<Json> {
        let delivery_id = actor_str(delivery, "id").unwrap_or_default();
        if delivery_id.is_empty() {
            return Err(ServiceError::new("Saved group result unavailable"));
        }
        let credentials = self.credentials()?;
        let mut saved_delivery = delivery.clone();
        {
            let _guard = self.inner.state_write_lock.lock().await;
            let state = self.read_state()?;
            let Some(context) = state
                .get("bots")
                .and_then(Json::as_object)
                .and_then(|bots| bots.get(key))
                .cloned()
            else {
                return Err(ServiceError::new(
                    "Saved group result cannot be reconciled in the current state",
                ));
            };
            let group = context.get("group").cloned().unwrap_or(Json::Null);
            let existing = group
                .get("deliveries")
                .and_then(Json::as_object)
                .and_then(|deliveries| deliveries.get(&delivery_id))
                .cloned();
            if let Some(existing) = existing {
                let status = actor_str(&existing, "status").unwrap_or_default();
                let in_flight = self
                    .inner
                    .in_flight_deliveries
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .contains(&delivery_id);
                if in_flight || (status != "failed" || !retry) {
                    return Ok(existing);
                }
                saved_delivery = existing;
            }
            let bot_id = actor_str(bot, "id").unwrap_or_default();
            let bot_enabled = bot.get("enabled").and_then(Json::as_bool) == Some(true);
            let group_enabled = group.get("enabled").and_then(Json::as_bool) == Some(true);
            let owner_matches = actor_str(&group, "ownerId") == actor_str(bot, "providerUserId");
            let authorization_matches = match actor_str(&saved_delivery, "authorizationId") {
                Some(delivery_auth) => {
                    actor_str(&group, "authorizationId").as_deref() == Some(delivery_auth.as_str())
                }
                None => true,
            };
            let task_matches = match actor_str(&saved_delivery, "taskId") {
                Some(task_id) => {
                    actor_str(&context, "activeTaskId").as_deref() == Some(task_id.as_str())
                }
                None => true,
            };
            if !bot_enabled
                || !group_enabled
                || !owner_matches
                || !authorization_matches
                || !task_matches
                || actor_str(&context, "botId").as_deref() != Some(bot_id.as_str())
                    && actor_str(&context, "botId").is_some()
            {
                let mut invalidated = saved_delivery.clone();
                if let Some(object) = invalidated.as_object_mut() {
                    object.insert("status".to_owned(), Json::String("invalidated".to_owned()));
                    object.insert("updatedAt".to_owned(), json!(self.now()));
                    object.remove("lastError");
                }
                let updated_context = set_delivery_in_context(&context, &delivery_id, &invalidated);
                self.inner
                    .repo
                    .update_context(key, move |_| Some(updated_context))?;
                return Ok(invalidated);
            }
            // Mark unknown before attempting the network call.
            let mut pending = saved_delivery.clone();
            if let Some(object) = pending.as_object_mut() {
                object.insert("status".to_owned(), Json::String("unknown".to_owned()));
                object.insert("updatedAt".to_owned(), json!(self.now()));
                object.remove("lastError");
            }
            let updated_context = set_delivery_in_context(&context, &delivery_id, &pending);
            self.inner
                .repo
                .update_context(key, move |_| Some(updated_context))?;
            saved_delivery = pending;
            self.inner
                .in_flight_deliveries
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .insert(delivery_id.clone());
        }
        // Network delivery with bounded retries for transient provider limits.
        let mut attempts = 0;
        let result: ServiceResult<Option<String>> = loop {
            let outbound = self.build_delivery_outbound(
                bot,
                &{
                    // Re-read the context for current thread/delivery metadata.
                    self.read_state()?
                        .get("bots")
                        .and_then(Json::as_object)
                        .and_then(|bots| bots.get(key))
                        .cloned()
                        .unwrap_or(Json::Null)
                },
                &saved_delivery,
            );
            let attempt_result = send_outbound(
                self.http_client()?,
                &self.inner.endpoints,
                credentials.as_ref(),
                bot,
                &outbound,
                Some(&delivery_id),
            )
            .await;
            attempts += 1;
            match attempt_result {
                Ok(value) => break Ok(value),
                Err(error) => {
                    let retryable = error.message.contains("429")
                        || error.message.contains("230020")
                        || error.message.contains("99991400");
                    if retryable && attempts < 3 {
                        let delay = (1000 * attempts as u64).clamp(250, 30_000);
                        tokio::time::sleep(Duration::from_millis(delay)).await;
                        continue;
                    }
                    break Err(error);
                }
            }
        };
        let _guard = self.inner.state_write_lock.lock().await;
        self.inner
            .in_flight_deliveries
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .remove(&delivery_id);
        let state = self.read_state()?;
        let Some(context) = state
            .get("bots")
            .and_then(Json::as_object)
            .and_then(|bots| bots.get(key))
            .cloned()
        else {
            return Ok(delivery.clone());
        };
        let mut final_delivery = saved_delivery.clone();
        match result {
            Ok(provider_message_id) => {
                if let Some(object) = final_delivery.as_object_mut() {
                    object.insert("status".to_owned(), Json::String("sent".to_owned()));
                    if let Some(message_id) = provider_message_id {
                        object.insert("providerMessageId".to_owned(), Json::String(message_id));
                    }
                    object.insert("updatedAt".to_owned(), json!(self.now()));
                    object.remove("lastError");
                }
            }
            Err(error) => {
                let rejected = error.kind.as_ref().and_then(|value| value.as_str())
                    == Some("deliveryRejected");
                if let Some(object) = final_delivery.as_object_mut() {
                    object.insert(
                        "status".to_owned(),
                        Json::String(if rejected { "failed" } else { "unknown" }.to_owned()),
                    );
                    object.insert("lastError".to_owned(), Json::String(error.message));
                    object.insert("updatedAt".to_owned(), json!(self.now()));
                }
            }
        }
        let updated_context = set_delivery_in_context(&context, &delivery_id, &final_delivery);
        self.inner
            .repo
            .update_context(key, move |_| Some(updated_context))?;
        Ok(final_delivery)
    }

    pub async fn reconcile_group_result(&self, params: &Json) -> ServiceResult<Json> {
        let bot_id = actor_str(params, "botId").unwrap_or_default();
        let chat_id = actor_str(params, "chatId").unwrap_or_default();
        let delivery_id = actor_str(params, "deliveryId").unwrap_or_default();
        let thread_id = actor_str(params, "threadId");
        let received = params
            .get("received")
            .and_then(Json::as_bool)
            .unwrap_or(false);
        let key =
            get_bot_conversation_key(&bot_id, "group", Some(&chat_id), thread_id.as_deref(), None)
                .map_err(ServiceError::new)?;
        let _guard = self.inner.state_write_lock.lock().await;
        let config = self.inner.repo.read_config()?;
        let bot = find_bot(&config, &bot_id).cloned();
        let state = self.read_state()?;
        let context = state
            .get("bots")
            .and_then(Json::as_object)
            .and_then(|bots| bots.get(&key))
            .cloned();
        let Some(context) = context else {
            return Err(ServiceError::new(
                "Saved group result cannot be reconciled in the current state",
            ));
        };
        let group = context.get("group").cloned().unwrap_or(Json::Null);
        let result = group
            .get("deliveries")
            .and_then(Json::as_object)
            .and_then(|deliveries| deliveries.get(&delivery_id))
            .cloned();
        let bot_ok = bot
            .as_ref()
            .map(|bot| {
                bot.get("enabled").and_then(Json::as_bool) == Some(true)
                    && actor_str(&group, "ownerId") == actor_str(bot, "providerUserId")
            })
            .unwrap_or(false);
        let in_flight = self
            .inner
            .in_flight_deliveries
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .contains(&delivery_id);
        let Some(result) = result else {
            return Err(ServiceError::new(
                "Saved group result cannot be reconciled in the current state",
            ));
        };
        if !bot_ok
            || group.get("enabled").and_then(Json::as_bool) != Some(true)
            || actor_str(&result, "taskId") != actor_str(&context, "activeTaskId")
            || actor_str(&result, "status").as_deref() != Some("unknown")
            || in_flight
        {
            return Err(ServiceError::new(
                "Saved group result cannot be reconciled in the current state",
            ));
        }
        let mut reconciled = result.clone();
        if let Some(object) = reconciled.as_object_mut() {
            object.insert(
                "status".to_owned(),
                Json::String(if received { "sent" } else { "failed" }.to_owned()),
            );
            object.insert("updatedAt".to_owned(), json!(self.now()));
            object.remove("lastError");
        }
        let updated_context = set_delivery_in_context(&context, &delivery_id, &reconciled);
        self.inner
            .repo
            .update_context(&key, move |_| Some(updated_context))?;
        Ok(reconciled)
    }

    pub async fn resend_group_result(&self, params: &Json) -> ServiceResult<Json> {
        let config = self.inner.repo.read_config()?;
        let bot_id = actor_str(params, "botId").unwrap_or_default();
        let chat_id = actor_str(params, "chatId").unwrap_or_default();
        let delivery_id = actor_str(params, "deliveryId").unwrap_or_default();
        let thread_id = actor_str(params, "threadId");
        let Some(bot) = find_bot(&config, &bot_id).cloned() else {
            return Err(ServiceError::new("Group bot unavailable"));
        };
        let provider = actor_str(&bot, "provider").unwrap_or_default();
        if !is_feishu_provider(&provider) {
            return Err(ServiceError::new("Group bot unavailable"));
        }
        let key =
            get_bot_conversation_key(&bot_id, "group", Some(&chat_id), thread_id.as_deref(), None)
                .map_err(ServiceError::new)?;
        let state = self.read_state()?;
        let result = state
            .get("bots")
            .and_then(Json::as_object)
            .and_then(|bots| bots.get(&key))
            .and_then(|context| context.pointer("/group/deliveries"))
            .and_then(Json::as_object)
            .and_then(|deliveries| deliveries.get(&delivery_id))
            .cloned();
        let Some(result) = result else {
            return Err(ServiceError::new("Saved group result unavailable"));
        };
        let delivered = self.deliver_group_result(&bot, &key, &result, true).await?;
        let latest = self.read_state()?;
        Ok(latest
            .get("bots")
            .and_then(Json::as_object)
            .and_then(|bots| bots.get(&key))
            .and_then(|context| context.pointer("/group/deliveries"))
            .and_then(Json::as_object)
            .and_then(|deliveries| deliveries.get(&delivery_id))
            .cloned()
            .unwrap_or(delivered))
    }

    pub async fn retry_private_delivery(&self, params: &Json) -> ServiceResult<()> {
        let bot_id = actor_str(params, "botId").unwrap_or_default();
        let delivery_id = actor_str(params, "deliveryId").unwrap_or_default();
        let config = self.inner.repo.read_config()?;
        let bot = find_bot(&config, &bot_id).cloned();
        let state = self.read_state()?;
        let context_key = bot_id.clone();
        let context = state
            .get("bots")
            .and_then(Json::as_object)
            .and_then(|bots| bots.get(&context_key))
            .cloned()
            .unwrap_or(Json::Null);
        let failed = self
            .inner
            .failed_private_deliveries
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .get(&bot_id)
            .cloned();
        let Some(failed) = failed else {
            return Err(ServiceError::new("Private delivery is no longer available"));
        };
        let provider = bot
            .as_ref()
            .and_then(|bot| actor_str(bot, "provider"))
            .unwrap_or_default();
        let recipient = if provider == "weixin" {
            actor_str(&context, "privateRecipientId")
        } else {
            bot.as_ref()
                .and_then(|bot| actor_str(bot, "providerUserId"))
        };
        let message_recipient = failed
            .message
            .get("providerUserId")
            .and_then(Json::as_str)
            .map(ToOwned::to_owned);
        let available = failed.id == delivery_id
            && !failed.sending
            && bot
                .as_ref()
                .map(|bot| bot.get("enabled").and_then(Json::as_bool) == Some(true))
                .unwrap_or(false)
            && actor_str(&context, "privateBindingId") == failed.binding_id
            && actor_str(&context, "activeTaskId").as_deref() == Some(failed.task_id.as_str())
            && recipient == message_recipient;
        if !available {
            return Err(ServiceError::new("Private delivery is no longer available"));
        }
        let Some(bot) = bot else {
            return Err(ServiceError::new("Private delivery is no longer available"));
        };
        {
            let mut map = self
                .inner
                .failed_private_deliveries
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if let Some(entry) = map.get_mut(&bot_id) {
                entry.sending = true;
            }
        }
        let credentials = self.credentials()?;
        let send_result = send_outbound(
            self.http_client()?,
            &self.inner.endpoints,
            credentials.as_ref(),
            &bot,
            &failed.message,
            None,
        )
        .await;
        let mut map = self
            .inner
            .failed_private_deliveries
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some(entry) = map.get_mut(&bot_id) {
            entry.sending = false;
            if send_result.is_ok() {
                map.remove(&bot_id);
            }
        }
        send_result.map(|_| ())
    }

    // -----------------------------------------------------------------------
    // Topic details, preparation retry and topic resources
    // -----------------------------------------------------------------------

    pub async fn get_topic_details(&self, params: &Json) -> ServiceResult<Json> {
        let state = self.read_state()?;
        let bot_id = actor_str(params, "botId").unwrap_or_default();
        let chat_id = actor_str(params, "chatId").unwrap_or_default();
        let thread_id = actor_str(params, "threadId");
        let task_id = actor_str(params, "taskId").unwrap_or_default();
        let workspace_path = actor_str(params, "workspacePath").unwrap_or_default();
        let workspace_identity = actor_str(params, "workspaceIdentity");
        let key =
            get_bot_conversation_key(&bot_id, "group", Some(&chat_id), thread_id.as_deref(), None)
                .map_err(ServiceError::new)?;
        let context = state
            .get("bots")
            .and_then(Json::as_object)
            .and_then(|bots| bots.get(&key))
            .cloned();
        let Some(context) = context else {
            return Err(ServiceError::new("Topic task scope mismatch"));
        };
        let group = context.get("group").cloned().unwrap_or(Json::Null);
        let workspace = group
            .get("taskWorkspaces")
            .and_then(Json::as_object)
            .and_then(|workspaces| workspaces.get(&task_id))
            .filter(|value| value.is_object())
            .cloned()
            .unwrap_or_else(|| context.clone());
        let task_ids = group
            .get("taskIds")
            .and_then(Json::as_array)
            .cloned()
            .unwrap_or_default();
        let has_task = task_ids
            .iter()
            .any(|value| value.as_str() == Some(task_id.as_str()));
        let context_workspace = get_workspace_key(
            actor_str(&context, "workspacePath")
                .unwrap_or_default()
                .as_str(),
            actor_str(&context, "workspaceIdentity").as_deref(),
        );
        let workspace_key = get_workspace_key(
            actor_str(&workspace, "workspacePath")
                .unwrap_or_default()
                .as_str(),
            actor_str(&workspace, "workspaceIdentity").as_deref(),
        );
        let request_workspace = get_workspace_key(&workspace_path, workspace_identity.as_deref());
        let _ = context_workspace;
        if !has_task || workspace_key != request_workspace {
            return Err(ServiceError::new("Topic task scope mismatch"));
        }
        let config = self.inner.repo.read_config()?;
        let bot_ok = find_bot(&config, &bot_id)
            .map(|bot| actor_str(bot, "providerUserId") == actor_str(&group, "ownerId"))
            .unwrap_or(false);
        if !bot_ok {
            return Err(ServiceError::new("Topic owner scope mismatch"));
        }
        let mut batches: Vec<Json> = Vec::new();
        if let Some(inputs) = group.get("inputs").and_then(Json::as_object) {
            for input in inputs.values() {
                if actor_str(input, "taskId").as_deref() != Some(task_id.as_str()) {
                    continue;
                }
                if actor_str(input, "admission").as_deref() != Some("accepted") {
                    continue;
                }
                if let Some(topic_context) = input
                    .pointer("/source/topicContext")
                    .filter(|value| value.is_object())
                {
                    batches.push(topic_context.clone());
                }
            }
        }
        let mut ids = HashSet::new();
        let mut has_gap = false;
        for batch in &batches {
            if batch.get("hasGap").and_then(Json::as_bool) == Some(true) {
                has_gap = true;
            }
            if let Some(messages) = batch.get("messages").and_then(Json::as_array) {
                for message in messages {
                    if let Some(id) = message.get("id") {
                        ids.insert(compact_json(id));
                    }
                }
            }
        }
        let parent_key = get_bot_conversation_key(&bot_id, "group", Some(&chat_id), None, None)
            .map_err(ServiceError::new)?;
        let history_enabled = state
            .get("bots")
            .and_then(Json::as_object)
            .and_then(|bots| bots.get(&parent_key))
            .and_then(|parent| parent.pointer("/group/historyEnabled"))
            .and_then(Json::as_bool)
            != Some(false);
        let summaries = match &self.inner.topic_summary_provider {
            Some(provider) => {
                provider
                    .read_summaries(task_id, workspace_path, workspace_identity)
                    .await?
            }
            None => Vec::new(),
        };
        Ok(json!({
            "messageCount": ids.len(),
            "hasGap": has_gap,
            "historyEnabled": history_enabled,
            "summaries": summaries,
        }))
    }

    pub async fn retry_topic_preparation(&self, params: &Json) -> ServiceResult<()> {
        let bot_id = actor_str(params, "botId").unwrap_or_default();
        let chat_id = actor_str(params, "chatId").unwrap_or_default();
        let thread_id = actor_str(params, "threadId");
        let message_id = actor_str(params, "messageId").unwrap_or_default();
        let task_id = actor_str(params, "taskId").unwrap_or_default();
        let workspace_path = actor_str(params, "workspacePath").unwrap_or_default();
        let workspace_identity = actor_str(params, "workspaceIdentity");
        let key =
            get_bot_conversation_key(&bot_id, "group", Some(&chat_id), thread_id.as_deref(), None)
                .map_err(ServiceError::new)?;
        let state = self.read_state()?;
        let context = state
            .get("bots")
            .and_then(Json::as_object)
            .and_then(|bots| bots.get(&key))
            .cloned();
        let config = self.inner.repo.read_config()?;
        let bot = find_bot(&config, &bot_id).cloned();
        let authorized = bot
            .as_ref()
            .map(|bot| {
                bot.get("enabled").and_then(Json::as_bool) == Some(true)
                    && actor_str(bot, "providerUserId").as_deref()
                        == context
                            .as_ref()
                            .and_then(|context| context.pointer("/group/ownerId"))
                            .and_then(Json::as_str)
            })
            .unwrap_or(false)
            && context
                .as_ref()
                .and_then(|context| context.pointer("/group/enabled"))
                .and_then(Json::as_bool)
                == Some(true);
        let Some(context) = context else {
            return Err(ServiceError::new(
                "Topic preparation target is no longer authorized",
            ));
        };
        if !authorized {
            return Err(ServiceError::new(
                "Topic preparation target is no longer authorized",
            ));
        }
        if actor_str(&context, "activeTaskId").as_deref() != Some(task_id.as_str()) {
            return Err(ServiceError::new("Topic preparation task changed"));
        }
        let context_workspace = get_workspace_key(
            actor_str(&context, "workspacePath")
                .unwrap_or_default()
                .as_str(),
            actor_str(&context, "workspaceIdentity").as_deref(),
        );
        let request_workspace = get_workspace_key(&workspace_path, workspace_identity.as_deref());
        if context_workspace != request_workspace {
            return Err(ServiceError::new("Topic preparation workspace changed"));
        }
        let latest = self.read_state()?;
        let latest_context = latest
            .get("bots")
            .and_then(Json::as_object)
            .and_then(|bots| bots.get(&key))
            .cloned()
            .unwrap_or(Json::Null);
        let already_submitted = latest_context
            .pointer("/group/inputs")
            .and_then(Json::as_object)
            .map(|inputs| {
                inputs.values().any(|input| {
                    actor_str(input, "messageId")
                        .or_else(|| {
                            input
                                .pointer("/source/messageId")
                                .and_then(Json::as_str)
                                .map(|text| text.to_owned())
                        })
                        .is_some()
                        && {
                            let direct = input.pointer("/source/messageId").and_then(Json::as_str)
                                == Some(message_id.as_str());
                            let nested = input
                                .pointer("/source/messages")
                                .and_then(Json::as_array)
                                .map(|messages| {
                                    messages.iter().any(|message| {
                                        actor_str(message, "messageId").as_deref()
                                            == Some(message_id.as_str())
                                    })
                                })
                                .unwrap_or(false);
                            direct || nested
                        }
                })
            })
            .unwrap_or(false);
        if already_submitted {
            return Err(ServiceError::new(
                "Topic input was already submitted; preparation cannot be retried",
            ));
        }
        Err(ServiceError::new(
            "Topic preparation is no longer retryable",
        ))
    }

    async fn authorize_topic_resource(
        &self,
        request: &Json,
    ) -> ServiceResult<ResourceAuthorization> {
        let task_id = actor_str(request, "taskId")
            .ok_or_else(|| ServiceError::new("Topic resource task scope unavailable"))?;
        let input_id = actor_str(request, "inputId")
            .ok_or_else(|| ServiceError::new("Topic resource task scope unavailable"))?;
        let bot_id = actor_str(request, "botId")
            .ok_or_else(|| ServiceError::new("Topic resource task scope unavailable"))?;
        let chat_id = actor_str(request, "chatId")
            .ok_or_else(|| ServiceError::new("Topic resource task scope unavailable"))?;
        let workspace_path = actor_str(request, "workspacePath").unwrap_or_default();
        let workspace_identity = actor_str(request, "workspaceIdentity");
        let request_workspace = get_workspace_key(&workspace_path, workspace_identity.as_deref());
        let request_authorization = actor_str(request, "authorizationId").unwrap_or_default();
        let request_message_id = actor_str(request, "messageId").ok_or_else(|| {
            ServiceError::new("Topic resource is not in this task's admitted archive")
        })?;
        let state = self.read_state()?;
        let config = self.inner.repo.read_config()?;
        let bots = state
            .get("bots")
            .and_then(Json::as_object)
            .cloned()
            .unwrap_or_default();
        let mut matches: Vec<(String, Json, Json)> = Vec::new();
        for (key, context) in &bots {
            if actor_str(context, "activeTaskId").as_deref() != Some(task_id.as_str()) {
                continue;
            }
            let Some(input) = context
                .pointer(&format!("/group/inputs/{input_id}"))
                .filter(|value| value.is_object())
            else {
                continue;
            };
            if actor_str(input, "taskId").as_deref() != Some(task_id.as_str()) {
                continue;
            }
            if actor_str(input, "admission").as_deref() != Some("accepted") {
                continue;
            }
            let context_workspace = get_workspace_key(
                actor_str(context, "workspacePath")
                    .unwrap_or_default()
                    .as_str(),
                actor_str(context, "workspaceIdentity").as_deref(),
            );
            if context_workspace != request_workspace {
                continue;
            }
            matches.push((key.clone(), context.clone(), input.clone()));
        }
        if matches.len() != 1 {
            return Err(ServiceError::new("Topic resource task scope unavailable"));
        }
        let (key, context, input) = matches.remove(0);
        let group = context
            .get("group")
            .filter(|value| value.is_object())
            .cloned()
            .ok_or_else(|| ServiceError::new("Topic resource authorization unavailable"))?;
        let source = input
            .get("source")
            .filter(|value| value.is_object())
            .cloned()
            .ok_or_else(|| ServiceError::new("Topic resource authorization unavailable"))?;
        let bot = find_bot(&config, &bot_id)
            .cloned()
            .ok_or_else(|| ServiceError::new("Topic resource authorization unavailable"))?;
        let provider = actor_str(&bot, "provider").unwrap_or_default();
        let bot_owner = actor_str(&bot, "providerUserId");
        let context_bot_id = actor_str(&context, "botId").unwrap_or_default();
        let group_chat_id = map_str(&group, "chatId").unwrap_or_default();
        let parents: Vec<Json> = bots
            .values()
            .filter(|candidate| {
                actor_str(candidate, "botId").as_deref() == Some(context_bot_id.as_str())
                    && candidate.pointer("/group/chatId").and_then(Json::as_str)
                        == Some(group_chat_id.as_str())
                    && candidate
                        .pointer("/group/threadId")
                        .and_then(Json::as_str)
                        .map(str::trim)
                        .filter(|value| !value.is_empty())
                        .is_none()
            })
            .filter_map(|candidate| {
                candidate
                    .get("group")
                    .filter(|value| value.is_object())
                    .cloned()
            })
            .collect();
        if parents.len() != 1 {
            return Err(ServiceError::new(
                "Topic resource authorization unavailable",
            ));
        }
        let parent = &parents[0];
        let source_thread_id = actor_str(&source, "threadId").unwrap_or_default();
        let group_thread_id = map_str(&group, "threadId");
        let authorized = bot.get("enabled").and_then(Json::as_bool) == Some(true)
            && is_feishu_provider(&provider)
            && group.get("enabled").and_then(Json::as_bool) == Some(true)
            && parent.get("enabled").and_then(Json::as_bool) == Some(true)
            && parent.get("historyEnabled").and_then(Json::as_bool) != Some(false)
            && !request_authorization.is_empty()
            && actor_str(&group, "authorizationId").as_deref()
                == Some(request_authorization.as_str())
            && actor_str(parent, "authorizationId").as_deref()
                == Some(request_authorization.as_str())
            && actor_str(&group, "ownerId").is_some()
            && actor_str(&group, "ownerId") == bot_owner
            && actor_str(parent, "ownerId") == bot_owner
            && actor_str(&source, "botId").as_deref() == actor_str(&bot, "id").as_deref()
            && actor_str(&source, "authorizationId").as_deref()
                == Some(request_authorization.as_str())
            && actor_str(&source, "provider").as_deref() == Some(provider.as_str())
            && actor_str(&source, "chatId").as_deref() == Some(group_chat_id.as_str())
            && !source_thread_id.is_empty()
            && group_thread_id
                .as_deref()
                .map(|thread| thread == source_thread_id)
                .unwrap_or(true);
        if !authorized {
            return Err(ServiceError::new(
                "Topic resource authorization unavailable",
            ));
        }
        let archived = group
            .get("inputs")
            .and_then(Json::as_object)
            .map(|inputs| {
                inputs.values().any(|other| {
                    let other_source = other.get("source").cloned().unwrap_or(Json::Null);
                    actor_str(other, "admission").as_deref() == Some("accepted")
                        && actor_str(other, "taskId").as_deref() == Some(task_id.as_str())
                        && actor_str(&other_source, "botId").as_deref()
                            == actor_str(&bot, "id").as_deref()
                        && actor_str(&other_source, "chatId").as_deref()
                            == Some(group_chat_id.as_str())
                        && actor_str(&other_source, "threadId").as_deref()
                            == Some(source_thread_id.as_str())
                        && other_source
                            .pointer("/topicContext/messages")
                            .and_then(Json::as_array)
                            .map(|messages| {
                                messages.iter().any(|record| {
                                    actor_str(record, "id").as_deref()
                                        == Some(request_message_id.as_str())
                                        && actor_str(record, "chatId").as_deref()
                                            == Some(group_chat_id.as_str())
                                        && actor_str(record, "threadId").as_deref()
                                            == Some(source_thread_id.as_str())
                                        && record.get("deleted").and_then(Json::as_bool)
                                            != Some(true)
                                        && matches!(
                                            actor_str(record, "kind").as_deref(),
                                            Some("file") | Some("image") | Some("post")
                                        )
                                })
                            })
                            .unwrap_or(false)
                })
            })
            .unwrap_or(false);
        if !archived {
            return Err(ServiceError::new(
                "Topic resource is not in this task's admitted archive",
            ));
        }
        let identity = compact_json(&json!([
            actor_str(&bot, "id"),
            actor_str(&bot, "provider"),
            actor_str(&bot, "providerUserId"),
            actor_str(&bot, "credentialRef"),
            actor_str(&bot, "feishuAppId"),
            group_chat_id,
            source_thread_id,
            actor_str(&group, "authorizationId"),
        ]));
        let target = json!({
            "messageId": request_message_id,
            "chatId": group_chat_id,
            "threadId": source_thread_id,
        });
        let _ = chat_id;
        Ok(ResourceAuthorization {
            bot,
            target,
            identity,
            key,
        })
    }

    pub async fn validate_topic_resource(&self, request: &Json) -> ServiceResult<()> {
        self.authorize_topic_resource(request).await?;
        Ok(())
    }

    pub async fn read_topic_resource(&self, request: &Json) -> ServiceResult<Json> {
        let authorization = self.authorize_topic_resource(request).await?;
        let credentials = self.credentials()?;
        let native = read_topic_resource_message(
            self.http_client()?,
            &self.inner.endpoints,
            credentials.as_ref(),
            &authorization.bot,
            &authorization.target,
        )
        .await?;
        let matches_target = native.get("messageId") == authorization.target.get("messageId")
            && native.get("chatId") == authorization.target.get("chatId")
            && native.get("threadId") == authorization.target.get("threadId")
            && native.get("deleted").and_then(Json::as_bool) != Some(true);
        if !matches_target {
            return Err(ServiceError::new("Topic resource native scope mismatch"));
        }
        let resource_index = match request.get("resourceIndex") {
            None | Some(Json::Null) => Some(0usize),
            Some(value) => value
                .as_u64()
                .and_then(|index| usize::try_from(index).ok())
                .or_else(|| {
                    value
                        .as_f64()
                        .filter(|index| index.is_finite() && *index >= 0.0 && index.fract() == 0.0)
                        .and_then(|index| usize::try_from(index as u64).ok())
                }),
        };
        let attachment = resource_index
            .and_then(|index| {
                native
                    .get("attachments")
                    .and_then(Json::as_array)
                    .and_then(|items| items.get(index))
                    .cloned()
            })
            .ok_or_else(|| ServiceError::new("Topic resource index unavailable"))?;
        let before = self.authorize_topic_resource(request).await?;
        if before.identity != authorization.identity || before.target != authorization.target {
            return Err(ServiceError::new("Topic resource authorization changed"));
        }
        let downloaded = download_attachment(
            self.http_client()?,
            &self.inner.endpoints,
            credentials.as_ref(),
            &authorization.bot,
            &native,
            &attachment,
        )
        .await?;
        let Some((bytes, _mime)) = downloaded else {
            return Err(ServiceError::new("Topic resource download unavailable"));
        };
        let after = self.authorize_topic_resource(request).await?;
        if after.identity != authorization.identity || after.target != authorization.target {
            return Err(ServiceError::new("Topic resource authorization changed"));
        }
        if bytes.len() > PROTOCOL_ATTACHMENT_MAX_BYTES {
            return Err(ServiceError::new(
                "Topic resource exceeds attachment size limit",
            ));
        }
        let kind = actor_str(&attachment, "kind").unwrap_or_default();
        if kind != "file" && kind != "image" {
            return Err(ServiceError::new("Topic resource format unsupported"));
        }
        let filename = actor_str(&attachment, "filename").unwrap_or_else(|| "resource".to_owned());
        let mime_type = actor_str(&attachment, "mimeType")
            .filter(|value| !value.is_empty())
            .unwrap_or_else(|| "application/octet-stream".to_owned());
        let data_base64 = base64::engine::general_purpose::STANDARD.encode(&bytes);
        Ok(json!({
            "kind": kind,
            "filename": filename,
            "mimeType": mime_type,
            "sizeBytes": bytes.len(),
            "dataBase64": data_base64,
        }))
    }

    // -----------------------------------------------------------------------
    // Channel reply
    // -----------------------------------------------------------------------

    pub async fn reply_to_channel(&self, request: &Json) -> ServiceResult<Json> {
        let task_id = actor_str(request, "taskId")
            .ok_or_else(|| ServiceError::new("Channel reply taskId is required"))?;
        let input_id = actor_str(request, "inputId")
            .ok_or_else(|| ServiceError::new("Channel reply inputId is required"))?;
        let tool_call_id = actor_str(request, "toolCallId")
            .ok_or_else(|| ServiceError::new("Channel reply toolCallId is required"))?;
        let workspace_path = actor_str(request, "workspacePath")
            .ok_or_else(|| ServiceError::new("Channel reply workspacePath is required"))?;
        let workspace_identity = actor_str(request, "workspaceIdentity");
        let workspace_scope = workspace_identity
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .unwrap_or(&workspace_path)
            .to_owned();
        let parts = request
            .get("parts")
            .and_then(Json::as_array)
            .cloned()
            .ok_or_else(|| ServiceError::new("Channel reply parts are required"))?;
        if parts.is_empty() || parts.len() > 50 {
            return Err(ServiceError::new(
                "Channel reply must contain 1–50 content parts",
            ));
        }
        let request_authorization = actor_str(request, "authorizationId");
        let state = self.read_state()?;
        let config = self.inner.repo.read_config()?;
        let bots = state
            .get("bots")
            .and_then(Json::as_object)
            .cloned()
            .unwrap_or_default();
        let request_workspace = get_workspace_key(&workspace_path, workspace_identity.as_deref());
        let mut bindings: Vec<(String, Json)> = Vec::new();
        for (key, context) in &bots {
            if actor_str(context, "activeTaskId").as_deref() != Some(task_id.as_str()) {
                continue;
            }
            if actor_str(context, "workspacePath").as_deref() != Some(workspace_path.as_str()) {
                continue;
            }
            let context_workspace = get_workspace_key(
                actor_str(context, "workspacePath")
                    .unwrap_or_default()
                    .as_str(),
                actor_str(context, "workspaceIdentity").as_deref(),
            );
            if context_workspace != request_workspace {
                continue;
            }
            if context.get("group").map(Json::is_object).unwrap_or(false) {
                bindings.push((key.clone(), context.clone()));
            }
        }
        if bindings.len() != 1 {
            return Err(ServiceError::new(
                "Channel reply requires exactly one active task channel binding; do not retry without restoring the binding",
            ));
        }
        let (key, context) = bindings.remove(0);
        let bot_id = actor_str(&context, "botId")
            .ok_or_else(|| ServiceError::new("Channel reply authorization changed"))?;
        let bot = find_bot(&config, &bot_id)
            .cloned()
            .ok_or_else(|| ServiceError::new("Channel reply authorization changed"))?;
        let group = context
            .get("group")
            .and_then(Json::as_object)
            .cloned()
            .ok_or_else(|| ServiceError::new("Channel reply authorization changed"))?;
        let provider = actor_str(&bot, "provider").unwrap_or_default();
        let group_authorization = record_str(&group, "authorizationId").unwrap_or_default();
        let authorized = bot.get("enabled").and_then(Json::as_bool) == Some(true)
            && group.get("enabled").and_then(Json::as_bool) == Some(true)
            && record_str(&group, "ownerId").is_some()
            && record_str(&group, "ownerId") == actor_str(&bot, "providerUserId")
            && !group_authorization.is_empty()
            && group.get("topicActive").and_then(Json::as_bool) != Some(false)
            && request_authorization
                .as_deref()
                .map(|value| value == group_authorization)
                .unwrap_or(true);
        if !authorized {
            return Err(ServiceError::new("Channel reply authorization changed"));
        }
        let bot_feishu_app_id = actor_str(&bot, "feishuAppId").unwrap_or_default();
        let group_chat_id = record_str(&group, "chatId").unwrap_or_default();
        let group_thread_id = record_str(&group, "threadId");
        let inputs = group
            .get("inputs")
            .and_then(Json::as_object)
            .cloned()
            .unwrap_or_default();
        // Native inputs: accepted Feishu inputs bound to this bot app and group authorization.
        let mut native_inputs: Vec<(String, Json)> = Vec::new();
        for (id, input) in &inputs {
            if actor_str(input, "admission").as_deref() != Some("accepted") {
                continue;
            }
            let Some(source) = input.get("source").and_then(Json::as_object) else {
                continue;
            };
            let source_app_id = source
                .get("appId")
                .and_then(Json::as_str)
                .map(str::trim)
                .filter(|value| !value.is_empty());
            let source_thread_id = source
                .get("threadId")
                .and_then(Json::as_str)
                .map(str::trim)
                .filter(|value| !value.is_empty())
                .map(ToOwned::to_owned);
            let app_matches =
                !bot_feishu_app_id.is_empty() && source_app_id == Some(bot_feishu_app_id.as_str());
            let matches = app_matches
                && source.get("botId").and_then(Json::as_str)
                    == bot.get("id").and_then(Json::as_str)
                && source.get("provider").and_then(Json::as_str) == Some(provider.as_str())
                && source.get("chatId").and_then(Json::as_str) == Some(group_chat_id.as_str())
                && source_thread_id == group_thread_id
                && source.get("authorizationId").and_then(Json::as_str)
                    == Some(group_authorization.as_str());
            if matches {
                native_inputs.push((id.clone(), input.clone()));
            }
        }
        let is_eligible = |input: &Json| -> bool {
            if actor_str(input, "taskId").as_deref() != Some(task_id.as_str()) {
                return false;
            }
            let progress_status = input
                .pointer("/progress/status")
                .and_then(Json::as_str)
                .unwrap_or("");
            !matches!(progress_status, "cancelled" | "discarded" | "stopped")
        };
        let eligible: Vec<(String, Json)> = native_inputs
            .iter()
            .filter(|(_, input)| is_eligible(input))
            .cloned()
            .collect();
        if inputs.contains_key(&input_id) {
            let current_eligible = eligible.iter().any(|(id, _)| id == &input_id);
            if !current_eligible {
                return Err(ServiceError::new(
                    "Channel reply execution input is no longer authorized",
                ));
            }
        }
        let anchor = eligible
            .iter()
            .find(|(id, _)| id == &input_id)
            .or_else(|| eligible.last())
            .cloned()
            .ok_or_else(|| {
                ServiceError::new(
                    "Channel reply has no valid native conversation context; do not retry unchanged",
                )
            })?;
        let anchor_source = anchor.1.get("source").cloned().unwrap_or(Json::Null);
        let source_command_id = anchor.0;
        let source_app_id = actor_str(&anchor_source, "appId");
        let source_message_id = actor_str(&anchor_source, "messageId");
        let source_thread_id = actor_str(&anchor_source, "threadId");
        let source_root_message_id = actor_str(&anchor_source, "rootMessageId");
        let collect_parts = |input: &Json, out: &mut Vec<Json>| {
            let Some(source) = input.get("source").and_then(Json::as_object) else {
                return;
            };
            if let Some(messages) = source.get("messages").and_then(Json::as_array) {
                for message in messages {
                    if let Some(parts) = message.get("contentParts").and_then(Json::as_array) {
                        out.extend(parts.iter().cloned());
                    }
                }
            }
            if let Some(parts) = source.get("contentParts").and_then(Json::as_array) {
                out.extend(parts.iter().cloned());
            }
        };
        let mut name_candidates: Vec<Json> = Vec::new();
        for (_, input) in &native_inputs {
            collect_parts(input, &mut name_candidates);
        }
        let mut trusted: Vec<Json> = Vec::new();
        for (_, input) in &eligible {
            collect_parts(input, &mut trusted);
        }
        let scope = compact_json(&json!([
            key,
            task_id,
            workspace_scope,
            actor_str(&bot, "id"),
            actor_str(&bot, "provider"),
            actor_str(&bot, "feishuAppId"),
            actor_str(&bot, "credentialRef"),
            actor_str(&bot, "providerUserId"),
            group_authorization,
        ]));
        let delivery_id = sha256_hex(&compact_json(&json!([
            "channel-reply",
            actor_str(&bot, "id").unwrap_or_default(),
            task_id,
            input_id,
            tool_call_id,
        ])));
        let map_request_hash_part = |part: &Json| -> ServiceResult<Json> {
            let part_type = actor_str(part, "type").unwrap_or_default();
            match part_type.as_str() {
                "text" => {
                    let text = part
                        .get("text")
                        .and_then(Json::as_str)
                        .ok_or_else(|| ServiceError::new("Channel reply text part is invalid"))?;
                    Ok(json!(["text", text]))
                }
                "mention" => {
                    let ref_id = actor_str(part, "refId")
                        .ok_or_else(|| ServiceError::new("Channel mention reference is missing"))?;
                    Ok(json!(["mention", ref_id]))
                }
                "mentionName" => {
                    let name = actor_str(part, "name")
                        .ok_or_else(|| ServiceError::new("Channel mention name is missing"))?;
                    let candidate_ref = actor_str(part, "candidateRef");
                    Ok(json!(["mentionName", name, candidate_ref]))
                }
                _ => Err(ServiceError::new("Unknown channel reply content part")),
            }
        };
        let mut hashed_parts = Vec::new();
        for part in &parts {
            hashed_parts.push(map_request_hash_part(part)?);
        }
        let request_hash = sha256_hex(&compact_json(&Json::Array(hashed_parts)));
        let existing = group
            .get("deliveries")
            .and_then(Json::as_object)
            .and_then(|deliveries| deliveries.get(&delivery_id))
            .cloned();
        if let Some(existing) = &existing {
            if let Some(saved_hash) = actor_str(existing, "channelReplyRequestHash") {
                if saved_hash != request_hash {
                    return Err(ServiceError::new("Channel reply idempotency conflict"));
                }
            }
            if let Some(receipt) = replay_delivery_receipt(existing) {
                return Ok(receipt);
            }
            let delivered = self
                .deliver_group_result(&bot, &key, existing, false)
                .await?;
            let latest = self.read_state()?;
            let latest_delivery = latest
                .get("bots")
                .and_then(Json::as_object)
                .and_then(|bots| bots.get(&key))
                .and_then(|context| context.pointer("/group/deliveries"))
                .and_then(Json::as_object)
                .and_then(|deliveries| deliveries.get(&delivery_id))
                .cloned()
                .unwrap_or(delivered);
            return Ok(delivery_receipt(&latest_delivery));
        }
        let has_mention_name = parts
            .iter()
            .any(|part| actor_str(part, "type").as_deref() == Some("mentionName"));
        let collect_mention_nodes = |source_parts: &[Json]| -> Vec<MentionNode> {
            let mut nodes = Vec::new();
            for part in source_parts {
                if actor_str(part, "type").as_deref() != Some("channelMention") {
                    continue;
                }
                let Some(ref_id) = actor_str(part, "refId") else {
                    continue;
                };
                let Some(target_id) = actor_str(part, "targetId") else {
                    continue;
                };
                let channel = actor_str(part, "channel").unwrap_or_default();
                let name = actor_str(part, "name").unwrap_or_else(|| target_id.clone());
                nodes.push(MentionNode {
                    ref_id,
                    target_id,
                    name,
                    channel,
                    id_type: actor_str(part, "idType").unwrap_or_else(|| "open_id".to_owned()),
                    entity_type: actor_str(part, "entityType")
                        .unwrap_or_else(|| "unknown".to_owned()),
                });
            }
            nodes
        };
        let reference_nodes = collect_mention_nodes(&trusted);
        let mut name_nodes = reference_nodes.clone();
        name_nodes.extend(collect_mention_nodes(&name_candidates));
        let resolved_parts: Vec<Json>;
        if has_mention_name {
            if !is_feishu_provider(&provider) {
                return Err(ServiceError::new("Unsupported mention channel"));
            }
            let credentials = self.credentials()?;
            let members = get_group_member_names(
                self.http_client()?,
                &self.inner.endpoints,
                credentials.as_ref(),
                &bot,
                &group_chat_id,
            )
            .await
            .ok();
            // Re-read the binding after the directory lookup.
            let latest_state = self.read_state()?;
            let latest_context = latest_state
                .get("bots")
                .and_then(Json::as_object)
                .and_then(|bots| bots.get(&key))
                .cloned()
                .ok_or_else(|| {
                    ServiceError::new("Channel reply authorization changed during lookup")
                })?;
            let latest_group = latest_context
                .get("group")
                .and_then(Json::as_object)
                .cloned()
                .ok_or_else(|| {
                    ServiceError::new("Channel reply authorization changed during lookup")
                })?;
            if actor_str(&latest_context, "activeTaskId").as_deref() != Some(task_id.as_str())
                || record_str(&latest_group, "authorizationId").as_deref()
                    != Some(group_authorization.as_str())
                || actor_str(&latest_context, "workspacePath").as_deref()
                    != Some(workspace_path.as_str())
            {
                return Err(ServiceError::new(
                    "Channel reply authorization changed during lookup",
                ));
            }
            let anchor_source_message_id = latest_context
                .pointer(&format!(
                    "/group/inputs/{source_command_id}/source/messageId"
                ))
                .and_then(Json::as_str)
                .map(ToOwned::to_owned);
            let original_source_message_id = inputs
                .get(&source_command_id)
                .and_then(|input| input.pointer("/source/messageId"))
                .and_then(Json::as_str)
                .map(ToOwned::to_owned);
            if anchor_source_message_id != original_source_message_id {
                return Err(ServiceError::new(
                    "Channel reply authorization changed during lookup",
                ));
            }
            if let Some(existing) = latest_group
                .get("deliveries")
                .and_then(Json::as_object)
                .and_then(|deliveries| deliveries.get(&delivery_id))
                .cloned()
            {
                if let Some(saved_hash) = actor_str(&existing, "channelReplyRequestHash") {
                    if saved_hash != request_hash {
                        return Err(ServiceError::new("Channel reply idempotency conflict"));
                    }
                }
                if let Some(receipt) = replay_delivery_receipt(&existing) {
                    return Ok(receipt);
                }
                let delivered = self
                    .deliver_group_result(&bot, &key, &existing, false)
                    .await?;
                return Ok(delivery_receipt(&delivered));
            }
            let mut all_nodes = name_nodes.clone();
            if let Some(members) = &members {
                if let Some(map) = members.as_object() {
                    for (target_id, value) in map {
                        let name = value.as_str().unwrap_or(target_id).to_owned();
                        all_nodes.push(MentionNode {
                            ref_id: "directory".to_owned(),
                            target_id: target_id.clone(),
                            name,
                            channel: provider.clone(),
                            id_type: "open_id".to_owned(),
                            entity_type: "user".to_owned(),
                        });
                    }
                }
            }
            let resolution = resolve_mention_names(
                &parts,
                &reference_nodes,
                &all_nodes,
                members.is_some(),
                &scope,
                &provider,
            )?;
            match resolution {
                MentionResolution::NeedsClarification(result) => return Ok(result),
                MentionResolution::Resolved(parts) => resolved_parts = parts,
            }
        } else {
            resolved_parts = resolve_reply_parts(&parts, &reference_nodes, &provider)?;
        }
        let resolved_text = channel_content_text(&resolved_parts);
        if resolved_text.trim().is_empty()
            || resolved_text.chars().count() > CONVERSATION_REPLY_MAX_CHARS
        {
            return Err(ServiceError::new(
                "Channel reply must contain 1–2000 characters",
            ));
        }
        if let Some(existing) = &existing {
            if let Some(saved_parts) = existing
                .get("contentParts")
                .filter(|value| !value.is_null())
            {
                if saved_parts != &Json::Array(resolved_parts.clone()) {
                    return Err(ServiceError::new("Channel reply idempotency conflict"));
                }
            }
        }
        let now = self.now();
        let mut delivery = Map::new();
        delivery.insert("id".to_owned(), Json::String(delivery_id));
        delivery.insert(
            "channelReplyRequestHash".to_owned(),
            Json::String(request_hash),
        );
        if let Some(app_id) = source_app_id {
            delivery.insert("appId".to_owned(), Json::String(app_id));
        }
        if let Some(trace) = request.get("trace").filter(|value| !value.is_null()) {
            delivery.insert("trace".to_owned(), trace.clone());
        }
        delivery.insert(
            "authorizationId".to_owned(),
            Json::String(group_authorization),
        );
        delivery.insert("taskId".to_owned(), Json::String(task_id));
        delivery.insert(
            "sourceCommandId".to_owned(),
            Json::String(source_command_id),
        );
        delivery.insert("text".to_owned(), Json::String(resolved_text));
        delivery.insert("contentParts".to_owned(), Json::Array(resolved_parts));
        if let Some(message_id) = source_message_id {
            delivery.insert("replyToMessageId".to_owned(), Json::String(message_id));
        }
        if let Some(thread_id) = source_thread_id {
            delivery.insert("threadId".to_owned(), Json::String(thread_id));
        }
        if let Some(root_message_id) = source_root_message_id {
            delivery.insert("rootMessageId".to_owned(), Json::String(root_message_id));
        }
        delivery.insert("status".to_owned(), Json::String("pending".to_owned()));
        delivery.insert("updatedAt".to_owned(), json!(now));
        let delivery = Json::Object(delivery);
        let delivered = self
            .deliver_group_result(&bot, &key, &delivery, false)
            .await?;
        Ok(delivery_receipt(&delivered))
    }
}

// ---------------------------------------------------------------------------
// Standalone helpers
// ---------------------------------------------------------------------------

fn locale_code(locale: Locale) -> &'static str {
    match locale {
        Locale::ZhCn => "zh-CN",
        Locale::EnUs => "en-US",
    }
}

fn message_locale(message: &Json) -> Locale {
    let value = message
        .get("locale")
        .and_then(Json::as_str)
        .or_else(|| message.pointer("/actor/locale").and_then(Json::as_str));
    locale_from_str(value)
}

fn normalize_bot_config_file(config: &Json) -> Json {
    let bots = config
        .get("bots")
        .and_then(Json::as_array)
        .map(|items| items.iter().map(normalize_bot_config).collect::<Vec<_>>())
        .unwrap_or_default();
    json!({ "version": 3, "bots": bots })
}

fn is_group_owner_command(command: &str) -> bool {
    !["help", "status", "message", "answer"].contains(&command)
}

fn is_user_command_allowed(bot: &Json, requested: &str) -> bool {
    if ["help", "message", "approve", "task", "stop"].contains(&requested) {
        return true;
    }
    let policy = bot.get("allowedCommands").and_then(Json::as_object);
    let key = if requested == "reconnect" {
        "workspace"
    } else {
        requested
    };
    policy
        .and_then(|commands| commands.get(key))
        .and_then(Json::as_bool)
        != Some(false)
}

fn actor_context_key(actor: &Json) -> String {
    let bot_id = actor_str(actor, "botId").unwrap_or_default();
    let provider = actor_str(actor, "provider").unwrap_or_default();
    let chat_type = actor_str(actor, "chatType").unwrap_or_else(|| "private".to_owned());
    let chat = actor_str(actor, "chatId")
        .or_else(|| actor_str(actor, "providerUserId"))
        .unwrap_or_default();
    let thread = actor_str(actor, "threadId").unwrap_or_default();
    compact_json(&json!([bot_id, provider, chat_type, chat, thread]))
}

fn conversation_key_without_thread(actor: &Json) -> Option<String> {
    let mut clone = actor.clone();
    if let Some(object) = clone.as_object_mut() {
        object.remove("threadId");
        object.remove("conversationThreadId");
    }
    get_bot_conversation_key(
        actor_str(actor, "botId").unwrap_or_default().as_str(),
        actor_str(actor, "chatType")
            .unwrap_or_else(|| "private".to_owned())
            .as_str(),
        actor_str(actor, "chatId").as_deref(),
        None,
        Some(None),
    )
    .ok()
    .or_else(|| conversation_key_from_actor_safe(&clone))
}

fn conversation_key_from_actor_safe(actor: &Json) -> Option<String> {
    let bot_id = actor_str(actor, "botId").unwrap_or_default();
    let chat_type = actor_str(actor, "chatType").unwrap_or_else(|| "private".to_owned());
    if chat_type == "private" {
        return Some(bot_id);
    }
    let chat_id = actor_str(actor, "chatId")?;
    let thread_id = actor_str(actor, "threadId");
    get_bot_conversation_key(&bot_id, "group", Some(&chat_id), thread_id.as_deref(), None).ok()
}

fn conversation_key_from_actor(actor: &Json) -> Result<String, String> {
    let bot_id = actor_str(actor, "botId").unwrap_or_default();
    let chat_type = actor_str(actor, "chatType").unwrap_or_else(|| "private".to_owned());
    let chat_id = actor_str(actor, "chatId");
    let thread_id = actor_str(actor, "threadId");
    let conversation_thread_id = match actor.get("conversationThreadId") {
        Some(Json::Null) => Some(None),
        Some(Json::String(text)) => Some(Some(text.as_str())),
        _ => None,
    };
    if chat_type == "private" {
        return Ok(bot_id);
    }
    let chat = chat_id.as_deref();
    let thread = thread_id.as_deref();
    get_bot_conversation_key(&bot_id, &chat_type, chat, thread, conversation_thread_id)
}

fn format_model_selection(selection: &Json) -> Option<String> {
    let provider_id = actor_str(selection, "providerId")?;
    let model_id = actor_str(selection, "modelId")?;
    Some(format!("{provider_id}/{model_id}"))
}

fn mark_selection(selection: &Json) -> Json {
    let mut marked = selection.clone();
    let current_id = selection.get("currentId").and_then(Json::as_str);
    if let Some(options) = marked.get_mut("options").and_then(Json::as_array_mut) {
        for option in options.iter_mut() {
            let is_current = option.get("id").and_then(Json::as_str) == current_id;
            if let Some(object) = option.as_object_mut() {
                object.insert("isCurrent".to_owned(), Json::Bool(is_current));
            }
        }
    }
    marked
}

fn format_selection_fallback(selection: &Json, locale: Locale) -> String {
    let title = selection.get("title").and_then(Json::as_str).unwrap_or("");
    let options = selection
        .get("options")
        .and_then(Json::as_array)
        .cloned()
        .unwrap_or_default();
    let lines: Vec<String> = options
        .iter()
        .enumerate()
        .map(|(index, option)| {
            let label = option.get("label").and_then(Json::as_str).unwrap_or("");
            let description = actor_str(option, "description")
                .map(|text| format!(" {text}"))
                .unwrap_or_default();
            format!("{}. {label}{description}", index + 1)
        })
        .collect();
    let hint = match locale {
        Locale::ZhCn => "回复数字选择，0 取消。",
        Locale::EnUs => "Reply with a number to choose, or 0 to cancel.",
    };
    if selection.get("showCancel").and_then(Json::as_bool) == Some(false) {
        let hint = match locale {
            Locale::ZhCn => "回复数字选择。",
            Locale::EnUs => "Reply with a number to choose.",
        };
        return format!("{title}\n{}\n\n{hint}", lines.join("\n"));
    }
    let cancel_label = selection
        .get("cancelLabel")
        .and_then(Json::as_str)
        .unwrap_or(match locale {
            Locale::ZhCn => "取消",
            Locale::EnUs => "Cancel",
        });
    format!("{title}\n0. {cancel_label}\n{}\n\n{hint}", lines.join("\n"))
}

fn clear_pending_selection(service: &BotsService, actor: &Json) {
    let key = actor_context_key(actor);
    service
        .inner
        .pending_selections
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .remove(&key);
}

fn resolve_pending_selection_command(
    service: &BotsService,
    actor: &Json,
    text: &str,
) -> Option<BotCommand> {
    let key = actor_context_key(actor);
    let selection = service
        .inner
        .pending_selections
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .get(&key)
        .cloned()?;
    let trimmed = text.trim();
    let index: usize = trimmed.parse().ok()?;
    if index == 0 {
        return Some(BotCommand::SelectionCancel);
    }
    let options = selection.get("options").and_then(Json::as_array)?;
    let option = options.get(index - 1)?;
    let option_id = actor_str(option, "id")?;
    let action = selection.get("action").and_then(Json::as_str).unwrap_or("");
    let command = match action {
        "workspace.set" => BotCommand::WorkspaceSet { value: option_id },
        "model.provider.set" => BotCommand::ModelProviderSet { value: option_id },
        "model.set" => BotCommand::ModelSet { value: option_id },
        "mode.set" => BotCommand::ModeSet { value: option_id },
        "thoughtLevel.set" => BotCommand::ThoughtLevelSet { value: option_id },
        "task.set" => BotCommand::TaskSet { value: option_id },
        "reply.set" => BotCommand::ReplySet { value: option_id },
        "queue.cancel" => BotCommand::QueueCancel {
            command_id: option_id,
        },
        "permission.respond" => BotCommand::PermissionRespond { value: option_id },
        "elicitation.respond" => {
            let token = actor_str(&selection, "token");
            let value = match token {
                Some(token) => format!("{token} {option_id}"),
                None => option_id,
            };
            BotCommand::ElicitationRespond { value }
        }
        _ => return None,
    };
    Some(command)
}

fn reply_options(provider: &str, locale: Locale) -> Vec<Json> {
    if is_feishu_provider(provider) {
        let label = match locale {
            Locale::ZhCn => "流式卡片",
            Locale::EnUs => "Streaming card",
        };
        return vec![json!({ "id": "streaming_card", "label": label })];
    }
    let options = [
        (
            "assistant_changes",
            match locale {
                Locale::ZhCn => "最终回复与文件变更",
                Locale::EnUs => "Assistant changes",
            },
        ),
        (
            "assistant_toolcalls_changes",
            match locale {
                Locale::ZhCn => "回复、工具调用与文件变更",
                Locale::EnUs => "Assistant tool calls and changes",
            },
        ),
        (
            "summary_changes",
            match locale {
                Locale::ZhCn => "摘要与文件变更",
                Locale::EnUs => "Summary changes",
            },
        ),
    ];
    options
        .iter()
        .map(|(id, label)| json!({ "id": id, "label": label }))
        .collect()
}

fn resolve_workspace_by_value(workspaces: &[Json], value: &str) -> Option<Json> {
    let trimmed = value.trim();
    if let Ok(index) = trimmed.parse::<usize>() {
        if index > 0 {
            return workspaces.get(index - 1).cloned();
        }
    }
    let normalized = trimmed.to_lowercase();
    if let Some(exact) = workspaces
        .iter()
        .find(|workspace| actor_str(workspace, "id").as_deref() == Some(trimmed))
    {
        return Some(exact.clone());
    }
    let mut matches: Vec<Json> = workspaces
        .iter()
        .filter(|workspace| {
            let label = actor_str(workspace, "label")
                .unwrap_or_default()
                .to_lowercase();
            let workspace_path = actor_str(workspace, "workspacePath").unwrap_or_default();
            let identity = actor_str(workspace, "workspaceIdentity");
            let key = get_workspace_key(&workspace_path, identity.as_deref());
            label == normalized || workspace_path == trimmed || key == trimmed
        })
        .cloned()
        .collect();
    if matches.len() == 1 {
        Some(matches.remove(0))
    } else {
        None
    }
}

fn find_callback_bot(config: &Json, provider: &str, payload: &Json) -> Option<Json> {
    let payload = payload.as_object()?;
    let bot_id = payload.get("botId").and_then(Json::as_str).unwrap_or("");
    if !bot_id.is_empty() {
        return find_bot(config, bot_id).cloned();
    }
    config
        .get("bots")
        .and_then(Json::as_array)
        .and_then(|bots| {
            bots.iter()
                .find(|bot| {
                    actor_str(bot, "provider").as_deref() == Some(provider)
                        && bot.get("enabled").and_then(Json::as_bool) == Some(true)
                })
                .cloned()
        })
}

fn build_inbound_delivery_key(message: &Json) -> Option<String> {
    let actor = message.get("actor")?;
    let provider_message_id = actor_str(actor, "providerMessageId")?;
    let bot_id = actor_str(actor, "botId").unwrap_or_default();
    let provider = actor_str(actor, "provider").unwrap_or_default();
    let chat_id = actor_str(actor, "chatId")
        .or_else(|| actor_str(actor, "providerUserId"))
        .unwrap_or_default();
    Some(format!(
        "{bot_id}::{provider}::{chat_id}::{provider_message_id}"
    ))
}

fn set_delivery_in_context(context: &Json, delivery_id: &str, delivery: &Json) -> Json {
    let mut updated = context.clone();
    if let Some(group) = updated.get_mut("group").and_then(Json::as_object_mut) {
        let deliveries = group
            .entry("deliveries".to_owned())
            .or_insert_with(|| json!({}));
        if let Some(deliveries) = deliveries.as_object_mut() {
            deliveries.insert(delivery_id.to_owned(), delivery.clone());
        }
    }
    updated
}

fn delivery_receipt(delivery: &Json) -> Json {
    let status = actor_str(delivery, "status").unwrap_or_default();
    let receipt_status = if matches!(status.as_str(), "sent" | "failed" | "invalidated") {
        status
    } else {
        "unknown".to_owned()
    };
    let mut receipt = Map::new();
    receipt.insert("status".to_owned(), Json::String(receipt_status));
    receipt.insert(
        "deliveryId".to_owned(),
        Json::String(actor_str(delivery, "id").unwrap_or_default()),
    );
    if let Some(message_id) = actor_str(delivery, "providerMessageId") {
        receipt.insert("providerMessageId".to_owned(), Json::String(message_id));
    }
    if let Some(error) = actor_str(delivery, "lastError") {
        receipt.insert("error".to_owned(), Json::String(error));
    }
    Json::Object(receipt)
}

fn replay_delivery_receipt(delivery: &Json) -> Option<Json> {
    let status = actor_str(delivery, "status").unwrap_or_default();
    if matches!(status.as_str(), "sent" | "invalidated") {
        Some(delivery_receipt(delivery))
    } else {
        None
    }
}

#[derive(Clone)]
struct MentionNode {
    ref_id: String,
    target_id: String,
    name: String,
    channel: String,
    id_type: String,
    entity_type: String,
}

enum MentionResolution {
    Resolved(Vec<Json>),
    NeedsClarification(Json),
}

fn normalize_match_text(value: &str) -> String {
    value.trim().to_lowercase()
}

fn mention_candidate_ref(scope: &str, target_id: &str) -> String {
    let digest = sha256_hex(&compact_json(&json!([scope, target_id])));
    format!("name:{digest}")
}

fn resolve_mention_names(
    parts: &[Json],
    trusted_nodes: &[MentionNode],
    nodes: &[MentionNode],
    members_available: bool,
    scope: &str,
    provider: &str,
) -> ServiceResult<MentionResolution> {
    let mut resolved_parts = Vec::new();
    let mut unresolved = Vec::new();
    for part in parts {
        let part_type = actor_str(part, "type").unwrap_or_default();
        match part_type.as_str() {
            "text" => {
                let text = part
                    .get("text")
                    .and_then(Json::as_str)
                    .ok_or_else(|| ServiceError::new("Channel reply text part is invalid"))?;
                if text.chars().count() > CONVERSATION_REPLY_MAX_CHARS {
                    return Err(ServiceError::new(
                        "Channel reply must contain 1–2000 characters",
                    ));
                }
                resolved_parts.push(json!({ "type": "text", "text": text }));
            }
            "mention" => {
                let mut resolved =
                    resolve_reply_parts(std::slice::from_ref(part), trusted_nodes, provider)?;
                resolved_parts.append(&mut resolved);
            }
            "mentionName" => {
                let raw_name = actor_str(part, "name")
                    .ok_or_else(|| ServiceError::new("Channel mention name is missing"))?;
                let name = raw_name.trim().to_owned();
                if name.is_empty() || name.chars().count() > 200 {
                    return Err(ServiceError::new("Channel mention name is invalid"));
                }
                let candidate_ref = part
                    .get("candidateRef")
                    .and_then(Json::as_str)
                    .map(ToOwned::to_owned);
                let normalized_name = normalize_match_text(&name);
                let mut by_id: HashMap<String, MentionNode> = HashMap::new();
                for node in nodes {
                    if node.channel == provider
                        && !normalized_name.is_empty()
                        && normalize_match_text(&node.name).contains(&normalized_name)
                    {
                        by_id.insert(node.target_id.clone(), node.clone());
                    }
                }
                let mut candidates: Vec<(MentionNode, String)> = by_id
                    .into_values()
                    .map(|node| {
                        let reference = mention_candidate_ref(scope, &node.target_id);
                        (node, reference)
                    })
                    .collect();
                candidates.sort_by(|left, right| left.0.target_id.cmp(&right.0.target_id));
                let exact_count = candidates
                    .iter()
                    .filter(|(node, _)| normalize_match_text(&node.name) == normalized_name)
                    .count();
                let exact_index = candidates
                    .iter()
                    .position(|(node, _)| normalize_match_text(&node.name) == normalized_name);
                let automatic = if exact_count == 1 {
                    exact_index
                } else if candidates.len() == 1 {
                    Some(0)
                } else {
                    None
                };
                let selected = if let Some(candidate) = candidate_ref.as_deref() {
                    candidates
                        .iter()
                        .position(|(_, reference)| reference == candidate)
                } else {
                    automatic
                };
                if members_available {
                    if let Some(index) = selected {
                        let (node, reference) = &candidates[index];
                        resolved_parts.push(resolved_channel_mention(node, reference));
                        continue;
                    }
                }
                let reason = if !members_available {
                    "unavailable"
                } else if candidate_ref.is_some() {
                    "selection_expired"
                } else if !candidates.is_empty() {
                    "ambiguous"
                } else {
                    "not_found"
                };
                let candidate_values: Vec<Json> = if members_available {
                    candidates
                        .iter()
                        .take(10)
                        .map(|(node, reference)| {
                            let suffix: String = node
                                .target_id
                                .chars()
                                .rev()
                                .take(6)
                                .collect::<String>()
                                .chars()
                                .rev()
                                .collect();
                            json!({
                                "ref": reference,
                                "name": node.name,
                                "kind": node.entity_type,
                                "label": format!("{} ({}, …{suffix})", node.name, node.entity_type),
                            })
                        })
                        .collect()
                } else {
                    Vec::new()
                };
                unresolved.push(json!({
                    "name": name,
                    "reason": reason,
                    "candidates": candidate_values,
                    "truncated": candidates.len() > 10,
                }));
            }
            _ => return Err(ServiceError::new("Unknown channel reply content part")),
        }
    }
    if !unresolved.is_empty() {
        return Ok(MentionResolution::NeedsClarification(json!({
            "status": "needs_clarification",
            "unresolved": unresolved,
        })));
    }
    Ok(MentionResolution::Resolved(resolved_parts))
}

fn resolved_channel_mention(node: &MentionNode, ref_id: &str) -> Json {
    json!({
        "type": "channelMention",
        "refId": ref_id,
        "name": node.name,
        "channel": node.channel,
        "targetId": node.target_id,
        "idType": node.id_type,
        "entityType": node.entity_type,
    })
}

fn resolve_reply_parts(
    parts: &[Json],
    trusted_nodes: &[MentionNode],
    provider: &str,
) -> ServiceResult<Vec<Json>> {
    let mut reference_map: HashMap<String, MentionNode> = HashMap::new();
    for node in trusted_nodes {
        if let Some(existing) = reference_map.get(&node.ref_id) {
            if existing.target_id != node.target_id
                || existing.channel != node.channel
                || existing.id_type != node.id_type
                || existing.name != node.name
                || existing.entity_type != node.entity_type
            {
                return Err(ServiceError::new("Conflicting channel mention reference"));
            }
        } else {
            reference_map.insert(node.ref_id.clone(), node.clone());
        }
    }
    let mut resolved = Vec::new();
    for part in parts {
        let part_type = actor_str(part, "type").unwrap_or_default();
        match part_type.as_str() {
            "text" => {
                let text = part
                    .get("text")
                    .and_then(Json::as_str)
                    .ok_or_else(|| ServiceError::new("Channel reply text part is invalid"))?;
                if text.chars().count() > CONVERSATION_REPLY_MAX_CHARS {
                    return Err(ServiceError::new(
                        "Channel reply must contain 1–2000 characters",
                    ));
                }
                resolved.push(json!({ "type": "text", "text": text }));
            }
            "mention" => {
                let ref_id = actor_str(part, "refId")
                    .ok_or_else(|| ServiceError::new("Channel mention reference is missing"))?;
                let node = reference_map
                    .get(&ref_id)
                    .ok_or_else(|| ServiceError::new("Unknown channel mention reference"))?;
                if node.channel != provider {
                    return Err(ServiceError::new("Channel mention provider mismatch"));
                }
                resolved.push(resolved_channel_mention(node, &node.ref_id));
            }
            "mentionName" => {
                return Err(ServiceError::new(
                    "Channel mention name must be resolved by Host",
                ));
            }
            _ => return Err(ServiceError::new("Unknown channel reply content part")),
        }
    }
    Ok(resolved)
}

fn channel_content_text(parts: &[Json]) -> String {
    let mut text = String::new();
    for part in parts {
        match actor_str(part, "type").unwrap_or_default().as_str() {
            "text" => {
                if let Some(value) = part.get("text").and_then(Json::as_str) {
                    text.push_str(value);
                }
            }
            "mention" | "channelMention" => {
                if let Some(name) = part.get("name").and_then(Json::as_str) {
                    text.push('@');
                    text.push_str(name);
                }
            }
            _ => {}
        }
    }
    text
}

/// Ensures `default_state` is referenced for cleanup helpers.
#[allow(dead_code)]
fn _unused_default_state() -> Json {
    default_state()
}
