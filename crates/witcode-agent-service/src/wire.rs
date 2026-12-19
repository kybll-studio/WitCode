//! Wire helpers for the `witcode-agent` channel adapter.
//!
//! `channel.call(method, args)` forwards positional arguments (normally one
//! params object) to the service, mirroring `ProxyChannel.fromService`.
//! Results are plain JSON values (`undefined` for `void`). Unknown methods
//! return `Method not found: <command>` and unknown events return
//! `Event not found: <event>`.

use serde_json::{Map, Number, Value as Json};
use witcode_rpc::{Error, Value};

/// Returns the positional arguments carried by an RPC `call` argument value.
pub(crate) fn args_from_value(arg: &Value) -> Vec<&Value> {
    match arg {
        Value::Array(items) => items.iter().collect(),
        Value::Undefined | Value::Null => Vec::new(),
        other => vec![other],
    }
}

/// Checks whether a positional argument is present and not `undefined`.
pub(crate) fn optional_arg<'a>(args: &[&'a Value], index: usize) -> Option<&'a Value> {
    match args.get(index) {
        None | Some(Value::Undefined) => None,
        Some(value) => Some(value),
    }
}

/// Converts a wire `Value` into a `serde_json::Value`.
pub(crate) fn value_to_json(value: &Value) -> Json {
    match value {
        Value::Undefined | Value::Null => Json::Null,
        Value::Bool(inner) => Json::Bool(*inner),
        Value::Int(inner) => Json::Number(Number::from(*inner)),
        Value::Float(inner) => Number::from_f64(*inner)
            .map(Json::Number)
            .unwrap_or(Json::Null),
        Value::String(inner) => Json::String(inner.clone()),
        Value::Buffer(bytes) | Value::VSBuffer(bytes) => Json::Array(
            bytes
                .iter()
                .map(|byte| Json::Number(Number::from(*byte)))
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
pub(crate) fn json_to_value(value: Json) -> Value {
    Value::from(value)
}

/// Upstream `ProxyChannel` error for an unknown method.
pub(crate) fn method_not_found(command: &str) -> Error {
    Error::new(format!("Method not found: {command}"))
}

/// Upstream `ProxyChannel` error for an unknown event.
pub(crate) fn event_not_found(event: &str) -> Error {
    Error::new(format!("Event not found: {event}"))
}

/// Plain structured error used for invalid params and unsupported features.
pub(crate) fn plain(message: impl Into<String>) -> Error {
    Error::new(message)
}

pub(crate) fn invalid_params(message: impl Into<String>) -> Error {
    Error::new(format!("invalidParams: {}", message.into()))
}

pub(crate) fn ok(value: Json) -> Result<Value, Error> {
    Ok(json_to_value(value))
}

pub(crate) fn void_result() -> Result<Value, Error> {
    Ok(Value::Undefined)
}

/// Extracts the first positional argument as a JSON object (or `Null`).
pub(crate) fn params_from_args(args: &[&Value]) -> Json {
    optional_arg(args, 0)
        .map(value_to_json)
        .unwrap_or(Json::Null)
}

/// Upstream-style workspace target (`workspacePath`, optional
/// `workspaceIdentity`, optional `remoteSessionId`). Also accepts the nested
/// `workspace: { workspacePath, workspaceIdentity }` reference shape.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct WorkspaceTarget {
    pub workspace_path: String,
    pub workspace_identity: Option<String>,
    pub workspace_key: String,
}

impl WorkspaceTarget {
    pub fn from_params(params: &Json) -> Result<Self, Error> {
        let source = match params.get("workspacePath") {
            Some(Json::String(_)) => params,
            _ => match params.get("workspace") {
                Some(inner @ Json::Object(_)) => inner,
                _ => params,
            },
        };
        let path = source
            .get("workspacePath")
            .and_then(Json::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .ok_or_else(|| invalid_params("workspacePath must be a non-empty string"))?;
        let identity = source
            .get("workspaceIdentity")
            .or_else(|| params.get("workspaceIdentity"))
            .and_then(Json::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(str::to_string);
        let workspace_key = identity.clone().unwrap_or_else(|| path.to_string());
        Ok(Self {
            workspace_path: path.to_string(),
            workspace_identity: identity,
            workspace_key,
        })
    }
}

#[allow(dead_code)]
pub(crate) fn opt_non_empty_str(params: &Json, key: &str) -> Option<String> {
    params
        .get(key)
        .and_then(Json::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_string)
}

pub(crate) fn req_non_empty_str<'a>(params: &'a Json, key: &str) -> Result<&'a str, Error> {
    params
        .get(key)
        .and_then(Json::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .ok_or_else(|| invalid_params(format!("{key} must be a non-empty string")))
}

pub(crate) fn opt_str(params: &Json, key: &str) -> Option<String> {
    params.get(key).and_then(Json::as_str).map(str::to_string)
}

pub(crate) fn opt_i64(params: &Json, key: &str) -> Option<i64> {
    params.get(key).and_then(Json::as_i64)
}

#[allow(dead_code)]
pub(crate) fn opt_u64(params: &Json, key: &str) -> Option<u64> {
    params.get(key).and_then(Json::as_u64)
}

pub(crate) fn opt_bool(params: &Json, key: &str) -> Option<bool> {
    params.get(key).and_then(Json::as_bool)
}

pub(crate) fn req_i64(params: &Json, key: &str) -> Result<i64, Error> {
    params
        .get(key)
        .and_then(Json::as_i64)
        .ok_or_else(|| invalid_params(format!("{key} must be an integer")))
}

#[allow(dead_code)]
pub(crate) fn opt_array<'a>(params: &'a Json, key: &str) -> Option<&'a Vec<Json>> {
    params.get(key).and_then(Json::as_array)
}

/// Ensures a path/identifier stays inside `base` without `..` or absolute
/// components escaping it.
#[allow(dead_code)]
pub(crate) fn safe_join(base: &std::path::Path, relative: &str) -> Option<std::path::PathBuf> {
    use std::path::Component;
    let rel = std::path::Path::new(relative);
    if rel.is_absolute() {
        return None;
    }
    let mut out = base.to_path_buf();
    for component in rel.components() {
        match component {
            Component::Normal(part) => out.push(part),
            Component::CurDir => {}
            _ => return None,
        }
    }
    Some(out)
}

/// Current unix time in milliseconds.
pub(crate) fn now_ms() -> i64 {
    chrono::Utc::now().timestamp_millis()
}

/// Lowercases a content type (`image/PNG` -> `image/png`).
pub(crate) fn normalize_media_type(mime: &str) -> String {
    mime.split(';')
        .next()
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase()
}

/// Best-effort media type inference from file name extension.
pub(crate) fn guess_media_type(file_name: &str) -> String {
    let lower = file_name.to_ascii_lowercase();
    let ext = lower.rsplit('.').next().unwrap_or("");
    match ext {
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "gif" => "image/gif",
        "webp" => "image/webp",
        "svg" => "image/svg+xml",
        "bmp" => "image/bmp",
        "mp4" => "video/mp4",
        "webm" => "video/webm",
        "mov" => "video/quicktime",
        "mp3" => "audio/mpeg",
        "wav" => "audio/wav",
        "ogg" => "audio/ogg",
        "pdf" => "application/pdf",
        "txt" => "text/plain",
        "md" => "text/markdown",
        "json" => "application/json",
        "csv" => "text/csv",
        "html" | "htm" => "text/html",
        "css" => "text/css",
        "js" | "mjs" | "ts" | "tsx" | "jsx" => "text/plain",
        "rs" => "text/plain",
        "py" => "text/plain",
        "doc" => "application/msword",
        "docx" => "application/vnd.openxmlformats-officedocument.wordprocessingml.document",
        "xls" => "application/vnd.ms-excel",
        "xlsx" => "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet",
        "ppt" => "application/vnd.ms-powerpoint",
        "pptx" => "application/vnd.openxmlformats-officedocument.presentationml.presentation",
        _ => "application/octet-stream",
    }
    .to_string()
}

/// Whether a media type is text-like (used for attachment previews).
pub(crate) fn is_text_like_media_type(mime: &str) -> bool {
    let mime = normalize_media_type(mime);
    mime.starts_with("text/")
        || matches!(
            mime.as_str(),
            "application/json"
                | "application/xml"
                | "application/javascript"
                | "application/typescript"
                | "application/x-yaml"
                | "application/yaml"
                | "application/toml"
        )
        || mime.ends_with("+json")
        || mime.ends_with("+xml")
}

/// Whether a media type is allowed by the strict `attachmentReadV4` result.
pub(crate) fn is_strict_attachment_media_type(mime: &str) -> bool {
    let mime = normalize_media_type(mime);
    mime.starts_with("image/")
        || mime.starts_with("video/")
        || mime == "application/pdf"
        || mime == "application/octet-stream"
        || is_text_like_media_type(&mime)
        || is_office_media_type(&mime)
}

/// Lowercase SHA-256 hex digest of arbitrary bytes (pure Rust, no extra
/// dependency).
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
    for chunk in padded.as_chunks::<64>().0 {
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

/// Lowercase SHA-256 hex digest of UTF-8 text.
pub(crate) fn sha256_hex_text(text: &str) -> String {
    sha256_hex_bytes(text.as_bytes())
}

fn is_office_media_type(mime: &str) -> bool {
    matches!(
        mime,
        "application/msword"
            | "application/vnd.ms-excel"
            | "application/vnd.ms-powerpoint"
            | "application/vnd.openxmlformats-officedocument.wordprocessingml.document"
            | "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet"
            | "application/vnd.openxmlformats-officedocument.presentationml.presentation"
            | "application/vnd.oasis.opendocument.text"
            | "application/vnd.oasis.opendocument.spreadsheet"
            | "application/vnd.oasis.opendocument.presentation"
            | "application/rtf"
    )
}

#[cfg(test)]
mod tests {
    use super::sha256_hex_bytes;

    #[test]
    fn sha256_matches_known_vectors() {
        assert_eq!(
            sha256_hex_bytes(b""),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
        assert_eq!(
            sha256_hex_bytes(b"abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        assert_eq!(
            sha256_hex_bytes(b"abcdbcdecdefdefgefghfghighijhijkijkljklmklmnlmnomnopnopq"),
            "248d6a61d20638b8e5c026930c3e6039a33ce45964ff2167f6ecedd419db06c1"
        );
    }
}
