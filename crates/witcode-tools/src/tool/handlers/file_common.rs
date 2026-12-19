//! Shared helpers for Read/Write/Edit handlers (real filesystem access).

use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use chrono::Utc;

use crate::error::{CoreError, CoreErrorType, ToolError, ToolHandlerFailure};
use crate::paths::assert_no_symlink_between;
use crate::permission::preapproved::is_workflow_draft_path;
use crate::tool::edit_matchers::{levenshtein_distance, normalize_line_endings};
use crate::tool::read_state::{
    detect_line_endings, find_latest_read_file_state, normalize_read_file_state_mtime_ms,
    read_file_state_content_matches, requested_path_field, set_read_file_state_entry,
    ReadFileStateEntry, ReadFileStateMap,
};

#[derive(Debug, Clone)]
pub struct FileSnapshot {
    pub content: String,
    pub mtime_ms: u64,
    pub size_bytes: u64,
    pub revision_id: String,
    pub line_endings: &'static str,
}

pub fn metadata_mtime_ms(meta: &fs::Metadata) -> u64 {
    meta.modified()
        .ok()
        .and_then(|time| time.duration_since(UNIX_EPOCH).ok())
        .map(|duration| duration.as_millis() as u64)
        .unwrap_or(0)
}

pub fn revision_id_for(mtime_ms: u64, size_bytes: u64) -> String {
    format!("mtime:{mtime_ms}:size:{size_bytes}")
}

pub fn normalize_lf(content: &str) -> String {
    normalize_line_endings(content)
}

pub fn apply_line_endings(content: &str, endings: &str) -> String {
    let lf = normalize_line_endings(content);
    if endings == "CRLF" {
        lf.replace('\n', "\r\n")
    } else {
        lf
    }
}

/// Read an existing UTF-8 text file snapshot.
/// Returns `Ok(None)` when the path does not exist.
pub fn read_existing_text(path: &Path) -> Result<Option<FileSnapshot>, ToolError> {
    let meta = match fs::metadata(path) {
        Ok(meta) => meta,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => {
            return Err(ToolError::Core(CoreError::tool_execution(format!(
                "Failed to stat {}: {error}",
                path.display()
            ))))
        }
    };
    if meta.is_dir() {
        return Err(ToolError::Core(
            CoreError::tool_execution(format!(
                "Cannot read directory as text file: {}",
                path.display()
            ))
            .code("is_directory"),
        ));
    }
    if !meta.is_file() {
        return Err(ToolError::Core(
            CoreError::tool_execution(format!(
                "Cannot read non-file path as text: {}",
                path.display()
            ))
            .code("not_file"),
        ));
    }
    let bytes = fs::read(path).map_err(|error| {
        ToolError::Core(CoreError::tool_execution(format!(
            "Failed to read {}: {error}",
            path.display()
        )))
    })?;
    let content = decode_utf8_text(&bytes).ok_or_else(|| {
        ToolError::Core(
            CoreError::tool_execution("Unsupported or binary text encoding")
                .code("unsupported_encoding"),
        )
    })?;
    let mtime_ms = metadata_mtime_ms(&meta);
    let size_bytes = meta.len();
    let line_endings = detect_line_endings(&content);
    Ok(Some(FileSnapshot {
        content: normalize_lf(&content),
        mtime_ms,
        size_bytes,
        revision_id: revision_id_for(mtime_ms, size_bytes),
        line_endings,
    }))
}

/// Strict UTF-8 decode (rejects NUL-containing binary payloads).
pub fn decode_utf8_text(bytes: &[u8]) -> Option<String> {
    if bytes.contains(&0) {
        return None;
    }
    String::from_utf8(bytes.to_vec()).ok()
}

pub fn format_file_size(bytes: u64) -> String {
    if bytes < 1024 {
        return format!("{bytes}B");
    }
    if bytes < 1024 * 1024 {
        let value = bytes as f64 / 1024.0;
        return format_unit(value, "KB");
    }
    let value = bytes as f64 / (1024.0 * 1024.0);
    format_unit(value, "MB")
}

fn format_unit(value: f64, unit: &str) -> String {
    if (value.fract()).abs() < f64::EPSILON {
        format!("{value:.0}{unit}")
    } else {
        let text = format!("{value:.1}");
        format!("{}{unit}", text.trim_end_matches(".0"))
    }
}

pub fn handler_failure(error_code: i64, message: impl Into<String>) -> ToolError {
    ToolError::HandlerFailure(ToolHandlerFailure::new(error_code, message))
}

pub fn is_strict_full_read(entry: &ReadFileStateEntry) -> bool {
    if entry.is_partial_view {
        return false;
    }
    entry.offset.unwrap_or(1) <= 1 && entry.limit.is_none()
}

/// Whether the recorded read state is stale relative to current file contents.
pub fn read_state_changed(
    last_read: &ReadFileStateEntry,
    content: &str,
    mtime_ms: u64,
    size_bytes: u64,
    revision_id: &str,
) -> bool {
    let Some(last_mtime) = last_read.mtime_ms else {
        if last_read.size_bytes.is_some_and(|size| size != size_bytes) {
            return true;
        }
        return last_read
            .revision_id
            .as_deref()
            .is_some_and(|id| id != revision_id);
    };
    let normalized_current = normalize_read_file_state_mtime_ms(Some(mtime_ms as f64));
    let normalized_last = normalize_read_file_state_mtime_ms(Some(last_mtime as f64));
    let mtime_advanced = match (normalized_current, normalized_last) {
        (Some(current), Some(last)) => current > last,
        _ => false,
    };
    if mtime_advanced || last_read.size_bytes != Some(size_bytes) {
        return true;
    }
    if is_strict_full_read(last_read) && read_file_state_content_matches(last_read, content) {
        return false;
    }
    // Same mtime and size but content differs for a full read means stale.
    is_strict_full_read(last_read)
}

/// Shared writable/editable read-state validation.
#[allow(clippy::too_many_arguments)]
pub fn validate_read_state_for_write(
    state: &ReadFileStateMap,
    file_path: &str,
    content: &str,
    mtime_ms: u64,
    size_bytes: u64,
    revision_id: &str,
    error_not_read: i64,
    error_stale: i64,
    message_not_read: &str,
    message_stale: &str,
) -> Option<ToolHandlerFailure> {
    let Some(last_read) = find_latest_read_file_state(state, file_path) else {
        return Some(ToolHandlerFailure::new(error_not_read, message_not_read));
    };
    if last_read.is_partial_view {
        return Some(ToolHandlerFailure::new(error_not_read, message_not_read));
    }
    if !read_state_changed(last_read, content, mtime_ms, size_bytes, revision_id) {
        return None;
    }
    if is_strict_full_read(last_read) && read_file_state_content_matches(last_read, content) {
        return None;
    }
    Some(ToolHandlerFailure::new(error_stale, message_stale))
}

pub fn record_post_write_state(
    state: &mut ReadFileStateMap,
    resolved_path: &str,
    requested_path: &str,
    content: &str,
    source_tool: &str,
    meta: &fs::Metadata,
) {
    let mtime_ms = metadata_mtime_ms(meta);
    let size_bytes = meta.len();
    let entry = ReadFileStateEntry {
        path: resolved_path.to_string(),
        requested_path: requested_path_field(Some(requested_path), resolved_path),
        content: Some(content.to_string()),
        content_sha256: None,
        offset: None,
        limit: None,
        is_partial_view: false,
        read_at: Utc::now(),
        source_tool: Some(source_tool.to_string()),
        revision_id: Some(revision_id_for(mtime_ms, size_bytes)),
        mtime_ms: Some(mtime_ms),
        size_bytes: Some(size_bytes),
    };
    set_read_file_state_entry(state, entry);
}

/// Write `content` to `path` atomically, guarding workflow draft paths against symlink escapes.
pub fn write_text_file_checked(
    path: &Path,
    content: &str,
    working_directory: &Path,
    create_parents: bool,
) -> Result<fs::Metadata, ToolError> {
    let resolved_str = path.to_string_lossy().to_string();
    let cwd_str = working_directory.to_string_lossy().to_string();
    let draft_guard = is_workflow_draft_path(&resolved_str, &cwd_str);
    if draft_guard {
        assert_no_symlink_between(working_directory, path)?;
    }
    let parent = path.parent().ok_or_else(|| {
        ToolError::Core(CoreError::tool_execution(format!(
            "Path has no parent directory: {}",
            path.display()
        )))
    })?;
    if create_parents {
        fs::create_dir_all(parent).map_err(|error| {
            ToolError::Core(CoreError::tool_execution(format!(
                "Failed to create parent directories for {}: {error}",
                path.display()
            )))
        })?;
    }
    if draft_guard {
        assert_no_symlink_between(working_directory, path)?;
    }
    let file_name = path
        .file_name()
        .map(|name| name.to_string_lossy().to_string())
        .unwrap_or_else(|| "file".to_string());
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let temp_path = parent.join(format!(".{file_name}.{}.{nanos}.tmp", std::process::id()));
    let write_result = (|| -> std::io::Result<()> {
        let mut file = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&temp_path)?;
        file.write_all(content.as_bytes())?;
        file.flush()?;
        drop(file);
        fs::rename(&temp_path, path)?;
        Ok(())
    })();
    if let Err(error) = write_result {
        let _ = fs::remove_file(&temp_path);
        return Err(ToolError::Core(CoreError::tool_execution(format!(
            "Failed to write {}: {error}",
            path.display()
        ))));
    }
    fs::metadata(path).map_err(|error| {
        ToolError::Core(CoreError::tool_execution(format!(
            "Failed to stat written file {}: {error}",
            path.display()
        )))
    })
}

/// Find a suggestion for a missing file (same stem first, then Levenshtein <= 3).
pub fn find_similar_filename(file_path: &Path) -> Option<String> {
    let parent = file_path.parent()?;
    let target_name = file_path.file_name()?.to_string_lossy().to_string();
    let target_stem = Path::new(&target_name)
        .file_stem()
        .map(|s| s.to_string_lossy().to_string())
        .unwrap_or_else(|| target_name.clone());
    let entries = fs::read_dir(parent).ok()?;
    let mut names: Vec<String> = entries
        .filter_map(|entry| entry.ok())
        .filter(|entry| {
            entry
                .file_type()
                .map(|ft| ft.is_file() || ft.is_symlink())
                .unwrap_or(false)
        })
        .map(|entry| entry.file_name().to_string_lossy().to_string())
        .filter(|name| name != &target_name)
        .collect();
    names.sort();
    if let Some(same_stem) = names.iter().find(|name| {
        Path::new(name.as_str())
            .file_stem()
            .map(|s| s.to_string_lossy().to_string())
            == Some(target_stem.clone())
    }) {
        return Some(same_stem.clone());
    }
    let target_chars: Vec<char> = target_name.chars().collect();
    names.into_iter().find(|name| {
        let chars: Vec<char> = name.chars().collect();
        levenshtein_distance(&chars, &target_chars) <= 3
    })
}

pub fn missing_file_message(file_path: &Path, working_directory: &Path) -> String {
    let suggestion = find_similar_filename(file_path);
    let base = format!(
        "File does not exist. Note: your current working directory is {}.",
        working_directory.display()
    );
    match suggestion {
        Some(suggestion) => format!("{base} Did you mean {suggestion}?"),
        None => base,
    }
}

pub fn path_to_string(path: &Path) -> String {
    path.to_string_lossy().to_string()
}

pub fn resolve_or_workdir(path: &Path) -> PathBuf {
    path.to_path_buf()
}

pub fn tool_execution_error(message: impl Into<String>, code: &str) -> ToolError {
    ToolError::Core(
        CoreError::new(CoreErrorType::ToolExecutionFailed, message)
            .code(code)
            .recoverable(true),
    )
}
