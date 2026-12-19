//! Small shared helpers (URI encoding, hashing, filename sanitization, time).

use std::time::{SystemTime, UNIX_EPOCH};

use sha2::{Digest, Sha256};

/// Current Unix time in milliseconds.
pub fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_millis() as i64)
        .unwrap_or(0)
}

/// Lowercase hex SHA-256 digest.
pub fn sha256_hex(bytes: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    let digest = hasher.finalize();
    let mut output = String::with_capacity(digest.len() * 2);
    for byte in digest {
        use std::fmt::Write as _;
        let _ = write!(output, "{byte:02x}");
    }
    output
}

pub fn is_sha256_hex(value: &str) -> bool {
    value.len() == 64
        && value
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}

/// JavaScript `encodeURIComponent` equivalent (leaves `A-Z a-z 0-9 - _ . ! ~ * ' ( )`).
pub fn encode_uri_component(value: &str) -> String {
    let mut output = String::with_capacity(value.len());
    for byte in value.as_bytes() {
        let unreserved = byte.is_ascii_alphanumeric()
            || matches!(
                byte,
                b'-' | b'_' | b'.' | b'!' | b'~' | b'*' | b'\'' | b'(' | b')'
            );
        if unreserved {
            output.push(*byte as char);
        } else {
            use std::fmt::Write as _;
            let _ = write!(output, "%{byte:02X}");
        }
    }
    output
}

/// Replaces characters forbidden in Windows/Unix file names and control chars.
pub fn sanitize_file_segment(value: &str) -> String {
    let forbidden = ['<', '>', ':', '"', '/', '\\', '|', '?', '*'];
    value
        .chars()
        .map(|character| {
            if (character as u32) < 32 || forbidden.contains(&character) {
                '-'
            } else {
                character
            }
        })
        .collect()
}

/// Normalizes a MIME type (`text/markdown; charset=utf-8` -> `text/markdown`).
pub fn normalize_mime_type(mime: &str) -> String {
    let normalized = mime
        .split(';')
        .next()
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    if normalized.is_empty() {
        "application/octet-stream".to_owned()
    } else {
        normalized
    }
}

/// Extracts a lowercase extension from a path/display name, or `None` when the
/// file name has no usable extension.
pub fn file_extension(path: &str) -> Option<String> {
    let file_name = path.replace('\\', "/");
    let file_name = file_name.rsplit('/').next().unwrap_or(path);
    let dot = file_name.rfind('.')?;
    if dot == 0 || dot + 1 >= file_name.len() {
        return None;
    }
    Some(file_name[dot + 1..].to_ascii_lowercase())
}

pub fn file_name_of(path: &str) -> String {
    let normalized = path.replace('\\', "/");
    normalized.rsplit('/').next().unwrap_or(path).to_owned()
}

/// `toZhOrEnLocale`: only `zh-CN` selects Chinese; everything else maps to English.
pub fn is_zh_locale(locale: Option<&str>) -> bool {
    locale == Some("zh-CN")
}

/// Rewrites `/share/<code>` to `/cn/share/<code>` (or back) when the pathname
/// matches the known share page shape; any other URL is returned unchanged.
pub fn localize_share_url(share_url: &str, locale: &str) -> String {
    let Ok(mut parsed) = url::Url::parse(share_url) else {
        return share_url.to_owned();
    };
    let pathname = parsed.path();
    let rest = if let Some(rest) = pathname.strip_prefix("/cn/share/") {
        rest
    } else if let Some(rest) = pathname.strip_prefix("/share/") {
        rest
    } else {
        return share_url.to_owned();
    };
    let raw_code = rest.strip_suffix('/').unwrap_or(rest);
    if raw_code.is_empty() || raw_code.contains('/') {
        return share_url.to_owned();
    }
    let prefix = if locale == "zh-CN" { "/cn" } else { "" };
    parsed.set_path(&format!("{prefix}/share/{raw_code}"));
    parsed.to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn encode_uri_component_matches_js() {
        assert_eq!(encode_uri_component("share-code_1.2~"), "share-code_1.2~");
        assert_eq!(encode_uri_component("a b/c?d"), "a%20b%2Fc%3Fd");
        assert_eq!(encode_uri_component("中文"), "%E4%B8%AD%E6%96%87");
    }

    #[test]
    fn localize_share_url_only_rewrites_known_shape() {
        assert_eq!(
            localize_share_url("https://zcode.z.ai/share/abc", "zh-CN"),
            "https://zcode.z.ai/cn/share/abc"
        );
        assert_eq!(
            localize_share_url("https://zcode.z.ai/cn/share/abc/", "en-US"),
            "https://zcode.z.ai/share/abc"
        );
        assert_eq!(
            localize_share_url("https://example.com/other/abc", "zh-CN"),
            "https://example.com/other/abc"
        );
        assert_eq!(localize_share_url("not a url", "zh-CN"), "not a url");
    }

    #[test]
    fn sanitize_file_segment_replaces_forbidden_chars() {
        assert_eq!(sanitize_file_segment("a/b\\c:d"), "a-b-c-d");
        assert_eq!(sanitize_file_segment("share-1_ok"), "share-1_ok");
    }
}
