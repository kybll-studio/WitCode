//! Native port of the WitCode `feedback` ServiceChannel.
//!
//! Implements ticket create/list/get/comment, anonymous access-token issuance
//! with retry-on-3601, OSS multipart attachment uploads with progress events,
//! bounded diagnostic log archives, device snapshots and the upstream privacy
//! redaction rules.

mod crash;
mod device;
mod http_client;
mod json_lite;
mod log_archive;
mod log_redaction;
mod memory;
mod privacy;
mod zip;

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use base64::Engine;
use reqwest::Client;
use serde_json::{json, Map, Value as Json};
use witcode_rpc::{
    BoxFuture, CancellationToken, ChannelServer, Error, EventListener, ServerChannel, Subscription,
    Value,
};
use witcode_shared::channels::service_channels::FEEDBACK;
use witcode_storage::paths::{WitcodeEnv, WitcodePaths};

use crate::credentials::{create_store, CredentialAccess, StoreCredentialAccess};
use crate::error::{ServiceError, ServiceResult};
use crate::http::default_http_client_slot;
use crate::settings::{
    load_settings_snapshot, now_ms as system_now_ms, resolve_feedback_api_base_url,
    SettingsSnapshot,
};
use crate::wire::{
    args_from_value, event_not_found, json_to_value, json_type_name, method_not_found,
    optional_arg, required_arg, string_arg, value_to_json,
};

pub use log_archive::{FullArchiveHook, PreparedLogArchive, ProgressCallback};

use device::build_device_snapshot;
use http_client::{
    anonymous_request_auth_headers, basename_platform, is_feedback_access_token_invalid_error,
    is_upload_canceled_error, user_request_auth_headers, AbortController, AbortSignal,
    FeedbackHttpClient, FeedbackUploadFileOptions,
};
use log_archive::{cleanup_log_archive, prepare_compact_log_archive as build_log_archive};

const WITCODE_JWT_TOKEN_KEY: &str = "witcodejwt";
const FEEDBACK_ACCESS_TOKEN_KEY: &str = "witcodefeedbackaccesstoken";

/// Hook used by `revealLogArchive` (upstream `revealPath`).
pub type RevealPathHook =
    Arc<dyn Fn(String) -> BoxFuture<'static, ServiceResult<()>> + Send + Sync>;
/// Injectable clock returning Unix milliseconds.
pub type FeedbackNowFn = Arc<dyn Fn() -> i64 + Send + Sync>;
/// Settings provider (injectable for tests).
pub type FeedbackSettingsLoader = Arc<dyn Fn() -> SettingsSnapshot + Send + Sync>;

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

struct ProgressEmitter {
    listeners: Mutex<Vec<(u64, EventListener)>>,
    next_id: AtomicU64,
}

impl ProgressEmitter {
    fn new() -> Self {
        Self {
            listeners: Mutex::new(Vec::new()),
            next_id: AtomicU64::new(0),
        }
    }

    fn add(&self, listener: EventListener) -> u64 {
        let id = self.next_id.fetch_add(1, Ordering::SeqCst);
        self.listeners
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .push((id, listener));
        id
    }

    /// Removes the listener; returns true when no listeners remain.
    fn remove(&self, id: u64) -> bool {
        let mut listeners = self
            .listeners
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        listeners.retain(|(listener_id, _)| *listener_id != id);
        listeners.is_empty()
    }

    fn fire(&self, payload: &Json) {
        let listeners: Vec<EventListener> = self
            .listeners
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .iter()
            .map(|(_, listener)| Arc::clone(listener))
            .collect();
        for listener in listeners {
            listener(json_to_value(payload.clone()));
        }
    }
}

struct RequestAuth {
    headers: Vec<(String, String)>,
    access_token: Option<String>,
}

/// Options for [`FeedbackService`].
pub struct FeedbackServiceOptions {
    pub paths: WitcodePaths,
    pub env: WitcodeEnv,
    pub settings: Option<SettingsSnapshot>,
    pub settings_loader: Option<FeedbackSettingsLoader>,
    pub credentials: Option<Arc<dyn CredentialAccess>>,
    pub http: Option<Client>,
    /// Explicit feedback API base URL (injected for tests or hosts).
    pub base_url: Option<String>,
    pub reveal_path: Option<RevealPathHook>,
    pub create_full_log_archive: Option<FullArchiveHook>,
    pub now: Option<FeedbackNowFn>,
}

impl FeedbackServiceOptions {
    pub fn new(paths: WitcodePaths) -> Self {
        let env = paths.env().clone();
        Self {
            paths,
            env,
            settings: None,
            settings_loader: None,
            credentials: None,
            http: None,
            base_url: None,
            reveal_path: None,
            create_full_log_archive: None,
            now: None,
        }
    }

    pub fn with_env(mut self, env: WitcodeEnv) -> Self {
        self.env = env;
        self
    }

    pub fn with_settings(mut self, settings: SettingsSnapshot) -> Self {
        self.settings = Some(settings);
        self
    }

    pub fn with_settings_loader(mut self, loader: FeedbackSettingsLoader) -> Self {
        self.settings_loader = Some(loader);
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

    pub fn with_base_url(mut self, base_url: impl Into<String>) -> Self {
        self.base_url = Some(base_url.into());
        self
    }

    pub fn with_reveal_path(mut self, hook: RevealPathHook) -> Self {
        self.reveal_path = Some(hook);
        self
    }

    pub fn with_create_full_log_archive(mut self, hook: FullArchiveHook) -> Self {
        self.create_full_log_archive = Some(hook);
        self
    }

    pub fn with_now(mut self, now: FeedbackNowFn) -> Self {
        self.now = Some(now);
        self
    }
}

pub struct FeedbackService {
    paths: WitcodePaths,
    credentials: Arc<dyn CredentialAccess>,
    http: FeedbackHttpClient,
    reveal_path: Option<RevealPathHook>,
    create_full_log_archive: Option<FullArchiveHook>,
    now: FeedbackNowFn,
    upload_progress_emitters: Arc<Mutex<HashMap<String, Arc<ProgressEmitter>>>>,
    active_upload_controllers: Mutex<HashMap<String, Arc<AbortController>>>,
    active_create_controllers: Mutex<HashMap<String, Arc<AbortController>>>,
}

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

impl FeedbackService {
    pub fn new(options: FeedbackServiceOptions) -> Self {
        let FeedbackServiceOptions {
            paths,
            env,
            settings,
            settings_loader,
            credentials,
            http,
            base_url,
            reveal_path,
            create_full_log_archive,
            now,
        } = options;
        let settings = match settings {
            Some(settings) => settings,
            None => match settings_loader {
                Some(loader) => loader(),
                None => load_settings_snapshot(&paths),
            },
        };
        let resolved_base_url = resolve_feedback_api_base_url(base_url.as_deref(), &env, &settings);
        let credentials: Arc<dyn CredentialAccess> =
            credentials.unwrap_or_else(|| match create_store(&paths) {
                Ok(store) => Arc::new(StoreCredentialAccess::new(store)),
                Err(error) => Arc::new(UnavailableCredentialAccess {
                    message: error.message,
                }),
            });
        let now: FeedbackNowFn = now.unwrap_or_else(|| Arc::new(system_now_ms));
        let http = default_http_client_slot(http, &paths);
        let http_client = FeedbackHttpClient::new(resolved_base_url, http, env, Arc::clone(&now));
        Self {
            paths,
            credentials,
            http: http_client,
            reveal_path,
            create_full_log_archive,
            now,
            upload_progress_emitters: Arc::new(Mutex::new(HashMap::new())),
            active_upload_controllers: Mutex::new(HashMap::new()),
            active_create_controllers: Mutex::new(HashMap::new()),
        }
    }

    /// Base URL currently used by the service (useful for diagnostics/tests).
    pub fn http_base_url(&self) -> String {
        self.http.base_url().to_owned()
    }

    fn now_ms(&self) -> i64 {
        (self.now)()
    }

    fn load_credential(&self, key: &str) -> ServiceResult<Option<String>> {
        Ok(self
            .credentials
            .load(key)?
            .map(|value| value.trim().to_owned())
            .filter(|value| !value.is_empty()))
    }

    fn load_request_auth(&self) -> ServiceResult<Option<RequestAuth>> {
        if let Some(jwt_token) = self.load_credential(WITCODE_JWT_TOKEN_KEY)? {
            return Ok(Some(RequestAuth {
                headers: user_request_auth_headers(&jwt_token),
                access_token: None,
            }));
        }
        if let Some(access_token) = self.load_credential(FEEDBACK_ACCESS_TOKEN_KEY)? {
            return Ok(Some(RequestAuth {
                headers: anonymous_request_auth_headers(&access_token),
                access_token: Some(access_token),
            }));
        }
        Ok(None)
    }

    fn require_request_auth(&self) -> ServiceResult<RequestAuth> {
        self.load_request_auth()?
            .ok_or_else(|| ServiceError::new("Missing feedback credential"))
    }

    async fn ensure_access_token(&self, signal: &AbortSignal) -> ServiceResult<String> {
        if let Some(stored) = self.load_credential(FEEDBACK_ACCESS_TOKEN_KEY)? {
            return Ok(stored);
        }
        let issued = self.http.issue_access_token(signal).await?;
        self.credentials
            .save_if_absent(FEEDBACK_ACCESS_TOKEN_KEY, &issued)
    }

    async fn discard_rejected_access_token(
        &self,
        auth: &RequestAuth,
        error: &ServiceError,
    ) -> ServiceResult<()> {
        if let Some(access_token) = &auth.access_token {
            if is_feedback_access_token_invalid_error(error) {
                self.credentials
                    .delete_if_value(FEEDBACK_ACCESS_TOKEN_KEY, access_token)?;
            }
        }
        Ok(())
    }

    async fn handle_auth_error<T>(
        &self,
        auth: &RequestAuth,
        result: ServiceResult<T>,
    ) -> ServiceResult<T> {
        if let Err(error) = &result {
            self.discard_rejected_access_token(auth, error).await?;
        }
        result
    }

    async fn create_ticket(&self, input: &Json, signal: &AbortSignal) -> ServiceResult<Json> {
        if let Some(jwt_token) = self.load_credential(WITCODE_JWT_TOKEN_KEY)? {
            let headers = user_request_auth_headers(&jwt_token);
            return self.http.create_ticket(input, &headers, signal).await;
        }
        let first_token = self.ensure_access_token(signal).await?;
        let first_auth = RequestAuth {
            headers: anonymous_request_auth_headers(&first_token),
            access_token: Some(first_token),
        };
        match self
            .http
            .create_ticket(input, &first_auth.headers, signal)
            .await
        {
            Ok(ticket) => Ok(ticket),
            Err(error) => {
                if !is_feedback_access_token_invalid_error(&error) {
                    return Err(error);
                }
                self.discard_rejected_access_token(&first_auth, &error)
                    .await?;
                let retry_token = self.ensure_access_token(signal).await?;
                let retry_auth = RequestAuth {
                    headers: anonymous_request_auth_headers(&retry_token),
                    access_token: Some(retry_token),
                };
                let result = self
                    .http
                    .create_ticket(input, &retry_auth.headers, signal)
                    .await;
                self.handle_auth_error(&retry_auth, result).await
            }
        }
    }

    /// `create(input, options?)`.
    pub async fn create(&self, input: Json, operation_id: Option<String>) -> ServiceResult<Json> {
        if !input.is_object() {
            return Err(ServiceError::new("Feedback create input must be an object"));
        }
        let device = match input.get("device") {
            Some(value) if !value.is_null() => value.clone(),
            _ => build_device_snapshot(),
        };
        let mut merged = input;
        if let Some(object) = merged.as_object_mut() {
            object.insert("device".to_owned(), device);
        }
        let operation_id = operation_id
            .map(|value| value.trim().to_owned())
            .filter(|value| !value.is_empty());
        let controller = Arc::new(AbortController::new());
        if let Some(operation_id) = &operation_id {
            let mut active = lock(&self.active_create_controllers);
            if let Some(previous) = active.get(operation_id) {
                previous.abort();
            }
            active.insert(operation_id.clone(), Arc::clone(&controller));
        }
        let result = {
            let signal = controller.signal();
            self.create_ticket(&merged, &signal).await
        };
        if let Some(operation_id) = &operation_id {
            let mut active = lock(&self.active_create_controllers);
            if let Some(current) = active.get(operation_id) {
                if Arc::ptr_eq(current, &controller) {
                    active.remove(operation_id);
                }
            }
        }
        result
    }

    /// `cancelCreate(operationId)`.
    pub fn cancel_create(&self, operation_id: &str) {
        let key = operation_id.trim();
        if key.is_empty() {
            return;
        }
        let controller = lock(&self.active_create_controllers).get(key).cloned();
        if let Some(controller) = controller {
            controller.abort();
        }
    }

    /// `list(query?)`.
    pub async fn list(&self, query: Option<Json>) -> ServiceResult<Json> {
        let Some(auth) = self.load_request_auth()? else {
            return Ok(json!({ "items": [], "total": 0 }));
        };
        let query = query.filter(|value| !value.is_null());
        let result = self.http.list(query.as_ref(), &auth.headers).await;
        self.handle_auth_error(&auth, result).await
    }

    /// `get(id)`.
    pub async fn get(&self, id: &str) -> ServiceResult<Json> {
        let auth = self.require_request_auth()?;
        let result = self.http.get(id, &auth.headers).await;
        self.handle_auth_error(&auth, result).await
    }

    /// `comment(id, body)`.
    pub async fn comment(&self, id: &str, body: &str) -> ServiceResult<Json> {
        let auth = self.require_request_auth()?;
        let result = self.http.comment(id, body, &auth.headers).await;
        self.handle_auth_error(&auth, result).await
    }

    /// `uploadAttachment(id, kind, file)`.
    pub async fn upload_attachment(
        &self,
        id: &str,
        kind: &str,
        file: &Json,
    ) -> ServiceResult<Json> {
        let auth = self.require_request_auth()?;
        let upload = parse_upload_file(file, kind)?;
        let options = FeedbackUploadFileOptions {
            auth_headers: auth.headers.clone(),
            message_id: upload.message_id,
            on_progress: None,
            signal: None,
        };
        let result = self
            .http
            .upload_file(
                id,
                kind,
                Path::new(&upload.path),
                &upload.filename,
                &upload.content_type,
                options,
            )
            .await;
        self.handle_auth_error(&auth, result).await
    }

    /// `uploadAttachmentWithProgress(id, kind, file, progressId)`.
    pub async fn upload_attachment_with_progress(
        &self,
        id: &str,
        kind: &str,
        file: &Json,
        progress_id: &str,
    ) -> ServiceResult<Json> {
        let auth = self.require_request_auth()?;
        let upload = parse_upload_file(file, kind)?;
        let emitter = self.get_progress_emitter(progress_id);
        emitter.fire(&json!({
            "id": progress_id,
            "phase": "preparing",
            "uploadedBytes": 0,
            "totalBytes": 0,
        }));
        let controller = Arc::new(AbortController::new());
        lock(&self.active_upload_controllers)
            .insert(progress_id.to_owned(), Arc::clone(&controller));
        let progress_emitter = Arc::clone(&emitter);
        let progress_key = progress_id.to_owned();
        let on_progress: crate::feedback::http_client::UploadProgressCallback =
            Arc::new(move |uploaded_bytes, total_bytes| {
                let phase = if uploaded_bytes >= total_bytes {
                    "complete"
                } else {
                    "uploading"
                };
                progress_emitter.fire(&json!({
                    "id": progress_key,
                    "phase": phase,
                    "uploadedBytes": uploaded_bytes,
                    "totalBytes": total_bytes,
                }));
            });
        let options = FeedbackUploadFileOptions {
            auth_headers: auth.headers.clone(),
            message_id: upload.message_id,
            on_progress: Some(on_progress),
            signal: Some(controller.signal()),
        };
        let result = self
            .http
            .upload_file(
                id,
                kind,
                Path::new(&upload.path),
                &upload.filename,
                &upload.content_type,
                options,
            )
            .await;
        if let Err(error) = &result {
            if is_upload_canceled_error(error) {
                emitter.fire(&json!({
                    "id": progress_id,
                    "phase": "canceled",
                    "uploadedBytes": 0,
                    "totalBytes": 0,
                }));
            }
        }
        lock(&self.active_upload_controllers).remove(progress_id);
        self.handle_auth_error(&auth, result).await
    }

    /// `cancelUpload(progressId)`.
    pub fn cancel_upload(&self, progress_id: &str) {
        let controller = lock(&self.active_upload_controllers)
            .get(progress_id)
            .cloned();
        if let Some(controller) = controller {
            controller.abort();
        }
    }

    /// `uploadAttachmentData(id, kind, file)`.
    pub async fn upload_attachment_data(
        &self,
        id: &str,
        kind: &str,
        file: &Json,
    ) -> ServiceResult<Json> {
        let auth = self.require_request_auth()?;
        let object = file
            .as_object()
            .ok_or_else(|| ServiceError::new("Feedback upload file must be an object"))?;
        let data_base64 = object
            .get("dataBase64")
            .and_then(Json::as_str)
            .ok_or_else(|| ServiceError::new("dataBase64 must be a string"))?;
        let filename_raw = object
            .get("filename")
            .and_then(Json::as_str)
            .ok_or_else(|| ServiceError::new("filename must be a string"))?;
        let content_type = object
            .get("contentType")
            .and_then(Json::as_str)
            .ok_or_else(|| ServiceError::new("contentType must be a string"))?;
        let message_id = optional_message_id(object.get("messageId"));
        let filename = basename_from_renderer(filename_raw);
        let filename = if filename.is_empty() {
            "attachment".to_owned()
        } else {
            filename
        };
        let attachment_root = self.paths.feedback_attachment_dir();
        tokio::fs::create_dir_all(&attachment_root)
            .await
            .map_err(|error| ServiceError::new(error.to_string()))?;
        let temp_dir = create_unique_temp_dir(&attachment_root).await?;
        let temp_path = temp_dir.join("content");
        let result = async {
            let bytes = decode_base64_lenient(data_base64);
            tokio::fs::write(&temp_path, bytes)
                .await
                .map_err(|error| ServiceError::new(error.to_string()))?;
            let options = FeedbackUploadFileOptions {
                auth_headers: auth.headers.clone(),
                message_id,
                on_progress: None,
                signal: None,
            };
            self.http
                .upload_file(id, kind, &temp_path, &filename, content_type, options)
                .await
        }
        .await;
        let _ = tokio::fs::remove_dir_all(&temp_dir).await;
        self.handle_auth_error(&auth, result).await
    }

    /// `attachLogsFromExport(id, options?)`.
    pub async fn attach_logs_from_export(&self, id: &str, full: bool) -> ServiceResult<Json> {
        let auth = self.require_request_auth()?;
        let archive = build_log_archive(
            &self.paths,
            full,
            self.create_full_log_archive.clone(),
            None,
            self.now_ms(),
        )
        .await?;
        let archive_path = archive.path.clone();
        let filename = basename_platform(&archive_path.to_string_lossy());
        let options = FeedbackUploadFileOptions {
            auth_headers: auth.headers.clone(),
            message_id: None,
            on_progress: None,
            signal: None,
        };
        let result = self
            .http
            .upload_file(
                id,
                "log",
                &archive_path,
                &filename,
                "application/zip",
                options,
            )
            .await;
        cleanup_log_archive(&archive_path);
        self.handle_auth_error(&auth, result).await
    }

    /// `getDeviceSnapshot()`.
    pub fn get_device_snapshot(&self) -> Json {
        build_device_snapshot()
    }

    /// `prepareCompactLogArchive(options?)`.
    pub async fn prepare_compact_log_archive(
        &self,
        full: bool,
        progress_id: Option<String>,
    ) -> ServiceResult<Json> {
        let progress_id = progress_id.filter(|id| !id.is_empty());
        let on_progress: Option<ProgressCallback> = progress_id.as_ref().map(|id| {
            let emitter = self.get_progress_emitter(id);
            let key = id.clone();
            let callback: ProgressCallback = Arc::new(move |processed, total| {
                emitter.fire(&json!({
                    "id": key,
                    "phase": "preparing",
                    "uploadedBytes": processed,
                    "totalBytes": total,
                }));
            });
            callback
        });
        let archive = build_log_archive(
            &self.paths,
            full,
            self.create_full_log_archive.clone(),
            on_progress,
            self.now_ms(),
        )
        .await?;
        Ok(archive.to_json())
    }

    /// `cleanupPreparedLogArchive(path)`.
    pub fn cleanup_prepared_log_archive(&self, path: &str) {
        cleanup_log_archive(Path::new(path));
    }

    /// `revealLogArchive(path)`.
    pub async fn reveal_log_archive(&self, path: &str) -> ServiceResult<()> {
        if let Some(hook) = self.reveal_path.clone() {
            hook(path.to_owned()).await?;
        }
        Ok(())
    }

    fn get_progress_emitter(&self, id: &str) -> Arc<ProgressEmitter> {
        let mut emitters = lock(&self.upload_progress_emitters);
        if let Some(existing) = emitters.get(id) {
            return Arc::clone(existing);
        }
        let emitter = Arc::new(ProgressEmitter::new());
        emitters.insert(id.to_owned(), Arc::clone(&emitter));
        emitter
    }

    /// Subscribes to `onDynamicUploadProgress(id)`.
    pub fn subscribe_upload_progress(&self, id: &str, listener: EventListener) -> Subscription {
        let emitter = self.get_progress_emitter(id);
        let listener_id = emitter.add(listener);
        let key = id.to_owned();
        let emitters = Arc::clone(&self.upload_progress_emitters);
        Subscription::new(move || {
            let empty = emitter.remove(listener_id);
            if empty {
                let mut guard = lock(&emitters);
                if let Some(current) = guard.get(&key) {
                    if Arc::ptr_eq(current, &emitter) {
                        guard.remove(&key);
                    }
                }
            }
        })
    }
}

struct ParsedUploadFile {
    path: String,
    filename: String,
    content_type: String,
    message_id: Option<String>,
}

fn optional_message_id(value: Option<&Json>) -> Option<String> {
    match value {
        Some(Json::String(text)) if !text.is_empty() => Some(text.clone()),
        _ => None,
    }
}

fn nullish_string_field(object: &Map<String, Json>, key: &str) -> Option<String> {
    match object.get(key) {
        None | Some(Json::Null) => None,
        Some(Json::String(text)) => Some(text.clone()),
        Some(other) => Some(other.to_string()),
    }
}

fn parse_upload_file(file: &Json, kind: &str) -> ServiceResult<ParsedUploadFile> {
    let object = file
        .as_object()
        .ok_or_else(|| ServiceError::new("Feedback upload file must be an object"))?;
    let path = object
        .get("path")
        .and_then(Json::as_str)
        .ok_or_else(|| ServiceError::new("file.path must be a string"))?
        .to_owned();
    let filename =
        nullish_string_field(object, "filename").unwrap_or_else(|| basename_platform(&path));
    let content_type = nullish_string_field(object, "contentType").unwrap_or_else(|| {
        if kind == "image" {
            "image/png".to_owned()
        } else {
            "application/zip".to_owned()
        }
    });
    let message_id = optional_message_id(object.get("messageId"));
    Ok(ParsedUploadFile {
        path,
        filename,
        content_type,
        message_id,
    })
}

fn basename_from_renderer(filename: &str) -> String {
    let normalized = filename.replace('\\', "/");
    let trimmed = normalized.trim_end_matches('/');
    if trimmed.is_empty() {
        return String::new();
    }
    trimmed.rsplit('/').next().unwrap_or(trimmed).to_owned()
}

fn decode_base64_lenient(input: &str) -> Vec<u8> {
    let mut cleaned = String::with_capacity(input.len());
    for character in input.chars() {
        match character {
            'A'..='Z' | 'a'..='z' | '0'..='9' | '+' | '/' => cleaned.push(character),
            '-' => cleaned.push('+'),
            '_' => cleaned.push('/'),
            _ => {}
        }
    }
    while !cleaned.len().is_multiple_of(4) {
        cleaned.push('=');
    }
    base64::engine::general_purpose::STANDARD
        .decode(cleaned.as_bytes())
        .unwrap_or_default()
}

async fn create_unique_temp_dir(root: &Path) -> ServiceResult<PathBuf> {
    for _ in 0..64 {
        let id = uuid::Uuid::new_v4().simple().to_string();
        let candidate = root.join(format!("attachment-{}", &id[..12]));
        match tokio::fs::create_dir(&candidate).await {
            Ok(()) => return Ok(candidate),
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(error) => return Err(ServiceError::new(error.to_string())),
        }
    }
    Err(ServiceError::new(
        "Unable to create feedback attachment temp directory",
    ))
}

// ── Channel adapter ─────────────────────────────────────────────────────────

pub struct FeedbackChannel {
    service: Arc<FeedbackService>,
}

fn truthy_json(value: &Json) -> bool {
    match value {
        Json::Null => false,
        Json::Bool(flag) => *flag,
        Json::Number(number) => number.as_f64().map(|value| value != 0.0).unwrap_or(false),
        Json::String(text) => !text.is_empty(),
        Json::Array(_) | Json::Object(_) => true,
    }
}

fn required_object_arg(args: &[&Value], index: usize, name: &str) -> Result<Json, Error> {
    let value = required_arg(args, index, name)?;
    let json = value_to_json(value);
    if json.is_object() {
        Ok(json)
    } else {
        Err(Error::new(format!(
            "{name} must be an object (got {})",
            json_type_name(&json)
        )))
    }
}

fn optional_options_arg(
    args: &[&Value],
    index: usize,
    name: &str,
) -> Result<Option<Map<String, Json>>, Error> {
    match optional_arg(args, index) {
        None | Some(Value::Null) | Some(Value::Undefined) => Ok(None),
        Some(value) => {
            let json = value_to_json(value);
            match json {
                Json::Object(map) => Ok(Some(map)),
                other => Err(Error::new(format!(
                    "{name} must be an object (got {})",
                    json_type_name(&other)
                ))),
            }
        }
    }
}

fn options_truthy(options: &Option<Map<String, Json>>, key: &str) -> bool {
    options
        .as_ref()
        .and_then(|map| map.get(key))
        .map(truthy_json)
        .unwrap_or(false)
}

fn options_string(options: &Option<Map<String, Json>>, key: &str) -> Result<Option<String>, Error> {
    match options.as_ref().and_then(|map| map.get(key)) {
        None | Some(Json::Null) => Ok(None),
        Some(Json::String(text)) => Ok(Some(text.clone())),
        Some(other) => Err(Error::new(format!(
            "{key} must be a string (got {})",
            json_type_name(other)
        ))),
    }
}

impl FeedbackChannel {
    pub fn new(service: Arc<FeedbackService>) -> Self {
        Self { service }
    }

    pub fn service(&self) -> &Arc<FeedbackService> {
        &self.service
    }

    fn subscribe(
        &self,
        event: &str,
        arg: &Value,
        listener: EventListener,
    ) -> Result<Subscription, Error> {
        match event {
            "onDynamicUploadProgress" => {
                let id = match arg {
                    Value::String(id) => id.clone(),
                    _ => "undefined".to_owned(),
                };
                Ok(self.service.subscribe_upload_progress(&id, listener))
            }
            other => Err(event_not_found(other)),
        }
    }

    async fn dispatch(&self, command: &str, arg: &Value) -> Result<Value, Error> {
        let args = args_from_value(arg);
        match command {
            "create" => {
                let input = required_object_arg(&args, 0, "input")?;
                let options = optional_options_arg(&args, 1, "options")?;
                let operation_id = options_string(&options, "operationId")?;
                let detail = self
                    .service
                    .create(input, operation_id)
                    .await
                    .map_err(crate::wire::service_error_to_rpc)?;
                Ok(json_to_value(detail))
            }
            "cancelCreate" => {
                let operation_id =
                    string_arg(required_arg(&args, 0, "operationId")?, "operationId")?;
                self.service.cancel_create(&operation_id);
                Ok(Value::Undefined)
            }
            "list" => {
                let query = optional_arg(&args, 0).map(value_to_json);
                let result = self
                    .service
                    .list(query)
                    .await
                    .map_err(crate::wire::service_error_to_rpc)?;
                Ok(json_to_value(result))
            }
            "get" => {
                let id = string_arg(required_arg(&args, 0, "id")?, "id")?;
                let detail = self
                    .service
                    .get(&id)
                    .await
                    .map_err(crate::wire::service_error_to_rpc)?;
                Ok(json_to_value(detail))
            }
            "comment" => {
                let id = string_arg(required_arg(&args, 0, "id")?, "id")?;
                let body = string_arg(required_arg(&args, 1, "body")?, "body")?;
                let comment = self
                    .service
                    .comment(&id, &body)
                    .await
                    .map_err(crate::wire::service_error_to_rpc)?;
                Ok(json_to_value(comment))
            }
            "uploadAttachment" => {
                let id = string_arg(required_arg(&args, 0, "id")?, "id")?;
                let kind = string_arg(required_arg(&args, 1, "kind")?, "kind")?;
                let file = required_object_arg(&args, 2, "file")?;
                let attachment = self
                    .service
                    .upload_attachment(&id, &kind, &file)
                    .await
                    .map_err(crate::wire::service_error_to_rpc)?;
                Ok(json_to_value(attachment))
            }
            "uploadAttachmentWithProgress" => {
                let id = string_arg(required_arg(&args, 0, "id")?, "id")?;
                let kind = string_arg(required_arg(&args, 1, "kind")?, "kind")?;
                let file = required_object_arg(&args, 2, "file")?;
                let progress_id = string_arg(required_arg(&args, 3, "progressId")?, "progressId")?;
                let attachment = self
                    .service
                    .upload_attachment_with_progress(&id, &kind, &file, &progress_id)
                    .await
                    .map_err(crate::wire::service_error_to_rpc)?;
                Ok(json_to_value(attachment))
            }
            "cancelUpload" => {
                let progress_id = string_arg(required_arg(&args, 0, "progressId")?, "progressId")?;
                self.service.cancel_upload(&progress_id);
                Ok(Value::Undefined)
            }
            "uploadAttachmentData" => {
                let id = string_arg(required_arg(&args, 0, "id")?, "id")?;
                let kind = string_arg(required_arg(&args, 1, "kind")?, "kind")?;
                let file = required_object_arg(&args, 2, "file")?;
                let attachment = self
                    .service
                    .upload_attachment_data(&id, &kind, &file)
                    .await
                    .map_err(crate::wire::service_error_to_rpc)?;
                Ok(json_to_value(attachment))
            }
            "attachLogsFromExport" => {
                let id = string_arg(required_arg(&args, 0, "id")?, "id")?;
                let options = optional_options_arg(&args, 1, "options")?;
                let full = options_truthy(&options, "full");
                let attachment = self
                    .service
                    .attach_logs_from_export(&id, full)
                    .await
                    .map_err(crate::wire::service_error_to_rpc)?;
                Ok(json_to_value(attachment))
            }
            "getDeviceSnapshot" => Ok(json_to_value(self.service.get_device_snapshot())),
            "prepareCompactLogArchive" => {
                let options = optional_options_arg(&args, 0, "options")?;
                let full = options_truthy(&options, "full");
                let progress_id = options_string(&options, "progressId")?;
                let archive = self
                    .service
                    .prepare_compact_log_archive(full, progress_id)
                    .await
                    .map_err(crate::wire::service_error_to_rpc)?;
                Ok(json_to_value(archive))
            }
            "cleanupPreparedLogArchive" => {
                let path = string_arg(required_arg(&args, 0, "path")?, "path")?;
                self.service.cleanup_prepared_log_archive(&path);
                Ok(Value::Undefined)
            }
            "revealLogArchive" => {
                let path = string_arg(required_arg(&args, 0, "path")?, "path")?;
                self.service
                    .reveal_log_archive(&path)
                    .await
                    .map_err(crate::wire::service_error_to_rpc)?;
                Ok(Value::Undefined)
            }
            other => Err(method_not_found(other)),
        }
    }
}

impl<C: Send + Sync + 'static> ServerChannel<C> for FeedbackChannel {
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
        arg: Value,
        listener: EventListener,
    ) -> Result<Subscription, Error> {
        self.subscribe(event, &arg, listener)
    }
}

pub fn register_feedback_channel<C: Send + Sync + 'static>(
    server: &ChannelServer<C>,
    service: Arc<FeedbackService>,
) {
    server.register_channel(FEEDBACK, Arc::new(FeedbackChannel::new(service)));
}
