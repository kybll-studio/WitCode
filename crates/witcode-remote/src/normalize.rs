//! Remote connection error normalization and connection log sanitization.
//!
//! Mirrors upstream `packages/shared/src/source-server/connectionErrors.ts` and
//! `connectionLog.ts`: every user-visible connection log is self-contained and
//! sanitized so credentials, tokens, URLs, UUIDs and paths never leak.

use std::sync::OnceLock;

use regex::Regex;

use crate::codes::*;
use crate::error::ServiceError;

fn regex_cell(cell: &'static OnceLock<Regex>, pattern: &str) -> &'static Regex {
    cell.get_or_init(|| Regex::new(pattern).expect("static sanitization regex must compile"))
}

fn is_phase_code_value(code: &str) -> bool {
    matches!(
        code,
        REMOTE_DOWNLOAD_FAILED
            | REMOTE_UPLOAD_FAILED
            | REMOTE_PREFLIGHT_FAILED
            | REMOTE_INSTALL_FAILED
    )
}

fn phase_code(phase: &str) -> Option<&'static str> {
    match phase {
        "download" => Some(REMOTE_DOWNLOAD_FAILED),
        "upload" => Some(REMOTE_UPLOAD_FAILED),
        "preflight" => Some(REMOTE_PREFLIGHT_FAILED),
        "extract" | "verify-archive" | "verify" | "restart" | "install" => {
            Some(REMOTE_INSTALL_FAILED)
        }
        _ => None,
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemoteConnectionFailure {
    pub code: String,
    pub message: String,
    pub retryable: Option<bool>,
}

pub fn normalize_remote_connection_error(
    error: &ServiceError,
    phase: Option<&str>,
) -> RemoteConnectionFailure {
    let sanitized_message = {
        let sanitized = sanitize_remote_connection_log(&error.message, &[]);
        if sanitized.is_empty() {
            "Remote connection failed".to_owned()
        } else {
            sanitized
        }
    };

    if let Some(code) = error.code.as_deref() {
        if is_public_witcode_error_code(code)
            && code != REMOTE_CONNECTION_UNKNOWN
            && !is_phase_code_value(code)
        {
            return RemoteConnectionFailure {
                code: code.to_owned(),
                message: sanitized_message,
                retryable: error.retryable,
            };
        }
    }

    let raw_code = error.code.clone().unwrap_or_default();
    let mut code: Option<&'static str> = match raw_code.as_str() {
        "ECONNREFUSED" | "EHOSTUNREACH" | "ENETUNREACH" | "ECONNRESET" => {
            Some(REMOTE_HOST_UNREACHABLE)
        }
        "ETIMEDOUT" => Some(REMOTE_CONNECTION_TIMEOUT),
        "ENOTFOUND" | "EAI_AGAIN" => Some(REMOTE_HOST_NOT_FOUND),
        "ENOSPC" => Some(REMOTE_SPACE_INSUFFICIENT),
        "EACCES" | "EPERM" => Some(REMOTE_PERMISSION_DENIED),
        "ABORT_ERR" => Some(REMOTE_CONNECTION_CANCELED),
        "ERR_SSH_HOST_KEY_MISMATCH" => Some(REMOTE_HOST_KEY_CHANGED),
        _ => None,
    };
    let message = &error.message;
    if code.is_none()
        && regex_cell(
            &AUTH_FAILED_RE,
            r"(?i)all configured authentication methods failed|authentication failed|SSH\s*认证失败",
        )
        .is_match(message)
    {
        code = Some(REMOTE_AUTHENTICATION_FAILED);
    }
    if code.is_none()
        && regex_cell(
            &HOST_UNREACHABLE_RE,
            r"(?i)\b(?:ECONNREFUSED|EHOSTUNREACH|ENETUNREACH|ECONNRESET)\b|connection refused|no route to host",
        )
        .is_match(message)
    {
        code = Some(REMOTE_HOST_UNREACHABLE);
    }
    let install_phase_failure = phase
        .and_then(phase_code)
        .is_some_and(|value| value == REMOTE_INSTALL_FAILED);
    if code.is_none()
        && (regex_cell(&ETIMEDOUT_RE, r"(?i)\bETIMEDOUT\b").is_match(message)
            || (!install_phase_failure
                && regex_cell(&TIMEOUT_RE, r"(?i)timed? out|timeout").is_match(message)))
    {
        code = Some(REMOTE_CONNECTION_TIMEOUT);
    }
    if code.is_none()
        && regex_cell(
            &HOST_NOT_FOUND_RE,
            r"(?i)\b(?:ENOTFOUND|EAI_AGAIN)\b|could not resolve hostname",
        )
        .is_match(message)
    {
        code = Some(REMOTE_HOST_NOT_FOUND);
    }
    if code.is_none()
        && regex_cell(&NO_SPACE_RE, r"(?i)no space left on device|\bENOSPC\b").is_match(message)
    {
        code = Some(REMOTE_SPACE_INSUFFICIENT);
    }
    if code.is_none()
        && regex_cell(
            &PERMISSION_RE,
            r"(?i)permission denied|read-only file system",
        )
        .is_match(message)
    {
        code = Some(REMOTE_PERMISSION_DENIED);
    }
    if code.is_none()
        && regex_cell(
            &HOST_KEY_RE,
            r"REMOTE HOST IDENTIFICATION HAS CHANGED|host key verification failed",
        )
        .is_match(message)
    {
        code = Some(REMOTE_HOST_KEY_CHANGED);
    }

    let final_code = code
        .or_else(|| phase.and_then(phase_code))
        .unwrap_or(REMOTE_CONNECTION_UNKNOWN);
    RemoteConnectionFailure {
        code: final_code.to_owned(),
        message: sanitized_message,
        retryable: error.retryable,
    }
}

static AUTH_FAILED_RE: OnceLock<Regex> = OnceLock::new();
static HOST_UNREACHABLE_RE: OnceLock<Regex> = OnceLock::new();
static ETIMEDOUT_RE: OnceLock<Regex> = OnceLock::new();
static TIMEOUT_RE: OnceLock<Regex> = OnceLock::new();
static HOST_NOT_FOUND_RE: OnceLock<Regex> = OnceLock::new();
static NO_SPACE_RE: OnceLock<Regex> = OnceLock::new();
static PERMISSION_RE: OnceLock<Regex> = OnceLock::new();
static HOST_KEY_RE: OnceLock<Regex> = OnceLock::new();

static PEM_RE: OnceLock<Regex> = OnceLock::new();
static QUOTED_HEADER_RE: OnceLock<Regex> = OnceLock::new();
static BARE_HEADER_RE: OnceLock<Regex> = OnceLock::new();
static BEARER_RE: OnceLock<Regex> = OnceLock::new();
static KEY_VALUE_SECRET_RE: OnceLock<Regex> = OnceLock::new();
static UUID_RE: OnceLock<Regex> = OnceLock::new();
static URL_RE: OnceLock<Regex> = OnceLock::new();
static QUOTED_WIN_PATH_RE: OnceLock<Regex> = OnceLock::new();
static QUOTED_POSIX_PATH_RE: OnceLock<Regex> = OnceLock::new();
static BARE_WIN_PATH_RE: OnceLock<Regex> = OnceLock::new();
static BARE_POSIX_PATH_RE: OnceLock<Regex> = OnceLock::new();
static ANSI_RE: OnceLock<Regex> = OnceLock::new();
static TRANSFER_PREFIX_RE: OnceLock<Regex> = OnceLock::new();
static DOWNLOAD_PROGRESS_RE: OnceLock<Regex> = OnceLock::new();
static UPLOAD_PROGRESS_RE: OnceLock<Regex> = OnceLock::new();

fn replace_secret_token(message: &str, secret: &str) -> String {
    if secret.is_empty() {
        return message.to_owned();
    }
    let first_is_word = secret
        .chars()
        .next()
        .is_some_and(|ch| ch.is_ascii_alphanumeric() || ch == '_');
    let last_is_word = secret
        .chars()
        .last()
        .is_some_and(|ch| ch.is_ascii_alphanumeric() || ch == '_');
    let mut result = String::with_capacity(message.len());
    let mut cursor = 0usize;
    while let Some(found) = message[cursor..].find(secret) {
        let start = cursor + found;
        let end = start + secret.len();
        let before_ok = if first_is_word {
            start == 0
                || !message[..start]
                    .chars()
                    .next_back()
                    .is_some_and(|ch| ch.is_ascii_alphanumeric() || ch == '_')
        } else {
            true
        };
        let after_ok = if last_is_word {
            end == message.len()
                || !message[end..]
                    .chars()
                    .next()
                    .is_some_and(|ch| ch.is_ascii_alphanumeric() || ch == '_')
        } else {
            true
        };
        if before_ok && after_ok {
            result.push_str(&message[cursor..start]);
            result.push_str("[redacted]");
            cursor = end;
        } else {
            let advance = start + secret.chars().next().map(char::len_utf8).unwrap_or(1);
            result.push_str(&message[cursor..advance]);
            cursor = advance;
        }
    }
    result.push_str(&message[cursor..]);
    result
}

/// Sanitizes a user-visible remote connection log line.
pub fn sanitize_remote_connection_log(message: &str, secrets: &[String]) -> String {
    let mut result = message.to_owned();
    let mut secret_list: Vec<&String> = secrets.iter().filter(|s| !s.is_empty()).collect();
    secret_list.sort_by_key(|secret| std::cmp::Reverse(secret.len()));
    for secret in secret_list {
        result = replace_secret_token(&result, secret);
    }
    result = regex_cell(&PEM_RE, r"(?s)-----BEGIN .*?-----END [^-]+-----")
        .replace_all(&result, "[redacted]")
        .into_owned();
    result = regex_cell(
        &QUOTED_HEADER_RE,
        r#"(?i)(["'](?:authorization|(?:set-)?cookie)["'][ \t]*[:=][ \t]*)(?:"(?:\\.|[^"\\\r\n])*"|'(?:\\.|[^'\\\r\n])*'|[^\r\n]*)"#,
    )
    .replace_all(&result, "${1}[redacted]")
    .into_owned();
    result = regex_cell(
        &BARE_HEADER_RE,
        r"(?i)(\b(?:authorization|(?:set-)?cookie)[ \t]*[:=][ \t]*)[^\r\n]*",
    )
    .replace_all(&result, "${1}[redacted]")
    .into_owned();
    result = regex_cell(&BEARER_RE, r#"(?i)\b(Bearer|Basic)[ \t]+[^\s,\"'};]+"#)
        .replace_all(&result, "${1} [redacted]")
        .into_owned();
    result = regex_cell(
        &KEY_VALUE_SECRET_RE,
        r#"(?i)(["']?(?:[\w-]*token|[\w-]*api[_-]?key|[\w-]*secret|password|passphrase|privateKey|credentialRef|credentialId|profileId|sourceServerId|serverId|deviceId)["']?\s*[:=]\s*)(?:"(?:\\.|[^"\\])*"|'(?:\\.|[^'\\])*'|[^\s,;}]+)"#,
    )
    .replace_all(&result, "${1}[redacted]")
    .into_owned();
    result = regex_cell(
        &UUID_RE,
        r"\b[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}\b",
    )
    .replace_all(&result, "[redacted]")
    .into_owned();
    result = regex_cell(
        &URL_RE,
        r#"(?i)(?:https?|wss?|file|unix|npipe|tcp)://[^\s"'<>]+"#,
    )
    .replace_all(&result, "[redacted-url]")
    .into_owned();
    result = regex_cell(
        &QUOTED_WIN_PATH_RE,
        r#""(?:~?/|[A-Za-z]:[\\/]|\\\\)(?:\\[^\r\n]|[^"\\\r\n])*""#,
    )
    .replace_all(&result, "\"[redacted-path]\"")
    .into_owned();
    result = regex_cell(
        &QUOTED_POSIX_PATH_RE,
        r#"'(?:~?/|[A-Za-z]:[\\/]|\\\\)[^'\r\n]*'"#,
    )
    .replace_all(&result, "'[redacted-path]'")
    .into_owned();
    result = regex_cell(&BARE_WIN_PATH_RE, r#"(?:[A-Za-z]:[\\/]|\\\\)[^\r\n"'<>]+"#)
        .replace_all(&result, "[redacted-path]")
        .into_owned();
    result = regex_cell(
        &BARE_POSIX_PATH_RE,
        r#"(^|[\s("'=:\[])(~?/[^\r\n"'<>),;]+)"#,
    )
    .replace_all(&result, "${1}[redacted-path]")
    .into_owned();
    result = regex_cell(&ANSI_RE, r"\x1b\[[0-9;]*[A-Za-z]")
        .replace_all(&result, "")
        .into_owned();
    result.trim().to_owned()
}

/// Transfer progress key so repeated download/upload progress lines collapse
/// to the latest entry in operation logs (upstream `getRemoteTransferProgressKey`).
pub fn remote_transfer_progress_key(message: &str) -> Option<String> {
    let stripped =
        regex_cell(&TRANSFER_PREFIX_RE, r"^\[source-server:[^\]]+\]\s*").replace(message, "");
    if let Some(captures) = regex_cell(
        &DOWNLOAD_PROGRESS_RE,
        r"(?i)^download progress:\s*(?:\[([^\]]+)\])?",
    )
    .captures(&stripped)
    {
        let key = captures
            .get(1)
            .map(|value| value.as_str().trim().to_owned())
            .unwrap_or_default();
        return Some(format!("download:{key}"));
    }
    if let Some(captures) = regex_cell(
        &UPLOAD_PROGRESS_RE,
        r"(?i)^upload progress(?:\s*\[([^\]]+)\])?(?:\s*\((.+)\))?:",
    )
    .captures(&stripped)
    {
        let first = captures
            .get(1)
            .map(|value| value.as_str().trim().to_owned())
            .unwrap_or_default();
        let second = captures
            .get(2)
            .map(|value| value.as_str().trim().to_owned())
            .unwrap_or_default();
        return Some(format!("upload:{first}:{second}"));
    }
    None
}

pub fn remote_connection_failure_log_level(code: &str) -> &'static str {
    if matches!(
        code,
        SOURCE_SERVER_INSTALL_REQUIRED
            | SOURCE_SERVER_UPDATE_IN_PROGRESS
            | REMOTE_CONNECTION_CANCELED
            | REMOTE_BIND_CANCELED
    ) {
        "info"
    } else {
        "error"
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sanitizes_secrets_headers_urls_and_uuids() {
        let secret = "s3cr3t-pass";
        let input = format!(
            "login failed for password={secret} Authorization: Bearer abc.def at https://host.example/path id 123e4567-e89b-12d3-a456-426614174000"
        );
        let sanitized = sanitize_remote_connection_log(&input, &[secret.to_owned()]);
        assert!(!sanitized.contains(secret));
        assert!(!sanitized.contains("abc.def"));
        assert!(!sanitized.contains("host.example"));
        assert!(!sanitized.contains("123e4567-e89b-12d3-a456-426614174000"));
        assert!(sanitized.contains("[redacted]"));
    }

    #[test]
    fn secret_token_boundaries_respect_word_chars() {
        let sanitized = sanitize_remote_connection_log("device dev endpoint", &["dev".to_owned()]);
        assert!(sanitized.contains("device"));
        assert!(sanitized.contains("[redacted]"));
    }

    #[test]
    fn normalizes_known_error_codes() {
        let error =
            ServiceError::new("ssh: connect to host example.com port 22: Connection refused");
        let failure = normalize_remote_connection_error(&error, None);
        assert_eq!(failure.code, REMOTE_HOST_UNREACHABLE);
    }
}
