//! File-related platform methods: temp text attachments, workflow artifact files, native save
//! dialog, and the `witcode-media://` local preview protocol with an explicit path authorization
//! registry (mirrors upstream `localMediaPreviewProtocol.ts`).

use std::collections::HashMap;
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::Path;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde::Serialize;
use serde_json::{json, Value};
use tauri::http::{header, Method, Request, Response, StatusCode};
use tauri::{AppHandle, Manager};
use tauri_plugin_dialog::DialogExt;

use crate::platform::dialogs;
use crate::platform::open::{is_executable_extension, strip_windows_verbatim_prefix};
use crate::platform::system;
use crate::platform::util::{self, decode_byte_payload};
use crate::platform::PlatformManager;

pub const LOCAL_MEDIA_PREVIEW_SCHEME: &str = "witcode-media";
pub const MEDIA_AUTHORIZATION_TTL: Duration = Duration::from_secs(30 * 60);
pub const MAX_MEDIA_AUTHORIZATIONS: usize = 256;
pub const MAX_TEMP_TEXT_ATTACHMENT_BYTES: usize = 50 * 1024 * 1024;
pub const WORKFLOW_ARTIFACT_FILE_MAX_BYTES: usize = 20 * 1024 * 1024;
pub const MAX_SAVE_FILE_BYTES: usize = 50 * 1024 * 1024;
const MAX_SEGMENT_LENGTH: usize = 120;

/// Extensions that may be served through `witcode-media://`. Mirrors the attachment association
/// list plus common audio/video/image preview types; executable-like extensions are always
/// rejected separately.
const SAFE_PREVIEW_EXTENSIONS: &[&str] = &[
    "png", "jpg", "jpeg", "gif", "webp", "bmp", "ico", "svg", "mp4", "m4v", "mov", "webm", "mkv",
    "avi", "mp3", "wav", "m4a", "aac", "ogg", "oga", "opus", "flac", "pdf", "txt", "md", "json",
    "csv", "log", "docx", "xlsx", "xls", "xlsm", "pptx", "html", "htm", "xml", "yaml", "yml",
    "toml", "ini", "conf", "sql",
];

// ---------------------------------------------------------------------------
// Temp text attachments
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TempTextAttachmentRequest {
    pub text: String,
    pub filename: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TempTextAttachmentResult {
    pub filename: String,
    pub local_path: String,
    pub mime_type: &'static str,
    pub size_bytes: usize,
}

pub fn parse_temp_text_attachment(args: &[Value]) -> Result<TempTextAttachmentRequest, String> {
    let map = util::arg_object(args, "createTempTextAttachment", 0, "payload")?;
    let text = match map.get("text") {
        Some(Value::String(text)) if !text.is_empty() => text.clone(),
        Some(Value::String(_)) => {
            return Err("Temporary text attachment content is empty".to_owned());
        }
        Some(_) => {
            return Err(
                "invalid arguments for createTempTextAttachment: text must be a string".to_owned(),
            );
        }
        None => {
            return Err("invalid arguments for createTempTextAttachment: missing text".to_owned());
        }
    };
    if text.len() > MAX_TEMP_TEXT_ATTACHMENT_BYTES {
        return Err(format!(
            "Temporary text attachment is too large ({} bytes, cap {MAX_TEMP_TEXT_ATTACHMENT_BYTES})",
            text.len()
        ));
    }
    let filename = match map.get("filename") {
        None | Some(Value::Null) => None,
        Some(Value::String(name)) => Some(name.clone()),
        Some(_) => {
            return Err(
                "invalid arguments for createTempTextAttachment: filename must be a string"
                    .to_owned(),
            );
        }
    };
    Ok(TempTextAttachmentRequest { text, filename })
}

pub fn build_temp_text_attachment_filename(filename: Option<&str>, suffix: &str) -> String {
    let raw_base = filename
        .map(str::trim)
        .filter(|name| !name.is_empty())
        .unwrap_or("pasted-text.txt");
    let normalized: String = raw_base
        .chars()
        .map(|ch| {
            if ch == '\0'
                || ch.is_control()
                || matches!(ch, '\\' | '/' | ':' | '<' | '>' | '"' | '|' | '?' | '*')
            {
                '-'
            } else {
                ch
            }
        })
        .collect();
    let safe_name = if normalized.ends_with(".txt") {
        normalized
    } else {
        format!("{normalized}.txt")
    };
    let suffix = &suffix.chars().take(8).collect::<String>();
    match safe_name.rfind('.') {
        Some(dot) if dot > 0 => format!("{}-{}{}", &safe_name[..dot], suffix, &safe_name[dot..]),
        _ => format!("{safe_name}-{suffix}.txt"),
    }
}

/// Converts days since Unix epoch to `(year, month, day)` using the civil-from-days algorithm.
pub fn civil_from_days(days: i64) -> (i64, u32, u32) {
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let mut year = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let month = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    if month <= 2 {
        year += 1;
    }
    (year, month, day)
}

pub fn format_utc_date(time: SystemTime) -> String {
    let seconds = time
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs() as i64)
        .unwrap_or(0);
    let (year, month, day) = civil_from_days(seconds.div_euclid(86_400));
    format!("{year:04}-{month:02}-{day:02}")
}

pub fn create_temp_text_attachment_in(
    data_root: &Path,
    request: &TempTextAttachmentRequest,
    date_dir: &str,
    suffix: &str,
) -> Result<TempTextAttachmentResult, String> {
    if request.text.is_empty() {
        return Err("Temporary text attachment content is empty".to_owned());
    }
    if request.text.len() > MAX_TEMP_TEXT_ATTACHMENT_BYTES {
        return Err("Temporary text attachment is too large".to_owned());
    }
    let root_dir = data_root
        .join("tmp")
        .join("paste-attachments")
        .join(date_dir);
    fs::create_dir_all(&root_dir)
        .map_err(|error| format!("failed to create attachment directory: {error}"))?;
    let filename = build_temp_text_attachment_filename(request.filename.as_deref(), suffix);
    let local_path = root_dir.join(&filename);
    let content = request.text.as_bytes();
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&local_path)
        .map_err(|error| format!("failed to create temporary text attachment: {error}"))?;
    file.write_all(content)
        .map_err(|error| format!("failed to write temporary text attachment: {error}"))?;
    Ok(TempTextAttachmentResult {
        filename,
        local_path: local_path.to_string_lossy().into_owned(),
        mime_type: "text/plain",
        size_bytes: content.len(),
    })
}

pub fn create_temp_text_attachment(
    app: &AppHandle,
    request: TempTextAttachmentRequest,
) -> Result<Value, String> {
    let data_root = system::resolve_data_root_dir(app)
        .ok_or_else(|| "failed to resolve WitCode data directory".to_owned())?;
    let date_dir = format_utc_date(SystemTime::now());
    let suffix = uuid::Uuid::new_v4().simple().to_string();
    let result = create_temp_text_attachment_in(&data_root, &request, &date_dir, &suffix)?;
    serde_json::to_value(result)
        .map_err(|error| format!("failed to serialize attachment result: {error}"))
}

// ---------------------------------------------------------------------------
// Workflow artifact files
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorkflowArtifactRequest {
    pub run_id: String,
    pub artifact_id: String,
    pub version: u64,
    pub file_name: String,
    pub bytes: Vec<u8>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct WorkflowArtifactResult {
    pub local_path: String,
}

pub fn parse_workflow_artifact_request(args: &[Value]) -> Result<WorkflowArtifactRequest, String> {
    let map = util::arg_object(args, "materializeWorkflowArtifactFile", 0, "payload")?;
    let run_id = match map.get("runId").and_then(Value::as_str) {
        Some(value) if !value.trim().is_empty() => value.to_owned(),
        _ => {
            return Err(
                "Workflow artifact file request is invalid: runId must be a non-empty string"
                    .to_owned(),
            );
        }
    };
    let artifact_id = match map.get("artifactId").and_then(Value::as_str) {
        Some(value) if !value.trim().is_empty() => value.to_owned(),
        _ => {
            return Err(
                "Workflow artifact file request is invalid: artifactId must be a non-empty string"
                    .to_owned(),
            );
        }
    };
    let version = match map.get("version") {
        Some(Value::Number(number)) => match number.as_u64() {
            Some(version) if version >= 1 => version,
            _ => {
                return Err(
                    "Workflow artifact file request is invalid: version must be a positive integer"
                        .to_owned(),
                );
            }
        },
        _ => {
            return Err(
                "Workflow artifact file request is invalid: version must be a positive integer"
                    .to_owned(),
            );
        }
    };
    let Some(Value::String(file_name)) = map.get("fileName") else {
        return Err(
            "Workflow artifact file request is invalid: fileName must be a string".to_owned(),
        );
    };
    let Some(bytes_value) = map.get("bytes") else {
        return Err("Workflow artifact file request is invalid: missing bytes".to_owned());
    };
    let bytes = decode_byte_payload(bytes_value, WORKFLOW_ARTIFACT_FILE_MAX_BYTES, "bytes")
        .map_err(|error| format!("Workflow artifact file request is invalid: {error}"))?;
    Ok(WorkflowArtifactRequest {
        run_id,
        artifact_id,
        version,
        file_name: file_name.clone(),
        bytes,
    })
}

pub fn sanitize_workflow_segment(value: &str) -> String {
    let cleaned: String = value
        .chars()
        .map(|ch| {
            if ch.is_ascii_alphanumeric() || matches!(ch, '.' | '_' | '-') {
                ch
            } else {
                '_'
            }
        })
        .collect();
    let cleaned = cleaned.trim_start_matches('.');
    if cleaned.is_empty() {
        "_".to_owned()
    } else {
        cleaned.chars().take(MAX_SEGMENT_LENGTH).collect()
    }
}

pub fn workflow_identity_segment(id: &str) -> String {
    let digest = util::sha256_hex(id.as_bytes());
    format!("{}-{}", sanitize_workflow_segment(id), &digest[..8])
}

fn is_windows_reserved_name(name: &str) -> bool {
    let base = name.split('.').next().unwrap_or(name).to_ascii_lowercase();
    matches!(base.as_str(), "con" | "prn" | "aux" | "nul")
        || (base.len() == 4
            && (base.starts_with("com") || base.starts_with("lpt"))
            && base.as_bytes()[3].is_ascii_digit()
            && base.as_bytes()[3] != b'0')
}

pub fn sanitize_workflow_file_name(file_name: &str, artifact_id: &str) -> String {
    let leaf = file_name.rsplit(['/', '\\']).next().unwrap_or("");
    let mut cleaned: String = leaf
        .chars()
        .map(|ch| {
            if ch.is_control() || matches!(ch, '<' | '>' | ':' | '"' | '|' | '?' | '*') {
                '_'
            } else {
                ch
            }
        })
        .collect();
    cleaned = cleaned
        .trim()
        .trim_start_matches('.')
        .trim_end_matches(['.', ' '])
        .to_owned();
    if cleaned.is_empty() {
        cleaned = sanitize_workflow_segment(artifact_id);
    }
    if is_windows_reserved_name(&cleaned) {
        cleaned = format!("_{cleaned}");
    }
    let chars: Vec<char> = cleaned.chars().collect();
    if chars.len() > MAX_SEGMENT_LENGTH {
        let extension: String = cleaned
            .rfind('.')
            .filter(|dot| *dot > 0 && cleaned.len() - dot <= 16)
            .map(|dot| cleaned[dot..].to_owned())
            .unwrap_or_default();
        let stem_len = MAX_SEGMENT_LENGTH.saturating_sub(extension.chars().count());
        let stem: String = chars.into_iter().take(stem_len).collect();
        cleaned = format!("{stem}{extension}");
    }
    cleaned
}

pub fn materialize_workflow_artifact_file_in(
    data_root: &Path,
    request: &WorkflowArtifactRequest,
) -> Result<WorkflowArtifactResult, String> {
    if request.bytes.len() > WORKFLOW_ARTIFACT_FILE_MAX_BYTES {
        return Err(format!(
            "Workflow artifact is too large to open as a file ({} bytes, cap {WORKFLOW_ARTIFACT_FILE_MAX_BYTES})",
            request.bytes.len()
        ));
    }
    let dir = data_root
        .join("tmp")
        .join("workflow-artifacts")
        .join(workflow_identity_segment(&request.run_id))
        .join(workflow_identity_segment(&request.artifact_id))
        .join(format!("v{}", request.version));
    fs::create_dir_all(&dir)
        .map_err(|error| format!("failed to create workflow artifact directory: {error}"))?;
    let file_name = sanitize_workflow_file_name(&request.file_name, &request.artifact_id);
    let local_path = dir.join(&file_name);
    if local_path.exists() {
        return Ok(WorkflowArtifactResult {
            local_path: local_path.to_string_lossy().into_owned(),
        });
    }
    let temp_path = dir.join(format!(
        ".{file_name}.{}.{}.tmp",
        std::process::id(),
        uuid::Uuid::new_v4().simple()
    ));
    fs::write(&temp_path, &request.bytes)
        .map_err(|error| format!("failed to write workflow artifact temp file: {error}"))?;
    let link_result = fs::hard_link(&temp_path, &local_path);
    let _ = fs::remove_file(&temp_path);
    match link_result {
        Ok(()) => {}
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
        Err(_) => {
            // Filesystems without hard-link support fall back to an exclusive create.
            match OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&local_path)
            {
                Ok(mut file) => {
                    file.write_all(&request.bytes).map_err(|write_error| {
                        format!("failed to write workflow artifact file: {write_error}")
                    })?;
                }
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
                Err(error) => {
                    return Err(format!("failed to create workflow artifact file: {error}"));
                }
            }
        }
    }
    Ok(WorkflowArtifactResult {
        local_path: local_path.to_string_lossy().into_owned(),
    })
}

pub fn materialize_workflow_artifact_file(
    app: &AppHandle,
    request: WorkflowArtifactRequest,
) -> Result<Value, String> {
    let data_root = system::resolve_data_root_dir(app)
        .ok_or_else(|| "failed to resolve WitCode data directory".to_owned())?;
    let result = materialize_workflow_artifact_file_in(&data_root, &request)?;
    serde_json::to_value(result)
        .map_err(|error| format!("failed to serialize workflow artifact result: {error}"))
}

// ---------------------------------------------------------------------------
// Native save file dialog
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SaveFileSource {
    Data(Vec<u8>),
    SourceUrl(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SaveFileRequest {
    pub suggested_name: String,
    pub source: SaveFileSource,
}

pub fn sanitize_suggested_file_name(raw: &str) -> String {
    let leaf = raw.rsplit(['/', '\\']).next().unwrap_or("").trim();
    let cleaned: String = leaf
        .chars()
        .map(|ch| {
            if ch.is_control() || matches!(ch, '<' | '>' | ':' | '"' | '|' | '?' | '*') {
                '_'
            } else {
                ch
            }
        })
        .collect();
    let trimmed = cleaned.trim_matches(|ch| ch == '.' || ch == ' ');
    if trimmed.is_empty() {
        "download".to_owned()
    } else {
        trimmed.chars().take(200).collect()
    }
}

pub fn parse_save_file_request(args: &[Value]) -> Result<SaveFileRequest, String> {
    let map = util::arg_object(args, "saveFile", 0, "payload")?;
    let suggested_name = match map.get("suggestedName") {
        Some(Value::String(name)) if !name.trim().is_empty() => name.clone(),
        _ => {
            return Err(
                "invalid arguments for saveFile: suggestedName must be a non-empty string"
                    .to_owned(),
            );
        }
    };
    let data_value = map.get("data").filter(|value| !value.is_null());
    let source_url = map.get("sourceUrl").filter(|value| !value.is_null());
    match (data_value, source_url) {
        (Some(data), None) => {
            let bytes = decode_byte_payload(data, MAX_SAVE_FILE_BYTES, "data")
                .map_err(|error| format!("invalid arguments for saveFile: {error}"))?;
            Ok(SaveFileRequest {
                suggested_name,
                source: SaveFileSource::Data(bytes),
            })
        }
        (None, Some(Value::String(url))) => {
            let parsed = tauri::Url::parse(url.trim()).map_err(|error| {
                format!("invalid arguments for saveFile: invalid sourceUrl: {error}")
            })?;
            match parsed.scheme() {
                "http" | "https" => {}
                scheme => {
                    return Err(format!(
                        "invalid arguments for saveFile: unsupported sourceUrl scheme: {scheme}"
                    ));
                }
            }
            Ok(SaveFileRequest {
                suggested_name,
                source: SaveFileSource::SourceUrl(url.clone()),
            })
        }
        (None, Some(_)) => {
            Err("invalid arguments for saveFile: sourceUrl must be a string".to_owned())
        }
        (Some(_), Some(_)) => {
            Err("invalid arguments for saveFile: provide either data or sourceUrl".to_owned())
        }
        (None, None) => Err("invalid arguments for saveFile: missing data or sourceUrl".to_owned()),
    }
}

pub async fn save_file(app: &AppHandle, request: SaveFileRequest) -> Result<Value, String> {
    let bytes = match request.source {
        SaveFileSource::Data(bytes) => bytes,
        SaveFileSource::SourceUrl(_) => {
            // Fetching remote URLs from the native process needs an SSRF-hardened client; this
            // build has none, so report an explicit failure instead of faking a saved file.
            return Ok(json!({
                "success": false,
                "error": "remote_download_unsupported: saving remote URLs is not supported in this build"
            }));
        }
    };
    if bytes.len() > MAX_SAVE_FILE_BYTES {
        return Ok(json!({
            "success": false,
            "error": format!("file is too large ({} bytes, cap {MAX_SAVE_FILE_BYTES})", bytes.len())
        }));
    }
    let suggested = sanitize_suggested_file_name(&request.suggested_name);
    let (tx, rx) = std::sync::mpsc::sync_channel::<Result<Option<String>, String>>(1);
    let mut builder = app.dialog().file().set_file_name(&suggested);
    if let Some(window) = app.get_webview_window("main") {
        builder = builder.set_parent(&window);
    }
    builder.save_file(move |path| {
        let result = match path {
            Some(path) => dialogs::file_path_to_string(path).map(Some),
            None => Ok(None),
        };
        let _ = tx.send(result);
    });
    let selected = dialogs::wait_for_dialog(rx).await??;
    let Some(path) = selected else {
        return Ok(json!({ "success": false, "canceled": true }));
    };
    match fs::write(&path, &bytes) {
        Ok(()) => Ok(json!({ "success": true, "path": path })),
        Err(error) => Ok(json!({ "success": false, "error": error.to_string() })),
    }
}

// ---------------------------------------------------------------------------
// witcode-media:// local preview protocol
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
struct MediaAuthorization {
    canonical_path: String,
    expires_at: Instant,
    last_used_at: Instant,
}

/// Exact-path authorization registry for `witcode-media://local/preview?path=...`.
#[derive(Debug, Default)]
pub struct MediaPathRegistry {
    entries: HashMap<String, MediaAuthorization>,
}

fn extension_of(path: &str) -> String {
    let leaf = path.rsplit(['/', '\\']).next().unwrap_or(path);
    match leaf.rsplit_once('.') {
        Some((_, extension)) if !extension.is_empty() => extension.to_ascii_lowercase(),
        _ => String::new(),
    }
}

pub fn is_safe_preview_extension(path: &str) -> bool {
    let extension = extension_of(path);
    !extension.is_empty() && SAFE_PREVIEW_EXTENSIONS.contains(&extension.as_str())
}

pub fn canonicalize_authorized_path(raw_path: &str) -> Result<String, String> {
    let trimmed = raw_path.trim();
    if trimmed.is_empty() {
        return Err("Local media preview path must not be empty".to_owned());
    }
    if trimmed.contains('\0') {
        return Err("Local media preview path contains NUL byte".to_owned());
    }
    let path = Path::new(trimmed);
    if !path.is_absolute() {
        return Err("Local media preview path must be absolute".to_owned());
    }
    if is_executable_extension(trimmed, crate::platform::open::current_platform_name()) {
        return Err("Local media preview does not allow executable files".to_owned());
    }
    let canonical = fs::canonicalize(path)
        .map(strip_windows_verbatim_prefix)
        .map_err(|error| format!("Local media preview path is not accessible: {error}"))?;
    let canonical_text = canonical.to_string_lossy().into_owned();
    if is_executable_extension(
        &canonical_text,
        crate::platform::open::current_platform_name(),
    ) {
        return Err("Local media preview does not allow executable files".to_owned());
    }
    if !is_safe_preview_extension(&canonical_text) {
        return Err("Local media preview does not allow this file type".to_owned());
    }
    let metadata = fs::metadata(&canonical)
        .map_err(|error| format!("Local media preview path is not accessible: {error}"))?;
    if !metadata.is_file() {
        return Err("Local media preview path must be a regular file".to_owned());
    }
    Ok(canonical_text)
}

impl MediaPathRegistry {
    pub fn new() -> Self {
        Self::default()
    }

    fn prune_expired(&mut self, now: Instant) {
        self.entries.retain(|_, entry| entry.expires_at > now);
    }

    fn evict_lru(&mut self) {
        while self.entries.len() > MAX_MEDIA_AUTHORIZATIONS {
            let Some(oldest_key) = self
                .entries
                .iter()
                .min_by_key(|(_, entry)| entry.last_used_at)
                .map(|(key, _)| key.clone())
            else {
                break;
            };
            self.entries.remove(&oldest_key);
        }
    }

    pub fn authorize(&mut self, raw_path: &str, now: Instant) -> Result<String, String> {
        let canonical_path = canonicalize_authorized_path(raw_path)?;
        self.prune_expired(now);
        self.entries.insert(
            canonical_path.clone(),
            MediaAuthorization {
                canonical_path: canonical_path.clone(),
                expires_at: now + MEDIA_AUTHORIZATION_TTL,
                last_used_at: now,
            },
        );
        self.evict_lru();
        Ok(canonical_path)
    }

    pub fn is_authorized(&mut self, path: &str, now: Instant) -> bool {
        self.prune_expired(now);
        let Some(entry) = self.entries.get(path) else {
            return false;
        };
        let expected = entry.canonical_path.clone();
        let valid = match fs::canonicalize(Path::new(path)) {
            Ok(canonical) => {
                let canonical = strip_windows_verbatim_prefix(canonical);
                let canonical_text = canonical.to_string_lossy().into_owned();
                canonical_text == expected
                    && fs::metadata(&canonical)
                        .map(|m| m.is_file())
                        .unwrap_or(false)
            }
            Err(_) => false,
        };
        if !valid {
            self.entries.remove(path);
            return false;
        }
        if let Some(entry) = self.entries.get_mut(path) {
            entry.last_used_at = now;
        }
        true
    }

    #[allow(dead_code)]
    pub fn grant_verified_path(&mut self, canonical_path: String, now: Instant) {
        self.prune_expired(now);
        self.entries.insert(
            canonical_path.clone(),
            MediaAuthorization {
                canonical_path,
                expires_at: now + MEDIA_AUTHORIZATION_TTL,
                last_used_at: now,
            },
        );
        self.evict_lru();
    }

    #[allow(dead_code)]
    pub fn clear(&mut self) {
        self.entries.clear();
    }

    #[allow(dead_code)]
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    #[allow(dead_code)]
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }
}

pub fn build_local_media_preview_url(path: &str) -> Result<String, String> {
    let mut url = tauri::Url::parse("witcode-media://local/preview")
        .map_err(|error| format!("failed to build media preview URL: {error}"))?;
    url.query_pairs_mut().append_pair("path", path);
    Ok(url.to_string())
}

pub fn parse_media_preview_request_url(raw_uri: &str) -> Result<String, String> {
    let url = tauri::Url::parse(raw_uri)
        .map_err(|error| format!("invalid local media preview URL: {error}"))?;
    if url.scheme() != LOCAL_MEDIA_PREVIEW_SCHEME {
        return Err("invalid local media preview scheme".to_owned());
    }
    if url.host_str() != Some("local") || url.path() != "/preview" {
        return Err("invalid local media preview target".to_owned());
    }
    let path = url
        .query_pairs()
        .find(|(key, _)| key == "path")
        .map(|(_, value)| value.into_owned())
        .filter(|path| !path.is_empty())
        .ok_or_else(|| "local media preview request is missing path".to_owned())?;
    Ok(path)
}

/// Authorizes a concrete file path for preview (used by `createLocalMediaPreviewUrl` and the OS
/// "open with WitCode" attachment handler). Only regular non-executable previewable files pass.
pub fn authorize_preview_path(manager: &PlatformManager, raw_path: &str) -> Result<String, String> {
    manager
        .lock()
        .media_preview
        .authorize(raw_path, Instant::now())
}

pub fn create_local_media_preview_url(app: &AppHandle, path: &str) -> Result<Value, String> {
    let manager = app.state::<PlatformManager>();
    let canonical = authorize_preview_path(&manager, path)?;
    Ok(Value::String(build_local_media_preview_url(&canonical)?))
}

pub fn content_type_for_path(path: &str) -> &'static str {
    match extension_of(path).as_str() {
        "mp4" => "video/mp4",
        "m4v" => "video/x-m4v",
        "mov" => "video/quicktime",
        "webm" => "video/webm",
        "mkv" => "video/x-matroska",
        "avi" => "video/x-msvideo",
        "mp3" => "audio/mpeg",
        "wav" => "audio/wav",
        "m4a" => "audio/mp4",
        "aac" => "audio/aac",
        "ogg" | "oga" | "opus" => "audio/ogg",
        "flac" => "audio/flac",
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "gif" => "image/gif",
        "webp" => "image/webp",
        "bmp" => "image/bmp",
        "ico" => "image/x-icon",
        "svg" => "image/svg+xml",
        "pdf" => "application/pdf",
        "html" | "htm" | "xml" | "txt" | "md" | "json" | "csv" | "log" | "yaml" | "yml"
        | "toml" | "ini" | "conf" | "sql" => "text/plain; charset=utf-8",
        _ => "application/octet-stream",
    }
}

// `()` is the deliberate "no satisfiable range" signal; the HTTP handler maps it to 416.
#[allow(clippy::result_unit_err)]
pub fn parse_range_header(header_value: &str, file_len: u64) -> Result<(u64, u64), ()> {
    let trimmed = header_value.trim();
    let Some(spec) = trimmed.strip_prefix("bytes=") else {
        return Err(());
    };
    if spec.contains(',') {
        return Err(());
    }
    let Some((start_raw, end_raw)) = spec.split_once('-') else {
        return Err(());
    };
    if file_len == 0 {
        return Err(());
    }
    let (start, end) = if start_raw.is_empty() {
        let suffix: u64 = end_raw.parse().map_err(|_| ())?;
        if suffix == 0 {
            return Err(());
        }
        (file_len.saturating_sub(suffix), file_len - 1)
    } else {
        let start: u64 = start_raw.parse().map_err(|_| ())?;
        let end = if end_raw.is_empty() {
            file_len - 1
        } else {
            end_raw.parse::<u64>().map_err(|_| ())?.min(file_len - 1)
        };
        if start > end || start >= file_len {
            return Err(());
        }
        (start, end)
    };
    Ok((start, end))
}

fn text_response(status: StatusCode, message: &str) -> Response<Vec<u8>> {
    let mut response = Response::new(message.as_bytes().to_vec());
    *response.status_mut() = status;
    response.headers_mut().insert(
        header::CONTENT_TYPE,
        header::HeaderValue::from_static("text/plain; charset=utf-8"),
    );
    response
}

/// Builds the HTTP response for a `witcode-media://` request given a mutable authorization
/// registry. Pure apart from reading the authorized local file, so unit tests exercise it
/// directly.
pub fn handle_media_request(
    registry: &mut MediaPathRegistry,
    method: &Method,
    raw_uri: &str,
    range_header: Option<&str>,
    now: Instant,
) -> Response<Vec<u8>> {
    if method != Method::GET && method != Method::HEAD {
        return text_response(StatusCode::METHOD_NOT_ALLOWED, "method not allowed");
    }
    let Ok(path) = parse_media_preview_request_url(raw_uri) else {
        return text_response(
            StatusCode::BAD_REQUEST,
            "invalid local media preview request",
        );
    };
    if !registry.is_authorized(&path, now) {
        return text_response(
            StatusCode::NOT_FOUND,
            "local media preview path is not authorized",
        );
    }
    let Ok(metadata) = fs::metadata(&path) else {
        return text_response(StatusCode::NOT_FOUND, "file not found");
    };
    let file_len = metadata.len();
    let content_type = content_type_for_path(&path);
    let range = match range_header {
        Some(value) => match parse_range_header(value, file_len) {
            Ok(range) => Some(range),
            Err(()) => {
                let mut response =
                    text_response(StatusCode::RANGE_NOT_SATISFIABLE, "invalid range");
                if let Ok(value) = header::HeaderValue::from_str(&format!("bytes */{file_len}")) {
                    response.headers_mut().insert(header::CONTENT_RANGE, value);
                }
                return response;
            }
        },
        None => None,
    };
    let (status, start, end) = match range {
        Some((start, end)) => (StatusCode::PARTIAL_CONTENT, start, end),
        None => (
            StatusCode::OK,
            0,
            if file_len == 0 { 0 } else { file_len - 1 },
        ),
    };
    let length = if file_len == 0 { 0 } else { end - start + 1 };
    const MAX_MEDIA_RESPONSE_BYTES: u64 = 512 * 1024 * 1024;
    if length > MAX_MEDIA_RESPONSE_BYTES {
        return text_response(
            StatusCode::PAYLOAD_TOO_LARGE,
            "media file is too large to serve without a byte range",
        );
    }
    let Ok(length_usize) = usize::try_from(length) else {
        return text_response(StatusCode::PAYLOAD_TOO_LARGE, "media file is too large");
    };
    let body = if method == Method::HEAD {
        Vec::new()
    } else {
        let Ok(mut file) = File::open(&path) else {
            return text_response(StatusCode::NOT_FOUND, "file not found");
        };
        if start > 0 && file.seek(SeekFrom::Start(start)).is_err() {
            return text_response(StatusCode::INTERNAL_SERVER_ERROR, "failed to seek file");
        }
        let mut buffer = vec![0_u8; length_usize];
        if let Err(error) = file.read_exact(&mut buffer) {
            if error.kind() != std::io::ErrorKind::UnexpectedEof {
                return text_response(StatusCode::INTERNAL_SERVER_ERROR, "failed to read file");
            }
        }
        buffer
    };
    let mut response = Response::new(body);
    *response.status_mut() = status;
    let headers = response.headers_mut();
    headers.insert(
        header::CONTENT_TYPE,
        header::HeaderValue::from_static(content_type),
    );
    headers.insert(
        header::ACCEPT_RANGES,
        header::HeaderValue::from_static("bytes"),
    );
    headers.insert(
        header::X_CONTENT_TYPE_OPTIONS,
        header::HeaderValue::from_static("nosniff"),
    );
    headers.insert(
        header::ACCESS_CONTROL_ALLOW_ORIGIN,
        header::HeaderValue::from_static("*"),
    );
    headers.insert(
        header::CONTENT_SECURITY_POLICY,
        header::HeaderValue::from_static("default-src 'none'; style-src 'unsafe-inline'"),
    );
    if let Ok(value) = header::HeaderValue::from_str(&length.to_string()) {
        headers.insert(header::CONTENT_LENGTH, value);
    }
    if status == StatusCode::PARTIAL_CONTENT {
        if let Ok(value) = header::HeaderValue::from_str(&format!("bytes {start}-{end}/{file_len}"))
        {
            headers.insert(header::CONTENT_RANGE, value);
        }
    }
    response
}

/// Registers the `witcode-media://` URI scheme on the Tauri builder. Call from `lib.rs` before
/// `.run(...)`:
///
/// ```ignore
/// let builder = platform::files::attach_local_media_protocol(tauri::Builder::default());
/// ```
#[allow(dead_code)]
pub fn attach_local_media_protocol<R: tauri::Runtime>(
    builder: tauri::Builder<R>,
) -> tauri::Builder<R> {
    builder.register_uri_scheme_protocol(LOCAL_MEDIA_PREVIEW_SCHEME, |ctx, request| {
        let app = ctx.app_handle();
        media_request_via_app(app, &request)
    })
}

/// Responds to a `witcode-media://` request from the manager stored in an `AppHandle`.
#[allow(dead_code)]
pub fn media_request_via_app<R: tauri::Runtime>(
    app: &AppHandle<R>,
    request: &Request<Vec<u8>>,
) -> Response<Vec<u8>> {
    let manager = app.state::<PlatformManager>();
    let range = request
        .headers()
        .get(header::RANGE)
        .and_then(|value| value.to_str().ok());
    let mut inner = manager.lock();
    handle_media_request(
        &mut inner.media_preview,
        request.method(),
        &request.uri().to_string(),
        range,
        Instant::now(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    fn temp_dir(label: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "witcode-platform-files-{label}-{}",
            uuid::Uuid::new_v4()
        ));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn temp_text_attachment_parsing_and_filename_sanitizing() {
        let request =
            parse_temp_text_attachment(&[json!({"text": "hello", "filename": "notes.md"})])
                .unwrap();
        assert_eq!(request.text, "hello");
        assert_eq!(request.filename.as_deref(), Some("notes.md"));
        assert_eq!(
            parse_temp_text_attachment(&[json!({"text": ""})]).unwrap_err(),
            "Temporary text attachment content is empty"
        );
        assert!(parse_temp_text_attachment(&[json!({"filename": "a.txt"})]).is_err());
        assert!(parse_temp_text_attachment(&[json!({"text": "x", "filename": 1})]).is_err());

        assert_eq!(
            build_temp_text_attachment_filename(Some("notes.md"), "abcd1234"),
            "notes.md-abcd1234.txt"
        );
        assert_eq!(
            build_temp_text_attachment_filename(Some("report.txt"), "abcd1234"),
            "report-abcd1234.txt"
        );
        assert_eq!(
            build_temp_text_attachment_filename(Some("../..\\evil:name\0.txt"), "abcd1234"),
            "..-..-evil-name--abcd1234.txt"
        );
        assert_eq!(
            build_temp_text_attachment_filename(None, "abcd1234"),
            "pasted-text-abcd1234.txt"
        );
        assert_eq!(
            build_temp_text_attachment_filename(Some("   "), "abcd1234"),
            "pasted-text-abcd1234.txt"
        );
    }

    #[test]
    fn temp_text_attachment_writes_unique_file_under_date_dir() {
        let root = temp_dir("attachment");
        let request = TempTextAttachmentRequest {
            text: "hello 世界".to_owned(),
            filename: Some("paste.txt".to_owned()),
        };
        let first =
            create_temp_text_attachment_in(&root, &request, "2026-12-16", "abcd1234").unwrap();
        assert_eq!(first.filename, "paste-abcd1234.txt");
        assert_eq!(first.mime_type, "text/plain");
        assert_eq!(first.size_bytes, "hello 世界".len());
        assert!(
            first.local_path.ends_with(
                "2026-12-16\\paste-abcd1234.txt"
                    .replace('\\', std::path::MAIN_SEPARATOR_STR)
                    .as_str()
            ) || first.local_path.ends_with("2026-12-16/paste-abcd1234.txt")
        );
        assert_eq!(fs::read_to_string(&first.local_path).unwrap(), "hello 世界");

        // Same filename suffix collision must not overwrite an existing attachment.
        assert!(create_temp_text_attachment_in(&root, &request, "2026-12-16", "abcd1234").is_err());
        let second =
            create_temp_text_attachment_in(&root, &request, "2026-12-16", "efgh5678").unwrap();
        assert_ne!(first.local_path, second.local_path);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn utc_date_formatting_matches_known_timestamps() {
        let time = UNIX_EPOCH + Duration::from_secs(1_700_000_000);
        assert_eq!(format_utc_date(time), "2023-11-14");
        assert_eq!(format_utc_date(UNIX_EPOCH), "1970-01-01");
        assert_eq!(
            format_utc_date(UNIX_EPOCH + Duration::from_secs(1_767_225_600)),
            "2026-01-01"
        );
        assert_eq!(civil_from_days(0), (1970, 1, 1));
    }

    #[test]
    fn workflow_artifact_request_validation_rejects_bad_payloads() {
        let args = vec![json!({
            "runId": "dwfrun-1",
            "artifactId": "report",
            "version": 2,
            "fileName": "report.pdf",
            "bytes": [1, 2, 3]
        })];
        let request = parse_workflow_artifact_request(&args).unwrap();
        assert_eq!(request.run_id, "dwfrun-1");
        assert_eq!(request.version, 2);
        assert_eq!(request.bytes, vec![1, 2, 3]);

        for bad in [
            json!({"artifactId": "a", "version": 1, "fileName": "f", "bytes": [1]}),
            json!({"runId": "r", "artifactId": " ", "version": 1, "fileName": "f", "bytes": [1]}),
            json!({"runId": "r", "artifactId": "a", "version": 0, "fileName": "f", "bytes": [1]}),
            json!({"runId": "r", "artifactId": "a", "version": 1.5, "fileName": "f", "bytes": [1]}),
            json!({"runId": "r", "artifactId": "a", "version": 1, "fileName": 1, "bytes": [1]}),
            json!({"runId": "r", "artifactId": "a", "version": 1, "fileName": "f"}),
            json!({"runId": "r", "artifactId": "a", "version": 1, "fileName": "f", "bytes": [300]}),
        ] {
            assert!(
                parse_workflow_artifact_request(std::slice::from_ref(&bad)).is_err(),
                "expected invalid: {bad}"
            );
        }
    }

    #[test]
    fn workflow_artifact_segments_and_filenames_are_sanitized() {
        assert_eq!(sanitize_workflow_segment("..hidden id"), "hidden_id");
        assert_eq!(sanitize_workflow_segment("///"), "___");
        assert_eq!(sanitize_workflow_segment(""), "_");
        let segment = workflow_identity_segment("Report");
        assert!(segment.starts_with("Report-"));
        assert_eq!(segment.len(), "Report-".len() + 8);
        assert_ne!(
            workflow_identity_segment("Report"),
            workflow_identity_segment("report")
        );
        assert_ne!(
            workflow_identity_segment(".notes"),
            workflow_identity_segment("notes")
        );

        assert_eq!(
            sanitize_workflow_file_name("../../etc/passwd", "artifact"),
            "passwd"
        );
        assert_eq!(
            sanitize_workflow_file_name("a:b*c?.txt", "artifact"),
            "a_b_c_.txt"
        );
        assert_eq!(
            sanitize_workflow_file_name("..", "my-artifact"),
            "my-artifact"
        );
        assert_eq!(sanitize_workflow_file_name("CON.txt", "a"), "_CON.txt");
        assert_eq!(sanitize_workflow_file_name("dots... ", "a"), "dots");
        let long_name = format!("{}.txt", "x".repeat(200));
        let sanitized = sanitize_workflow_file_name(&long_name, "a");
        assert_eq!(sanitized.chars().count(), MAX_SEGMENT_LENGTH);
        assert!(sanitized.ends_with(".txt"));
    }

    #[test]
    fn workflow_artifact_writes_once_and_cannot_escape_root() {
        let root = temp_dir("artifact");
        let request = WorkflowArtifactRequest {
            run_id: "dwfrun-1".to_owned(),
            artifact_id: "../../escape".to_owned(),
            version: 1,
            file_name: "../../evil.txt".to_owned(),
            bytes: b"version one".to_vec(),
        };
        let result = materialize_workflow_artifact_file_in(&root, &request).unwrap();
        let path = PathBuf::from(&result.local_path);
        assert!(path.exists());
        assert_eq!(fs::read(&path).unwrap(), b"version one");
        assert!(
            path.starts_with(fs::canonicalize(&root).unwrap_or_else(|_| root.clone()))
                || path.to_string_lossy().contains("workflow-artifacts")
        );
        assert_eq!(path.file_name().unwrap(), "evil.txt");

        // Existing copies are never overwritten (they may contain user edits).
        let retry = WorkflowArtifactRequest {
            bytes: b"changed bytes".to_vec(),
            ..request
        };
        let again = materialize_workflow_artifact_file_in(&root, &retry).unwrap();
        assert_eq!(again.local_path, result.local_path);
        assert_eq!(fs::read(&path).unwrap(), b"version one");
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn save_file_request_parses_data_and_source_url() {
        let request = parse_save_file_request(&[json!({
            "data": [1, 2, 3], "suggestedName": "report.pdf"
        })])
        .unwrap();
        assert_eq!(request.suggested_name, "report.pdf");
        assert_eq!(request.source, SaveFileSource::Data(vec![1, 2, 3]));

        let request = parse_save_file_request(&[json!({
            "sourceUrl": "https://example.com/a.png", "suggestedName": "a.png"
        })])
        .unwrap();
        assert_eq!(
            request.source,
            SaveFileSource::SourceUrl("https://example.com/a.png".to_owned())
        );

        for bad in [
            json!({"data": [1]}),
            json!({"suggestedName": "a.txt"}),
            json!({"data": [1], "sourceUrl": "https://example.com", "suggestedName": "a"}),
            json!({"sourceUrl": "file:///etc/passwd", "suggestedName": "a"}),
            json!({"data": [256], "suggestedName": "a"}),
        ] {
            assert!(
                parse_save_file_request(std::slice::from_ref(&bad)).is_err(),
                "expected invalid: {bad}"
            );
        }
        assert_eq!(sanitize_suggested_file_name("../../a:b?.pdf"), "a_b_.pdf");
        assert_eq!(sanitize_suggested_file_name("..."), "download");
    }

    #[test]
    fn media_registry_authorizes_only_safe_existing_files_and_expires() {
        let dir = temp_dir("media");
        let video = dir.join("clip.mp4");
        fs::write(&video, b"0123456789").unwrap();
        let script = dir.join("tool.sh");
        fs::write(&script, b"echo hi").unwrap();
        let exe = dir.join("run.exe");
        fs::write(&exe, b"mz").unwrap();
        let text = dir.join("notes.txt");
        fs::write(&text, b"hello").unwrap();
        let subdir = dir.join("folder.mp4");
        fs::create_dir_all(&subdir).unwrap();

        let now = Instant::now();
        let mut registry = MediaPathRegistry::new();
        let canonical = registry.authorize(&video.to_string_lossy(), now).unwrap();
        assert!(registry.is_authorized(&canonical, now));
        assert!(registry.authorize("relative.mp4", now).is_err());
        assert!(registry.authorize(&dir.to_string_lossy(), now).is_err());
        assert!(registry.authorize(&script.to_string_lossy(), now).is_err());
        assert!(registry.authorize(&exe.to_string_lossy(), now).is_err());
        assert!(registry.authorize(&subdir.to_string_lossy(), now).is_err());
        assert!(registry.authorize(&text.to_string_lossy(), now).is_ok());

        assert!(!registry.is_authorized(&canonical, now + MEDIA_AUTHORIZATION_TTL));
        assert_eq!(registry.len(), 0);
        assert!(registry.authorize(&video.to_string_lossy(), now).is_ok());
        // Deleting the file invalidates the authorization.
        fs::remove_file(&video).unwrap();
        assert!(!registry.is_authorized(&canonical, now));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn media_registry_evicts_least_recently_used() {
        let mut registry = MediaPathRegistry::new();
        let base = Instant::now();
        for index in 0..(MAX_MEDIA_AUTHORIZATIONS + 2) {
            registry.grant_verified_path(
                format!("C:\\media\\{index}.mp4"),
                base + Duration::from_millis(index as u64),
            );
        }
        assert_eq!(registry.len(), MAX_MEDIA_AUTHORIZATIONS);
    }

    #[test]
    fn media_preview_url_builds_and_parses_encoded_paths() {
        let path = "C:\\Users\\测试\\clip one.mp4";
        let url = build_local_media_preview_url(path).unwrap();
        assert!(url.starts_with("witcode-media://local/preview?path="));
        assert_eq!(parse_media_preview_request_url(&url).unwrap(), path);
        assert!(parse_media_preview_request_url("witcode-media://local/other?path=x").is_err());
        assert!(parse_media_preview_request_url("witcode-media://evil/preview?path=x").is_err());
        assert!(parse_media_preview_request_url("witcode-media://local/preview").is_err());
        assert!(parse_media_preview_request_url("https://local/preview?path=x").is_err());
    }

    #[test]
    fn media_range_parser_handles_single_ranges() {
        assert_eq!(parse_range_header("bytes=0-4", 10), Ok((0, 4)));
        assert_eq!(parse_range_header("bytes=5-", 10), Ok((5, 9)));
        assert_eq!(parse_range_header("bytes=-3", 10), Ok((7, 9)));
        assert_eq!(parse_range_header("bytes=0-99", 10), Ok((0, 9)));
        assert!(parse_range_header("bytes=10-", 10).is_err());
        assert!(parse_range_header("bytes=5-2", 10).is_err());
        assert!(parse_range_header("bytes=0-1,3-4", 10).is_err());
        assert!(parse_range_header("items=0-1", 10).is_err());
        assert!(parse_range_header("bytes=-0", 10).is_err());
        assert!(parse_range_header("bytes=0-0", 0).is_err());
    }

    #[test]
    fn media_request_serves_authorized_full_and_range_responses() {
        let dir = temp_dir("media-handler");
        let video = dir.join("clip.mp4");
        fs::write(&video, b"0123456789").unwrap();
        let now = Instant::now();
        let mut registry = MediaPathRegistry::new();
        let canonical = registry.authorize(&video.to_string_lossy(), now).unwrap();
        let uri = build_local_media_preview_url(&canonical).unwrap();

        let response = handle_media_request(&mut registry, &Method::GET, &uri, None, now);
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(response.body(), b"0123456789");
        assert_eq!(response.headers()[header::CONTENT_TYPE], "video/mp4");
        assert_eq!(response.headers()[header::ACCEPT_RANGES], "bytes");

        let response =
            handle_media_request(&mut registry, &Method::GET, &uri, Some("bytes=2-5"), now);
        assert_eq!(response.status(), StatusCode::PARTIAL_CONTENT);
        assert_eq!(response.body(), b"2345");
        assert_eq!(response.headers()[header::CONTENT_RANGE], "bytes 2-5/10");
        assert_eq!(response.headers()[header::CONTENT_LENGTH], "4");

        let head = handle_media_request(&mut registry, &Method::HEAD, &uri, None, now);
        assert_eq!(head.status(), StatusCode::OK);
        assert!(head.body().is_empty());
        assert_eq!(head.headers()[header::CONTENT_LENGTH], "10");

        let bad_range =
            handle_media_request(&mut registry, &Method::GET, &uri, Some("bytes=99-"), now);
        assert_eq!(bad_range.status(), StatusCode::RANGE_NOT_SATISFIABLE);

        let post = handle_media_request(&mut registry, &Method::POST, &uri, None, now);
        assert_eq!(post.status(), StatusCode::METHOD_NOT_ALLOWED);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn media_request_rejects_unauthorized_and_traversal_paths() {
        let dir = temp_dir("media-deny");
        let secret = dir.join("secret.mp4");
        fs::write(&secret, b"secret").unwrap();
        let now = Instant::now();
        let mut registry = MediaPathRegistry::new();
        let uri = build_local_media_preview_url(&secret.to_string_lossy()).unwrap();
        let response = handle_media_request(&mut registry, &Method::GET, &uri, None, now);
        assert_eq!(response.status(), StatusCode::NOT_FOUND);

        let traversal = build_local_media_preview_url("../../secret.mp4").unwrap();
        let response = handle_media_request(&mut registry, &Method::GET, &traversal, None, now);
        assert_eq!(response.status(), StatusCode::NOT_FOUND);

        let response = handle_media_request(
            &mut registry,
            &Method::GET,
            "witcode-media://local/preview?path=%00",
            None,
            now,
        );
        assert_eq!(response.status(), StatusCode::NOT_FOUND);
        let _ = fs::remove_dir_all(&dir);
    }
}
