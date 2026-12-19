//! Port of the shared `logRedaction.ts` (feedback log upload redaction).
//!
//! The upstream implementation relies on a few JS regex features (lookbehind,
//! backreferences) that Rust's `regex` crate does not support; those scanners
//! are written by hand below, while the remaining rules use close regexes.

use std::sync::OnceLock;

use regex::{Captures, Regex};

use super::json_lite::JsonLite;
use super::privacy::is_token_count_key_name;

pub(crate) const LOG_REDACTED_PLACEHOLDER: &str = "***REDACTED***";
const REDACTED: &str = LOG_REDACTED_PLACEHOLDER;
const MAX_JSON_REDACTION_DEPTH: usize = 256;
const JSON_DEPTH_EXCEEDED_LINE: &str =
    r#"{"exportRedaction":"line replaced: JSON nested deeper than 256 levels"}"#;

fn regex(pattern: &str, case_insensitive: bool) -> Regex {
    let mut builder = regex::RegexBuilder::new(pattern);
    builder.case_insensitive(case_insensitive);
    builder.build().expect("valid log redaction regex")
}

static SENSITIVE_KEY_NAME: OnceLock<Regex> = OnceLock::new();
static NON_SENSITIVE_KEY_NAME: OnceLock<Regex> = OnceLock::new();
static PRIVATE_KEY_BLOCK: OnceLock<Regex> = OnceLock::new();
static SENSITIVE_ASSIGNMENT_STYLE: OnceLock<Regex> = OnceLock::new();
static SENSITIVE_HEADER_STYLE: OnceLock<Regex> = OnceLock::new();
static BEARER_TOKEN: OnceLock<Regex> = OnceLock::new();
static QUERY_TOKEN: OnceLock<Regex> = OnceLock::new();
static CONNECTION_STRING_CREDENTIALS: OnceLock<Regex> = OnceLock::new();
static USER_PATH: OnceLock<Regex> = OnceLock::new();

fn sensitive_key_name_regex() -> &'static Regex {
    SENSITIVE_KEY_NAME.get_or_init(|| {
        regex(
            r"(?:password|passwd|pwd|secret|token|credential|api(?:_|-)?key|access(?:_|-)?key|private(?:_|-)?key|auth|cookie|dsn|conn(?:ection)?(?:_|-)?str(?:ing)?|database(?:_|-)?url|db(?:_|-)?url)",
            true,
        )
    })
}

fn non_sensitive_key_name_regex() -> &'static Regex {
    NON_SENSITIVE_KEY_NAME.get_or_init(|| {
        regex(
            r"^(?:public(?:_|-)?key|keywords?|tokenizer|build(?:_|-)?snapshot|author(?:s|ity|ed)?)$",
            true,
        )
    })
}

pub(crate) fn is_sensitive_key_name(key_name: &str) -> bool {
    if is_token_count_key_name(key_name) || non_sensitive_key_name_regex().is_match(key_name) {
        return false;
    }
    sensitive_key_name_regex().is_match(key_name)
}

pub(crate) fn redact_private_key_blocks(text: &str, placeholder: &str) -> String {
    let regex = PRIVATE_KEY_BLOCK.get_or_init(|| {
        Regex::new(r"-----BEGIN [A-Z0-9 ]*PRIVATE KEY-----(?:[A-Za-z0-9+/=\s\\:,.-]*?-----END [A-Z0-9 ]*PRIVATE KEY-----|[^\r\n]*)")
            .expect("private key regex")
    });
    regex.replace_all(text, placeholder).into_owned()
}

fn redact_value(raw_value: &str, quote_bare_value: bool) -> String {
    let leading_len = raw_value.len() - raw_value.trim_start().len();
    let trailing_len = raw_value.len() - raw_value.trim_end().len();
    let leading = &raw_value[..leading_len];
    let trailing = &raw_value[raw_value.len() - trailing_len..];
    let core = raw_value.trim();
    let quote = if core.len() >= 2 && core.starts_with('"') && core.ends_with('"') {
        "\""
    } else if core.len() >= 2 && core.starts_with('\'') && core.ends_with('\'') {
        "'"
    } else if quote_bare_value {
        "\""
    } else {
        ""
    };
    let redacted = if quote.is_empty() {
        REDACTED.to_owned()
    } else {
        format!("{quote}{REDACTED}{quote}")
    };
    format!("{leading}{redacted}{trailing}")
}

fn redact_header_value(raw_value: &str) -> String {
    let trimmed = raw_value.trim();
    if trimmed.len() >= 7 && trimmed[..7].eq_ignore_ascii_case("bearer ") {
        return format!("Bearer {REDACTED}");
    }
    if trimmed.len() >= 7 && trimmed[..7].eq_ignore_ascii_case("bearer\t") {
        return format!("Bearer {REDACTED}");
    }
    if let Some(rest) = trimmed
        .strip_prefix("Bearer")
        .or_else(|| trimmed.strip_prefix("bearer"))
        .or_else(|| trimmed.strip_prefix("BEARER"))
    {
        if rest.starts_with(char::is_whitespace) && !rest.trim().is_empty() {
            return format!("Bearer {REDACTED}");
        }
    }
    REDACTED.to_owned()
}

fn redact_connection_string_credentials(text: &str) -> String {
    let regex = CONNECTION_STRING_CREDENTIALS.get_or_init(|| {
        regex(
            r"\b([a-z][a-z0-9+.-]*://)([^:/\s]*):([^/\s]+)@([^@/\s])",
            true,
        )
    });
    regex
        .replace_all(text, |caps: &Captures| {
            format!("{}{}:{}@{}", &caps[1], REDACTED, REDACTED, &caps[4])
        })
        .into_owned()
}

fn find_bracketed_value_end(content: &str, start: usize) -> Option<usize> {
    let bytes = content.as_bytes();
    let mut depth = 0i32;
    let mut string_quote = 0u8;
    let mut index = start;
    while index < bytes.len() {
        let character = bytes[index];
        if character == b'\n' || character == b'\r' {
            return None;
        }
        if string_quote != 0 {
            if character == b'\\' {
                index += 2;
                continue;
            }
            if character == string_quote {
                string_quote = 0;
            }
            index += 1;
            continue;
        }
        if character == b'"' || character == b'\'' {
            string_quote = character;
        } else if character == b'{' || character == b'[' {
            depth += 1;
        } else if character == b'}' || character == b']' {
            depth -= 1;
            if depth == 0 {
                return Some(index + 1);
            }
        }
        index += 1;
    }
    None
}

#[derive(Debug, Clone)]
struct JsonStyleMatch {
    end: usize,
    quote: char,
    key: String,
    value_start: usize,
    raw_value: String,
}

fn match_json_style_at(content: &str, start: usize) -> Option<JsonStyleMatch> {
    let bytes = content.as_bytes();
    let quote_byte = *bytes.get(start)?;
    if quote_byte != b'"' && quote_byte != b'\'' {
        return None;
    }
    let mut index = start + 1;
    while index < bytes.len() && bytes[index] != quote_byte {
        index += 1;
    }
    if index >= bytes.len() {
        return None;
    }
    let key = content[start + 1..index].to_owned();
    if key.is_empty()
        || !key
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'.' | b'-'))
    {
        return None;
    }
    let quote_char = quote_byte as char;
    index += 1;
    while index < bytes.len() && (bytes[index] as char).is_whitespace() {
        index += 1;
    }
    if bytes.get(index) != Some(&b':') {
        return None;
    }
    index += 1;
    while index < bytes.len() && (bytes[index] as char).is_whitespace() {
        index += 1;
    }
    let value_start = index;
    let raw_value: String = if bytes.get(index) == Some(&b'"') {
        index += 1;
        while index < bytes.len() {
            if bytes[index] == b'\\' {
                index += 2;
                continue;
            }
            if bytes[index] == b'"' {
                index += 1;
                break;
            }
            index += 1;
        }
        content[value_start..index].to_owned()
    } else if bytes.get(index) == Some(&b'\'') {
        index += 1;
        while index < bytes.len() {
            if bytes[index] == b'\\' {
                index += 2;
                continue;
            }
            if bytes[index] == b'\'' {
                index += 1;
                break;
            }
            index += 1;
        }
        content[value_start..index].to_owned()
    } else if matches!(bytes.get(index), Some(b'[') | Some(b'{')) {
        index += 1;
        content[value_start..index].to_owned()
    } else {
        while index < bytes.len() && !matches!(bytes[index], b',' | b'\r' | b'\n' | b'}' | b']') {
            index += 1;
        }
        if index == value_start {
            return None;
        }
        content[value_start..index].to_owned()
    };
    let _ = quote_char;
    Some(JsonStyleMatch {
        end: index,
        quote: quote_char,
        key,
        value_start,
        raw_value,
    })
}

fn redact_json_style_values(content: &str) -> String {
    let mut output = String::new();
    let mut cursor = 0usize;
    let mut index = 0usize;
    while index < content.len() {
        let Some(found) = match_json_style_at(content, index) else {
            index += 1;
            continue;
        };
        if !is_sensitive_key_name(&found.key) {
            index = found.end.max(index + 1);
            continue;
        }
        let mut value_end = found.value_start + found.raw_value.len();
        let replacement: String = if found.raw_value == "{" || found.raw_value == "[" {
            match find_bracketed_value_end(content, found.value_start) {
                None => {
                    let line_break = content[found.value_start..]
                        .find(['\r', '\n'])
                        .map(|offset| found.value_start + offset)
                        .unwrap_or(content.len());
                    if content[found.value_start + 1..line_break].trim().is_empty() {
                        index = found.end.max(index + 1);
                        continue;
                    }
                    value_end = line_break;
                }
                Some(end) => value_end = end,
            }
            format!("{}{REDACTED}{}", found.quote, found.quote)
        } else {
            redact_value(&found.raw_value, found.quote == '"')
        };
        output.push_str(&content[cursor..found.value_start]);
        output.push_str(&replacement);
        cursor = value_end;
        index = value_end.max(index + 1);
    }
    output.push_str(&content[cursor..]);
    output
}

fn sanitize_sensitive_log_content(raw_content: &str) -> String {
    let with_connections = redact_connection_string_credentials(raw_content);
    let with_json = redact_json_style_values(&with_connections);
    let assignment = SENSITIVE_ASSIGNMENT_STYLE.get_or_init(|| {
        regex(
            r"(?m)^([ \t]*)([A-Za-z0-9_.-]+)([ \t]*=[ \t]*)([^\r\n#]+)",
            false,
        )
    });
    let after_assignment = assignment.replace_all(&with_json, |caps: &Captures| {
        if is_sensitive_key_name(&caps[2]) {
            format!(
                "{}{}{}{}",
                &caps[1],
                &caps[2],
                &caps[3],
                redact_value(&caps[4], false)
            )
        } else {
            caps[0].to_owned()
        }
    });
    let header = SENSITIVE_HEADER_STYLE.get_or_init(|| {
        regex(
            r"(?m)^([ \t]*)([A-Za-z0-9-]+)([ \t]*:[ \t]*)([^\r\n]+)",
            false,
        )
    });
    let after_header = header.replace_all(&after_assignment, |caps: &Captures| {
        if is_sensitive_key_name(&caps[2]) {
            format!(
                "{}{}{}{}",
                &caps[1],
                &caps[2],
                &caps[3],
                redact_header_value(&caps[4])
            )
        } else {
            caps[0].to_owned()
        }
    });
    let bearer = BEARER_TOKEN.get_or_init(|| regex(r#"(Bearer\s+)([^\s"']+)"#, false));
    let after_bearer = bearer.replace_all(&after_header, format!("${{1}}{REDACTED}"));
    let query = QUERY_TOKEN.get_or_init(|| {
        regex(
            r"([?&](?:key|api(?:_|-)?key|access(?:_|-)?token|refresh(?:_|-)?token|token|password|passwd|pwd|secret|client(?:_|-)?secret|auth(?:_|-)?token|session(?:_|-)?token)=)([^&#\s]+)",
            true,
        )
    });
    let after_query = query.replace_all(&after_bearer, format!("${{1}}{REDACTED}"));
    after_query.into_owned()
}

fn is_sensitive_assignment_key_byte(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'.' | b'-')
}

/// Hand-written port of `INLINE_ASSIGNMENT_REGEX` (JS lookbehind/backref).
fn replace_inline_assignments(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut output = String::new();
    let mut cursor = 0usize;
    let mut index = 0usize;
    while index < bytes.len() {
        let previous_ok = index == 0 || {
            let previous = bytes[index - 1];
            !(is_sensitive_assignment_key_byte(previous))
        };
        if !previous_ok || !bytes[index].is_ascii_alphabetic() {
            index += 1;
            continue;
        }
        let mut key_end = index + 1;
        while key_end < bytes.len() && is_sensitive_assignment_key_byte(bytes[key_end]) {
            key_end += 1;
        }
        let mut separator_end = key_end;
        while separator_end < bytes.len()
            && (bytes[separator_end] == b' ' || bytes[separator_end] == b'\t')
        {
            separator_end += 1;
        }
        if bytes.get(separator_end) != Some(&b'=') {
            index += 1;
            continue;
        }
        separator_end += 1;
        while separator_end < bytes.len()
            && (bytes[separator_end] == b' ' || bytes[separator_end] == b'\t')
        {
            separator_end += 1;
        }
        let key = &text[index..key_end];
        let Some((value_end, raw_value)) = match_inline_value(text, separator_end) else {
            index += 1;
            continue;
        };
        if is_sensitive_key_name(key) {
            output.push_str(&text[cursor..index]);
            output.push_str(key);
            output.push_str(&text[key_end..separator_end]);
            output.push_str(&redact_value(raw_value, false));
            cursor = value_end;
            index = value_end;
        } else {
            index = value_end.max(index + 1);
        }
    }
    output.push_str(&text[cursor..]);
    output
}

fn is_inline_value_follow_boundary(text: &str, position: usize) -> bool {
    match text[position..].chars().next() {
        None => true,
        Some(character) => {
            character.is_whitespace() || matches!(character, ',' | ';' | '&' | '}' | ')' | ']')
        }
    }
}

fn match_inline_value(text: &str, start: usize) -> Option<(usize, &str)> {
    let bytes = text.as_bytes();
    let first = *bytes.get(start)?;
    if first == b'"' {
        let mut index = start + 1;
        while index < bytes.len() {
            match bytes[index] {
                b'\\' => index += 2,
                b'"' => {
                    let end = index + 1;
                    if is_inline_value_follow_boundary(text, end) {
                        return Some((end, &text[start..end]));
                    }
                    break;
                }
                b'\r' | b'\n' => break,
                _ => index += 1,
            }
        }
    } else if first == b'\'' {
        let mut index = start + 1;
        while index < bytes.len()
            && bytes[index] != b'\''
            && bytes[index] != b'\r'
            && bytes[index] != b'\n'
        {
            index += 1;
        }
        if index < bytes.len() && bytes[index] == b'\'' {
            let end = index + 1;
            if is_inline_value_follow_boundary(text, end) {
                return Some((end, &text[start..end]));
            }
        }
    }
    // \"...\" escaped-quote form
    if first == b'\\' && bytes.get(start + 1) == Some(&b'"') {
        let mut index = start + 2;
        while index < bytes.len() {
            if bytes[index] == b'\\' {
                if bytes.get(index + 1) == Some(&b'"') {
                    let end = index + 2;
                    return Some((end, &text[start..end]));
                }
                index += 2;
                continue;
            }
            if bytes[index] == b'"' || bytes[index] == b'\r' || bytes[index] == b'\n' {
                break;
            }
            index += 1;
        }
    }
    // bare value
    let mut index = start;
    while index < bytes.len() {
        let byte = bytes[index];
        if byte.is_ascii_whitespace() || matches!(byte, b',' | b';' | b'&' | b'"' | b'\'' | b'\\') {
            break;
        }
        index += 1;
    }
    if index > start {
        Some((index, &text[start..index]))
    } else {
        None
    }
}

fn sanitize_diagnostic_text_value(text: &str) -> String {
    let sanitized = sanitize_sensitive_log_content(text);
    replace_inline_assignments(&sanitized)
}

fn user_path_regex() -> &'static Regex {
    USER_PATH.get_or_init(|| {
        regex(
            r#"(?i)(^|[^A-Za-z0-9_.-])(?:/(?:Users|home)/|[a-z]:\\{1,2}Users\\{1,2})[^\s"'<>]*[^\s"'<>\\]"#,
            false,
        )
    })
}

fn apply_user_path_redaction(text: &str) -> String {
    let regex = user_path_regex();
    regex
        .replace_all(text, |caps: &Captures| format!("{}[USER_PATH]", &caps[1]))
        .into_owned()
}

// ── Structured JSON line redaction ──────────────────────────────────────────

#[derive(Debug)]
enum JsonRedactionResult {
    Invalid,
    Unchanged,
    Changed(String),
}

struct RedactionState<'a> {
    changed: bool,
    text_rule: &'a dyn Fn(&str) -> String,
}

#[derive(Debug)]
struct DepthExceeded;

fn is_word_dollar_dash_key(key: &str) -> bool {
    key.bytes()
        .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'$' | b'.' | b'-'))
}

fn redact_json_object_key(
    key: &str,
    source_keys: &[String],
    result_keys: &mut Vec<String>,
    next_suffix: &mut std::collections::HashMap<String, usize>,
    state: &mut RedactionState<'_>,
    sensitive: bool,
) -> String {
    let sanitized: String = if sensitive {
        REDACTED.to_owned()
    } else {
        if is_word_dollar_dash_key(key) {
            return key.to_owned();
        }
        let candidate = (state.text_rule)(key);
        if candidate == key {
            return key.to_owned();
        }
        candidate
    };
    state.changed = true;
    let mut index = next_suffix.get(&sanitized).copied().unwrap_or(1);
    let mut candidate = if index == 1 {
        sanitized.clone()
    } else {
        format!("{sanitized} ({index})")
    };
    while result_keys.contains(&candidate) || source_keys.contains(&candidate) {
        index += 1;
        candidate = format!("{sanitized} ({index})");
    }
    next_suffix.insert(sanitized, index + 1);
    result_keys.push(candidate.clone());
    candidate
}

fn redact_json_string_value(value: &str, state: &mut RedactionState<'_>, depth: usize) -> String {
    let trimmed = value.trim();
    if trimmed.starts_with('{') || trimmed.starts_with('[') {
        match redact_json_text(trimmed, depth + 1, state.text_rule) {
            JsonRedactionResult::Unchanged => return value.to_owned(),
            JsonRedactionResult::Changed(text) => {
                state.changed = true;
                return text;
            }
            JsonRedactionResult::Invalid => {}
        }
    }
    let sanitized = (state.text_rule)(value);
    if sanitized != value {
        state.changed = true;
    }
    sanitized
}

fn redact_json_value(
    value: &JsonLite,
    sensitive: bool,
    state: &mut RedactionState<'_>,
    depth: usize,
) -> Result<JsonLite, DepthExceeded> {
    if depth > MAX_JSON_REDACTION_DEPTH {
        return Err(DepthExceeded);
    }
    match value {
        JsonLite::String(text) => {
            if sensitive {
                state.changed = true;
                Ok(JsonLite::String(REDACTED.to_owned()))
            } else {
                Ok(JsonLite::String(redact_json_string_value(
                    text, state, depth,
                )))
            }
        }
        JsonLite::Number(raw) => {
            if sensitive {
                state.changed = true;
                Ok(JsonLite::String(REDACTED.to_owned()))
            } else {
                Ok(JsonLite::Number(raw.clone()))
            }
        }
        JsonLite::Array(items) => {
            let mut mapped = Vec::with_capacity(items.len());
            for item in items {
                mapped.push(redact_json_value(item, sensitive, state, depth + 1)?);
            }
            Ok(JsonLite::Array(mapped))
        }
        JsonLite::Object(entries) => {
            let source_keys: Vec<String> = entries.iter().map(|(key, _)| key.clone()).collect();
            let mut result_keys: Vec<String> = Vec::new();
            let mut next_suffix: std::collections::HashMap<String, usize> =
                std::collections::HashMap::new();
            let mut output: Vec<(String, JsonLite)> = Vec::with_capacity(entries.len());
            for (key, item) in entries {
                let output_key = redact_json_object_key(
                    key,
                    &source_keys,
                    &mut result_keys,
                    &mut next_suffix,
                    state,
                    sensitive,
                );
                let child_sensitive = sensitive || is_sensitive_key_name(key);
                let output_value = redact_json_value(item, child_sensitive, state, depth + 1)?;
                output.push((output_key, output_value));
            }
            Ok(JsonLite::Object(output))
        }
        JsonLite::Bool(flag) => Ok(JsonLite::Bool(*flag)),
        JsonLite::Null => Ok(JsonLite::Null),
    }
}

fn redact_json_text(
    text: &str,
    depth: usize,
    text_rule: &dyn Fn(&str) -> String,
) -> JsonRedactionResult {
    let Some(parsed) = JsonLite::parse(text) else {
        return JsonRedactionResult::Invalid;
    };
    let mut probe = RedactionState {
        changed: false,
        text_rule,
    };
    if redact_json_value(&parsed, false, &mut probe, depth).is_err() {
        return JsonRedactionResult::Changed(JSON_DEPTH_EXCEEDED_LINE.to_owned());
    }
    if !probe.changed {
        return JsonRedactionResult::Unchanged;
    }
    let mut state = RedactionState {
        changed: false,
        text_rule,
    };
    match redact_json_value(&parsed, false, &mut state, depth) {
        Ok(redacted) => JsonRedactionResult::Changed(redacted.stringify(true)),
        Err(_) => JsonRedactionResult::Changed(JSON_DEPTH_EXCEEDED_LINE.to_owned()),
    }
}

fn sanitize_sensitive_json_line(line: &str, text_rule: &dyn Fn(&str) -> String) -> Option<String> {
    let trimmed = line.trim();
    if !(trimmed.starts_with('[') || trimmed.starts_with('{') || trimmed.starts_with('"')) {
        return None;
    }
    match redact_json_text(trimmed, 0, text_rule) {
        JsonRedactionResult::Invalid => None,
        JsonRedactionResult::Unchanged => Some(line.to_owned()),
        JsonRedactionResult::Changed(text) => {
            let leading_len = line.len() - line.trim_start().len();
            let trailing_len = line.len() - line.trim_end().len();
            let leading = &line[..leading_len];
            let trailing = &line[line.len() - trailing_len..];
            Some(format!("{leading}{text}{trailing}"))
        }
    }
}

fn sanitize_log_lines(chunk: &str, text_rule: &dyn Fn(&str) -> String) -> String {
    let with_private = redact_private_key_blocks(chunk, REDACTED);
    let line_regex = Regex::new(r"[^\r\n]+").expect("line regex");
    line_regex
        .replace_all(&with_private, |caps: &Captures| {
            let line = &caps[0];
            sanitize_sensitive_json_line(line, text_rule).unwrap_or_else(|| text_rule(line))
        })
        .into_owned()
}

pub(crate) fn redact_diagnostic_log_text(text: &str) -> String {
    let sanitized = sanitize_log_lines(text, &sanitize_diagnostic_text_value);
    apply_user_path_redaction(&sanitized)
}
