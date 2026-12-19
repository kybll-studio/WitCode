//! Filesystem, path-containment, JSON persistence and time helpers.

use std::fs;
use std::io;
use std::path::{Component, Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use serde_json::Value as Json;
use sha2::{Digest, Sha256};
use witcode_storage::atomic_file::{
    atomic_write_json_newline, atomic_write_private_text_file, atomic_write_text,
    backup_corrupt_file, AtomicWriteOptions,
};

/// Lexically normalizes a path (resolves `.` and `..` without touching the filesystem).
pub fn normalize_lexical(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                if !out.pop() {
                    out.push("..");
                }
            }
            other => out.push(other.as_os_str()),
        }
    }
    if out.as_os_str().is_empty() {
        out.push(".");
    }
    out
}

/// Returns true when `value` looks like an absolute user path.
pub fn is_absolute_user_path(value: &str) -> bool {
    let path = Path::new(value);
    if path.is_absolute() {
        return true;
    }
    let bytes = value.as_bytes();
    bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':'
}

/// Resolves `relative` inside `base`, rejecting absolute inputs and `..` escapes.
///
/// Both the lexical result and (for the base) canonical comparison must stay inside `base`.
pub fn resolve_inside(base: &Path, relative: &str) -> Option<PathBuf> {
    if relative.is_empty() || is_absolute_user_path(relative) {
        return None;
    }
    let rel_path = Path::new(relative);
    if rel_path
        .components()
        .any(|component| matches!(component, Component::RootDir | Component::Prefix(_)))
    {
        return None;
    }
    let normalized_base = normalize_lexical(base);
    let candidate = normalize_lexical(&normalized_base.join(rel_path));
    if !candidate.starts_with(&normalized_base) {
        return None;
    }
    Some(candidate)
}

/// Returns true when `candidate` is lexically inside `base` (or equal to it).
pub fn path_is_inside(base: &Path, candidate: &Path) -> bool {
    let normalized_base = normalize_lexical(base);
    let normalized_candidate = normalize_lexical(candidate);
    normalized_candidate.starts_with(&normalized_base)
}

/// Mirrors upstream `sanitizePluginId`: replaces characters outside `[A-Za-z0-9_.@-]` with `-`.
pub fn sanitize_plugin_id(value: &str) -> String {
    value
        .chars()
        .map(|ch| {
            if ch.is_ascii_alphanumeric() || matches!(ch, '_' | '.' | '@' | '-') {
                ch
            } else {
                '-'
            }
        })
        .collect()
}

/// Lowercase hex SHA-256 digest.
pub fn sha256_hex(data: &[u8]) -> String {
    let digest = Sha256::digest(data);
    digest.iter().map(|byte| format!("{byte:02x}")).collect()
}

/// Current UNIX time in milliseconds.
pub fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_millis() as i64)
        .unwrap_or(0)
}

/// Current UTC time in ISO-8601 (`YYYY-MM-DDTHH:MM:SS.sssZ`).
pub fn iso8601_now() -> String {
    iso8601_from_ms(now_ms())
}

/// Formats UNIX milliseconds as ISO-8601 UTC.
pub fn iso8601_from_ms(ms: i64) -> String {
    use chrono::{DateTime, SecondsFormat, Utc};
    DateTime::<Utc>::from_timestamp_millis(ms)
        .map(|dt| dt.to_rfc3339_opts(SecondsFormat::Millis, true))
        .unwrap_or_else(|| "1970-01-01T00:00:00.000Z".to_owned())
}

/// Local calendar date (`YYYY-MM-DD`) for a UNIX millisecond timestamp.
pub fn local_date_from_ms(ms: i64) -> String {
    use chrono::{Local, TimeZone};
    match Local.timestamp_millis_opt(ms).single() {
        Some(dt) => dt.format("%Y-%m-%d").to_string(),
        None => "1970-01-01".to_owned(),
    }
}

fn atomic_options() -> AtomicWriteOptions {
    AtomicWriteOptions {
        use_file_lock: false,
        ..AtomicWriteOptions::default()
    }
}

/// Atomically writes pretty JSON with a trailing newline.
pub fn write_json_atomic(path: &Path, value: &Json) -> Result<(), String> {
    atomic_write_json_newline(path, value, &atomic_options()).map_err(|error| error.to_string())
}

/// Atomically writes text.
pub fn write_text_atomic(path: &Path, content: &str) -> Result<(), String> {
    atomic_write_text(path, content, &atomic_options()).map_err(|error| error.to_string())
}

/// Atomically writes a private (0600) JSON file.
pub fn write_private_json_atomic(path: &Path, value: &Json) -> Result<(), String> {
    let mut content = serde_json::to_string_pretty(value).map_err(|error| error.to_string())?;
    content.push('\n');
    atomic_write_private_text_file(path, &content).map_err(|error| error.to_string())
}

/// Reads a JSON file. Returns `Ok(None)` when the file does not exist.
pub fn read_json_file(path: &Path) -> Result<Option<Json>, String> {
    match fs::read_to_string(path) {
        Ok(text) => serde_json::from_str(&text)
            .map(Some)
            .map_err(|error| format!("Invalid JSON in {}: {error}", path.display())),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(format!("Failed to read {}: {error}", path.display())),
    }
}

/// Reads a JSON file, backing it up and returning `None` when the content is corrupt.
pub fn read_json_file_backup_corrupt(path: &Path) -> Option<Json> {
    match fs::read_to_string(path) {
        Ok(text) => match serde_json::from_str::<Json>(&text) {
            Ok(value) => Some(value),
            Err(_) => {
                let _ = backup_corrupt_file(path);
                None
            }
        },
        Err(_) => None,
    }
}

/// Reads a JSON object file; missing or non-object content yields an empty map.
pub fn read_json_object(path: &Path) -> Result<serde_json::Map<String, Json>, String> {
    match read_json_file(path)? {
        None | Some(Json::Null) => Ok(serde_json::Map::new()),
        Some(Json::Object(map)) => Ok(map),
        Some(_) => Err(format!("Expected a JSON object in {}", path.display())),
    }
}

/// Recursively copies a directory tree, refusing symbolic links (escape guard) and skipping
/// common VCS metadata directories.
pub fn copy_dir_recursive(src: &Path, dst: &Path) -> Result<(), String> {
    let metadata = fs::symlink_metadata(src)
        .map_err(|error| format!("Failed to inspect {}: {error}", src.display()))?;
    if metadata.file_type().is_symlink() {
        return Err(format!("Refusing to copy symbolic link: {}", src.display()));
    }
    if !metadata.is_dir() {
        return Err(format!("Not a directory: {}", src.display()));
    }
    fs::create_dir_all(dst)
        .map_err(|error| format!("Failed to create {}: {error}", dst.display()))?;
    let entries =
        fs::read_dir(src).map_err(|error| format!("Failed to read {}: {error}", src.display()))?;
    for entry in entries {
        let entry = entry.map_err(|error| format!("Failed to read {}: {error}", src.display()))?;
        let name = entry.file_name();
        let name_str = name.to_string_lossy();
        if name_str == ".git" {
            continue;
        }
        let from = entry.path();
        let to = dst.join(&name);
        let file_type = entry
            .file_type()
            .map_err(|error| format!("Failed to inspect {}: {error}", from.display()))?;
        if file_type.is_symlink() {
            return Err(format!(
                "Refusing to copy symbolic link: {}",
                from.display()
            ));
        }
        if file_type.is_dir() {
            copy_dir_recursive(&from, &to)?;
        } else if file_type.is_file() {
            fs::copy(&from, &to)
                .map_err(|error| format!("Failed to copy {}: {error}", from.display()))?;
        }
    }
    Ok(())
}

/// Removes a directory tree if present.
pub fn remove_dir_if_exists(path: &Path) -> Result<(), String> {
    match fs::remove_dir_all(path) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(format!("Failed to remove {}: {error}", path.display())),
    }
}

/// Removes a file if present.
pub fn remove_file_if_exists(path: &Path) -> Result<(), String> {
    match fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(format!("Failed to remove {}: {error}", path.display())),
    }
}

/// Returns true when `path` exists and is a directory.
pub fn is_dir(path: &Path) -> bool {
    path.is_dir()
}

/// Returns true when `path` exists and is a file.
pub fn is_file(path: &Path) -> bool {
    path.is_file()
}

/// Extracts a minimal frontmatter `name` / `description` pair from a Markdown file.
pub fn parse_markdown_frontmatter(text: &str) -> (Option<String>, Option<String>) {
    let mut name = None;
    let mut description = None;
    let Some(rest) = text.strip_prefix("---") else {
        return (name, description);
    };
    let rest = rest
        .strip_prefix('\n')
        .or_else(|| rest.strip_prefix("\r\n"));
    let Some(rest) = rest else {
        return (name, description);
    };
    let mut lines = rest.lines();
    for line in &mut lines {
        let trimmed = line.trim();
        if trimmed == "---" || trimmed == "..." {
            break;
        }
        if let Some(value) = trimmed.strip_prefix("name:") {
            let value = value.trim().trim_matches('"').trim_matches('\'').trim();
            if !value.is_empty() {
                name = Some(value.to_owned());
            }
        } else if let Some(value) = trimmed.strip_prefix("description:") {
            let value = value.trim().trim_matches('"').trim_matches('\'').trim();
            if !value.is_empty() {
                description = Some(value.to_owned());
            }
        }
    }
    (name, description)
}
