//! `prompt-attachment-transfer` service channel.
//!
//! Mirrors the upstream local zero-copy service and the remote desktop host
//! service (`promptAttachmentTransferService.ts`): chunked upload through an
//! injectable backend, throttled progress events keyed by `operationId`,
//! replacement/cancel/cleanup semantics and persisted temporary transfer state.

use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use serde::{Deserialize, Serialize};
use serde_json::Value as Json;
use tokio::io::AsyncReadExt;
use tokio::sync::watch;
use witcode_rpc::{
    BoxFuture, CancellationToken, ChannelServer, Error, EventListener, ServerChannel, Subscription,
    Value,
};
use witcode_shared::channels::service_channels::PROMPT_ATTACHMENT_TRANSFER;
use witcode_storage::atomic_file::{atomic_write_json, AtomicWriteOptions};
use witcode_storage::paths::WitcodePaths;

use crate::error::{ServiceError, ServiceResult};
use crate::util::{lock, now_ms, StaticFuture};
use crate::wire::{
    args_from_value, event_not_found, json_f64, json_to_value, method_not_found, required_arg,
    required_string_arg, value_to_json,
};

pub const DEFAULT_CHUNK_SIZE: usize = 256 * 1024;
pub const DEFAULT_PROGRESS_MIN_INTERVAL_MS: i64 = 100;
pub const ABORT_ERROR_NAME: &str = "AbortError";

pub fn aborted_error() -> ServiceError {
    ServiceError::named(ABORT_ERROR_NAME, "Remote attachment transfer canceled")
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum PromptAttachmentTransferPhase {
    Uploading,
    Committing,
    Complete,
    Canceled,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PromptAttachmentTransferProgress {
    pub operation_id: String,
    pub phase: PromptAttachmentTransferPhase,
    pub uploaded_bytes: i64,
    pub total_bytes: i64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PromptAttachmentStageParams {
    pub operation_id: String,
    pub session_id: String,
    pub workspace_path: String,
    pub workspace_identity: Option<String>,
    pub remote_session_id: Option<String>,
    pub local_path: String,
    pub file_name: String,
    pub mime: String,
    pub size_bytes: Option<i64>,
}

fn optional_string_field(
    object: &serde_json::Map<String, Json>,
    key: &str,
) -> Result<Option<String>, String> {
    match object.get(key) {
        None | Some(Json::Null) => Ok(None),
        Some(Json::String(value)) => Ok(Some(value.clone())),
        Some(_) => Err(format!("{key} must be a string")),
    }
}

fn required_string_field(
    object: &serde_json::Map<String, Json>,
    key: &str,
) -> Result<String, String> {
    match object.get(key) {
        Some(Json::String(value)) => Ok(value.clone()),
        Some(_) => Err(format!("{key} must be a string")),
        None => Err(format!("{key} is required")),
    }
}

impl PromptAttachmentStageParams {
    pub fn from_json(value: &Json) -> Result<Self, String> {
        let object = value
            .as_object()
            .ok_or_else(|| "params must be an object".to_owned())?;
        let size_bytes = match object.get("sizeBytes") {
            None | Some(Json::Null) => None,
            Some(raw) => {
                let number = json_f64(raw)
                    .filter(|number| number.is_finite())
                    .ok_or_else(|| "sizeBytes must be a number".to_owned())?;
                Some(number.trunc() as i64)
            }
        };
        Ok(Self {
            operation_id: required_string_field(object, "operationId")?,
            session_id: required_string_field(object, "sessionId")?,
            workspace_path: required_string_field(object, "workspacePath")?,
            workspace_identity: optional_string_field(object, "workspaceIdentity")?,
            remote_session_id: optional_string_field(object, "remoteSessionId")?,
            local_path: required_string_field(object, "localPath")?,
            file_name: required_string_field(object, "fileName")?,
            mime: required_string_field(object, "mime")?,
            size_bytes,
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PromptAttachmentStageResult {
    pub operation_id: String,
    #[serde(rename = "ref")]
    pub ref_path: String,
    pub bytes: i64,
    pub staged: bool,
}

/// Metadata handed to a remote transfer backend for one attachment.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PromptAttachmentUploadMetadata {
    pub operation_id: String,
    pub session_id: String,
    pub workspace_path: String,
    pub workspace_identity: Option<String>,
    pub remote_session_id: Option<String>,
    pub local_path: String,
    pub file_name: String,
    pub mime: String,
    pub size_bytes: Option<i64>,
    /// `image` when the mime starts with `image/`, otherwise `file`.
    pub kind: String,
    pub workspace_key: String,
    pub trace_id: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PromptAttachmentUploadHandle {
    pub upload_id: String,
}

/// Injectable remote transfer backend (chunked upload + cleanup).
pub trait PromptAttachmentRemoteBackend: Send + Sync + 'static {
    fn begin_upload(
        &self,
        metadata: PromptAttachmentUploadMetadata,
        total_bytes: i64,
    ) -> StaticFuture<ServiceResult<PromptAttachmentUploadHandle>>;

    fn upload_chunk(
        &self,
        upload_id: String,
        chunk_index: u64,
        offset: u64,
        data: Vec<u8>,
    ) -> StaticFuture<ServiceResult<()>>;

    fn commit_upload(
        &self,
        upload_id: String,
        total_bytes: i64,
    ) -> StaticFuture<ServiceResult<String>>;

    fn abort_upload(&self, upload_id: String) -> StaticFuture<ServiceResult<()>>;

    fn cleanup_ref(&self, ref_path: String) -> StaticFuture<ServiceResult<()>>;
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PromptAttachmentScope {
    pub workspace_path: String,
    pub workspace_identity: Option<String>,
    pub remote_session_id: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct PersistedTransfer {
    operation_id: String,
    session_id: String,
    workspace_path: String,
    #[serde(default)]
    workspace_identity: Option<String>,
    #[serde(default)]
    remote_session_id: Option<String>,
    local_path: String,
    file_name: String,
    mime: String,
    bytes: i64,
    staged: bool,
    #[serde(default)]
    ref_path: Option<String>,
    #[serde(default)]
    upload_id: Option<String>,
    phase: String,
    #[serde(default)]
    generation: u64,
    created_at: i64,
    updated_at: i64,
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct PersistedState {
    #[serde(default)]
    transfers: BTreeMap<String, PersistedTransfer>,
}

struct PersistedStateRef<'a> {
    transfers: &'a BTreeMap<String, PersistedTransfer>,
}

impl Serialize for PersistedStateRef<'_> {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        use serde::ser::SerializeStruct;
        let mut state = serializer.serialize_struct("PersistedStateRef", 1)?;
        state.serialize_field("transfers", self.transfers)?;
        state.end()
    }
}

#[derive(Default)]
struct StageMutable {
    upload_id: Option<String>,
    ref_path: Option<String>,
    bytes: i64,
}

struct StageSlot {
    generation: u64,
    cancel_tx: watch::Sender<bool>,
    state: Mutex<StageMutable>,
}

type PromptAttachmentNowFn = Arc<dyn Fn() -> i64 + Send + Sync>;

pub struct PromptAttachmentTransferServiceOptions {
    pub state_dir: PathBuf,
    pub backend: Option<Arc<dyn PromptAttachmentRemoteBackend>>,
    pub chunk_size: usize,
    pub progress_min_interval_ms: i64,
    pub scope: Option<PromptAttachmentScope>,
    pub now: Option<PromptAttachmentNowFn>,
}

impl PromptAttachmentTransferServiceOptions {
    pub fn new(state_dir: impl Into<PathBuf>) -> Self {
        Self {
            state_dir: state_dir.into(),
            backend: None,
            chunk_size: DEFAULT_CHUNK_SIZE,
            progress_min_interval_ms: DEFAULT_PROGRESS_MIN_INTERVAL_MS,
            scope: None,
            now: None,
        }
    }

    pub fn for_paths(paths: &WitcodePaths) -> Self {
        Self::new(
            paths
                .data_root_dir()
                .join("tmp")
                .join("prompt-attachment-transfers"),
        )
    }

    pub fn with_backend(mut self, backend: Arc<dyn PromptAttachmentRemoteBackend>) -> Self {
        self.backend = Some(backend);
        self
    }

    pub fn with_chunk_size(mut self, chunk_size: usize) -> Self {
        self.chunk_size = chunk_size.max(1);
        self
    }

    pub fn with_progress_min_interval_ms(mut self, interval_ms: i64) -> Self {
        self.progress_min_interval_ms = interval_ms.max(0);
        self
    }

    pub fn with_scope(mut self, scope: PromptAttachmentScope) -> Self {
        self.scope = Some(scope);
        self
    }

    pub fn with_now(mut self, now: PromptAttachmentNowFn) -> Self {
        self.now = Some(now);
        self
    }
}

struct Inner {
    state_dir: PathBuf,
    state_file: PathBuf,
    backend: Option<Arc<dyn PromptAttachmentRemoteBackend>>,
    chunk_size: usize,
    progress_min_interval_ms: i64,
    scope: Option<PromptAttachmentScope>,
    now: PromptAttachmentNowFn,
    records: Mutex<BTreeMap<String, PersistedTransfer>>,
    active: Mutex<HashMap<String, Arc<StageSlot>>>,
    listeners: Mutex<HashMap<String, Vec<(u64, EventListener)>>>,
    next_listener_id: AtomicU64,
    next_generation: AtomicU64,
    disposed: AtomicBool,
}

impl Inner {
    fn now(&self) -> i64 {
        (self.now)()
    }

    fn write_state(&self, records: &BTreeMap<String, PersistedTransfer>) -> ServiceResult<()> {
        std::fs::create_dir_all(&self.state_dir)?;
        let state = PersistedStateRef { transfers: records };
        atomic_write_json(&self.state_file, &state, &AtomicWriteOptions::default())?;
        Ok(())
    }

    fn persist_current(&self, records: &BTreeMap<String, PersistedTransfer>) -> ServiceResult<()> {
        self.write_state(records)
    }

    fn update_record(
        &self,
        operation_id: &str,
        generation: u64,
        update: impl FnOnce(&mut PersistedTransfer),
    ) -> ServiceResult<()> {
        let mut records = lock(&self.records);
        let Some(record) = records.get_mut(operation_id) else {
            return Ok(());
        };
        if record.generation != generation {
            return Ok(());
        }
        update(record);
        record.updated_at = self.now();
        self.write_state(&records)
    }

    fn remove_record_if_generation(
        &self,
        operation_id: &str,
        generation: u64,
    ) -> ServiceResult<()> {
        let mut records = lock(&self.records);
        let matches = records
            .get(operation_id)
            .is_some_and(|record| record.generation == generation);
        if matches {
            records.remove(operation_id);
            self.write_state(&records)?;
        }
        Ok(())
    }

    fn emit_progress(&self, operation_id: &str, progress: PromptAttachmentTransferProgress) {
        let listeners: Vec<EventListener> = {
            let listeners = lock(&self.listeners);
            listeners
                .get(operation_id)
                .map(|entries| {
                    entries
                        .iter()
                        .map(|(_, listener)| Arc::clone(listener))
                        .collect()
                })
                .unwrap_or_default()
        };
        if listeners.is_empty() {
            return;
        }
        let Ok(value) = serde_json::to_value(&progress) else {
            return;
        };
        let value = json_to_value(value);
        for listener in listeners {
            listener(value.clone());
        }
    }

    fn ensure_current(&self, operation_id: &str, generation: u64) -> ServiceResult<()> {
        if self.disposed.load(Ordering::SeqCst) {
            return Err(aborted_error());
        }
        let active = lock(&self.active);
        let current = active
            .get(operation_id)
            .is_some_and(|slot| slot.generation == generation && !*slot.cancel_tx.borrow());
        if current {
            Ok(())
        } else {
            Err(aborted_error())
        }
    }

    pub async fn stage(
        self: &Arc<Self>,
        params: PromptAttachmentStageParams,
    ) -> ServiceResult<PromptAttachmentStageResult> {
        if self.disposed.load(Ordering::SeqCst) {
            return Err(ServiceError::new("Attachment transfer is disposed"));
        }
        if let Some(scope) = &self.scope {
            if params.workspace_path != scope.workspace_path
                || params.workspace_identity != scope.workspace_identity
                || params.remote_session_id != scope.remote_session_id
            {
                return Err(ServiceError::new("Remote attachment scope mismatch"));
            }
        }
        match self.backend.clone() {
            Some(backend) => self.stage_remote(backend, params).await,
            None => self.stage_local(params),
        }
    }

    fn stage_local(
        &self,
        params: PromptAttachmentStageParams,
    ) -> ServiceResult<PromptAttachmentStageResult> {
        let bytes = match params.size_bytes.filter(|size| *size > 0) {
            Some(size) => size,
            None => std::fs::metadata(&params.local_path)
                .map(|metadata| metadata.len() as i64)
                .unwrap_or(0),
        };
        let now = self.now();
        let generation = self.next_generation.fetch_add(1, Ordering::SeqCst) + 1;
        let record = PersistedTransfer {
            operation_id: params.operation_id.clone(),
            session_id: params.session_id,
            workspace_path: params.workspace_path,
            workspace_identity: params.workspace_identity,
            remote_session_id: params.remote_session_id,
            local_path: params.local_path.clone(),
            file_name: params.file_name,
            mime: params.mime,
            bytes,
            staged: false,
            ref_path: Some(params.local_path.clone()),
            upload_id: None,
            phase: "local".to_owned(),
            generation,
            created_at: now,
            updated_at: now,
        };
        {
            let mut records = lock(&self.records);
            records.insert(params.operation_id.clone(), record);
            self.persist_current(&records)?;
        }
        Ok(PromptAttachmentStageResult {
            operation_id: params.operation_id,
            ref_path: params.local_path,
            bytes,
            staged: false,
        })
    }

    async fn stage_remote(
        self: &Arc<Self>,
        backend: Arc<dyn PromptAttachmentRemoteBackend>,
        params: PromptAttachmentStageParams,
    ) -> ServiceResult<PromptAttachmentStageResult> {
        let operation_id = params.operation_id.clone();
        let generation = self.next_generation.fetch_add(1, Ordering::SeqCst) + 1;
        let now = self.now();
        let declared_bytes = params.size_bytes.unwrap_or(0).max(0);

        let previous_active = lock(&self.active).remove(&operation_id);
        let previous_record = lock(&self.records).remove(&operation_id);
        if let Some(previous_active) = &previous_active {
            let _ = previous_active.cancel_tx.send(true);
            // If the previous persisted record already carries a committed ref,
            // this stage cleans that ref up below; clear the duplicate reference
            // from the old slot so it is not cleaned twice.
            if previous_record
                .as_ref()
                .is_some_and(|record| record.staged && record.ref_path.is_some())
            {
                let mut previous_state = lock(&previous_active.state);
                previous_state.ref_path = None;
            }
        }

        let record = PersistedTransfer {
            operation_id: operation_id.clone(),
            session_id: params.session_id.clone(),
            workspace_path: params.workspace_path.clone(),
            workspace_identity: params.workspace_identity.clone(),
            remote_session_id: params.remote_session_id.clone(),
            local_path: params.local_path.clone(),
            file_name: params.file_name.clone(),
            mime: params.mime.clone(),
            bytes: declared_bytes,
            staged: false,
            ref_path: None,
            upload_id: None,
            phase: "uploading".to_owned(),
            generation,
            created_at: now,
            updated_at: now,
        };
        let (cancel_tx, mut cancel_rx) = watch::channel(false);
        let slot = Arc::new(StageSlot {
            generation,
            cancel_tx,
            state: Mutex::new(StageMutable {
                upload_id: None,
                ref_path: None,
                bytes: declared_bytes,
            }),
        });
        lock(&self.active).insert(operation_id.clone(), Arc::clone(&slot));
        {
            let mut records = lock(&self.records);
            records.insert(operation_id.clone(), record);
            if let Err(error) = self.persist_current(&records) {
                records.remove(&operation_id);
                lock(&self.active).remove(&operation_id);
                return Err(error);
            }
        }

        let outcome: ServiceResult<PromptAttachmentStageResult> = async {
            // Replacement cleanup: abort the previous remote ref (if any).
            if let Some(previous_record) = &previous_record {
                if previous_record.staged {
                    if let Some(ref_path) = &previous_record.ref_path {
                        backend.cleanup_ref(ref_path.clone()).await?;
                    }
                }
            }
            let metadata_len = tokio::fs::metadata(&params.local_path)
                .await
                .map_err(|error| ServiceError::new(error.to_string()))?
                .len() as i64;
            let total = declared_bytes.max(metadata_len);
            {
                let mut state = lock(&slot.state);
                state.bytes = total;
            }
            self.update_record(&operation_id, generation, |record| {
                record.bytes = total;
            })?;
            let workspace_key = params
                .workspace_identity
                .as_deref()
                .map(str::trim)
                .filter(|identity| !identity.is_empty())
                .map(str::to_owned)
                .unwrap_or_else(|| params.workspace_path.clone());
            let metadata = PromptAttachmentUploadMetadata {
                operation_id: operation_id.clone(),
                session_id: params.session_id.clone(),
                workspace_path: params.workspace_path.clone(),
                workspace_identity: params.workspace_identity.clone(),
                remote_session_id: params.remote_session_id.clone(),
                local_path: params.local_path.clone(),
                file_name: params.file_name.clone(),
                mime: params.mime.clone(),
                size_bytes: params.size_bytes,
                kind: if params.mime.starts_with("image/") {
                    "image".to_owned()
                } else {
                    "file".to_owned()
                },
                workspace_key: workspace_key.clone(),
                trace_id: format!(
                    "{}\u{0}{}\u{0}{}",
                    workspace_key,
                    params.remote_session_id.clone().unwrap_or_default(),
                    operation_id
                ),
            };
            let handle =
                select_cancel(backend.begin_upload(metadata, total), &mut cancel_rx).await?;
            lock(&slot.state).upload_id = Some(handle.upload_id.clone());
            self.update_record(&operation_id, generation, |record| {
                record.upload_id = Some(handle.upload_id.clone());
            })?;

            let mut file = tokio::fs::File::open(&params.local_path)
                .await
                .map_err(|error| ServiceError::new(error.to_string()))?;
            let mut buffer = vec![0_u8; self.chunk_size.max(1)];
            let mut chunk_index: u64 = 0;
            let mut offset: u64 = 0;
            let mut uploaded: i64 = 0;
            let mut last_percent: i64 = -1;
            let mut last_emitted_at: i64 = 0;
            loop {
                self.ensure_current(&operation_id, generation)?;
                let read = file
                    .read(&mut buffer)
                    .await
                    .map_err(|error| ServiceError::new(error.to_string()))?;
                if read == 0 {
                    break;
                }
                let chunk = buffer[..read].to_vec();
                select_cancel(
                    backend.upload_chunk(handle.upload_id.clone(), chunk_index, offset, chunk),
                    &mut cancel_rx,
                )
                .await?;
                uploaded += read as i64;
                offset += read as u64;
                chunk_index += 1;
                let total_now = total.max(uploaded);
                let percent = if total_now > 0 {
                    (uploaded * 100) / total_now
                } else {
                    0
                };
                let now = self.now();
                if percent > last_percent || now - last_emitted_at >= self.progress_min_interval_ms
                {
                    last_percent = last_percent.max(percent);
                    last_emitted_at = now;
                    self.emit_progress(
                        &operation_id,
                        PromptAttachmentTransferProgress {
                            operation_id: operation_id.clone(),
                            phase: PromptAttachmentTransferPhase::Uploading,
                            uploaded_bytes: uploaded,
                            total_bytes: total_now,
                        },
                    );
                }
            }
            self.ensure_current(&operation_id, generation)?;
            let commit = select_cancel(
                backend.commit_upload(handle.upload_id.clone(), total),
                &mut cancel_rx,
            )
            .await?;
            let ref_path = commit.trim().to_owned();
            if ref_path.is_empty() {
                return Err(ServiceError::new(
                    "Remote attachment staging returned no path",
                ));
            }
            lock(&slot.state).ref_path = Some(ref_path.clone());
            self.update_record(&operation_id, generation, |record| {
                record.ref_path = Some(ref_path.clone());
                record.staged = true;
                record.phase = "committed".to_owned();
            })?;
            for phase in [
                PromptAttachmentTransferPhase::Committing,
                PromptAttachmentTransferPhase::Complete,
            ] {
                self.ensure_current(&operation_id, generation)?;
                self.emit_progress(
                    &operation_id,
                    PromptAttachmentTransferProgress {
                        operation_id: operation_id.clone(),
                        phase,
                        uploaded_bytes: total,
                        total_bytes: total,
                    },
                );
            }
            Ok(PromptAttachmentStageResult {
                operation_id: operation_id.clone(),
                ref_path,
                bytes: total,
                staged: true,
            })
        }
        .await;

        match outcome {
            Ok(result) => {
                let mut active = lock(&self.active);
                if active
                    .get(&operation_id)
                    .is_some_and(|entry| entry.generation == generation)
                {
                    active.remove(&operation_id);
                }
                Ok(result)
            }
            Err(error) => {
                let aborted = error.name == ABORT_ERROR_NAME;
                let was_current = {
                    let mut active = lock(&self.active);
                    let current = active
                        .get(&operation_id)
                        .is_some_and(|entry| entry.generation == generation);
                    if current {
                        active.remove(&operation_id);
                    }
                    current
                };
                let (upload_id, ref_path, bytes) = {
                    let mut state = lock(&slot.state);
                    (state.upload_id.take(), state.ref_path.take(), state.bytes)
                };
                if aborted && was_current {
                    self.emit_progress(
                        &operation_id,
                        PromptAttachmentTransferProgress {
                            operation_id: operation_id.clone(),
                            phase: PromptAttachmentTransferPhase::Canceled,
                            uploaded_bytes: 0,
                            total_bytes: bytes,
                        },
                    );
                }
                if let Some(upload_id) = upload_id {
                    if let Err(cleanup_error) = backend.abort_upload(upload_id).await {
                        tracing::warn!(%cleanup_error, "prompt attachment abort upload failed");
                    }
                }
                if let Some(ref_path) = ref_path {
                    if let Err(cleanup_error) = backend.cleanup_ref(ref_path).await {
                        tracing::warn!(%cleanup_error, "prompt attachment cleanup ref failed");
                    }
                }
                if let Err(cleanup_error) =
                    self.remove_record_if_generation(&operation_id, generation)
                {
                    tracing::warn!(%cleanup_error, "prompt attachment state cleanup failed");
                }
                if aborted {
                    Err(aborted_error())
                } else {
                    Err(error)
                }
            }
        }
    }

    pub fn adopt(&self, operation_id: &str) -> ServiceResult<()> {
        let mut records = lock(&self.records);
        let adoptable = records
            .get(operation_id)
            .and_then(|record| record.ref_path.as_deref())
            .is_some_and(|path| !path.is_empty());
        if adoptable {
            records.remove(operation_id);
            self.persist_current(&records)?;
        }
        Ok(())
    }

    pub async fn cancel(&self, operation_id: &str) -> ServiceResult<()> {
        let active_slot = lock(&self.active).remove(operation_id);
        let record = {
            let mut records = lock(&self.records);
            let removed = records.remove(operation_id);
            if removed.is_some() {
                self.persist_current(&records)?;
            }
            removed
        };
        if self.backend.is_none() {
            // Local zero-copy mode: forget tracking state, never touch the
            // user's local file and never fabricate progress events.
            if let Some(slot) = active_slot {
                let _ = slot.cancel_tx.send(true);
                let mut state = lock(&slot.state);
                state.upload_id = None;
                state.ref_path = None;
            }
            return Ok(());
        }
        let Some(backend) = self.backend.clone() else {
            return Ok(());
        };
        if active_slot.is_none() && record.is_none() {
            return Ok(());
        }
        let total_bytes = record
            .as_ref()
            .map(|record| record.bytes)
            .or_else(|| active_slot.as_ref().map(|slot| lock(&slot.state).bytes))
            .unwrap_or(0);
        self.emit_progress(
            operation_id,
            PromptAttachmentTransferProgress {
                operation_id: operation_id.to_owned(),
                phase: PromptAttachmentTransferPhase::Canceled,
                uploaded_bytes: 0,
                total_bytes,
            },
        );
        let mut cleanup_upload: Option<String> = None;
        let mut cleanup_ref: Option<String> = None;
        if let Some(slot) = active_slot {
            let _ = slot.cancel_tx.send(true);
            let mut state = lock(&slot.state);
            cleanup_upload = state.upload_id.take();
            cleanup_ref = state.ref_path.take();
        }
        if let Some(record) = &record {
            if cleanup_upload.is_none() {
                cleanup_upload = record.upload_id.clone();
            }
            if cleanup_ref.is_none() && record.staged {
                cleanup_ref = record.ref_path.clone();
            }
        }
        if let Some(upload_id) = cleanup_upload {
            if let Err(error) = backend.abort_upload(upload_id).await {
                tracing::warn!(%error, "prompt attachment abort upload failed");
            }
        }
        if let Some(ref_path) = cleanup_ref {
            backend.cleanup_ref(ref_path).await?;
        }
        Ok(())
    }

    pub async fn cleanup_stale(&self) -> ServiceResult<usize> {
        let snapshot: Vec<(String, PersistedTransfer)> = lock(&self.records)
            .iter()
            .map(|(key, record)| (key.clone(), record.clone()))
            .collect();
        let mut cleaned: Vec<String> = Vec::new();
        for (operation_id, record) in snapshot {
            if lock(&self.active).contains_key(&operation_id) {
                continue;
            }
            if let Some(backend) = &self.backend {
                if record.staged {
                    if let Some(ref_path) = &record.ref_path {
                        if let Err(error) = backend.cleanup_ref(ref_path.clone()).await {
                            tracing::warn!(%error, operation_id, "prompt attachment stale cleanup failed");
                            continue;
                        }
                    }
                } else if let Some(upload_id) = &record.upload_id {
                    if let Err(error) = backend.abort_upload(upload_id.clone()).await {
                        tracing::warn!(%error, operation_id, "prompt attachment stale abort failed");
                    }
                }
            }
            cleaned.push(operation_id);
        }
        if !cleaned.is_empty() {
            let mut records = lock(&self.records);
            for operation_id in &cleaned {
                records.remove(operation_id);
            }
            self.persist_current(&records)?;
        }
        Ok(cleaned.len())
    }

    pub async fn dispose_all(&self) {
        if self.disposed.swap(true, Ordering::SeqCst) {
            return;
        }
        lock(&self.listeners).clear();
        let active_slots: Vec<(String, Arc<StageSlot>)> = {
            let mut active = lock(&self.active);
            active.drain().collect()
        };
        for (_, slot) in &active_slots {
            let _ = slot.cancel_tx.send(true);
        }
        let records: Vec<PersistedTransfer> = lock(&self.records).values().cloned().collect();
        if let Some(backend) = &self.backend {
            for (_, slot) in &active_slots {
                let (upload_id, ref_path) = {
                    let mut state = lock(&slot.state);
                    (state.upload_id.take(), state.ref_path.take())
                };
                if let Some(upload_id) = upload_id {
                    let _ = backend.abort_upload(upload_id).await;
                }
                if let Some(ref_path) = ref_path {
                    let _ = backend.cleanup_ref(ref_path).await;
                }
            }
            for record in &records {
                if record.staged {
                    if let Some(ref_path) = &record.ref_path {
                        let _ = backend.cleanup_ref(ref_path.clone()).await;
                    }
                } else if let Some(upload_id) = &record.upload_id {
                    let _ = backend.abort_upload(upload_id.clone()).await;
                }
            }
        }
        let mut records_guard = lock(&self.records);
        records_guard.clear();
        let _ = self.persist_current(&records_guard);
    }

    pub fn listen_progress(
        self: &Arc<Self>,
        operation_id: String,
        listener: EventListener,
    ) -> Subscription {
        let listener_id = self.next_listener_id.fetch_add(1, Ordering::SeqCst) + 1;
        lock(&self.listeners)
            .entry(operation_id.clone())
            .or_default()
            .push((listener_id, listener));
        let inner = Arc::clone(self);
        Subscription::new(move || {
            let mut listeners = lock(&inner.listeners);
            if let Some(entries) = listeners.get_mut(&operation_id) {
                entries.retain(|(id, _)| *id != listener_id);
                if entries.is_empty() {
                    listeners.remove(&operation_id);
                }
            }
        })
    }
}

async fn select_cancel<T>(
    future: impl std::future::Future<Output = ServiceResult<T>>,
    cancel: &mut watch::Receiver<bool>,
) -> ServiceResult<T> {
    if *cancel.borrow() {
        return Err(aborted_error());
    }
    tokio::select! {
        biased;
        result = future => result,
        _ = cancel.changed() => Err(aborted_error()),
    }
}

/// `prompt-attachment-transfer` service implementation.
pub struct PromptAttachmentTransferService {
    inner: Arc<Inner>,
}

impl PromptAttachmentTransferService {
    pub fn new(options: PromptAttachmentTransferServiceOptions) -> Self {
        Self::with_options(options)
    }

    pub fn with_options(options: PromptAttachmentTransferServiceOptions) -> Self {
        let state_dir = options.state_dir;
        let state_file = state_dir.join("transfers.json");
        let loaded = std::fs::read_to_string(&state_file)
            .ok()
            .and_then(|raw| serde_json::from_str::<PersistedState>(&raw).ok())
            .map(|state| state.transfers)
            .unwrap_or_default();
        let inner = Arc::new(Inner {
            state_dir,
            state_file,
            backend: options.backend,
            chunk_size: options.chunk_size.max(1),
            progress_min_interval_ms: options.progress_min_interval_ms.max(0),
            scope: options.scope,
            now: options.now.unwrap_or_else(|| Arc::new(now_ms)),
            records: Mutex::new(loaded),
            active: Mutex::new(HashMap::new()),
            listeners: Mutex::new(HashMap::new()),
            next_listener_id: AtomicU64::new(0),
            next_generation: AtomicU64::new(0),
            disposed: AtomicBool::new(false),
        });
        Self { inner }
    }

    pub fn with_paths(paths: &WitcodePaths) -> Self {
        Self::new(PromptAttachmentTransferServiceOptions::for_paths(paths))
    }

    pub fn state_file(&self) -> &Path {
        &self.inner.state_file
    }

    pub async fn stage(
        &self,
        params: PromptAttachmentStageParams,
    ) -> ServiceResult<PromptAttachmentStageResult> {
        self.inner.stage(params).await
    }

    pub fn adopt(&self, operation_id: &str) -> ServiceResult<()> {
        self.inner.adopt(operation_id)
    }

    pub async fn cancel(&self, operation_id: &str) -> ServiceResult<()> {
        self.inner.cancel(operation_id).await
    }

    pub async fn cleanup(&self, operation_id: &str) -> ServiceResult<()> {
        self.inner.cancel(operation_id).await
    }

    pub async fn cleanup_stale(&self) -> ServiceResult<usize> {
        self.inner.cleanup_stale().await
    }

    pub async fn dispose_all(&self) {
        self.inner.dispose_all().await;
    }

    pub fn is_disposed(&self) -> bool {
        self.inner.disposed.load(Ordering::SeqCst)
    }
}

// ── Channel ───────────────────────────────────────────────────────────────────

pub struct PromptAttachmentTransferChannel {
    service: Arc<PromptAttachmentTransferService>,
}

impl PromptAttachmentTransferChannel {
    pub fn new(service: Arc<PromptAttachmentTransferService>) -> Self {
        Self { service }
    }

    pub fn channel_name() -> &'static str {
        PROMPT_ATTACHMENT_TRANSFER
    }
}

fn operation_id_from_event_arg(arg: &Value) -> Result<String, Error> {
    match arg {
        Value::String(operation_id) => Ok(operation_id.clone()),
        Value::Array(items) if items.len() == 1 => match &items[0] {
            Value::String(operation_id) => Ok(operation_id.clone()),
            _ => Err(Error::new("operationId must be a string")),
        },
        _ => Err(Error::new("operationId must be a string")),
    }
}

impl<C: Send + Sync + 'static> ServerChannel<C> for PromptAttachmentTransferChannel {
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
                "stage" => {
                    let params_value = required_arg(&args, 0, "params")?;
                    let params_json = value_to_json(params_value);
                    let params =
                        PromptAttachmentStageParams::from_json(&params_json).map_err(Error::new)?;
                    let result = self.service.stage(params).await?;
                    Ok(json_to_value(serde_json::to_value(result)?))
                }
                "adopt" => {
                    let operation_id = required_string_arg(&args, 0, "operationId")?;
                    self.service.adopt(&operation_id)?;
                    Ok(Value::Undefined)
                }
                "cancel" => {
                    let operation_id = required_string_arg(&args, 0, "operationId")?;
                    self.service.cancel(&operation_id).await?;
                    Ok(Value::Undefined)
                }
                "cleanup" => {
                    let operation_id = required_string_arg(&args, 0, "operationId")?;
                    self.service.cleanup(&operation_id).await?;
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
        arg: Value,
        listener: EventListener,
    ) -> Result<Subscription, Error> {
        match event {
            "onDynamicProgress" => {
                let operation_id = operation_id_from_event_arg(&arg)?;
                Ok(self.service.inner.listen_progress(operation_id, listener))
            }
            other => Err(event_not_found(other)),
        }
    }
}

pub fn register_prompt_attachment_transfer_channel<C: Send + Sync + 'static>(
    server: &ChannelServer<C>,
    service: Arc<PromptAttachmentTransferService>,
) {
    server.register_channel(
        PROMPT_ATTACHMENT_TRANSFER,
        Arc::new(PromptAttachmentTransferChannel::new(service)),
    );
}
