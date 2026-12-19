//! Small shared helpers (UTF-16 length, SHA-256, MIME and base64 helpers,
//! app-tool model name sanitization).

use sha2::{Digest, Sha256};

/// JavaScript `String.prototype.length`: counts UTF-16 code units.
pub fn utf16_len(value: &str) -> usize {
    value.encode_utf16().count()
}

/// UTF-8 byte length, matching `Buffer.byteLength(value, "utf8")`.
pub fn utf8_len(value: &str) -> usize {
    value.len()
}

/// Lowercase SHA-256 hex digest of UTF-8 text.
pub fn sha256_hex(text: &str) -> String {
    let digest = Sha256::digest(text.as_bytes());
    let mut output = String::with_capacity(digest.len() * 2);
    for byte in digest {
        use std::fmt::Write as _;
        let _ = write!(&mut output, "{byte:02x}");
    }
    output
}

/// Checks the upstream `^[a-f0-9]{64}$` shape (e.g. `appIdentity`).
pub fn is_lower_hex_64(value: &str) -> bool {
    value.len() == 64
        && value
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}

/// Normalizes an MCP resource mimeType the way upstream `normalizeMimeType` does:
/// splits on `;`, trims/lowercases each parameter, drops empty parameters and
/// `charset=...`, then joins with `;` (keeping `profile=mcp-app`).
pub fn normalize_mime_type(value: Option<&str>) -> Option<String> {
    let value = value?;
    let parts: Vec<String> = value
        .split(';')
        .map(|part| part.trim().to_lowercase())
        .filter(|part| !part.is_empty() && !part.starts_with("charset="))
        .collect();
    if parts.is_empty() {
        None
    } else {
        Some(parts.join(";"))
    }
}

/// Decoded size of a base64 string, matching upstream `decodedBase64Length`.
pub fn decoded_base64_length(value: &str) -> usize {
    let trimmed: String = value.chars().filter(|c| !c.is_whitespace()).collect();
    if trimmed.is_empty() {
        return 0;
    }
    let padding = if trimmed.ends_with("==") {
        2
    } else if trimmed.ends_with('=') {
        1
    } else {
        0
    };
    (trimmed.len() * 3) / 4 - padding.min((trimmed.len() * 3) / 4)
}

/// Checks base64 validity with upstream flat regex: length % 4 == 0 and only
/// `[A-Za-z0-9+/]` with at most two trailing `=`.
pub fn is_valid_base64(value: &str) -> bool {
    if !value.len().is_multiple_of(4) {
        return false;
    }
    let bytes = value.as_bytes();
    let mut padding = 0usize;
    let mut index = bytes.len();
    while index > 0 && bytes[index - 1] == b'=' {
        padding += 1;
        index -= 1;
    }
    if padding > 2 {
        return false;
    }
    bytes[..index]
        .iter()
        .all(|byte| byte.is_ascii_alphanumeric() || *byte == b'+' || *byte == b'/')
}

/// Mirrors `sanitizeMcpAppsModelNamePart`: replace non `[A-Za-z0-9_-]` with `_`
/// and collapse runs of underscores; empty becomes `"unknown"`.
pub fn sanitize_mcp_apps_model_name_part(name: &str) -> String {
    let mut sanitized = String::with_capacity(name.len());
    let mut previous_underscore = false;
    for ch in name.chars() {
        let mapped = if ch.is_ascii_alphanumeric() || ch == '_' || ch == '-' {
            ch
        } else {
            '_'
        };
        if mapped == '_' {
            if previous_underscore {
                continue;
            }
            previous_underscore = true;
        } else {
            previous_underscore = false;
        }
        sanitized.push(mapped);
    }
    if sanitized.is_empty() {
        "unknown".to_owned()
    } else {
        sanitized
    }
}

/// `app__<server>__<tool>` model-facing name for App-Provided Tools.
pub fn build_mcp_apps_app_tool_model_name(server_name: &str, tool_name: &str) -> String {
    format!(
        "app__{}__{}",
        sanitize_mcp_apps_model_name_part(server_name),
        sanitize_mcp_apps_model_name_part(tool_name)
    )
}

/// Number of UTF-8 bytes of the compact JSON serialization.
pub fn json_compact_bytes<T: serde::Serialize>(value: &T) -> Result<usize, serde_json::Error> {
    serde_json::to_string(value).map(|text| text.len())
}
