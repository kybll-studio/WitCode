//! Shared wire argument parsing, JSON helpers, hashing and filesystem utilities.

use std::cmp::Ordering;
use std::path::{Component, Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::Serialize;
use serde_json::{Map, Value as Json};
use sha2::{Digest, Sha256};
use witcode_rpc::Value;
use witcode_storage::atomic_file::{
    atomic_write_private_text_file, read_json_object_file_for_update as storage_read_json_object,
};

use crate::error::{missing_arg, plain_error, SyncResult};

// ── Wire helpers ─────────────────────────────────────────────────────────────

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

pub fn required_arg<'a>(args: &[&'a Value], index: usize, name: &str) -> SyncResult<&'a Value> {
    optional_arg(args, index).ok_or_else(|| missing_arg(name))
}

/// Converts a wire `Value` into a `serde_json::Value`.
///
/// Binary values (`Buffer`/`VSBuffer`, including nested Uint8Array markers
/// restored by `witcode-rpc`) become arrays of byte numbers so they can flow
/// through the JSON-based service implementations. Use [`json_to_bytes`] to
/// recover the raw bytes.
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

/// Converts a `serde_json::Value` into a wire `Value` (no binary fields).
pub fn json_to_value(value: Json) -> Value {
    Value::from(value)
}

/// Serializes a service result into a wire `Value`.
pub fn to_wire<T: Serialize>(value: &T) -> SyncResult<Value> {
    let json = serde_json::to_value(value)
        .map_err(|error| plain_error(format!("Unable to serialize result: {error}")))?;
    Ok(json_to_value(json))
}

pub fn void_result() -> Value {
    Value::Undefined
}

/// Builds a wire object from `(key, value)` pairs preserving order.
pub fn wire_object(pairs: Vec<(&str, Value)>) -> Value {
    Value::Object(
        pairs
            .into_iter()
            .map(|(key, value)| (key.to_owned(), value))
            .collect(),
    )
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
pub fn string_arg(value: &Value, name: &str) -> SyncResult<String> {
    match value {
        Value::String(text) => Ok(text.clone()),
        other => {
            let json = value_to_json(other);
            Err(plain_error(format!(
                "{name} must be a string (got {})",
                json_type_name(&json)
            )))
        }
    }
}

/// Requires an argument to be a boolean.
pub fn bool_arg(value: &Value, name: &str) -> SyncResult<bool> {
    match value {
        Value::Bool(flag) => Ok(*flag),
        other => Err(plain_error(format!(
            "{name} must be a boolean (got {})",
            json_type_name(&value_to_json(other))
        ))),
    }
}

/// Requires a positional argument to be an object, converted to JSON.
pub fn required_object(args: &[&Value], index: usize, name: &str) -> SyncResult<Map<String, Json>> {
    let value = required_arg(args, index, name)?;
    let json = value_to_json(value);
    match json {
        Json::Object(map) => Ok(map),
        other => Err(plain_error(format!(
            "{name} must be an object (got {})",
            json_type_name(&other)
        ))),
    }
}

/// Optional positional object argument (undefined/null -> `None`).
pub fn optional_object(
    args: &[&Value],
    index: usize,
    name: &str,
) -> SyncResult<Option<Map<String, Json>>> {
    match optional_arg(args, index) {
        None => Ok(None),
        Some(Value::Null) => Ok(None),
        Some(value) => {
            let json = value_to_json(value);
            match json {
                Json::Object(map) => Ok(Some(map)),
                other => Err(plain_error(format!(
                    "{name} must be an object (got {})",
                    json_type_name(&other)
                ))),
            }
        }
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

/// Extracts raw bytes from a JSON byte array (or base64-free wire fallback).
pub fn json_to_bytes(value: &Json) -> SyncResult<Vec<u8>> {
    match value {
        Json::Array(items) => {
            let mut bytes = Vec::with_capacity(items.len());
            for item in items {
                let Some(number) = item.as_u64() else {
                    return Err(plain_error("binary field must be an array of byte values"));
                };
                if number > 255 {
                    return Err(plain_error("binary field contains a value outside 0..255"));
                }
                bytes.push(number as u8);
            }
            Ok(bytes)
        }
        Json::Null => Ok(Vec::new()),
        other => Err(plain_error(format!(
            "binary field must be a byte array (got {})",
            json_type_name(other)
        ))),
    }
}

/// Returns an optional string field from a JSON object.
pub fn json_str_field<'a>(object: &'a Map<String, Json>, key: &str) -> Option<&'a str> {
    object.get(key).and_then(Json::as_str)
}

/// Requires a string field on a JSON object.
pub fn require_json_string(
    object: &Map<String, Json>,
    key: &str,
    context: &str,
) -> SyncResult<String> {
    match object.get(key) {
        Some(Json::String(text)) => Ok(text.clone()),
        Some(other) => Err(plain_error(format!(
            "{context}.{key} must be a string (got {})",
            json_type_name(other)
        ))),
        None => Err(plain_error(format!("Missing {context}.{key}"))),
    }
}

/// Reads a required JSON object field as a string map.
pub fn json_map_field<'a>(
    object: &'a Map<String, Json>,
    key: &str,
) -> Option<&'a Map<String, Json>> {
    object.get(key).and_then(Json::as_object)
}

/// JS `String(value)` approximation used in error messages.
pub fn js_string(value: &Json) -> String {
    match value {
        Json::Null => "null".to_owned(),
        Json::Bool(flag) => flag.to_string(),
        Json::Number(number) => number.to_string(),
        Json::String(text) => text.clone(),
        Json::Array(items) => items
            .iter()
            .map(|item| match item {
                Json::Null => String::new(),
                other => js_string(other),
            })
            .collect::<Vec<_>>()
            .join(","),
        Json::Object(_) => "[object Object]".to_owned(),
    }
}

// ── JavaScript-compatible JSON/string hashing ────────────────────────────────

/// Formats a finite `f64` using ECMAScript `Number::toString` rules.
pub fn format_js_number(value: f64) -> String {
    if value.is_nan() {
        return "NaN".to_owned();
    }
    if value == 0.0 {
        return "0".to_owned();
    }
    if value.is_infinite() {
        return if value.is_sign_positive() {
            "Infinity".to_owned()
        } else {
            "-Infinity".to_owned()
        };
    }

    let negative = value.is_sign_negative();
    let fixed = format!("{}", value.abs());
    let (int_part, frac_part) = match fixed.split_once('.') {
        Some((int_part, frac_part)) => (int_part, frac_part),
        None => (fixed.as_str(), ""),
    };
    let int_trimmed = int_part.trim_start_matches('0');

    let (digits, n) = if !int_trimmed.is_empty() {
        let mut digits = String::with_capacity(int_trimmed.len() + frac_part.len());
        digits.push_str(int_trimmed);
        digits.push_str(frac_part);
        while digits.ends_with('0') {
            digits.pop();
        }
        (digits, int_trimmed.len() as i32)
    } else {
        let first = frac_part
            .find(|character| character != '0')
            .expect("non-zero finite float must contain a non-zero digit");
        let mut digits = frac_part[first..].to_owned();
        while digits.ends_with('0') {
            digits.pop();
        }
        (digits, -(first as i32))
    };

    let k = digits.len() as i32;
    let mut out = String::new();
    if negative {
        out.push('-');
    }
    if k <= n && n <= 21 {
        out.push_str(&digits);
        for _ in 0..(n - k) {
            out.push('0');
        }
    } else if 0 < n && n <= 21 {
        out.push_str(&digits[..n as usize]);
        out.push('.');
        out.push_str(&digits[n as usize..]);
    } else if -6 < n && n <= 0 {
        out.push_str("0.");
        for _ in 0..(-n) {
            out.push('0');
        }
        out.push_str(&digits);
    } else {
        let exponent = n - 1;
        out.push_str(&digits[..1]);
        if k > 1 {
            out.push('.');
            out.push_str(&digits[1..]);
        }
        out.push('e');
        if exponent >= 0 {
            out.push('+');
        } else {
            out.push('-');
        }
        out.push_str(&exponent.abs().to_string());
    }
    out
}

fn js_json_stringify_number(number: &serde_json::Number) -> String {
    if let Some(integer) = number.as_i64() {
        return integer.to_string();
    }
    if let Some(integer) = number.as_u64() {
        return integer.to_string();
    }
    number
        .as_f64()
        .map(format_js_number)
        .unwrap_or_else(|| "null".to_owned())
}

/// Compact JSON serialization matching JavaScript `JSON.stringify` for the
/// value shapes produced by `serde_json` (no `undefined`).
pub fn js_json_stringify(value: &Json) -> String {
    match value {
        Json::Null => "null".to_owned(),
        Json::Bool(flag) => flag.to_string(),
        Json::Number(number) => js_json_stringify_number(number),
        Json::String(text) => serde_json::to_string(text).unwrap_or_else(|_| "\"\"".to_owned()),
        Json::Array(items) => {
            let inner: Vec<String> = items.iter().map(js_json_stringify).collect();
            format!("[{}]", inner.join(","))
        }
        Json::Object(map) => {
            let inner: Vec<String> = map
                .iter()
                .map(|(key, entry)| {
                    format!(
                        "{}:{}",
                        serde_json::to_string(key).unwrap_or_else(|_| "\"\"".to_owned()),
                        js_json_stringify(entry)
                    )
                })
                .collect();
            format!("{{{}}}", inner.join(","))
        }
    }
}

fn utf16_cmp(left: &str, right: &str) -> Ordering {
    left.encode_utf16().cmp(right.encode_utf16())
}

/// Key-sorted JSON serialization (`stableStringify` upstream), used as the
/// canonical hash input for JSON class sync items.
pub fn stable_stringify(value: &Json) -> String {
    match value {
        Json::Array(items) => {
            let inner: Vec<String> = items.iter().map(stable_stringify).collect();
            format!("[{}]", inner.join(","))
        }
        Json::Object(map) => {
            let mut keys: Vec<&String> = map.keys().collect();
            keys.sort_by(|left, right| utf16_cmp(left, right));
            let inner: Vec<String> = keys
                .into_iter()
                .map(|key| {
                    let entry = map.get(key).unwrap_or(&Json::Null);
                    format!(
                        "{}:{}",
                        serde_json::to_string(key).unwrap_or_else(|_| "\"\"".to_owned()),
                        stable_stringify(entry)
                    )
                })
                .collect();
            format!("{{{}}}", inner.join(","))
        }
        Json::Null | Json::Bool(_) | Json::Number(_) | Json::String(_) => js_json_stringify(value),
    }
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

pub fn sha256_text(text: &str) -> String {
    sha256_hex(text.as_bytes())
}

// ── Path helpers ─────────────────────────────────────────────────────────────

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

/// Node `path.resolve(path)` equivalent (relative paths resolve against cwd).
pub fn resolve_path(path: impl AsRef<Path>) -> PathBuf {
    let path = path.as_ref();
    if path.is_absolute() {
        normalize_lexical(path)
    } else {
        let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
        normalize_lexical(&cwd.join(path))
    }
}

/// Node `path.resolve(base, path)` equivalent: resolves `path` if absolute,
/// otherwise joins it to `base` and normalizes.
pub fn resolve_against(base: &Path, path: impl AsRef<Path>) -> PathBuf {
    let path = path.as_ref();
    if path.is_absolute() {
        normalize_lexical(path)
    } else {
        normalize_lexical(&base.join(path))
    }
}

fn comparable_parts(path: &Path) -> Vec<String> {
    let resolved = resolve_path(path);
    let mut parts = Vec::new();
    for component in resolved.components() {
        match component {
            Component::Prefix(prefix) => {
                let text = prefix.as_os_str().to_string_lossy().to_string();
                parts.push(if cfg!(windows) {
                    text.to_ascii_lowercase()
                } else {
                    text
                });
            }
            Component::RootDir => parts.push("/".to_owned()),
            Component::CurDir => {}
            Component::ParentDir => {
                if parts.len() > 1 {
                    parts.pop();
                }
            }
            Component::Normal(part) => {
                let text = part.to_string_lossy().to_string();
                parts.push(if cfg!(windows) {
                    text.to_ascii_lowercase()
                } else {
                    text
                });
            }
        }
    }
    parts
}

/// True when `path` is strictly inside `root` (root itself is excluded).
pub fn is_path_within(root: &Path, path: &Path) -> bool {
    let root_parts = comparable_parts(root);
    let path_parts = comparable_parts(path);
    if path_parts.len() <= root_parts.len() {
        return false;
    }
    path_parts[..root_parts.len()] == root_parts[..]
}

/// Node `path.isAbsolute` approximation across Windows and POSIX styles.
pub fn is_absolute_any(path: &str) -> bool {
    let bytes = path.as_bytes();
    if path.starts_with('/') || path.starts_with('\\') {
        return true;
    }
    if bytes.len() >= 3
        && bytes[0].is_ascii_alphabetic()
        && bytes[1] == b':'
        && (bytes[2] == b'/' || bytes[2] == b'\\')
    {
        return true;
    }
    path.starts_with("\\\\")
}

/// Node `path.relative(root, path)` formatted with forward slashes when needed
/// by sync keys; returns an empty string when equal.
pub fn relative_path_string(root: &Path, path: &Path) -> String {
    let root_resolved = resolve_path(root);
    let path_resolved = resolve_path(path);
    if let Ok(relative) = path_resolved.strip_prefix(&root_resolved) {
        return relative.to_string_lossy().replace('\\', "/");
    }
    // Case-insensitive Windows fallback.
    let root_text = root_resolved.to_string_lossy().replace('\\', "/");
    let path_text = path_resolved.to_string_lossy().replace('\\', "/");
    if cfg!(windows) {
        let root_lower = root_text.to_ascii_lowercase();
        let path_lower = path_text.to_ascii_lowercase();
        if let Some(rest) = path_lower.strip_prefix(&root_lower) {
            let rest = rest.trim_start_matches('/');
            if rest.is_empty() {
                return String::new();
            }
            return path_text[path_text.len() - rest.len()..].to_owned();
        }
    }
    diff_path_components(&root_resolved, &path_resolved)
        .to_string_lossy()
        .replace('\\', "/")
}

fn diff_path_components(base: &Path, target: &Path) -> PathBuf {
    let base_components: Vec<Component<'_>> = base.components().collect();
    let target_components: Vec<Component<'_>> = target.components().collect();
    let mut common = 0;
    while common < base_components.len()
        && common < target_components.len()
        && base_components[common] == target_components[common]
    {
        common += 1;
    }
    let mut result = PathBuf::new();
    for _ in common..base_components.len() {
        result.push("..");
    }
    for component in &target_components[common..] {
        result.push(component.as_os_str());
    }
    result
}

pub fn path_to_string(path: &Path) -> String {
    path.to_string_lossy().into_owned()
}

/// Node `fs.realpath` simplified to strip Windows extended-length prefixes.
pub fn realpath_simplified(path: &Path) -> std::io::Result<PathBuf> {
    std::fs::canonicalize(path).map(simplify_canonical_path)
}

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

/// Node `fs.realpath` resolved (returns the input on failure like upstream callers that catch).
pub fn try_realpath(path: &Path) -> Option<PathBuf> {
    realpath_simplified(path).ok()
}

/// JS `path.posix.basename(value)`.
pub fn posix_basename(value: &str) -> String {
    let trimmed = value.trim_end_matches('/');
    match trimmed.rsplit_once('/') {
        Some((_, name)) => name.to_owned(),
        None => trimmed.to_owned(),
    }
}

/// Posix path join with lexical normalization (`.`/`..` collapsed).
pub fn posix_join(base: &str, segments: &[String]) -> String {
    let mut parts: Vec<String> = Vec::new();
    let absolute = base.starts_with('/');
    for segment in base.split('/').chain(segments.iter().map(|s| s.as_str())) {
        match segment {
            "" | "." => {}
            ".." => {
                if parts.last().is_some_and(|last| last != "..") {
                    parts.pop();
                } else if !absolute {
                    parts.push("..".to_owned());
                }
            }
            other => parts.push(other.to_owned()),
        }
    }
    let joined = parts.join("/");
    if absolute {
        format!("/{joined}")
    } else if joined.is_empty() {
        ".".to_owned()
    } else {
        joined
    }
}

/// Node `path.win32.join` approximation (`\` separators, lexical collapse).
pub fn win32_join(base: &str, segments: &[String]) -> String {
    let replaced = base.replace('/', "\\");
    let mut prefix = String::new();
    let mut rest = replaced.as_str();
    if rest.starts_with("\\\\") {
        // UNC prefix: keep leading `\\server\share` intact.
        let trimmed = &rest[2..];
        let mut split = trimmed.splitn(3, '\\');
        let server = split.next().unwrap_or("");
        let share = split.next().unwrap_or("");
        prefix = format!("\\\\{server}\\{share}");
        rest = split.next().unwrap_or("");
    } else if rest.len() >= 2 && rest.as_bytes()[1] == b':' {
        prefix = rest[..2].to_owned();
        rest = rest[2..].trim_start_matches('\\');
    }
    let mut parts: Vec<String> = Vec::new();
    for part in rest.split('\\').chain(segments.iter().map(|s| s.as_str())) {
        match part {
            "" | "." => {}
            ".." => {
                parts.pop();
            }
            other => parts.push(other.to_owned()),
        }
    }
    let joined = parts.join("\\");
    if prefix.starts_with("\\\\") {
        if joined.is_empty() {
            prefix
        } else {
            format!("{prefix}\\{joined}")
        }
    } else if !prefix.is_empty() {
        format!("{prefix}\\{joined}")
    } else {
        joined
    }
}

// ── Plugin/skill sync relative path safety ───────────────────────────────────

/// Upstream `normalizePluginSyncRelativePath` / `normalizeSkillSyncRelativePath`.
pub fn normalize_sync_relative_path(path: &str, unsafe_label: &str) -> Result<String, String> {
    let normalized = path
        .replace('\\', "/")
        .trim_start_matches('/')
        .trim_end_matches('/')
        .to_owned();
    let has_drive = {
        let bytes = path.as_bytes();
        bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':'
    };
    let invalid = normalized.is_empty()
        || Path::new(path).is_absolute()
        || path.starts_with('/')
        || path.contains('\\')
        || has_drive
        || normalized
            .split('/')
            .any(|part| part.is_empty() || part == "." || part == "..");
    if invalid {
        return Err(format!("{unsafe_label}: {path}"));
    }
    Ok(normalized)
}

/// Upstream `resolvePluginSyncPathWithin` / `resolveSkillSyncPathWithin`.
pub fn resolve_sync_path_within(
    target_root: &Path,
    path: &str,
    unsafe_label: &str,
) -> Result<PathBuf, String> {
    let normalized_root = resolve_path(target_root);
    let normalized_path = normalize_sync_relative_path(path, unsafe_label)?;
    let mut target_path = normalized_root.clone();
    for segment in normalized_path.split('/') {
        target_path.push(segment);
    }
    if !is_path_within(&normalized_root, &target_path) {
        return Err(format!("{unsafe_label}: {path}"));
    }
    Ok(target_path)
}

/// Upstream `toSafeDirectoryName`.
pub fn to_safe_directory_name(value: &str) -> String {
    let trimmed = value.trim();
    let mut sanitized = String::with_capacity(trimmed.len());
    for ch in trimmed.chars() {
        if matches!(ch, '\\' | '/' | ':') {
            sanitized.push('-');
        } else {
            sanitized.push(ch);
        }
    }
    let sanitized = if sanitized.is_empty() {
        "plugin".to_owned()
    } else {
        sanitized
    };
    match normalize_sync_relative_path(&sanitized, "unsafe plugin sync path") {
        Ok(normalized) => normalized,
        Err(_) => format!("plugin-{}", &sha256_text(value)[..8]),
    }
}

/// Upstream `normalizePluginId` (trimmed, non-empty, no path separators).
pub fn normalize_plugin_id(plugin_id: &str) -> Result<String, String> {
    let normalized = plugin_id.trim();
    if normalized.is_empty() || normalized.contains('/') || normalized.contains('\\') {
        return Err(format!("invalid plugin id: {plugin_id}"));
    }
    Ok(normalized.to_owned())
}

/// Upstream `normalizePluginIdKey` / `normalizeMarketplaceId`.
pub fn normalize_plugin_id_key(plugin_id: &str) -> Result<String, String> {
    Ok(normalize_plugin_id(plugin_id)?.to_lowercase())
}

// ── Filesystem / JSON helpers ────────────────────────────────────────────────

pub fn lstat_exists(path: &Path) -> bool {
    std::fs::symlink_metadata(path).is_ok()
}

/// Node `fs.existsSync` (follows symlinks; false for dangling links).
pub fn exists_sync(path: &Path) -> bool {
    std::fs::metadata(path).is_ok()
}

/// Upstream settings-sync `exists(path)` helper: `readdir` succeeds.
pub fn directory_readable(path: &Path) -> bool {
    std::fs::read_dir(path).is_ok()
}

pub fn ensure_parent_dir(path: &Path) -> std::io::Result<()> {
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            std::fs::create_dir_all(parent)?;
        }
    }
    Ok(())
}

pub fn now_millis() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

/// Atomically writes raw bytes via temp file + rename.
pub fn write_bytes_atomic(path: &Path, bytes: &[u8], mode: Option<u32>) -> std::io::Result<()> {
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    std::fs::create_dir_all(parent)?;
    let base = path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("file");
    let temp_path = parent.join(format!(
        ".{base}.{}.{}.{}.tmp",
        std::process::id(),
        now_millis(),
        uuid::Uuid::new_v4().simple()
    ));
    let result = (|| -> std::io::Result<()> {
        use std::io::Write as _;
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt as _;
            if let Some(mode) = mode {
                options.mode(mode & 0o777);
            }
        }
        #[cfg(not(unix))]
        let _ = mode;
        let mut file = options.open(&temp_path)?;
        file.write_all(bytes)?;
        file.flush()?;
        drop(file);
        std::fs::rename(&temp_path, path)
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(&temp_path);
    }
    result
}

pub fn write_text_atomic(path: &Path, content: &str) -> SyncResult<()> {
    write_bytes_atomic(path, content.as_bytes(), None)
        .map_err(|error| plain_error(error.to_string()))
}

pub fn write_json_pretty_atomic(path: &Path, value: &Json) -> SyncResult<()> {
    let mut content = serde_json::to_string_pretty(value)
        .map_err(|error| plain_error(format!("Unable to serialize JSON: {error}")))?;
    content.push('\n');
    write_bytes_atomic(path, content.as_bytes(), None)
        .map_err(|error| plain_error(error.to_string()))
}

pub fn remove_file_if_exists(path: &Path) -> SyncResult<()> {
    match std::fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(plain_error(error.to_string())),
    }
}

pub fn remove_dir_all_if_exists(path: &Path) -> SyncResult<()> {
    match std::fs::remove_dir_all(path) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(plain_error(error.to_string())),
    }
}

/// Strict raw JSON object read for update (missing -> empty map; corrupt -> error).
pub fn read_json_object_for_update(path: &Path) -> SyncResult<Map<String, Json>> {
    storage_read_json_object(path).map_err(|error| plain_error(error.to_string()))
}

/// Read -> update -> atomic replace, allowing the update closure to fail.
pub fn update_json_object_file_result<F>(path: &Path, update: F) -> SyncResult<()>
where
    F: FnOnce(Map<String, Json>) -> SyncResult<Map<String, Json>>,
{
    let current = read_json_object_for_update(path)?;
    let next = update(current)?;
    let mut content = serde_json::to_string_pretty(&Json::Object(next))
        .map_err(|error| plain_error(format!("Unable to serialize JSON: {error}")))?;
    content.push('\n');
    atomic_write_private_text_file(path, &content).map_err(|error| plain_error(error.to_string()))
}

/// Upstream `updateJsonObjectFile` (infallible closure that always writes).
pub fn update_json_object_file_infallible<F>(path: &Path, update: F) -> SyncResult<()>
where
    F: FnOnce(Map<String, Json>) -> Map<String, Json>,
{
    update_json_object_file_result(path, |current| Ok(update(current)))
}

/// JS `String.prototype.localeCompare` approximation (case-insensitive first).
pub fn locale_compare(left: &str, right: &str) -> Ordering {
    let l = left.to_lowercase();
    let r = right.to_lowercase();
    l.cmp(&r).then_with(|| left.cmp(right))
}

/// JS `<` string comparison (UTF-16 code units).
pub fn js_string_cmp(left: &str, right: &str) -> Ordering {
    utf16_cmp(left, right)
}

/// Recursive copy (`fs.cp` with `recursive: true`, no overwrite).
pub fn copy_dir_recursive_no_overwrite(source: &Path, target: &Path) -> std::io::Result<()> {
    if lstat_exists(target) {
        return Err(std::io::Error::new(
            std::io::ErrorKind::AlreadyExists,
            format!("target already exists: {}", target.display()),
        ));
    }
    let metadata = std::fs::symlink_metadata(source)?;
    if metadata.file_type().is_symlink() {
        return copy_symlink(source, target);
    }
    if metadata.is_dir() {
        std::fs::create_dir_all(target)?;
        let entries = std::fs::read_dir(source)?;
        for entry in entries {
            let entry = entry?;
            let name = entry.file_name();
            copy_dir_recursive_no_overwrite(&entry.path(), &target.join(name))?;
        }
        return Ok(());
    }
    copy_file_no_overwrite(source, target)
}

/// Single file copy without overwrite, preserving permissions on Unix.
pub fn copy_file_no_overwrite(source: &Path, target: &Path) -> std::io::Result<()> {
    if lstat_exists(target) {
        return Err(std::io::Error::new(
            std::io::ErrorKind::AlreadyExists,
            format!("target already exists: {}", target.display()),
        ));
    }
    let bytes = std::fs::read(source)?;
    write_bytes_atomic(
        target,
        &bytes,
        file_mode_bits(&std::fs::symlink_metadata(source)?),
    )
}

fn copy_symlink(source: &Path, target: &Path) -> std::io::Result<()> {
    let link_target = std::fs::read_link(source)?;
    ensure_parent_dir(target)?;
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(&link_target, target)
    }
    #[cfg(windows)]
    {
        if std::fs::metadata(source)
            .map(|m| m.is_dir())
            .unwrap_or(false)
        {
            std::os::windows::fs::symlink_dir(&link_target, target)
        } else {
            std::os::windows::fs::symlink_file(&link_target, target)
        }
    }
}

/// Permission bits (`mode & 0o777`) on Unix; sensible defaults elsewhere.
pub fn file_mode_bits(metadata: &std::fs::Metadata) -> Option<u32> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt as _;
        Some(metadata.mode() & 0o777)
    }
    #[cfg(not(unix))]
    {
        if metadata.is_dir() {
            Some(0o755)
        } else {
            Some(0o644)
        }
    }
}

/// True for symbolic links and Windows reparse points (junctions, mount points).
pub fn is_symlink_or_reparse(metadata: &std::fs::Metadata) -> bool {
    if metadata.file_type().is_symlink() {
        return true;
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt as _;
        const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x400;
        metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0
    }
    #[cfg(not(windows))]
    {
        false
    }
}

/// Creates a directory symlink (junction on Windows, `dir` symlink elsewhere).
pub fn create_directory_symlink(source: &Path, target: &Path) -> std::io::Result<()> {
    ensure_parent_dir(target)?;
    let absolute_source = resolve_path(source);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt as _;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        let status = std::process::Command::new("cmd")
            .args(["/C", "mklink", "/J"])
            .arg(target)
            .arg(&absolute_source)
            .creation_flags(CREATE_NO_WINDOW)
            .status()?;
        if status.success() {
            Ok(())
        } else {
            Err(std::io::Error::other(format!(
                "failed to create directory junction {} -> {}",
                target.display(),
                absolute_source.display()
            )))
        }
    }
    #[cfg(not(windows))]
    {
        std::os::unix::fs::symlink(&absolute_source, target)
    }
}

/// Creates a file symlink (hard link fallback on Windows, file symlink elsewhere).
pub fn create_file_symlink_with_fallback(source: &Path, target: &Path) -> std::io::Result<()> {
    ensure_parent_dir(target)?;
    let absolute_source = resolve_path(source);
    #[cfg(windows)]
    {
        match std::fs::hard_link(&absolute_source, target) {
            Ok(()) => return Ok(()),
            Err(error) => {
                tracing::warn!(
                    "[settings-sync] Windows hard link failed, falling back to copy: {error}"
                );
            }
        }
        copy_file_no_overwrite(source, target)
    }
    #[cfg(not(windows))]
    {
        std::os::unix::fs::symlink(&absolute_source, target)
    }
}

/// Test/helper convenience: deduplicated string list preserving order.
pub fn dedupe_strings(values: impl IntoIterator<Item = String>) -> Vec<String> {
    let mut seen = std::collections::HashSet::new();
    let mut result = Vec::new();
    for value in values {
        if seen.insert(value.clone()) {
            result.push(value);
        }
    }
    result
}
