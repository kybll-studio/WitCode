//! Shared argument parsing, path and JavaScript-compatibility helpers.

use std::cmp::Ordering;
use std::path::{Component, Path, PathBuf};

use witcode_rpc::{Error, Value};

use crate::error::invalid_params;

/// Extracts the positional argument array produced by `ProxyChannel.toService`.
///
/// Upstream `ProxyChannel.toService` always sends `[...args]` for method calls.
/// `Undefined`/`Null` are treated as no arguments, matching `args || []`.
pub fn call_args(arg: &Value) -> Result<&[Value], Error> {
    match arg {
        Value::Array(items) => Ok(items.as_slice()),
        Value::Undefined | Value::Null => Ok(&[]),
        _ => Err(witcode_rpc::Error::named(
            "Error",
            "Invalid RPC arguments: expected an array of method arguments",
        )),
    }
}

pub fn require_arg<'a>(args: &'a [Value], method: &str) -> Result<&'a Value, Error> {
    args.first()
        .ok_or_else(|| invalid_params(method, "missing argument object"))
}

pub fn require_object<'a>(value: &'a Value, method: &str) -> Result<&'a Value, Error> {
    if value.as_object().is_some() {
        Ok(value)
    } else {
        Err(invalid_params(method, "expected an object argument"))
    }
}

pub fn require_string_field(value: &Value, key: &str, method: &str) -> Result<String, Error> {
    match value.get(key) {
        Some(Value::String(text)) => Ok(text.clone()),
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
    value: &Value,
    key: &str,
    method: &str,
) -> Result<Option<String>, Error> {
    match value.get(key) {
        None | Some(Value::Undefined) | Some(Value::Null) => Ok(None),
        Some(Value::String(text)) => Ok(Some(text.clone())),
        Some(_) => Err(invalid_params(
            method,
            format!("field '{key}' must be a string"),
        )),
    }
}

pub fn optional_bool_field(value: &Value, key: &str, method: &str) -> Result<Option<bool>, Error> {
    match value.get(key) {
        None | Some(Value::Undefined) | Some(Value::Null) => Ok(None),
        Some(Value::Bool(flag)) => Ok(Some(*flag)),
        Some(_) => Err(invalid_params(
            method,
            format!("field '{key}' must be a boolean"),
        )),
    }
}

pub fn require_array_field<'a>(
    value: &'a Value,
    key: &str,
    method: &str,
) -> Result<&'a [Value], Error> {
    match value.get(key) {
        Some(Value::Array(items)) => Ok(items.as_slice()),
        Some(_) => Err(invalid_params(
            method,
            format!("field '{key}' must be an array"),
        )),
        None => Err(invalid_params(
            method,
            format!("missing required field '{key}'"),
        )),
    }
}

/// Returns a finite number as `f64` (RPC ints and floats are both JS numbers).
pub fn value_as_finite_f64(value: &Value) -> Option<f64> {
    match value {
        Value::Int(integer) => Some(*integer as f64),
        Value::Float(number) if number.is_finite() => Some(*number),
        _ => None,
    }
}

/// `Math.max(0, Math.trunc(params.offset ?? 0))`, saturated to `u64`.
pub fn optional_nonneg_u64(value: Option<&Value>) -> u64 {
    let Some(value) = value else {
        return 0;
    };
    if matches!(value, Value::Undefined | Value::Null) {
        return 0;
    }
    let Some(number) = value_as_finite_f64(value) else {
        return 0;
    };
    let truncated = number.trunc();
    if truncated <= 0.0 {
        0
    } else if truncated >= u64::MAX as f64 {
        u64::MAX
    } else {
        truncated as u64
    }
}

/// Clamps an optional byte/character length exactly like upstream `clamp*`:
/// non-finite or missing values fall back to `default`, others are truncated
/// and clamped to `[1, max]`.
pub fn clamped_length(value: Option<&Value>, default: u64, max: u64) -> u64 {
    let raw = match value {
        None | Some(Value::Undefined) | Some(Value::Null) => default as f64,
        Some(other) => match value_as_finite_f64(other) {
            Some(number) => number.trunc(),
            None => default as f64,
        },
    };
    let clamped = raw.max(1.0).min(max as f64);
    clamped as u64
}

/// Converts a non-negative JS number to `i64`, returning `None` if non-finite.
pub fn finite_trunc_i64(value: &Value) -> Option<i64> {
    let number = value_as_finite_f64(value)?.trunc();
    if number >= i64::MAX as f64 {
        Some(i64::MAX)
    } else if number <= i64::MIN as f64 {
        Some(i64::MIN)
    } else {
        Some(number as i64)
    }
}

/// JavaScript `String.prototype.length` counts UTF-16 code units.
pub fn utf16_len(text: &str) -> usize {
    text.encode_utf16().count()
}

/// Slices a string using UTF-16 code unit offsets, matching `String.prototype.slice`.
pub fn utf16_slice(text: &str, offset: usize, length: usize) -> String {
    if offset >= utf16_len(text) || length == 0 {
        return String::new();
    }
    let units: Vec<u16> = text.encode_utf16().collect();
    let end = offset.saturating_add(length).min(units.len());
    String::from_utf16_lossy(&units[offset..end])
}

/// Approximation of `String.prototype.localeCompare` used for stable ordering.
///
/// JavaScript's ICU collation is locale-dependent; for deterministic file lists
/// this uses case-insensitive primary comparison followed by a case-sensitive
/// tie-breaker, which matches the common ordering expected by the UI and tests.
pub fn locale_compare(left: &str, right: &str) -> Ordering {
    let left_lower = left.to_lowercase();
    let right_lower = right.to_lowercase();
    left_lower.cmp(&right_lower).then_with(|| left.cmp(right))
}

/// Converts a filesystem path to the string form used on the wire.
pub fn path_to_string(path: &Path) -> String {
    path.to_string_lossy().into_owned()
}

/// Converts a canonicalized path to Node-like `realpath` output.
///
/// On Windows `std::fs::canonicalize` returns extended-length `\\?\C:\...`
/// paths; Node's `fs.realpath` returns `C:\...` (and `\\server\share\...` for
/// UNC paths). Strip the verbatim prefix so path identity comparisons match.
pub fn simplify_canonical_path(path: PathBuf) -> PathBuf {
    #[cfg(windows)]
    {
        use std::path::Prefix;
        let text = path.to_string_lossy();
        if let Some(rest) = text.strip_prefix(r"\\?\UNC\") {
            return PathBuf::from(format!(r"\\{rest}"));
        }
        if let Some(rest) = text.strip_prefix(r"\\?\") {
            // Only strip for drive/UNC paths; verbatim paths with other
            // prefixes are unusual and left untouched.
            let bytes = rest.as_bytes();
            if bytes.len() >= 3 && bytes[1] == b':' && (bytes[2] == b'\\' || bytes[2] == b'/') {
                return PathBuf::from(rest);
            }
        }
        let _ = Prefix::Verbatim;
        path
    }
    #[cfg(not(windows))]
    {
        path
    }
}

/// Lexically resolves a path against the current directory and normalization,
/// mirroring Node `path.resolve` for a single path argument (no symlink resolution).
pub fn resolve_lexical_path(input: &str) -> PathBuf {
    let path = Path::new(input);
    let absolute = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()
            .unwrap_or_else(|_| PathBuf::from("."))
            .join(path)
    };
    normalize_lexical(&absolute)
}

/// Lexically normalizes `.` and `..` components without touching the filesystem.
pub fn normalize_lexical(path: &Path) -> PathBuf {
    let mut result = PathBuf::new();
    for component in path.components() {
        match component {
            Component::Prefix(prefix) => result.push(prefix.as_os_str()),
            Component::RootDir => result.push(component.as_os_str()),
            Component::CurDir => {}
            Component::ParentDir => {
                if !result.pop() {
                    // Keep `..` when there is no normal component to pop and the
                    // path is relative; absolute root already discards it.
                    if !result.has_root() {
                        result.push("..");
                    }
                }
            }
            Component::Normal(segment) => result.push(segment),
        }
    }
    if result.as_os_str().is_empty() {
        if path.is_absolute() {
            return PathBuf::from(std::path::MAIN_SEPARATOR.to_string());
        }
        return PathBuf::from(".");
    }
    result
}

fn component_eq(left: Component<'_>, right: Component<'_>) -> bool {
    #[cfg(windows)]
    {
        left.as_os_str()
            .to_string_lossy()
            .eq_ignore_ascii_case(&right.as_os_str().to_string_lossy())
    }
    #[cfg(not(windows))]
    {
        left == right
    }
}

/// True when `child` equals `root` or is located under it (component-wise).
pub fn is_same_or_under(root: &Path, child: &Path) -> bool {
    let mut root_components = root.components();
    let mut child_components = child.components();
    loop {
        match (root_components.next(), child_components.next()) {
            (None, _) => return true,
            (Some(_), None) => return false,
            (Some(left), Some(right)) => {
                if !component_eq(left, right) {
                    return false;
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn utf16_helpers_match_js_semantics() {
        assert_eq!(utf16_len("abc"), 3);
        assert_eq!(utf16_len("a😀b"), 4);
        assert_eq!(utf16_slice("a😀b", 1, 2), "😀");
        assert_eq!(utf16_slice("a😀b", 1, 1), "\u{fffd}");
        assert_eq!(utf16_slice("abc", 5, 2), "");
    }

    #[test]
    fn clamped_length_matches_upstream_defaults() {
        assert_eq!(clamped_length(None, 100, 500), 100);
        assert_eq!(clamped_length(Some(&Value::Float(f64::NAN)), 100, 500), 100);
        assert_eq!(clamped_length(Some(&Value::Int(0)), 100, 500), 1);
        assert_eq!(clamped_length(Some(&Value::Int(1000)), 100, 500), 500);
        assert_eq!(clamped_length(Some(&Value::Float(12.9)), 100, 500), 12);
    }

    #[test]
    fn lexical_path_boundaries() {
        assert!(is_same_or_under(Path::new("/a/b"), Path::new("/a/b")));
        assert!(is_same_or_under(Path::new("/a/b"), Path::new("/a/b/c")));
        assert!(!is_same_or_under(Path::new("/a/b"), Path::new("/a/bc")));
        assert!(!is_same_or_under(Path::new("/a/b/"), Path::new("/a")));
    }
}
