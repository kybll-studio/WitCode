//! Host [`TopicResourcePort`] implementation (G6).
//!
//! Flow (upstream `read-topic-resource.ts` + `reader.ts`):
//!
//! 1. Build the scoped `BotsService` request from the trusted intent fields
//!    (the model can only choose `messageId` / `index`).
//! 2. `validate_topic_resource` (authorization only, no download).
//! 3. `read_topic_resource` (re-authorizes before/after download) with
//!    cancellation support.
//! 4. Validate **everything** before touching disk: `sizeBytes` is a
//!    non-negative safe integer `<= 20 MiB`, `dataBase64` is canonical base64
//!    within the attachment-size bound, the reconstructed data URL matches the
//!    mime type, and the decoded length round-trips to the reported size.
//! 5. Write the managed artifact atomically-ish (both files or neither) to
//!    `<data_root>/agent-attachments/<sha256(workspace_key)>/<session_id>/committed/<upload_id>.bin`
//!    plus `<upload_id>.json` metadata (same layout as
//!    `witcode-agent-service` `attachment_methods.rs`), then return the upstream
//!    [`TopicResourceOutput`] shape with `message_id`/`index` echoing the
//!    request and `bytes` equal to the bytes actually written.
//!
//! Any failure before/while writing returns `Err` and leaves no partial files.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use async_trait::async_trait;
use serde_json::{json, Value};
use witcode_oauth::{BotsService, ServiceError};
use witcode_tools::{
    CoreError, CoreErrorType, ToolContext, TopicResourceOutput, TopicResourcePort,
    TopicResourceRequest,
};

/// Upstream `PROTOCOL_V4_LIMITS.attachmentMaxBytes` (20 MiB).
pub const TOPIC_ATTACHMENT_MAX_BYTES: u64 = 20 * 1024 * 1024;
/// Maximum safe integer representable in JavaScript (`Number.MAX_SAFE_INTEGER`).
const MAX_SAFE_INTEGER: u64 = 9_007_199_254_740_991;
const MAX_FILE_NAME_LEN: usize = 1024;
const MAX_MIME_LEN: usize = 256;

/// Minimal backend abstraction over `BotsService` so the port can be unit
/// tested without network/state fixtures.
#[async_trait]
pub trait TopicResourceBackend: Send + Sync {
    async fn validate_topic_resource(&self, request: &Value) -> Result<(), CoreError>;
    async fn read_topic_resource(&self, request: &Value) -> Result<Value, CoreError>;
}

struct BotsTopicResourceBackend {
    bots: Arc<BotsService>,
}

fn map_bots_error(error: ServiceError) -> CoreError {
    CoreError::new(CoreErrorType::ToolExecutionFailed, error.message)
}

#[async_trait]
impl TopicResourceBackend for BotsTopicResourceBackend {
    async fn validate_topic_resource(&self, request: &Value) -> Result<(), CoreError> {
        self.bots
            .validate_topic_resource(request)
            .await
            .map_err(map_bots_error)
    }

    async fn read_topic_resource(&self, request: &Value) -> Result<Value, CoreError> {
        self.bots
            .read_topic_resource(request)
            .await
            .map_err(map_bots_error)
    }
}

/// Host port that materializes authorized topic resources as managed local
/// files.
pub struct HostTopicResourcePort {
    backend: Arc<dyn TopicResourceBackend>,
    data_root: PathBuf,
    workspace_path: String,
    workspace_identity: Option<String>,
    max_bytes: u64,
}

impl std::fmt::Debug for HostTopicResourcePort {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("HostTopicResourcePort")
            .field("data_root", &self.data_root)
            .field("workspace_path", &self.workspace_path)
            .field("workspace_identity", &self.workspace_identity)
            .field("max_bytes", &self.max_bytes)
            .finish()
    }
}

impl HostTopicResourcePort {
    pub fn new(
        bots: Arc<BotsService>,
        data_root: PathBuf,
        workspace_path: impl Into<String>,
        workspace_identity: Option<String>,
    ) -> Self {
        Self {
            backend: Arc::new(BotsTopicResourceBackend { bots }),
            data_root,
            workspace_path: normalize_workspace_path(workspace_path.into()),
            workspace_identity: normalize_identity(workspace_identity),
            max_bytes: TOPIC_ATTACHMENT_MAX_BYTES,
        }
    }

    /// Test/embedding constructor with an explicit backend.
    pub fn with_backend(
        backend: Arc<dyn TopicResourceBackend>,
        data_root: PathBuf,
        workspace_path: impl Into<String>,
        workspace_identity: Option<String>,
    ) -> Self {
        Self {
            backend,
            data_root,
            workspace_path: normalize_workspace_path(workspace_path.into()),
            workspace_identity: normalize_identity(workspace_identity),
            max_bytes: TOPIC_ATTACHMENT_MAX_BYTES,
        }
    }

    pub fn max_bytes(&self) -> u64 {
        self.max_bytes
    }
}

fn normalize_workspace_path(value: String) -> String {
    value.trim().to_string()
}

fn normalize_identity(identity: Option<String>) -> Option<String> {
    identity
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
}

fn topic_cancelled() -> CoreError {
    CoreError::new(CoreErrorType::TurnCancelled, "Turn was cancelled")
}

fn invalid_output(message: &str) -> CoreError {
    CoreError::new(CoreErrorType::ToolExecutionFailed, message)
}

#[async_trait]
impl TopicResourcePort for HostTopicResourcePort {
    async fn read(
        &self,
        request: TopicResourceRequest,
        context: &ToolContext,
    ) -> Result<TopicResourceOutput, CoreError> {
        if context.cancel.is_cancelled() {
            return Err(topic_cancelled());
        }
        if request.task_id.trim().is_empty()
            || request.input_id.trim().is_empty()
            || request.authorization_id.trim().is_empty()
            || request.bot_id.trim().is_empty()
            || request.chat_id.trim().is_empty()
            || request.message_id.trim().is_empty()
        {
            return Err(CoreError::new(
                CoreErrorType::InvalidInput,
                "Topic resource request is missing required authorization scope",
            ));
        }
        if request.resource_index < 0 {
            return Err(CoreError::new(
                CoreErrorType::InvalidInput,
                "Topic resource index must be non-negative",
            ));
        }

        let workspace_path = if self.workspace_path.trim().is_empty() {
            normalize_workspace_path(request.workspace_path.clone())
        } else {
            self.workspace_path.clone()
        };
        if workspace_path.contains('\0') {
            return Err(CoreError::new(
                CoreErrorType::InvalidInput,
                "Topic resource workspace path is invalid",
            ));
        }
        let workspace_identity = self
            .workspace_identity
            .clone()
            .or_else(|| normalize_identity(request.workspace_identity.clone()));

        let mut bots_request = json!({
            "taskId": request.task_id,
            "inputId": request.input_id,
            "authorizationId": request.authorization_id,
            "botId": request.bot_id,
            "chatId": request.chat_id,
            "workspacePath": workspace_path,
            "messageId": request.message_id,
            "resourceIndex": request.resource_index,
        });
        if let Some(identity) = &workspace_identity {
            bots_request["workspaceIdentity"] = Value::String(identity.clone());
        }

        let validated = tokio::select! {
            result = self.backend.validate_topic_resource(&bots_request) => result,
            _ = context.cancel.cancelled() => return Err(topic_cancelled()),
        };
        validated?;
        if context.cancel.is_cancelled() {
            return Err(topic_cancelled());
        }

        let outcome = tokio::select! {
            result = self.backend.read_topic_resource(&bots_request) => result,
            _ = context.cancel.cancelled() => return Err(topic_cancelled()),
        }?;
        if context.cancel.is_cancelled() {
            return Err(topic_cancelled());
        }

        // Validate the backend outcome completely before writing anything.
        let decoded = decode_topic_resource_outcome(&outcome, self.max_bytes)?;

        if context.cancel.is_cancelled() {
            return Err(topic_cancelled());
        }

        let workspace_key = match &workspace_identity {
            Some(identity) => identity.clone(),
            None => workspace_path,
        };
        let upload_id = artifact_upload_id(&decoded);
        let data_root = self.data_root.clone();
        let workspace_key_for_write = workspace_key.clone();
        let session_id_for_write = request.task_id.clone();
        let upload_id_for_write = upload_id.clone();
        let decoded_for_write = decoded.clone();
        let written = tokio::task::spawn_blocking(move || {
            write_topic_artifact(
                &data_root,
                &workspace_key_for_write,
                &session_id_for_write,
                &upload_id_for_write,
                &decoded_for_write,
            )
        })
        .await
        .map_err(|error| {
            CoreError::new(
                CoreErrorType::ToolExecutionFailed,
                format!("Topic attachment could not be materialized: {error}"),
            )
        })??;

        if context.cancel.is_cancelled() {
            if !written.reused {
                remove_artifact_files(&written.bin_path, &written.meta_path);
            }
            return Err(topic_cancelled());
        }

        let path = written.bin_path.to_string_lossy().to_string();
        if path.is_empty() || path.contains('\0') || !written.bin_path.is_absolute() {
            if !written.reused {
                remove_artifact_files(&written.bin_path, &written.meta_path);
            }
            return Err(invalid_output("Topic attachment could not be materialized"));
        }

        Ok(TopicResourceOutput {
            status: "success".to_string(),
            path,
            file_name: decoded.file_name,
            mime: decoded.mime,
            bytes: decoded.bytes.len() as u64,
            message_id: request.message_id,
            index: request.resource_index,
        })
    }
}

#[derive(Clone)]
struct DecodedTopicResource {
    file_name: String,
    mime: String,
    bytes: Vec<u8>,
}

/// Validates the BotsService `read_topic_resource` payload with the same
/// invariants as upstream `reader.ts:92-112`.
fn decode_topic_resource_outcome(
    outcome: &Value,
    max_bytes: u64,
) -> Result<DecodedTopicResource, CoreError> {
    let object = outcome
        .as_object()
        .ok_or_else(|| invalid_output("Invalid topic attachment artifact"))?;
    match object.get("kind") {
        Some(Value::String(kind)) if kind == "file" || kind == "image" => {}
        _ => return Err(invalid_output("Topic resource format unsupported")),
    }
    let size_bytes = object
        .get("sizeBytes")
        .and_then(safe_non_negative_integer)
        .ok_or_else(|| invalid_output("Invalid topic attachment size"))?;
    if size_bytes > max_bytes {
        return Err(invalid_output("Invalid topic attachment size"));
    }

    let file_name = match object.get("filename") {
        None => "resource".to_string(),
        Some(Value::String(name)) => {
            if name.is_empty()
                || name.len() > MAX_FILE_NAME_LEN
                || name.contains('\0')
                || name.chars().any(char::is_control)
            {
                return Err(invalid_output("Invalid topic attachment artifact"));
            }
            name.clone()
        }
        Some(_) => return Err(invalid_output("Invalid topic attachment artifact")),
    };
    let mime = match object.get("mimeType") {
        Some(Value::String(mime)) => mime.clone(),
        _ => return Err(invalid_output("Invalid topic attachment artifact")),
    };
    if mime.is_empty()
        || mime.len() > MAX_MIME_LEN
        || mime.trim() != mime
        || mime.contains(';')
        || mime.contains(',')
        || mime.chars().any(|c| c.is_control() || c.is_whitespace())
    {
        return Err(invalid_output("Invalid topic attachment artifact"));
    }
    let data_base64 = object
        .get("dataBase64")
        .and_then(Value::as_str)
        .ok_or_else(|| invalid_output("Invalid topic attachment artifact"))?;

    // Upstream data URL: `^data:([^;,]+);base64,([A-Za-z0-9+/]*={0,2})$`.
    // The backend splits mime and base64, so reconstruct the URL and apply the
    // same bounded-shape checks (mime has no `;`/`,`, base64 charset/padding,
    // encoded length bound for the attachment cap).
    let max_encoded_len = ((max_bytes as usize).saturating_add(2) / 3) * 4;
    if data_base64.len() > max_encoded_len {
        return Err(invalid_output("Invalid topic attachment artifact"));
    }
    let bytes = decode_base64_strict(data_base64)
        .ok_or_else(|| invalid_output("Invalid topic attachment artifact"))?;
    if bytes.len() as u64 != size_bytes {
        return Err(invalid_output("Topic attachment size or encoding mismatch"));
    }
    if bytes.len() as u64 > max_bytes {
        return Err(invalid_output("Invalid topic attachment size"));
    }
    Ok(DecodedTopicResource {
        file_name,
        mime,
        bytes,
    })
}

fn safe_non_negative_integer(value: &Value) -> Option<u64> {
    if let Some(unsigned) = value.as_u64() {
        return (unsigned <= MAX_SAFE_INTEGER).then_some(unsigned);
    }
    value.as_f64().and_then(|number| {
        if number.is_finite()
            && number.fract() == 0.0
            && (0.0..=MAX_SAFE_INTEGER as f64).contains(&number)
        {
            Some(number as u64)
        } else {
            None
        }
    })
}

#[derive(Debug)]
struct WrittenArtifact {
    bin_path: PathBuf,
    meta_path: PathBuf,
    reused: bool,
}

fn remove_artifact_files(bin_path: &Path, meta_path: &Path) {
    let _ = std::fs::remove_file(bin_path);
    let _ = std::fs::remove_file(meta_path);
}

fn materialize_error(error: impl std::fmt::Display) -> CoreError {
    CoreError::new(
        CoreErrorType::ToolExecutionFailed,
        format!("Topic attachment could not be materialized: {error}"),
    )
}

/// Deterministic artifact id derived from the normalized outcome (file name,
/// MIME type and decoded content checksum). Repeated reads of the same
/// attachment in the same session reuse the committed artifact idempotently.
fn artifact_upload_id(decoded: &DecodedTopicResource) -> String {
    let content_checksum = sha256_hex_bytes(&decoded.bytes);
    let identity = format!(
        "{}\0{}\0{}",
        decoded.file_name, decoded.mime, content_checksum
    );
    format!("topic_{}", sha256_hex_bytes(identity.as_bytes()))
}

fn is_reparse_point_or_symlink(metadata: &std::fs::Metadata) -> bool {
    if metadata.file_type().is_symlink() {
        return true;
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x400;
        if metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
            return true;
        }
    }
    false
}

fn unsafe_artifact_path() -> CoreError {
    invalid_output("Topic attachment could not be materialized")
}

/// Creates `path` as a real directory (never following symlinks/reparse
/// points). If the path already exists it must be a plain directory.
fn ensure_plain_directory(path: &Path) -> Result<(), CoreError> {
    match std::fs::symlink_metadata(path) {
        Ok(metadata) => {
            if is_reparse_point_or_symlink(&metadata) || !metadata.file_type().is_dir() {
                return Err(unsafe_artifact_path());
            }
            Ok(())
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            match std::fs::create_dir(path) {
                Ok(()) => Ok(()),
                Err(create_error) if create_error.kind() == std::io::ErrorKind::AlreadyExists => {
                    let metadata = std::fs::symlink_metadata(path).map_err(materialize_error)?;
                    if is_reparse_point_or_symlink(&metadata) || !metadata.file_type().is_dir() {
                        return Err(unsafe_artifact_path());
                    }
                    Ok(())
                }
                Err(create_error) => Err(materialize_error(create_error)),
            }
        }
        Err(error) => Err(materialize_error(error)),
    }
}

/// Ensures `managed_root/<components...>` exists, rejecting symlinks/reparse
/// points at every component and verifying the canonical prefix.
fn ensure_managed_directory(
    managed_root: &Path,
    components: &[&str],
) -> Result<PathBuf, CoreError> {
    let mut current = managed_root.to_path_buf();
    for component in components {
        current.push(component);
        ensure_plain_directory(&current)?;
    }
    let canonical_root = std::fs::canonicalize(managed_root).map_err(materialize_error)?;
    let canonical_current = std::fs::canonicalize(&current).map_err(materialize_error)?;
    if !current.starts_with(managed_root) || !canonical_current.starts_with(&canonical_root) {
        return Err(unsafe_artifact_path());
    }
    Ok(current)
}

/// Returns `Ok(Some(metadata))` for an existing plain file, `Ok(None)` when
/// missing, and an error for symlinks/reparse points/directories.
fn existing_plain_file(path: &Path) -> Result<Option<std::fs::Metadata>, CoreError> {
    match std::fs::symlink_metadata(path) {
        Ok(metadata) => {
            if is_reparse_point_or_symlink(&metadata) || !metadata.file_type().is_file() {
                return Err(unsafe_artifact_path());
            }
            Ok(Some(metadata))
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(materialize_error(error)),
    }
}

fn write_new_file(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    use std::io::Write as _;
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(path)?;
    file.write_all(bytes)?;
    file.flush()?;
    Ok(())
}

fn existing_artifact_matches(
    bin_meta: &std::fs::Metadata,
    meta_path: &Path,
    upload_id: &str,
    decoded: &DecodedTopicResource,
    checksum: &str,
) -> bool {
    if bin_meta.len() != decoded.bytes.len() as u64 {
        return false;
    }
    let Some(meta_meta) = existing_plain_file(meta_path).ok().flatten() else {
        return false;
    };
    if meta_meta.len() > 64 * 1024 {
        return false;
    }
    let Ok(raw) = std::fs::read(meta_path) else {
        return false;
    };
    let Ok(meta) = serde_json::from_slice::<Value>(&raw) else {
        return false;
    };
    let stored_name = format!("{upload_id}.bin");
    meta.get("uploadId").and_then(Value::as_str) == Some(upload_id)
        && meta.get("ref").and_then(Value::as_str)
            == Some(format!("attachment://{upload_id}").as_str())
        && meta.get("storedFile").and_then(Value::as_str) == Some(stored_name.as_str())
        && meta.get("fileName").and_then(Value::as_str) == Some(decoded.file_name.as_str())
        && meta.get("mime").and_then(Value::as_str) == Some(decoded.mime.as_str())
        && meta.get("totalBytes").and_then(Value::as_u64) == Some(decoded.bytes.len() as u64)
        && meta.get("checksum").and_then(Value::as_str) == Some(checksum)
}

/// Writes `<upload_id>.bin` + `<upload_id>.json` under
/// `<data_root>/agent-attachments/<sha256(workspace_key)>/<session_id>/committed`.
///
/// The write is hardened and idempotent:
/// - deterministic `upload_id` lets repeated reads reuse the committed pair;
/// - every directory component is created/re-validated without following
///   symlinks (Windows reparse points included) and canonicalized under the
///   managed root;
/// - files are written to `create_new` temporary files and atomically renamed;
/// - any failure removes temporaries and final files (zero residue).
fn write_topic_artifact(
    data_root: &Path,
    workspace_key: &str,
    session_id: &str,
    upload_id: &str,
    decoded: &DecodedTopicResource,
) -> Result<WrittenArtifact, CoreError> {
    if workspace_key.contains('\0') {
        return Err(CoreError::new(
            CoreErrorType::InvalidInput,
            "Topic attachment workspace key is invalid",
        ));
    }
    if !is_safe_component(session_id) {
        return Err(CoreError::new(
            CoreErrorType::InvalidInput,
            "Topic attachment session id contains unsupported path characters",
        ));
    }
    if !is_safe_component(upload_id) {
        return Err(CoreError::new(
            CoreErrorType::InvalidInput,
            "Topic attachment identifier is invalid",
        ));
    }
    std::fs::create_dir_all(data_root).map_err(materialize_error)?;
    let workspace_hash = sha256_hex_bytes(workspace_key.as_bytes());
    let managed_root = data_root.join("agent-attachments");
    ensure_plain_directory(&managed_root)?;
    let committed_dir =
        ensure_managed_directory(&managed_root, &[&workspace_hash, session_id, "committed"])?;
    let stored_name = format!("{upload_id}.bin");
    let bin_path = committed_dir.join(&stored_name);
    let meta_path = committed_dir.join(format!("{upload_id}.json"));
    if !bin_path.is_absolute() || !bin_path.starts_with(&managed_root) {
        return Err(unsafe_artifact_path());
    }

    let checksum = sha256_hex_bytes(&decoded.bytes);
    let meta = json!({
        "ref": format!("attachment://{upload_id}"),
        "uploadId": upload_id,
        "fileName": decoded.file_name,
        "mime": decoded.mime,
        "totalBytes": decoded.bytes.len() as u64,
        "checksum": checksum,
        "storedFile": stored_name,
    });
    let meta_bytes = serde_json::to_vec_pretty(&meta).map_err(materialize_error)?;

    let existing_bin = existing_plain_file(&bin_path)?;
    let existing_meta = existing_plain_file(&meta_path)?;
    if let Some(bin_meta) = existing_bin {
        if existing_meta.is_some()
            && existing_artifact_matches(&bin_meta, &meta_path, upload_id, decoded, &checksum)
        {
            return Ok(WrittenArtifact {
                bin_path,
                meta_path,
                reused: true,
            });
        }
        remove_artifact_files(&bin_path, &meta_path);
    } else if existing_meta.is_some() {
        remove_artifact_files(&bin_path, &meta_path);
    }

    let temp_suffix = uuid::Uuid::new_v4().simple();
    let temp_bin_path = committed_dir.join(format!(".tmp-{upload_id}-{temp_suffix}.bin"));
    let temp_meta_path = committed_dir.join(format!(".tmp-{upload_id}-{temp_suffix}.json"));
    if let Err(error) = write_new_file(&temp_bin_path, &decoded.bytes) {
        let _ = std::fs::remove_file(&temp_bin_path);
        let _ = std::fs::remove_file(&temp_meta_path);
        return Err(materialize_error(error));
    }
    if let Err(error) = write_new_file(&temp_meta_path, &meta_bytes) {
        let _ = std::fs::remove_file(&temp_bin_path);
        let _ = std::fs::remove_file(&temp_meta_path);
        return Err(materialize_error(error));
    }
    if let Err(error) = std::fs::rename(&temp_bin_path, &bin_path) {
        let _ = std::fs::remove_file(&temp_bin_path);
        let _ = std::fs::remove_file(&temp_meta_path);
        // A concurrent writer may have committed the same content first; if
        // the committed pair matches, reuse it instead of failing.
        if let Ok(Some(bin_meta)) = existing_plain_file(&bin_path) {
            if existing_meta.is_some()
                && existing_artifact_matches(&bin_meta, &meta_path, upload_id, decoded, &checksum)
            {
                return Ok(WrittenArtifact {
                    bin_path,
                    meta_path,
                    reused: true,
                });
            }
        }
        return Err(materialize_error(error));
    }
    if let Err(error) = std::fs::rename(&temp_meta_path, &meta_path) {
        let _ = std::fs::remove_file(&temp_meta_path);
        if let Ok(Some(bin_meta)) = existing_plain_file(&bin_path) {
            if existing_meta.is_some()
                && existing_artifact_matches(&bin_meta, &meta_path, upload_id, decoded, &checksum)
            {
                return Ok(WrittenArtifact {
                    bin_path,
                    meta_path,
                    reused: true,
                });
            }
        }
        remove_artifact_files(&bin_path, &meta_path);
        return Err(materialize_error(error));
    }
    // Final self-check: the file actually on disk must match the reported byte
    // count (nothing is reported that was not written).
    let on_disk = existing_plain_file(&bin_path)
        .map_err(|_| invalid_output("Topic attachment size or encoding mismatch"))?
        .map(|metadata| metadata.len());
    if on_disk != Some(decoded.bytes.len() as u64) {
        remove_artifact_files(&bin_path, &meta_path);
        return Err(invalid_output("Topic attachment size or encoding mismatch"));
    }
    Ok(WrittenArtifact {
        bin_path,
        meta_path,
        reused: false,
    })
}

/// Removes one session's managed topic artifacts (and the session directory)
/// for the given workspace key, or across all workspace hash directories when
/// `workspace_key` is unknown. Symlinks/reparse points at any traversed level
/// are never followed or deleted.
pub(crate) fn cleanup_session_artifacts(
    data_root: &Path,
    workspace_key: Option<&str>,
    session_id: &str,
) {
    if !is_safe_component(session_id) {
        return;
    }
    let managed_root = data_root.join("agent-attachments");
    let Ok(root_meta) = std::fs::symlink_metadata(&managed_root) else {
        return;
    };
    if is_reparse_point_or_symlink(&root_meta) || !root_meta.file_type().is_dir() {
        return;
    }
    let mut workspace_dirs = Vec::new();
    if let Some(key) = workspace_key {
        if key.contains('\0') {
            return;
        }
        workspace_dirs.push(managed_root.join(sha256_hex_bytes(key.as_bytes())));
    } else if let Ok(entries) = std::fs::read_dir(&managed_root) {
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().to_string();
            if name.len() == 64
                && name.chars().all(|character| {
                    character.is_ascii_hexdigit() && !character.is_ascii_uppercase()
                })
            {
                workspace_dirs.push(entry.path());
            }
        }
    }
    for workspace_dir in workspace_dirs {
        let Ok(workspace_meta) = std::fs::symlink_metadata(&workspace_dir) else {
            continue;
        };
        if is_reparse_point_or_symlink(&workspace_meta) || !workspace_meta.file_type().is_dir() {
            continue;
        }
        let session_dir = workspace_dir.join(session_id);
        let Ok(session_meta) = std::fs::symlink_metadata(&session_dir) else {
            continue;
        };
        if is_reparse_point_or_symlink(&session_meta) || !session_meta.file_type().is_dir() {
            continue;
        }
        let committed_dir = session_dir.join("committed");
        if let Ok(committed_meta) = std::fs::symlink_metadata(&committed_dir) {
            if !is_reparse_point_or_symlink(&committed_meta) && committed_meta.file_type().is_dir()
            {
                let _ = std::fs::remove_dir_all(&committed_dir);
            }
        }
        let _ = std::fs::remove_dir_all(&session_dir);
    }
}

fn is_windows_reserved_stem(stem: &str) -> bool {
    let upper = stem.to_ascii_uppercase();
    if matches!(upper.as_str(), "CON" | "PRN" | "AUX" | "NUL") {
        return true;
    }
    let bytes = upper.as_bytes();
    bytes.len() == 4
        && (upper.starts_with("COM") || upper.starts_with("LPT"))
        && matches!(bytes[3], b'1'..=b'9')
}

/// Mirrors `attachment_methods.rs::is_safe_component`: single path component,
/// no separators / NUL / `.` / `..`; additionally rejects Windows reserved
/// device names (including with an extension), trailing dots and trailing
/// spaces.
fn is_safe_component(value: &str) -> bool {
    if value.is_empty() || value == "." || value == ".." || value.len() > 255 {
        return false;
    }
    if value.ends_with('.') || value.ends_with(' ') {
        return false;
    }
    if !value.chars().all(|character| {
        character.is_ascii_alphanumeric() || matches!(character, '-' | '_' | '.' | '@' | '+')
    }) {
        return false;
    }
    let stem = value.split('.').next().unwrap_or(value);
    !is_windows_reserved_stem(stem)
}

/// Strict standard base64 (canonical padding + round-trip equality).
fn decode_base64_strict(input: &str) -> Option<Vec<u8>> {
    if input.is_empty() {
        return Some(Vec::new());
    }
    if !input.len().is_multiple_of(4) {
        return None;
    }
    let bytes = input.as_bytes();
    let padding = if bytes.ends_with(b"==") {
        2
    } else if bytes.ends_with(b"=") {
        1
    } else {
        0
    };
    let data = &bytes[..bytes.len() - padding];
    if data.contains(&b'=') {
        return None;
    }
    let mut output = Vec::with_capacity(input.len() / 4 * 3);
    let mut buffer: u32 = 0;
    let mut bit_count: u32 = 0;
    for &byte in data {
        let value = match byte {
            b'A'..=b'Z' => (byte - b'A') as u32,
            b'a'..=b'z' => (byte - b'a' + 26) as u32,
            b'0'..=b'9' => (byte - b'0' + 52) as u32,
            b'+' => 62,
            b'/' => 63,
            _ => return None,
        };
        buffer = (buffer << 6) | value;
        bit_count += 6;
        if bit_count >= 8 {
            bit_count -= 8;
            output.push((buffer >> bit_count) as u8);
            buffer &= (1 << bit_count) - 1;
        }
    }
    // Canonical form check: non-zero trailing bits / misplaced padding would
    // re-encode differently.
    if encode_base64(&output) != input {
        return None;
    }
    Some(output)
}

fn encode_base64(input: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut output = String::with_capacity(input.len().div_ceil(3) * 4);
    for chunk in input.chunks(3) {
        let b0 = chunk[0] as u32;
        let b1 = chunk.get(1).copied().unwrap_or(0) as u32;
        let b2 = chunk.get(2).copied().unwrap_or(0) as u32;
        let combined = (b0 << 16) | (b1 << 8) | b2;
        output.push(TABLE[((combined >> 18) & 0x3f) as usize] as char);
        output.push(TABLE[((combined >> 12) & 0x3f) as usize] as char);
        if chunk.len() > 1 {
            output.push(TABLE[((combined >> 6) & 0x3f) as usize] as char);
        } else {
            output.push('=');
        }
        if chunk.len() > 2 {
            output.push(TABLE[(combined & 0x3f) as usize] as char);
        } else {
            output.push('=');
        }
    }
    output
}

/// Lowercase SHA-256 hex digest (pure Rust; same output as
/// `witcode-agent-service::wire::sha256_hex_bytes`).
#[allow(clippy::chunks_exact_to_as_chunks)]
pub(crate) fn sha256_hex_bytes(data: &[u8]) -> String {
    const K: [u32; 64] = [
        0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4,
        0xab1c5ed5, 0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe,
        0x9bdc06a7, 0xc19bf174, 0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f,
        0x4a7484aa, 0x5cb0a9dc, 0x76f988da, 0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7,
        0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967, 0x27b70a85, 0x2e1b2138, 0x4d2c6dfc,
        0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85, 0xa2bfe8a1, 0xa81a664b,
        0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070, 0x19a4c116,
        0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
        0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7,
        0xc67178f2,
    ];
    let mut state: [u32; 8] = [
        0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c, 0x1f83d9ab,
        0x5be0cd19,
    ];
    let bit_len = (data.len() as u64).wrapping_mul(8);
    let mut padded = Vec::with_capacity(data.len() + 72);
    padded.extend_from_slice(data);
    padded.push(0x80);
    while padded.len() % 64 != 56 {
        padded.push(0);
    }
    padded.extend_from_slice(&bit_len.to_be_bytes());
    for chunk in padded.chunks_exact(64) {
        let mut w = [0u32; 64];
        for (index, word) in w.iter_mut().take(16).enumerate() {
            let base = index * 4;
            *word = u32::from_be_bytes([
                chunk[base],
                chunk[base + 1],
                chunk[base + 2],
                chunk[base + 3],
            ]);
        }
        for index in 16..64 {
            let s0 = w[index - 15].rotate_right(7)
                ^ w[index - 15].rotate_right(18)
                ^ (w[index - 15] >> 3);
            let s1 = w[index - 2].rotate_right(17)
                ^ w[index - 2].rotate_right(19)
                ^ (w[index - 2] >> 10);
            w[index] = w[index - 16]
                .wrapping_add(s0)
                .wrapping_add(w[index - 7])
                .wrapping_add(s1);
        }
        let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut h] = state;
        for index in 0..64 {
            let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let ch = (e & f) ^ ((!e) & g);
            let temp1 = h
                .wrapping_add(s1)
                .wrapping_add(ch)
                .wrapping_add(K[index])
                .wrapping_add(w[index]);
            let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let maj = (a & b) ^ (a & c) ^ (b & c);
            let temp2 = s0.wrapping_add(maj);
            h = g;
            g = f;
            f = e;
            e = d.wrapping_add(temp1);
            d = c;
            c = b;
            b = a;
            a = temp1.wrapping_add(temp2);
        }
        state[0] = state[0].wrapping_add(a);
        state[1] = state[1].wrapping_add(b);
        state[2] = state[2].wrapping_add(c);
        state[3] = state[3].wrapping_add(d);
        state[4] = state[4].wrapping_add(e);
        state[5] = state[5].wrapping_add(f);
        state[6] = state[6].wrapping_add(g);
        state[7] = state[7].wrapping_add(h);
    }
    use std::fmt::Write as _;
    let mut output = String::with_capacity(64);
    for word in state {
        let _ = write!(&mut output, "{word:08x}");
    }
    output
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sha256_known_vectors() {
        assert_eq!(
            sha256_hex_bytes(b""),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
        assert_eq!(
            sha256_hex_bytes(b"abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
    }

    #[test]
    fn base64_roundtrip_and_strictness() {
        for sample in [&b""[..], b"a", b"ab", b"abc", b"hello world"] {
            let encoded = encode_base64(sample);
            assert_eq!(decode_base64_strict(&encoded).unwrap(), sample);
        }
        assert!(decode_base64_strict("aGVsbG8=").is_some());
        assert!(decode_base64_strict("aGVsbG8").is_none()); // missing padding
        assert!(decode_base64_strict("aGVsbG9=").is_none()); // non-canonical trailing bits
        assert!(decode_base64_strict("aGVs bG8=").is_none());
        assert!(decode_base64_strict("====").is_none());
    }

    #[test]
    fn safe_component_rejects_traversal() {
        assert!(is_safe_component("s-1"));
        assert!(is_safe_component("topic_abc123"));
        assert!(!is_safe_component(".."));
        assert!(!is_safe_component("a/b"));
        assert!(!is_safe_component("a\\b"));
        assert!(!is_safe_component(""));
    }

    #[test]
    fn safe_component_rejects_windows_reserved_names_and_trailing_dot_or_space() {
        for reserved in [
            "CON",
            "con",
            "Con",
            "PRN",
            "AUX",
            "NUL",
            "nul.txt",
            "COM1",
            "com9",
            "LPT1",
            "lpt9.log",
            "CON.tar.gz",
        ] {
            assert!(
                !is_safe_component(reserved),
                "reserved name {reserved:?} must be rejected"
            );
        }
        for invalid in [
            "sess.", "sess ", "a..", "name. ", "COM0", "LPT10", "COM", "xCON",
        ] {
            // `COM0`/`LPT10`/`COM`/`xCON` are not reserved device names, but
            // trailing dots/spaces are always rejected.
            if invalid.ends_with('.') || invalid.ends_with(' ') {
                assert!(!is_safe_component(invalid), "{invalid:?} must be rejected");
            } else {
                assert!(
                    is_safe_component(invalid),
                    "{invalid:?} should remain a valid component"
                );
            }
        }
    }

    fn decoded_sample(file_name: &str, mime: &str, bytes: &[u8]) -> DecodedTopicResource {
        DecodedTopicResource {
            file_name: file_name.to_string(),
            mime: mime.to_string(),
            bytes: bytes.to_vec(),
        }
    }

    fn temp_data_root() -> tempfile::TempDir {
        tempfile::tempdir().expect("tempdir")
    }

    fn committed_entries(data_root: &Path, workspace_key: &str, session_id: &str) -> Vec<String> {
        let dir = data_root
            .join("agent-attachments")
            .join(sha256_hex_bytes(workspace_key.as_bytes()))
            .join(session_id)
            .join("committed");
        let mut names: Vec<String> = std::fs::read_dir(dir)
            .map(|entries| {
                entries
                    .flatten()
                    .map(|entry| entry.file_name().to_string_lossy().to_string())
                    .collect()
            })
            .unwrap_or_default();
        names.sort();
        names
    }

    #[test]
    fn write_topic_artifact_is_atomic_and_idempotent() {
        let root = temp_data_root();
        let decoded = decoded_sample("photo.png", "image/png", b"hello-artifact");
        let upload_id = artifact_upload_id(&decoded);
        let first =
            write_topic_artifact(root.path(), "ws-key", "sess-1", &upload_id, &decoded).unwrap();
        assert!(!first.reused);
        assert!(first.bin_path.is_absolute());
        assert!(first
            .bin_path
            .starts_with(root.path().join("agent-attachments")));
        assert_eq!(std::fs::read(&first.bin_path).unwrap(), b"hello-artifact");
        let entries = committed_entries(root.path(), "ws-key", "sess-1");
        assert_eq!(entries.len(), 2);
        assert!(entries.iter().all(|name| !name.starts_with(".tmp-")));

        // Same content + metadata reuses the committed pair without growing files.
        let second =
            write_topic_artifact(root.path(), "ws-key", "sess-1", &upload_id, &decoded).unwrap();
        assert!(second.reused);
        assert_eq!(second.bin_path, first.bin_path);
        assert_eq!(second.meta_path, first.meta_path);
        assert_eq!(committed_entries(root.path(), "ws-key", "sess-1").len(), 2);

        // A different file name or MIME type produces a different upload id.
        let renamed = decoded_sample("other.png", "image/png", b"hello-artifact");
        let re_mimed = decoded_sample("photo.png", "application/octet-stream", b"hello-artifact");
        assert_ne!(artifact_upload_id(&renamed), upload_id);
        assert_ne!(artifact_upload_id(&re_mimed), upload_id);
        let third = write_topic_artifact(
            root.path(),
            "ws-key",
            "sess-1",
            &artifact_upload_id(&renamed),
            &renamed,
        )
        .unwrap();
        assert!(!third.reused);
        assert_ne!(third.bin_path, first.bin_path);
    }

    #[test]
    fn write_topic_artifact_repairs_corrupt_existing_pair_without_residue() {
        let root = temp_data_root();
        let decoded = decoded_sample("doc.txt", "text/plain", b"authoritative-bytes");
        let upload_id = artifact_upload_id(&decoded);
        let first =
            write_topic_artifact(root.path(), "ws", "sess-2", &upload_id, &decoded).unwrap();
        // Truncate the committed file: must not be reused as-is.
        std::fs::write(&first.bin_path, b"tampered").unwrap();
        let second =
            write_topic_artifact(root.path(), "ws", "sess-2", &upload_id, &decoded).unwrap();
        assert!(!second.reused);
        assert_eq!(
            std::fs::read(&second.bin_path).unwrap(),
            b"authoritative-bytes"
        );
        let entries = committed_entries(root.path(), "ws", "sess-2");
        assert_eq!(entries.len(), 2);
        assert!(entries.iter().all(|name| !name.starts_with(".tmp-")));
    }

    #[test]
    fn write_topic_artifact_rejects_unsafe_components_and_never_leaves_partial_files() {
        let root = temp_data_root();
        let decoded = decoded_sample("a.bin", "application/octet-stream", b"abc");
        let upload_id = artifact_upload_id(&decoded);
        for bad in ["CON", "nul.txt", "sess.", "sess ", "../x"] {
            let error =
                write_topic_artifact(root.path(), "ws", bad, &upload_id, &decoded).unwrap_err();
            assert_eq!(error.error_type, CoreErrorType::InvalidInput);
        }
        assert!(!root.path().join("agent-attachments").exists());

        // A regular file blocking the managed root is rejected and left untouched.
        std::fs::write(root.path().join("agent-attachments"), b"blocker").unwrap();
        let error =
            write_topic_artifact(root.path(), "ws", "sess-3", &upload_id, &decoded).unwrap_err();
        assert_eq!(error.error_type, CoreErrorType::ToolExecutionFailed);
        assert_eq!(
            std::fs::read(root.path().join("agent-attachments")).unwrap(),
            b"blocker"
        );
    }

    #[test]
    fn cleanup_session_artifacts_removes_only_that_session() {
        let root = temp_data_root();
        let decoded = decoded_sample("a.txt", "text/plain", b"cleanup");
        let upload_id = artifact_upload_id(&decoded);
        let session_one =
            write_topic_artifact(root.path(), "ws", "sess-1", &upload_id, &decoded).unwrap();
        let session_two =
            write_topic_artifact(root.path(), "ws", "sess-2", &upload_id, &decoded).unwrap();
        cleanup_session_artifacts(root.path(), Some("ws"), "sess-1");
        assert!(!session_one.bin_path.exists());
        assert!(!session_one.meta_path.exists());
        assert!(session_two.bin_path.exists());
        assert!(session_two.meta_path.exists());

        // Unknown workspace key scans all hash directories; unsafe ids are ignored.
        cleanup_session_artifacts(root.path(), None, "sess-2");
        assert!(!session_two.bin_path.exists());
        cleanup_session_artifacts(root.path(), None, "..");
        cleanup_session_artifacts(root.path(), Some("ws"), "CON");
    }
}
