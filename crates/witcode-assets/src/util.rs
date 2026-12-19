//! Shared wire argument parsing, JSON/path helpers and filesystem utilities.

use std::cmp::Ordering;
use std::path::{Component, Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::Serialize;
use serde_json::{Map, Value as Json};
use sha2::{Digest, Sha256};
use witcode_rpc::Value;
use witcode_storage::atomic_file::{
    atomic_write_text, update_json_object_file, AtomicWriteOptions,
};

use crate::error::{from_storage, invalid_params, missing_arg, plain_error, AssetResult};

/// Returns the positional arguments carried by an RPC `call` argument value.
pub fn args_from_value(arg: &Value) -> Vec<&Value> {
    match arg {
        Value::Array(items) => items.iter().collect(),
        Value::Undefined | Value::Null => Vec::new(),
        other => vec![other],
    }
}

pub fn optional_arg<'a>(args: &[&'a Value], index: usize) -> Option<&'a Value> {
    match args.get(index) {
        None | Some(Value::Undefined) => None,
        Some(value) => Some(value),
    }
}

pub fn required_arg<'a>(args: &[&'a Value], index: usize, name: &str) -> AssetResult<&'a Value> {
    optional_arg(args, index).ok_or_else(|| missing_arg(name))
}

/// Converts a wire `Value` into a `serde_json::Value`.
pub fn value_to_json(value: &Value) -> Json {
    match value {
        Value::Undefined | Value::Null => Json::Null,
        Value::Bool(inner) => Json::Bool(*inner),
        Value::Int(inner) => Json::Number((*inner).into()),
        Value::Float(inner) => serde_json::Number::from_f64(*inner)
            .map(Json::Number)
            .unwrap_or(Json::Null),
        Value::String(inner) => Json::String(inner.clone()),
        Value::Buffer(bytes) | Value::VSBuffer(bytes) => Json::Array(
            bytes
                .iter()
                .map(|byte| Json::Number((*byte).into()))
                .collect(),
        ),
        Value::Array(items) => Json::Array(items.iter().map(value_to_json).collect()),
        Value::Object(entries) => {
            let mut map = Map::new();
            for (key, entry) in entries {
                map.insert(key.clone(), value_to_json(entry));
            }
            Json::Object(map)
        }
    }
}

/// Converts a `serde_json::Value` into a wire `Value`.
pub fn json_to_value(value: Json) -> Value {
    Value::from(value)
}

/// Serializes a service result into a wire `Value`.
pub fn to_wire<T: Serialize>(value: &T) -> AssetResult<Value> {
    let json = serde_json::to_value(value)
        .map_err(|error| plain_error(format!("Unable to serialize result: {error}")))?;
    Ok(json_to_value(json))
}

pub fn void_result() -> Value {
    Value::Undefined
}

/// Upstream `ProxyChannel` error for an unknown method.
pub fn method_not_found(command: &str) -> witcode_rpc::Error {
    plain_error(format!("Method not found: {command}"))
}

/// Upstream `ProxyChannel` error for an unknown event.
pub fn event_not_found(event: &str) -> witcode_rpc::Error {
    plain_error(format!("Event not found: {event}"))
}

/// Requires an argument to be a string.
pub fn string_arg(value: &Value, name: &str) -> AssetResult<String> {
    match value {
        Value::String(text) => Ok(text.clone()),
        other => Err(plain_error(format!(
            "{name} must be a string (got {})",
            json_type_name(&value_to_json(other))
        ))),
    }
}

/// Requires an argument to be a boolean.
pub fn bool_arg(value: &Value, name: &str) -> AssetResult<bool> {
    match value {
        Value::Bool(flag) => Ok(*flag),
        other => Err(plain_error(format!(
            "{name} must be a boolean (got {})",
            json_type_name(&value_to_json(other))
        ))),
    }
}

/// Requires a positional argument to be a JSON object.
pub fn object_arg<'a>(args: &[&'a Value], index: usize, name: &str) -> AssetResult<&'a Value> {
    let value = required_arg(args, index, name)?;
    if matches!(value, Value::Object(_)) {
        Ok(value)
    } else {
        Err(invalid_params(name, "expected an object argument"))
    }
}

pub fn json_type_name(value: &Json) -> &'static str {
    match value {
        Json::Null => "null",
        Json::Bool(_) => "boolean",
        Json::Number(_) => "number",
        Json::String(_) => "string",
        Json::Array(_) => "array",
        Json::Object(_) => "object",
    }
}

/// Requires a field on a JSON object to be a string.
pub fn require_string_field(object: &Json, key: &str, method: &str) -> AssetResult<String> {
    match object.get(key) {
        Some(Json::String(text)) => Ok(text.clone()),
        Some(_) => Err(invalid_params(
            method,
            format!("field '{key}' must be a string"),
        )),
        None => Err(invalid_params(
            method,
            format!("missing required field '{key}'"),
        )),
    }
}

pub fn optional_string_field(
    object: &Json,
    key: &str,
    method: &str,
) -> AssetResult<Option<String>> {
    match object.get(key) {
        None | Some(Json::Null) => Ok(None),
        Some(Json::String(text)) => Ok(Some(text.clone())),
        Some(_) => Err(invalid_params(
            method,
            format!("field '{key}' must be a string"),
        )),
    }
}

pub fn optional_bool_field(object: &Json, key: &str, method: &str) -> AssetResult<Option<bool>> {
    match object.get(key) {
        None | Some(Json::Null) => Ok(None),
        Some(Json::Bool(flag)) => Ok(Some(*flag)),
        Some(_) => Err(invalid_params(
            method,
            format!("field '{key}' must be a boolean"),
        )),
    }
}

// ── Paths ───────────────────────────────────────────────────────────────────

/// Default user home directory mirroring upstream `resolveUserHomeDir`.
pub fn default_home_dir() -> PathBuf {
    if let Some(home) = std::env::var_os("HOME") {
        let text = home.to_string_lossy();
        if !text.trim().is_empty() {
            return PathBuf::from(text.trim());
        }
    }
    if let Some(home) = std::env::var_os("USERPROFILE") {
        let text = home.to_string_lossy();
        if !text.trim().is_empty() {
            return PathBuf::from(text.trim());
        }
    }
    witcode_storage::paths::system_home_dir().unwrap_or_else(|_| PathBuf::from("."))
}

/// Lexically normalizes a path (`resolve`-like) without touching the filesystem.
pub fn normalize_lexical(path: &Path) -> PathBuf {
    let mut normalized = PathBuf::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                if !normalized.pop() {
                    normalized.push("..");
                }
            }
            other => normalized.push(other.as_os_str()),
        }
    }
    if normalized.as_os_str().is_empty() {
        PathBuf::from(".")
    } else {
        normalized
    }
}

pub fn resolve_path(path: impl AsRef<Path>) -> PathBuf {
    let path = path.as_ref();
    if path.is_absolute() {
        normalize_lexical(path)
    } else {
        let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
        normalize_lexical(&cwd.join(path))
    }
}

/// Resolves a path against `base` when relative and normalizes lexically.
pub fn resolve_against(base: &Path, path: impl AsRef<Path>) -> PathBuf {
    let path = path.as_ref();
    if path.is_absolute() {
        normalize_lexical(path)
    } else {
        normalize_lexical(&base.join(path))
    }
}

/// Returns true when `path` has a `..` component.
pub fn has_parent_dir(path: &Path) -> bool {
    path.components()
        .any(|component| matches!(component, Component::ParentDir))
}

/// Lexical containment check (path is equal to or inside root).
pub fn path_is_inside(root: &Path, path: &Path) -> bool {
    let root = normalize_lexical(root);
    let path = normalize_lexical(path);
    let root_text = platform_comparable(&root);
    let path_text = platform_comparable(&path);
    if path_text == root_text {
        return true;
    }
    let prefix = if root_text.ends_with(std::path::MAIN_SEPARATOR) {
        root_text
    } else {
        format!("{root_text}{}", std::path::MAIN_SEPARATOR)
    };
    path_text.starts_with(&prefix)
}

fn platform_comparable(path: &Path) -> String {
    let text = path.to_string_lossy().to_string();
    if cfg!(windows) {
        text.replace('/', "\\").to_ascii_lowercase()
    } else {
        text
    }
}

/// Joins a user supplied relative path under `root`, rejecting traversal.
pub fn safe_relative_join(root: &Path, relative: &str, method: &str) -> AssetResult<PathBuf> {
    if relative.is_empty() {
        return Err(invalid_params(method, "path must not be empty"));
    }
    if relative.contains('\\') || relative.starts_with('/') {
        return Err(invalid_params(method, "path escapes target directory"));
    }
    let candidate = Path::new(relative);
    if candidate.is_absolute() || has_parent_dir(candidate) {
        return Err(invalid_params(method, "path escapes target directory"));
    }
    let mut result = root.to_path_buf();
    let mut saw_segment = false;
    for component in candidate.components() {
        match component {
            Component::Normal(part) => {
                result.push(part);
                saw_segment = true;
            }
            Component::CurDir => {}
            _ => return Err(invalid_params(method, "path escapes target directory")),
        }
    }
    if !saw_segment || !path_is_inside(root, &result) {
        return Err(invalid_params(method, "path escapes target directory"));
    }
    Ok(result)
}

/// Rejects absolute paths, parent traversal and other escapes for a file path
/// supplied by the renderer (e.g. `filePath` on delete/update methods).
pub fn validate_absolute_file_path(path: &str, method: &str) -> AssetResult<PathBuf> {
    if path.trim().is_empty() {
        return Err(invalid_params(method, "filePath must not be empty"));
    }
    let candidate = Path::new(path);
    if !candidate.is_absolute() || has_parent_dir(candidate) {
        return Err(invalid_params(method, "filePath escapes allowed directory"));
    }
    Ok(normalize_lexical(candidate))
}

pub fn path_to_string(path: &Path) -> String {
    path.to_string_lossy().into_owned()
}

/// Converts a canonicalized path to Node `fs.realpath`-like output by
/// stripping the Windows extended-length (`\\?\`) prefix for drive/UNC paths.
pub fn simplify_canonical_path(path: PathBuf) -> PathBuf {
    #[cfg(windows)]
    {
        let text = path.to_string_lossy();
        if let Some(rest) = text.strip_prefix("\\\\?\\UNC\\") {
            return PathBuf::from(format!("\\\\{rest}"));
        }
        if let Some(rest) = text.strip_prefix("\\\\?\\") {
            let bytes = rest.as_bytes();
            if bytes.len() >= 3 && bytes[1] == b':' && (bytes[2] == b'\\' || bytes[2] == b'/') {
                return PathBuf::from(rest);
            }
        }
        path
    }
    #[cfg(not(windows))]
    {
        path
    }
}

/// `std::fs::canonicalize` normalized to Node-like `realpath` strings.
pub fn canonicalize_path(path: &Path) -> std::io::Result<PathBuf> {
    std::fs::canonicalize(path).map(simplify_canonical_path)
}

/// JS `String.prototype.localeCompare` approximation (case-insensitive first).
pub fn locale_compare(left: &str, right: &str) -> Ordering {
    let l = left.to_lowercase();
    let r = right.to_lowercase();
    l.cmp(&r).then_with(|| left.cmp(right))
}

// ── Filesystem / JSON helpers ───────────────────────────────────────────────

pub fn path_exists(path: &Path) -> bool {
    std::fs::symlink_metadata(path).is_ok()
}

/// Reads a JSON value; any error (missing, invalid) yields `None`.
pub fn read_json_lossy(path: &Path) -> Option<Json> {
    let raw = std::fs::read_to_string(path).ok()?;
    serde_json::from_str(&raw).ok()
}

/// Reads a JSON object; any error or non-object yields `None`.
pub fn read_json_object_lossy(path: &Path) -> Option<Map<String, Json>> {
    match read_json_lossy(path)? {
        Json::Object(map) => Some(map),
        _ => None,
    }
}

/// Atomically writes pretty JSON with a trailing newline.
pub fn write_json_atomic(path: &Path, value: &Json) -> AssetResult<()> {
    let mut content = serde_json::to_string_pretty(value)
        .map_err(|error| plain_error(format!("Unable to serialize JSON: {error}")))?;
    content.push('\n');
    write_text_atomic(path, &content)
}

pub fn write_text_atomic(path: &Path, content: &str) -> AssetResult<()> {
    atomic_write_text(path, content, &AtomicWriteOptions::default()).map_err(from_storage)
}

/// Read → update → atomic replace with trailing newline (upstream
/// `updateJsonObjectFile`). Missing files start from `{}`; corrupt files error.
pub fn update_json_object_file_with<F>(path: &Path, update: F) -> AssetResult<()>
where
    F: FnOnce(Map<String, Json>) -> Map<String, Json>,
{
    update_json_object_file(path, update).map_err(from_storage)
}

/// Reads a JSON object for display-only callers; missing/corrupt/non-object -> empty.
pub fn read_user_config_lossy(path: &Path) -> Map<String, Json> {
    read_json_object_lossy(path).unwrap_or_default()
}

pub fn ensure_dir(path: &Path) -> AssetResult<()> {
    std::fs::create_dir_all(path).map_err(|error| crate::error::from_io(error, "mkdir", path))
}

pub fn remove_file_if_exists(path: &Path) -> AssetResult<()> {
    match std::fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(crate::error::from_io(error, "unlink", path)),
    }
}

pub fn remove_dir_all_if_exists(path: &Path) -> AssetResult<()> {
    match std::fs::remove_dir_all(path) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(crate::error::from_io(error, "rm", path)),
    }
}

/// Returns true when `path` is an existing regular file or directory (follows symlinks).
pub fn exists_following(path: &Path) -> bool {
    std::fs::metadata(path).is_ok()
}

/// Current time as JS `Date.now()` milliseconds.
pub fn now_millis() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs_f64()
        * 1000.0
}

/// Current UTC time as an ISO 8601 / RFC 3339 string with milliseconds.
pub fn now_iso8601() -> String {
    chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
}

/// SHA-256 hex digest of raw bytes.
pub fn sha256_hex(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    let mut out = String::with_capacity(digest.len() * 2);
    for byte in digest {
        use std::fmt::Write as _;
        let _ = write!(out, "{byte:02x}");
    }
    out
}

/// Stable 12-char hash used in skill ids.
pub fn hash_stable_id_part(value: &str) -> String {
    sha256_hex(value.as_bytes())[..12].to_owned()
}

/// Replaces a leading `~/` with the configured home directory.
pub fn expand_home_path(home: &Path, value: &str) -> PathBuf {
    if let Some(rest) = value.strip_prefix("~/") {
        home.join(rest)
    } else if value == "~" {
        home.to_path_buf()
    } else {
        PathBuf::from(value)
    }
}

/// Upstream `resolveConfigPath`: expand `~/`, then resolve relative against cwd.
pub fn resolve_config_path(home: &Path, value: &str) -> PathBuf {
    let expanded = expand_home_path(home, value);
    if expanded.is_absolute() {
        normalize_lexical(&expanded)
    } else {
        resolve_path(expanded)
    }
}

/// Checks whether `name` looks like a slug accepted by plugin manifests.
pub fn is_valid_plugin_name(name: &str) -> bool {
    let mut chars = name.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    if !(first.is_ascii_lowercase() || first.is_ascii_digit()) {
        return false;
    }
    if name.len() > 128 {
        return false;
    }
    chars.all(|ch| ch.is_ascii_lowercase() || ch.is_ascii_digit() || matches!(ch, '.' | '_' | '-'))
}

/// Official plugins enabled by default (mirrors `DEFAULT_ENABLED_OFFICIAL_PLUGIN_IDS`).
pub const DEFAULT_ENABLED_OFFICIAL_PLUGIN_IDS: &[&str] = &[
    "browser-use@zcode-plugins-official",
    "image-search@zcode-plugins-official",
    "documents@zcode-plugins-official",
    "pdf@zcode-plugins-official",
    "presentations@zcode-plugins-official",
    "spreadsheets@zcode-plugins-official",
    "node-repl-host@zcode-plugins-official",
    "skill-creator@zcode-plugins-official",
    "plugin-creator@zcode-plugins-official",
    "zcode-guide@zcode-plugins-official",
    "zcode-site@zcode-plugins-official",
];

pub fn is_default_enabled_official_plugin(id: &str) -> bool {
    DEFAULT_ENABLED_OFFICIAL_PLUGIN_IDS.contains(&id)
}

pub const WITCODE_OFFICIAL_PLUGIN_MARKETPLACE_ID: &str = "zcode-plugins-official";
pub const WITCODE_INLINE_PLUGIN_MARKETPLACE: &str = "inline";
pub const PLUGIN_MANIFEST_PATHS: [&str; 4] = [
    ".witcode-plugin/plugin.json",
    ".claude-plugin/plugin.json",
    ".codex-plugin/plugin.json",
    ".zcode-plugin/plugin.json",
];

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn path_escape_checks() {
        let root = Path::new("C:/tmp/root");
        assert!(safe_relative_join(root, "a/b.md", "test").is_ok());
        assert!(safe_relative_join(root, "../escape.md", "test").is_err());
        assert!(safe_relative_join(root, "/abs.md", "test").is_err());
        assert!(safe_relative_join(root, "a\\b.md", "test").is_err());
        assert!(validate_absolute_file_path("../../etc/passwd", "test").is_err());
        assert!(validate_absolute_file_path("relative.md", "test").is_err());
    }

    #[test]
    fn lexical_normalization() {
        assert_eq!(
            normalize_lexical(Path::new("/a/b/../c/./d")),
            PathBuf::from("/a/c/d")
        );
    }
}
