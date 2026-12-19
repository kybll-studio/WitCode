//! Redaction helpers for stdio stderr diagnostics and display strings.
//!
//! Port of `sanitizeMcpStdioStderr` from `apps/witcode-cli/packages/adapters/src/mcp/index.ts`.
//! Rust's `regex` crate has no backreferences, so quoted-value rules are split into
//! double-quoted and single-quoted expressions.

use regex::Regex;
use std::sync::LazyLock;

const SENSITIVE_KEY: &str = r"(?:[a-z0-9_.-]*[_-])?(?:api[_-]?key|access[_-]?key|secret(?:[_-]?key)?|private[_-]?key|token|password|passwd|pass|mysql_pass|mysql_password)";

struct Patterns {
    vt_control: Regex,
    bearer: Regex,
    authorization: Regex,
    query: Regex,
    json_double: Regex,
    json_single: Regex,
    assignment_double: Regex,
    assignment_single: Regex,
    assignment_quoted: Regex,
    assignment_bare: Regex,
    url_credentials: Regex,
}

fn compile(pattern: &str) -> Regex {
    Regex::new(pattern).expect("static redaction regex must compile")
}

static PATTERNS: LazyLock<Patterns> = LazyLock::new(|| Patterns {
    vt_control: compile(r"\x1b\[[0-?]*[ -/]*[@-~]|\x1b\][^\x07\x1b]*(?:\x07|\x1b\\)|\x1b[@-Z\\-_]"),
    bearer: compile(r#"(?i)(bearer\s+)[^\s"']+"#),
    authorization: compile(r"(?i)(\bauthorization\b\s*[:=]\s*)(bearer\s+)?[^\r\n]+"),
    query: compile(&format!(r"(?i)([?&]{SENSITIVE_KEY}=)[^&\s]+")),
    json_double: compile(&format!(
        r#"(?i)(["']{SENSITIVE_KEY}["']\s*:\s*)"(?:\\.|[^"\\\r\n])*""#
    )),
    json_single: compile(&format!(
        r#"(?i)(['"]{SENSITIVE_KEY}['"]\s*:\s*)'(?:\\.|[^'\\\r\n])*'"#
    )),
    assignment_double: compile(&format!(
        r#"(?i)(\b{SENSITIVE_KEY}\b\s*[:=]\s*)"(?:\\.|[^"\\\r\n])*""#
    )),
    assignment_single: compile(&format!(
        r#"(?i)(\b{SENSITIVE_KEY}\b\s*[:=]\s*)'(?:\\.|[^'\\\r\n])*'"#
    )),
    assignment_quoted: compile(&format!(
        r#"(?i)(\b{SENSITIVE_KEY}\b\s*[:=]\s*)(["']?)[^\s"',;)}}]+"#
    )),
    assignment_bare: compile(&format!(
        r#"(?i)(["']{SENSITIVE_KEY}["']\s*:\s*)["']?[^\s"',;)}}]+"#
    )),
    url_credentials: compile(r"(?i)([a-z][a-z0-9+.-]*://)[^:\s/@]+:[^@\s/]+@"),
});

/// Remove ANSI/VT control sequences (upstream `stripVTControlCharacters` approximation).
pub fn strip_vt_control(text: &str) -> String {
    PATTERNS.vt_control.replace_all(text, "").into_owned()
}

/// Redact credentials and sensitive values from MCP stdio stderr diagnostics.
pub fn sanitize_mcp_stdio_stderr(text: &str) -> String {
    let stripped = strip_vt_control(text);
    let mut result = PATTERNS
        .bearer
        .replace_all(&stripped, "${1}[Redacted]")
        .into_owned();
    result = PATTERNS
        .authorization
        .replace_all(&result, |caps: &regex::Captures<'_>| {
            let prefix = caps.get(1).map_or("", |m| m.as_str());
            let bearer = caps.get(2).map(|m| m.as_str()).unwrap_or("");
            format!("{prefix}{bearer}[Redacted]")
        })
        .into_owned();
    result = PATTERNS
        .query
        .replace_all(&result, "${1}[Redacted]")
        .into_owned();
    result = PATTERNS
        .json_double
        .replace_all(&result, r#"${1}"[Redacted]""#)
        .into_owned();
    result = PATTERNS
        .json_single
        .replace_all(&result, "${1}'[Redacted]'")
        .into_owned();
    result = PATTERNS
        .assignment_double
        .replace_all(&result, r#"${1}"[Redacted]""#)
        .into_owned();
    result = PATTERNS
        .assignment_single
        .replace_all(&result, "${1}'[Redacted]'")
        .into_owned();
    result = PATTERNS
        .assignment_quoted
        .replace_all(&result, "${1}${2}[Redacted]")
        .into_owned();
    result = PATTERNS
        .assignment_bare
        .replace_all(&result, "${1}[Redacted]")
        .into_owned();
    result = PATTERNS
        .url_credentials
        .replace_all(&result, "${1}[Redacted]@")
        .into_owned();
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn redacts_bearer_authorization_and_environment_style_values() {
        let input = "\x1b[31mMCP_TOKEN=abc123\x1b[0m Authorization: Bearer sekret\napi_key: \"hello world\" password='a b'";
        let output = sanitize_mcp_stdio_stderr(input);
        assert!(!output.contains("abc123"));
        assert!(!output.contains("sekret"));
        assert!(!output.contains("hello world"));
        assert!(!output.contains("a b"));
        assert!(output.contains("MCP_TOKEN=[Redacted]"));
        assert!(output.contains("Authorization: Bearer [Redacted]"));
        assert!(output.contains("[Redacted]"));
    }

    #[test]
    fn redacts_query_params_and_url_credentials() {
        let output =
            sanitize_mcp_stdio_stderr("GET https://user:pass@example.com/path?token=abc&x=1");
        assert!(!output.contains("pass@"));
        assert!(!output.contains("token=abc"));
        // Upstream's unquoted assignment rule consumes the remainder of the token once the
        // query param has been replaced; keep parity with `sanitizeMcpStdioStderr`.
        assert_eq!(
            output,
            "GET https://[Redacted]@example.com/path?token=[Redacted]"
        );
    }

    #[test]
    fn strips_vt_sequences_without_touching_plain_text() {
        assert_eq!(strip_vt_control("\x1b[1mready\x1b[0m"), "ready");
        assert_eq!(sanitize_mcp_stdio_stderr("plain message"), "plain message");
    }
}
