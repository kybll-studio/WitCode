//! Port of `feedbackPrivacy.ts` (`redactFeedbackText`) and the shared
//! token-count key whitelist.

use std::sync::OnceLock;

use regex::{Captures, Regex, RegexBuilder};
use serde_json::Value as Json;

use super::json_lite::JsonLite;

pub(crate) const REDACTED: &str = "[REDACTED]";

// ── Token count key whitelist ───────────────────────────────────────────────

pub(crate) fn is_token_count_key_name(key: &str) -> bool {
    let canonical: String = key
        .chars()
        .filter(|character| *character != '_' && *character != '-')
        .flat_map(char::to_lowercase)
        .collect();
    if canonical == "tokencount" {
        return true;
    }
    if cli_token_count_key_names().contains(canonical.as_str()) {
        return true;
    }
    let mut candidates: Vec<&str> = vec![canonical.as_str()];
    if let Some(rest) = canonical.strip_prefix("total") {
        candidates.push(rest);
    }
    for candidate in candidates {
        if let Some(prefix_len) = match_token_count_prefix(candidate) {
            let suffix = &candidate[prefix_len..];
            if matches!(suffix, "tokens" | "tokensdetails" | "tokencount") {
                return true;
            }
        }
    }
    false
}

fn cli_token_count_key_names() -> &'static std::collections::HashSet<&'static str> {
    static NAMES: OnceLock<std::collections::HashSet<&'static str>> = OnceLock::new();
    NAMES.get_or_init(|| {
        [
            "autoCompactThresholdTokens",
            "baseTokenCount",
            "baselineMaxOutputTokens",
            "bufferTokens",
            "cacheTokens",
            "computedTotalTokens",
            "contextUsageTokenCount",
            "contextUsageTokens",
            "effectiveBudgetTokens",
            "estimatedTokenCount",
            "freeTokens",
            "incrementalTokenCount",
            "inheritedTokens",
            "inputBudgetTokens",
            "inputTokenDetails",
            "maxFileTokens",
            "maxTotalTokens",
            "modelMaxOutputTokens",
            "modelTokens",
            "noCacheTokens",
            "outputReserveTokens",
            "outputTokenDetails",
            "peakDayTokens",
            "percentTokens",
            "policyContextWindowTokens",
            "postCompactTokenCount",
            "postMicrocompactTokenCount",
            "preCompactTokenCount",
            "preMicrocompactTokenCount",
            "providerBaseTokenCount",
            "providerCacheReadTokens",
            "providerCacheWriteTokens",
            "providerContextTokens",
            "providerContextUsageTokenCount",
            "providerIncrementalTokenCount",
            "providerInputTokens",
            "providerOutputTokens",
            "providerTotalTokens",
            "requestedBudgetTokens",
            "spentTokens",
            "summaryReserveTokens",
            "textTokens",
            "thresholdTokens",
            "truePostCompactTokenCount",
            "usageCacheReadTokens",
            "usageCacheWriteTokens",
            "usageInputTokens",
            "usageOutputTokens",
            "usageReasoningTokens",
            "usageTotalTokens",
            "usedTokens",
        ]
        .into_iter()
        .collect()
    })
}

fn match_token_count_prefix(canonical: &str) -> Option<usize> {
    const FIXED: [&str; 18] = [
        "prompt",
        "completion",
        "total",
        "input",
        "output",
        "reasoning",
        "max",
        "budget",
        "audio",
        "candidates",
        "thoughts",
        "acceptedprediction",
        "rejectedprediction",
        "tooluseprompt",
        "maxoutput",
        "maxcompletion",
        "promptcachehit",
        "promptcachemiss",
    ];
    for prefix in FIXED {
        if canonical.starts_with(prefix) {
            return Some(prefix.len());
        }
    }
    // (?:un)?cached(?:_(?:read|write|content))?(?:_input)?
    for base in ["uncached", "cached"] {
        if let Some(rest) = canonical.strip_prefix(base) {
            let mut offset = base.len();
            for segment in ["read", "write", "content"] {
                if rest.starts_with(segment) {
                    offset += segment.len();
                    let after = &canonical[offset..];
                    if after.starts_with("input") {
                        offset += "input".len();
                    }
                    return Some(offset);
                }
            }
            if rest.starts_with("input") {
                return Some(base.len() + "input".len());
            }
            return Some(base.len());
        }
    }
    // cache_(?:read|write|creation)(?:_input)?
    if let Some(rest) = canonical.strip_prefix("cache") {
        for segment in ["read", "write", "creation"] {
            if rest.starts_with(segment) {
                let mut offset = "cache".len() + segment.len();
                if canonical[offset..].starts_with("input") {
                    offset += "input".len();
                }
                return Some(offset);
            }
        }
    }
    // ephemeral_\d+[mh]_input
    if let Some(rest) = canonical.strip_prefix("ephemeral") {
        let digits = rest.bytes().take_while(u8::is_ascii_digit).count();
        if digits > 0 {
            let after = &rest[digits..];
            if after.starts_with('m') || after.starts_with('h') {
                let offset = "ephemeral".len() + digits + 1;
                if canonical[offset..].starts_with("input") {
                    return Some(offset + "input".len());
                }
                return Some(offset);
            }
        }
    }
    None
}

// ── feedbackPrivacy.ts ──────────────────────────────────────────────────────

fn normalize_key(key: &str) -> String {
    key.chars()
        .filter(|character| character.is_ascii_alphanumeric())
        .flat_map(char::to_lowercase)
        .collect()
}

fn is_sensitive_normalized(normalized: &str) -> bool {
    const SUBSTRINGS: &[&str] = &[
        "password",
        "passwd",
        "passphrase",
        "secret",
        "token",
        "apikey",
        "accesskey",
        "privatekey",
        "authorization",
        "cookie",
        "credential",
    ];
    SUBSTRINGS.iter().any(|needle| normalized.contains(needle))
}

fn should_redact_key(key: &str, diagnostic: bool) -> bool {
    if is_token_count_key_name(key) {
        return false;
    }
    let normalized = normalize_key(key);
    if is_sensitive_normalized(&normalized) {
        return true;
    }
    if diagnostic {
        const BODY_KEYS: &[&str] = &[
            "content",
            "message",
            "messages",
            "prompt",
            "systemprompt",
            "request",
            "response",
            "body",
            "payload",
            "input",
            "output",
            "toolinput",
            "tooloutput",
            "arguments",
            "args",
            "env",
            "environment",
            "headers",
            "text",
            "completion",
            "result",
            "stdout",
            "stderr",
            "data",
            "params",
        ];
        if BODY_KEYS.contains(&normalized.as_str()) {
            return true;
        }
    }
    false
}

fn should_redact_field(key: &str, value: &JsonLite, diagnostic: bool) -> bool {
    if matches!(value, JsonLite::Bool(_) | JsonLite::Null) {
        return false;
    }
    should_redact_key(key, diagnostic)
}

#[derive(Debug, Clone)]
struct FieldKey {
    key: String,
    quoted: bool,
    end: usize,
}

fn field_keys(text: &str) -> Vec<FieldKey> {
    static FIELD_RE: OnceLock<Regex> = OnceLock::new();
    let regex = FIELD_RE.get_or_init(|| {
        Regex::new(r#"(?:"((?:\\.|[^"\\])*)"|'([^']*)'|([A-Za-z0-9_.-]+))\s*[:=]\s*"#)
            .expect("field regex")
    });
    let mut fields = Vec::new();
    for captures in regex.captures_iter(text) {
        let Some(whole) = captures.get(0) else {
            continue;
        };
        let (key, quoted) = if let Some(group) = captures.get(1) {
            let raw = group.as_str();
            let decoded = serde_json::from_str::<Json>(&format!("\"{raw}\""))
                .ok()
                .and_then(|value| value.as_str().map(ToOwned::to_owned))
                .unwrap_or_else(|| raw.to_owned());
            (decoded, true)
        } else if let Some(group) = captures.get(2) {
            (group.as_str().to_owned(), true)
        } else if let Some(group) = captures.get(3) {
            (group.as_str().to_owned(), false)
        } else {
            continue;
        };
        fields.push(FieldKey {
            key,
            quoted,
            end: whole.end(),
        });
    }
    fields
}

fn should_redact_url_path(url: &url::Url, diagnostic: bool) -> bool {
    if diagnostic
        || !url.username().is_empty()
        || url.password().is_some()
        || url.host_str() == Some("hooks.slack.com")
    {
        return true;
    }
    if url.query_pairs().any(|(key, _)| {
        let normalized = normalize_key(&key);
        should_redact_key(&key, false)
            || normalized.ends_with("signature")
            || normalized == "sig"
            || normalized == "code"
    }) {
        return true;
    }
    let Ok(decoded) = percent_decode(url.path()) else {
        return true;
    };
    decoded.split('/').any(|segment| {
        let normalized = normalize_key(segment);
        is_sensitive_normalized(&normalized) || is_sensitive_path_segment(&normalized)
    })
}

fn is_sensitive_path_segment(normalized: &str) -> bool {
    let lower = normalized.to_lowercase();
    if lower.starts_with("webhook")
        && lower
            .chars()
            .all(|character| character.is_ascii_alphanumeric() || character == '_')
    {
        return true;
    }
    matches!(
        lower.as_str(),
        "reset"
            | "passwordreset"
            | "resetpassword"
            | "invite"
            | "invites"
            | "invitation"
            | "invitations"
            | "callback"
            | "download"
            | "downloads"
            | "signed"
            | "verify"
            | "verification"
            | "activate"
            | "magiclink"
    )
}

fn percent_decode(path: &str) -> Result<String, ()> {
    let bytes = path.as_bytes();
    let mut decoded = Vec::with_capacity(bytes.len());
    let mut index = 0usize;
    while index < bytes.len() {
        if bytes[index] == b'%' && index + 2 < bytes.len() {
            let high = (bytes[index + 1] as char).to_digit(16);
            let low = (bytes[index + 2] as char).to_digit(16);
            if let (Some(high), Some(low)) = (high, low) {
                decoded.push(((high << 4) | low) as u8);
                index += 3;
                continue;
            }
        }
        decoded.push(bytes[index]);
        index += 1;
    }
    String::from_utf8(decoded).map_err(|_| ())
}

fn redact_private_key_blocks(text: &str, placeholder: &str) -> String {
    static PRIVATE_KEY_RE: OnceLock<Regex> = OnceLock::new();
    let regex = PRIVATE_KEY_RE.get_or_init(|| {
        Regex::new(r"-----BEGIN [A-Z0-9 ]*PRIVATE KEY-----(?:[A-Za-z0-9+/=\s\\:,.-]*?-----END [A-Z0-9 ]*PRIVATE KEY-----|[^\r\n]*)")
            .expect("private key regex")
    });
    regex.replace_all(text, placeholder).into_owned()
}

fn redact_values(text: &str, diagnostic: bool) -> String {
    static HEADER_RE: OnceLock<Regex> = OnceLock::new();
    static BEARER_RE: OnceLock<Regex> = OnceLock::new();
    static ASSIGN_RE: OnceLock<Regex> = OnceLock::new();
    static URL_RE: OnceLock<Regex> = OnceLock::new();
    static USER_PATH_RE: OnceLock<Regex> = OnceLock::new();
    static EMAIL_RE: OnceLock<Regex> = OnceLock::new();

    let header_regex = HEADER_RE.get_or_init(|| {
        RegexBuilder::new(r"\b((?:Proxy-)?Authorization|Cookie|Set-Cookie)\s*:\s*[^\r\n]+")
            .case_insensitive(true)
            .build()
            .expect("header regex")
    });
    let with_headers = header_regex.replace_all(text, |caps: &Captures| {
        format!("{}: {}", &caps[1], REDACTED)
    });
    let with_keys = redact_private_key_blocks(&with_headers, REDACTED);
    let bearer_regex =
        BEARER_RE.get_or_init(|| Regex::new(r#"\bBearer\s+[^\s"'\\,;]+"#).expect("bearer regex"));
    let with_bearer = bearer_regex.replace_all(&with_keys, format!("Bearer {REDACTED}"));
    let assign_regex = ASSIGN_RE.get_or_init(|| {
        Regex::new(r#"([A-Za-z0-9_.-]+)(\s*[=:]\s*)(?:"(?:\\.|[^"\\])*"|'[^']*'|[^\s,;"'<>]+)"#)
            .expect("assign regex")
    });
    let with_assign = assign_regex.replace_all(&with_bearer, |caps: &Captures| {
        let key = &caps[1];
        let separator = &caps[2];
        if should_redact_key(key, false) {
            format!("{key}{separator}{REDACTED}")
        } else {
            caps[0].to_owned()
        }
    });
    let url_regex = URL_RE.get_or_init(|| {
        RegexBuilder::new(r#"\b[a-z][a-z0-9+.-]*://[^\s"'<>\\]+"#)
            .case_insensitive(true)
            .build()
            .expect("url regex")
    });
    let with_urls = url_regex.replace_all(&with_assign, |caps: &Captures| {
        let raw = &caps[0];
        match url::Url::parse(raw) {
            Ok(mut url) => {
                if should_redact_url_path(&url, diagnostic)
                    && url.path() != "/"
                    && !url.path().is_empty()
                {
                    url.set_path(&format!("/{REDACTED}"));
                }
                let _ = url.set_username("");
                let _ = url.set_password(None);
                url.set_query(None);
                url.set_fragment(None);
                url.to_string()
            }
            Err(_) => REDACTED.to_owned(),
        }
    });
    let user_path_regex = USER_PATH_RE.get_or_init(|| {
        RegexBuilder::new(r#"(?:/(?:Users|home)/|[a-z]:\\Users\\)[^\s"'<>]+"#)
            .case_insensitive(true)
            .build()
            .expect("user path regex")
    });
    let mut result = user_path_regex
        .replace_all(&with_urls, "[USER_PATH]")
        .into_owned();
    if diagnostic {
        let email_regex = EMAIL_RE.get_or_init(|| {
            RegexBuilder::new(r"\b[A-Z0-9._%+-]+@[A-Z0-9.-]+\.[A-Z]{2,}\b")
                .case_insensitive(true)
                .build()
                .expect("email regex")
        });
        result = email_regex.replace_all(&result, "[EMAIL]").into_owned();
    }
    result
}

fn scrub_value(value: &JsonLite, diagnostic: bool, depth: usize) -> JsonLite {
    if depth > 32 {
        return JsonLite::String(REDACTED.to_owned());
    }
    match value {
        JsonLite::String(text) => JsonLite::String(redact_text(text, diagnostic, depth + 1)),
        JsonLite::Array(items) => JsonLite::Array(
            items
                .iter()
                .map(|item| scrub_value(item, diagnostic, depth + 1))
                .collect(),
        ),
        JsonLite::Object(entries) => JsonLite::Object(
            entries
                .iter()
                .map(|(key, item)| {
                    let scrubbed = if should_redact_field(key, item, diagnostic) {
                        JsonLite::String(REDACTED.to_owned())
                    } else {
                        scrub_value(item, diagnostic, depth + 1)
                    };
                    (key.clone(), scrubbed)
                })
                .collect(),
        ),
        JsonLite::Bool(flag) => JsonLite::Bool(*flag),
        JsonLite::Null => JsonLite::Null,
        JsonLite::Number(raw) => JsonLite::Number(raw.clone()),
    }
}

fn redact_plain_text(text: &str, diagnostic: bool) -> String {
    let redacted = redact_values(text, diagnostic);
    redacted
        .split('\n')
        .map(|line| {
            let line = line.strip_suffix('\r').unwrap_or(line);
            let unsafe_line = field_keys(line).iter().any(|field| {
                should_redact_key(&field.key, diagnostic)
                    && (field.quoted || diagnostic || !line[field.end..].starts_with(REDACTED))
            });
            if unsafe_line {
                REDACTED.to_owned()
            } else {
                line.to_owned()
            }
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn json_fragment_end(text: &str, start: usize) -> usize {
    let bytes = text.as_bytes();
    let mut nesting = 0i32;
    let mut quoted = false;
    let mut escaped = false;
    let mut index = start;
    while index < bytes.len() {
        let byte = bytes[index];
        if quoted {
            if escaped {
                escaped = false;
            } else if byte == b'\\' {
                escaped = true;
            } else if byte == b'"' {
                quoted = false;
            }
        } else if byte == b'"' {
            quoted = true;
        } else if byte == b'{' || byte == b'[' {
            nesting += 1;
        } else if byte == b'}' || byte == b']' {
            nesting -= 1;
            if nesting == 0 {
                return index + 1;
            }
        }
        index += 1;
    }
    text.len()
}

fn byte_index_after(text: &str, byte_index: usize) -> usize {
    let mut index = byte_index;
    while index < text.len() && !text.is_char_boundary(index) {
        index += 1;
    }
    index
}

fn redact_text(text: &str, diagnostic: bool, depth: usize) -> String {
    if depth > 32 {
        return REDACTED.to_owned();
    }
    if let Some(parsed) = JsonLite::parse(text) {
        if matches!(parsed, JsonLite::Object(_) | JsonLite::Array(_)) {
            return scrub_value(&parsed, diagnostic, depth + 1).stringify(false);
        }
    }
    let source = redact_values(text, diagnostic);
    let mut chunks: Vec<String> = Vec::new();
    let mut cursor = 0usize;
    let mut index = 0usize;
    while index < source.len() {
        if source[index..].starts_with(REDACTED) {
            index = byte_index_after(&source, index + REDACTED.len());
            continue;
        }
        let byte = source.as_bytes()[index];
        if byte != b'{' && byte != b'[' {
            index += 1;
            continue;
        }
        let prefix = &source[cursor..index];
        let mut end = json_fragment_end(&source, index);
        let line_prefix = prefix.rsplit('\n').next().unwrap_or("");
        let sensitive_value = field_keys(line_prefix)
            .iter()
            .any(|field| should_redact_key(&field.key, diagnostic));
        if sensitive_value {
            end = source[end..]
                .find('\n')
                .map(|offset| end + offset)
                .unwrap_or(source.len());
        }
        let fragment = &source[index..end];
        chunks.push(redact_plain_text(prefix, diagnostic));
        match JsonLite::parse(fragment) {
            Some(parsed) if !sensitive_value => {
                chunks.push(scrub_value(&parsed, diagnostic, depth + 1).stringify(false));
            }
            Some(_) => chunks.push(REDACTED.to_owned()),
            None => {
                let has_sensitive_key = field_keys(fragment)
                    .iter()
                    .any(|field| should_redact_key(&field.key, diagnostic));
                if sensitive_value || has_sensitive_key {
                    chunks.push(REDACTED.to_owned());
                } else {
                    chunks.push(redact_plain_text(fragment, diagnostic));
                }
            }
        }
        cursor = end;
        index = byte_index_after(&source, end);
    }
    chunks.push(redact_plain_text(&source[cursor..], diagnostic));
    chunks.concat()
}

pub(crate) fn redact_feedback_text(text: &str, diagnostic: bool) -> String {
    redact_text(text, diagnostic, 0)
}
