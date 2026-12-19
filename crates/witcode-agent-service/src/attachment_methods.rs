//! V4 attachment upload/read methods. Uploaded content is persisted under the
//! managed data directory (`<dataRoot>/agent-attachments/...`) with strict
//! path-validation that prevents directory traversal.

use std::path::PathBuf;
use std::sync::Arc;

use base64::Engine;
use serde_json::{json, Value as Json};
use witcode_rpc::{Error, Value};

use crate::service::WitCodeAgentService;
use crate::state::UploadState;
use crate::wire::{
    guess_media_type, invalid_params, is_strict_attachment_media_type, normalize_media_type, ok,
    opt_str, plain, req_non_empty_str, sha256_hex_bytes, void_result,
};

const ATTACHMENT_MAX_BYTES: u64 = 20 * 1024 * 1024;
const ATTACHMENT_CHUNK_MAX_BYTES: usize = 512 * 1024;
const ATTACHMENT_UPLOAD_MAX_CHUNKS: u64 = 40;
const ATTACHMENT_PREVIEW_MAX_BYTES: u64 = 30 * 1024 * 1024;

pub(crate) async fn handle(
    service: Arc<WitCodeAgentService>,
    method: &str,
    params: Json,
) -> Result<Value, Error> {
    match method {
        "attachmentBeginV4" => attachment_begin_v4(service, params).await,
        "attachmentChunkV4" => attachment_chunk_v4(service, params).await,
        "attachmentCommitV4" => attachment_commit_v4(service, params).await,
        "attachmentAbortV4" => attachment_abort_v4(service, params).await,
        "attachmentReadV4" => attachment_read_v4(service, params).await,
        "attachmentPreviewSourceV4" => attachment_preview_source_v4(service, params).await,
        "conversationAttachmentReadV4" => conversation_attachment_read_v4(service, params).await,
        "conversationAttachmentStatV4" => conversation_attachment_stat_v4(service, params).await,
        other => Err(crate::wire::method_not_found(other)),
    }
}

fn sha256_hex(bytes: &[u8]) -> String {
    sha256_hex_bytes(bytes)
}

fn is_safe_component(value: &str) -> bool {
    if value.is_empty() || value.len() > 200 || value == "." || value == ".." {
        return false;
    }
    !value
        .chars()
        .any(|c| c == '/' || c == '\\' || c == '\0' || c == ':' || c.is_control())
}

fn valid_upload_id(value: &str) -> bool {
    if value.is_empty() || value.len() > 128 {
        return false;
    }
    let mut chars = value.chars();
    match chars.next() {
        Some(first) if first.is_ascii_alphanumeric() => {}
        _ => return false,
    }
    chars.all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | ':' | '-'))
}

fn valid_mime(value: &str) -> bool {
    let Some((kind, subtype)) = value.split_once('/') else {
        return false;
    };
    if kind.is_empty() || subtype.is_empty() || value.len() < 3 || value.len() > 255 {
        return false;
    }
    let valid_part = |part: &str| {
        let mut chars = part.chars();
        match chars.next() {
            Some(first) if first.is_ascii_alphanumeric() => {}
            _ => return false,
        }
        chars.all(|c| c.is_ascii_alphanumeric() || "!#$&^_.+-".contains(c))
    };
    valid_part(kind) && valid_part(subtype)
}

fn valid_checksum(value: &str) -> bool {
    let Some(hex) = value.strip_prefix("sha256:") else {
        return false;
    };
    hex.len() == 64
        && hex
            .chars()
            .all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase())
}

fn sanitize_file_name(file_name: &str) -> String {
    let cleaned: String = file_name
        .chars()
        .map(|c| {
            if c == '/' || c == '\\' || c == '\0' || c.is_control() || c == ':' {
                '_'
            } else {
                c
            }
        })
        .collect();
    let trimmed = cleaned.trim().trim_matches('.').to_string();
    if trimmed.is_empty() {
        "attachment".to_string()
    } else {
        trimmed
    }
}

fn workspace_dir(service: &WitCodeAgentService, workspace_key: &str) -> PathBuf {
    service
        .paths
        .data_root_dir()
        .join("agent-attachments")
        .join(sha256_hex(workspace_key.as_bytes()))
}

fn committed_dir(service: &WitCodeAgentService, workspace_key: &str, session_id: &str) -> PathBuf {
    workspace_dir(service, workspace_key)
        .join(session_id)
        .join("committed")
}

struct CommittedAttachment {
    ref_id: String,
    mime: String,
    total_bytes: u64,
    path: PathBuf,
}

#[allow(clippy::too_many_arguments)]
fn write_committed(
    service: &WitCodeAgentService,
    workspace_key: &str,
    session_id: &str,
    upload_id: &str,
    file_name: &str,
    mime: &str,
    bytes: &[u8],
    checksum: &str,
) -> Result<(String, PathBuf), Error> {
    let dir = committed_dir(service, workspace_key, session_id);
    std::fs::create_dir_all(&dir)
        .map_err(|error| plain(format!("failed to create attachment directory: {error}")))?;
    let stored_name = format!("{upload_id}.bin");
    let file_path = dir.join(&stored_name);
    std::fs::write(&file_path, bytes)
        .map_err(|error| plain(format!("failed to write attachment: {error}")))?;
    let ref_id = format!("attachment://{upload_id}");
    let meta = json!({
        "ref": ref_id,
        "uploadId": upload_id,
        "fileName": file_name,
        "mime": mime,
        "totalBytes": bytes.len() as u64,
        "checksum": checksum,
        "storedFile": stored_name,
    });
    std::fs::write(
        dir.join(format!("{upload_id}.json")),
        serde_json::to_vec_pretty(&meta).unwrap_or_default(),
    )
    .map_err(|error| plain(format!("failed to write attachment metadata: {error}")))?;
    Ok((ref_id, file_path))
}

fn find_committed(
    service: &WitCodeAgentService,
    workspace_key: &str,
    session_id: &str,
    ref_id: &str,
) -> Result<CommittedAttachment, Error> {
    if !is_safe_component(session_id) {
        return Err(invalid_params(
            "sessionId contains unsupported path characters",
        ));
    }
    let dir = committed_dir(service, workspace_key, session_id);
    let entries =
        std::fs::read_dir(&dir).map_err(|_| plain(format!("Attachment not found: {ref_id}")))?;
    for entry in entries.flatten() {
        let path = entry.path();
        if path.extension().and_then(|ext| ext.to_str()) != Some("json") {
            continue;
        }
        let Ok(raw) = std::fs::read(&path) else {
            continue;
        };
        let Ok(meta) = serde_json::from_slice::<Json>(&raw) else {
            continue;
        };
        if meta.get("ref").and_then(Json::as_str) != Some(ref_id) {
            continue;
        }
        let Some(stored_file) = meta.get("storedFile").and_then(Json::as_str) else {
            continue;
        };
        if !is_safe_component(stored_file) {
            continue;
        }
        let file_path = path
            .parent()
            .map(|parent| parent.join(stored_file))
            .ok_or_else(|| plain(format!("Attachment not found: {ref_id}")))?;
        let total_bytes = std::fs::metadata(&file_path)
            .map(|meta| meta.len())
            .map_err(|_| plain(format!("Attachment not found: {ref_id}")))?;
        let mime = meta
            .get("mime")
            .and_then(Json::as_str)
            .map(str::to_string)
            .unwrap_or_else(|| "application/octet-stream".to_string());
        return Ok(CommittedAttachment {
            ref_id: ref_id.to_string(),
            mime,
            total_bytes,
            path: file_path,
        });
    }
    Err(plain(format!("Attachment not found: {ref_id}")))
}

async fn attachment_begin_v4(
    service: Arc<WitCodeAgentService>,
    params: Json,
) -> Result<Value, Error> {
    let target = service.workspace_target(&params)?;
    let upload_id = req_non_empty_str(&params, "uploadId")?.to_string();
    if !valid_upload_id(&upload_id) {
        return Err(invalid_params(
            "uploadId must match ^[A-Za-z0-9][A-Za-z0-9._:-]*$ and be at most 128 chars",
        ));
    }
    let session_id = req_non_empty_str(&params, "sessionId")?.to_string();
    if !is_safe_component(&session_id) {
        return Err(invalid_params(
            "sessionId contains unsupported path characters",
        ));
    }
    let file_name = params
        .get("fileName")
        .and_then(Json::as_str)
        .filter(|value| {
            !value.is_empty()
                && value.len() <= 255
                && !value.contains('\0')
                && !value.contains('\n')
                && !value.contains('\r')
        })
        .ok_or_else(|| {
            invalid_params("fileName must be 1..=255 chars without control line breaks")
        })?
        .to_string();
    let mime = req_non_empty_str(&params, "mime")?.to_string();
    if !valid_mime(&mime) {
        return Err(invalid_params(
            "mime must be a valid type/subtype media type",
        ));
    }
    let total_bytes = params
        .get("totalBytes")
        .and_then(Json::as_u64)
        .ok_or_else(|| invalid_params("totalBytes must be a non-negative integer"))?;
    if total_bytes > ATTACHMENT_MAX_BYTES {
        return Err(invalid_params(
            "totalBytes exceeds the 20 MiB attachment limit",
        ));
    }
    let total_chunks = params
        .get("totalChunks")
        .and_then(Json::as_u64)
        .ok_or_else(|| invalid_params("totalChunks must be a non-negative integer"))?;
    if total_chunks > ATTACHMENT_UPLOAD_MAX_CHUNKS {
        return Err(invalid_params(
            "totalChunks exceeds the maximum upload chunk count",
        ));
    }
    if (total_bytes == 0) != (total_chunks == 0) {
        return Err(invalid_params("zero-byte upload must declare zero chunks"));
    }
    if total_bytes > 0 {
        let expected = total_bytes.div_ceil(ATTACHMENT_CHUNK_MAX_BYTES as u64);
        if total_chunks != expected {
            return Err(invalid_params(format!(
                "totalChunks must be {expected} for totalBytes {total_bytes}"
            )));
        }
    }
    let checksum = req_non_empty_str(&params, "checksum")?.to_string();
    if !valid_checksum(&checksum) {
        return Err(invalid_params("checksum must match ^sha256:[0-9a-f]{64}$"));
    }
    let connection_id =
        opt_str(&params, "connectionId").unwrap_or_else(|| service.connection_id.clone());

    // Existing upload (idempotent begin).
    {
        let state = service.lock_inner();
        if let Some(existing) = state.uploads.get(&upload_id) {
            if existing.session_id != session_id || existing.workspace_key != target.workspace_key {
                return Err(plain(format!(
                    "Attachment upload {upload_id} belongs to another session"
                )));
            }
            if existing.committed {
                let next = existing
                    .chunks
                    .iter()
                    .position(Option::is_none)
                    .unwrap_or(existing.chunks.len());
                return ok(json!({
                    "uploadId": upload_id,
                    "state": "committed",
                    "nextChunkIndex": next,
                    "ref": existing.committed_ref,
                }));
            }
            let next = existing
                .chunks
                .iter()
                .position(Option::is_none)
                .unwrap_or(existing.chunks.len());
            return ok(json!({
                "uploadId": upload_id,
                "state": "staging",
                "nextChunkIndex": next,
            }));
        }
    }

    if total_chunks == 0 {
        let bytes: Vec<u8> = Vec::new();
        let actual = format!("sha256:{}", sha256_hex(&bytes));
        if actual != checksum {
            return Err(plain("Attachment checksum mismatch"));
        }
        let (ref_id, _path) = write_committed(
            &service,
            &target.workspace_key,
            &session_id,
            &upload_id,
            &file_name,
            &normalize_media_type(&mime),
            &bytes,
            &checksum,
        )?;
        let mut state = service.lock_inner();
        state.uploads.insert(
            upload_id.clone(),
            UploadState {
                upload_id: upload_id.clone(),
                session_id,
                workspace_key: target.workspace_key,
                file_name,
                mime,
                total_bytes: 0,
                total_chunks: 0,
                checksum,
                connection_id,
                chunks: Vec::new(),
                committed: true,
                committed_ref: Some(ref_id.clone()),
                committed_bytes: Some(0),
            },
        );
        return ok(json!({
            "uploadId": upload_id,
            "state": "committed",
            "nextChunkIndex": 0,
            "ref": ref_id,
        }));
    }

    let mut state = service.lock_inner();
    state.uploads.insert(
        upload_id.clone(),
        UploadState {
            upload_id: upload_id.clone(),
            session_id,
            workspace_key: target.workspace_key,
            file_name,
            mime,
            total_bytes,
            total_chunks,
            checksum,
            connection_id,
            chunks: vec![None; total_chunks as usize],
            committed: false,
            committed_ref: None,
            committed_bytes: None,
        },
    );
    ok(json!({
        "uploadId": upload_id,
        "state": "staging",
        "nextChunkIndex": 0,
    }))
}

async fn attachment_chunk_v4(
    service: Arc<WitCodeAgentService>,
    params: Json,
) -> Result<Value, Error> {
    let upload_id = req_non_empty_str(&params, "uploadId")?.to_string();
    let session_id = req_non_empty_str(&params, "sessionId")?.to_string();
    let chunk_index = params
        .get("chunkIndex")
        .and_then(Json::as_u64)
        .ok_or_else(|| invalid_params("chunkIndex must be a non-negative integer"))?;
    let data_base64 = params
        .get("dataBase64")
        .and_then(Json::as_str)
        .ok_or_else(|| invalid_params("dataBase64 must be a string"))?;
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(data_base64)
        .map_err(|error| invalid_params(format!("dataBase64 is not valid base64: {error}")))?;
    if bytes.len() > ATTACHMENT_CHUNK_MAX_BYTES {
        return Err(invalid_params(
            "decoded attachment chunk exceeds the 512 KiB chunk limit",
        ));
    }
    let mut state = service.lock_inner();
    let Some(upload) = state.uploads.get_mut(&upload_id) else {
        return Err(plain(format!("Attachment upload not found: {upload_id}")));
    };
    if upload.session_id != session_id {
        return Err(plain(format!(
            "Attachment upload {upload_id} belongs to another session"
        )));
    }
    if upload.committed {
        return Err(plain(format!(
            "Attachment upload {upload_id} is already committed"
        )));
    }
    if chunk_index >= upload.total_chunks {
        return Err(invalid_params(format!(
            "chunkIndex {chunk_index} is out of range for totalChunks {}",
            upload.total_chunks
        )));
    }
    upload.chunks[chunk_index as usize] = Some(bytes);
    let next_chunk_index = upload
        .chunks
        .iter()
        .position(Option::is_none)
        .unwrap_or(upload.chunks.len());
    ok(json!({
        "uploadId": upload_id,
        "nextChunkIndex": next_chunk_index,
    }))
}

async fn attachment_commit_v4(
    service: Arc<WitCodeAgentService>,
    params: Json,
) -> Result<Value, Error> {
    let upload_id = req_non_empty_str(&params, "uploadId")?.to_string();
    let session_id = req_non_empty_str(&params, "sessionId")?.to_string();
    let snapshot = {
        let state = service.lock_inner();
        let Some(upload) = state.uploads.get(&upload_id) else {
            return Err(plain(format!("Attachment upload not found: {upload_id}")));
        };
        if upload.session_id != session_id {
            return Err(plain(format!(
                "Attachment upload {upload_id} belongs to another session"
            )));
        }
        upload.clone()
    };
    if snapshot.committed {
        if let Some(ref_id) = &snapshot.committed_ref {
            return ok(json!({"ref": ref_id}));
        }
    }
    if snapshot.chunks.iter().any(Option::is_none) {
        let next = snapshot
            .chunks
            .iter()
            .position(Option::is_none)
            .unwrap_or(snapshot.chunks.len());
        return Err(plain(format!(
            "Attachment upload {upload_id} is incomplete (nextChunkIndex {next})"
        )));
    }
    let mut bytes = Vec::with_capacity(snapshot.total_bytes as usize);
    for chunk in snapshot.chunks.iter().flatten() {
        bytes.extend_from_slice(chunk);
    }
    if bytes.len() as u64 != snapshot.total_bytes {
        return Err(plain(format!(
            "Attachment upload {upload_id} size mismatch: expected {} bytes, received {}",
            snapshot.total_bytes,
            bytes.len()
        )));
    }
    let actual = format!("sha256:{}", sha256_hex(&bytes));
    if actual != snapshot.checksum {
        return Err(plain("Attachment checksum mismatch"));
    }
    let (ref_id, _path) = write_committed(
        &service,
        &snapshot.workspace_key,
        &snapshot.session_id,
        &upload_id,
        &sanitize_file_name(&snapshot.file_name),
        &normalize_media_type(&snapshot.mime),
        &bytes,
        &snapshot.checksum,
    )?;
    let mut state = service.lock_inner();
    if let Some(upload) = state.uploads.get_mut(&upload_id) {
        upload.committed = true;
        upload.committed_ref = Some(ref_id.clone());
        upload.committed_bytes = Some(bytes.len() as u64);
    }
    ok(json!({"ref": ref_id}))
}

async fn attachment_abort_v4(
    service: Arc<WitCodeAgentService>,
    params: Json,
) -> Result<Value, Error> {
    let upload_id = req_non_empty_str(&params, "uploadId")?.to_string();
    let session_id = req_non_empty_str(&params, "sessionId")?.to_string();
    let mut state = service.lock_inner();
    if let Some(upload) = state.uploads.get(&upload_id) {
        if upload.session_id != session_id {
            return Err(plain(format!(
                "Attachment upload {upload_id} belongs to another session"
            )));
        }
    }
    state.uploads.remove(&upload_id);
    void_result()
}

fn resolve_target_pair(params: &Json, required: bool) -> Result<(), Error> {
    let has_target = params
        .get("target")
        .map(|value| !value.is_null())
        .unwrap_or(false);
    let has_index = params
        .get("attachmentIndex")
        .map(|value| !value.is_null())
        .unwrap_or(false);
    if required {
        if !has_target || !has_index {
            return Err(invalid_params(
                "target and attachmentIndex are required together",
            ));
        }
        if !params.get("target").map(Json::is_object).unwrap_or(false) {
            return Err(invalid_params("target must be an object"));
        }
        if params
            .get("attachmentIndex")
            .and_then(Json::as_u64)
            .is_none()
        {
            return Err(invalid_params(
                "attachmentIndex must be a non-negative integer",
            ));
        }
        return Ok(());
    }
    if has_target != has_index {
        return Err(invalid_params(
            "target and attachmentIndex must be provided together",
        ));
    }
    Ok(())
}

struct ReadChunk {
    data_base64: String,
    total_bytes: u64,
    next_offset: Option<u64>,
}

fn read_chunk(file: &CommittedAttachment, offset: u64, limit: u64) -> Result<ReadChunk, Error> {
    if limit == 0 || limit as usize > ATTACHMENT_CHUNK_MAX_BYTES {
        return Err(invalid_params("limit must be between 1 and 524288 bytes"));
    }
    if file.total_bytes > ATTACHMENT_PREVIEW_MAX_BYTES {
        return Err(plain("Attachment exceeds the 30 MiB preview limit"));
    }
    let bytes = std::fs::read(&file.path).map_err(|error| {
        plain(format!(
            "failed to read attachment {}: {error}",
            file.ref_id
        ))
    })?;
    let total = bytes.len() as u64;
    let start = offset.min(total) as usize;
    let end = (start + limit as usize).min(bytes.len());
    let slice = &bytes[start..end];
    let next_offset = if (end as u64) < total {
        Some(end as u64)
    } else {
        None
    };
    Ok(ReadChunk {
        data_base64: base64::engine::general_purpose::STANDARD.encode(slice),
        total_bytes: total,
        next_offset,
    })
}

async fn attachment_read_v4(
    service: Arc<WitCodeAgentService>,
    params: Json,
) -> Result<Value, Error> {
    let target = service.workspace_target(&params)?;
    let session_id = req_non_empty_str(&params, "sessionId")?.to_string();
    let ref_id = req_non_empty_str(&params, "ref")?.to_string();
    resolve_target_pair(&params, false)?;
    let offset = params
        .get("offset")
        .and_then(Json::as_u64)
        .ok_or_else(|| invalid_params("offset must be a non-negative integer"))?;
    let limit = params
        .get("limit")
        .and_then(Json::as_u64)
        .ok_or_else(|| invalid_params("limit must be a positive integer"))?;
    let file = find_committed(&service, &target.workspace_key, &session_id, &ref_id)?;
    let media_type = normalize_media_type(&file.mime);
    if !is_strict_attachment_media_type(&media_type) {
        return Err(plain(format!(
            "Attachment media type is not previewable: {media_type}"
        )));
    }
    let chunk = read_chunk(&file, offset, limit)?;
    ok(json!({
        "dataBase64": chunk.data_base64,
        "mediaType": media_type,
        "totalBytes": chunk.total_bytes,
        "nextOffset": chunk.next_offset,
    }))
}

async fn attachment_preview_source_v4(
    service: Arc<WitCodeAgentService>,
    params: Json,
) -> Result<Value, Error> {
    let target = service.workspace_target(&params)?;
    let session_id = req_non_empty_str(&params, "sessionId")?.to_string();
    let ref_id = req_non_empty_str(&params, "ref")?.to_string();
    resolve_target_pair(&params, false)?;
    let client_mode =
        opt_str(&params, "clientMode").unwrap_or_else(|| "desktop-continuous".to_string());
    let file = find_committed(&service, &target.workspace_key, &session_id, &ref_id)?;
    let media_type = normalize_media_type(&file.mime);
    if client_mode == "desktop-continuous" && media_type.starts_with("video/") {
        let path = std::fs::canonicalize(&file.path)
            .unwrap_or_else(|_| file.path.clone())
            .to_string_lossy()
            .to_string();
        ok(json!({
            "kind": "local_path",
            "path": path,
            "mediaType": media_type,
        }))
    } else {
        ok(json!({"kind": "chunked"}))
    }
}

async fn conversation_attachment_read_v4(
    service: Arc<WitCodeAgentService>,
    params: Json,
) -> Result<Value, Error> {
    let target = service.workspace_target(&params)?;
    let session_id = req_non_empty_str(&params, "sessionId")?.to_string();
    let ref_id = req_non_empty_str(&params, "ref")?.to_string();
    resolve_target_pair(&params, true)?;
    let offset = params
        .get("offset")
        .and_then(Json::as_u64)
        .ok_or_else(|| invalid_params("offset must be a non-negative integer"))?;
    let limit = params
        .get("limit")
        .and_then(Json::as_u64)
        .ok_or_else(|| invalid_params("limit must be a positive integer"))?;
    let file = find_committed(&service, &target.workspace_key, &session_id, &ref_id)?;
    let media_type = normalize_media_type(&file.mime);
    let chunk = read_chunk(&file, offset, limit)?;
    ok(json!({
        "dataBase64": chunk.data_base64,
        "mediaType": media_type,
        "totalBytes": chunk.total_bytes,
        "nextOffset": chunk.next_offset,
    }))
}

async fn conversation_attachment_stat_v4(
    service: Arc<WitCodeAgentService>,
    params: Json,
) -> Result<Value, Error> {
    let target = service.workspace_target(&params)?;
    let session_id = req_non_empty_str(&params, "sessionId")?.to_string();
    let ref_id = req_non_empty_str(&params, "ref")?.to_string();
    resolve_target_pair(&params, true)?;
    let file = find_committed(&service, &target.workspace_key, &session_id, &ref_id)?;
    let mut result = serde_json::Map::new();
    result.insert(
        "mediaType".to_string(),
        Json::String(normalize_media_type(&file.mime)),
    );
    result.insert("totalBytes".to_string(), json!(file.total_bytes));
    if let Ok(meta) = std::fs::metadata(&file.path) {
        if let Ok(modified) = meta.modified() {
            if let Ok(duration) = modified.duration_since(std::time::UNIX_EPOCH) {
                result.insert("mtimeMs".to_string(), json!(duration.as_millis() as u64));
            }
        }
    }
    ok(Json::Object(result))
}

#[allow(dead_code)]
pub(crate) fn fallback_media_type(file_name: &str) -> String {
    guess_media_type(file_name)
}
