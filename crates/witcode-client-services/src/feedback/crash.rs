//! Port of the shared `agentCrashDiagnostic.ts` helpers used by feedback log
//! projection (`sanitizeDiagnosticLog` / `parseAgentProcessExitDiagnostic`).

use std::collections::HashSet;
use std::sync::OnceLock;

use regex::{Captures, Regex};
use serde_json::{json, Value as Json};
use sha2::{Digest, Sha256};

const AGENT_CRASH_ERROR_DETAIL_MAX_LENGTH: usize = 4_000;
const WINDOWS_NATIVE_OUT_OF_MEMORY_EXIT_CODE: u32 = 0xe0000008;

fn regex(pattern: &str, case_insensitive: bool) -> Regex {
    let mut builder = regex::RegexBuilder::new(pattern);
    builder.case_insensitive(case_insensitive);
    builder.build().expect("valid crash regex")
}

fn build_regex(pattern: &str, case_insensitive: bool) -> Regex {
    regex(pattern, case_insensitive)
}

static AUTH_SCHEME: OnceLock<Regex> = OnceLock::new();
static COOKIE_PREFIX: OnceLock<Regex> = OnceLock::new();
static SENSITIVE_ASSIGNMENT: OnceLock<Regex> = OnceLock::new();
static API_KEY: OnceLock<Regex> = OnceLock::new();
static UUID_PATTERN: OnceLock<Regex> = OnceLock::new();
static STACK_LOCATION: OnceLock<Regex> = OnceLock::new();
static POSIX_HOME: OnceLock<Regex> = OnceLock::new();
static WINDOWS_HOME: OnceLock<Regex> = OnceLock::new();
static WINDOWS_ABS_PATH: OnceLock<Regex> = OnceLock::new();
static POSIX_ABS_PATH: OnceLock<Regex> = OnceLock::new();
static KNOWN_PLACEHOLDER: OnceLock<Regex> = OnceLock::new();
static OOM_LINE: OnceLock<Regex> = OnceLock::new();
static PID_PATTERN: OnceLock<Regex> = OnceLock::new();
static EXPLICIT_CODE: OnceLock<Regex> = OnceLock::new();
static IMPLICIT_CODE: OnceLock<Regex> = OnceLock::new();
static SQLITE_DIAGNOSTIC: OnceLock<Regex> = OnceLock::new();

fn windows_abs_path_regex() -> &'static Regex {
    WINDOWS_ABS_PATH.get_or_init(|| {
        build_regex(
            r#"\b[A-Za-z]:[\\/](?:[^\\/\s"'`()\[\]{}<>:]+[\\/])*[^\\/\s"'`()\[\]{}<>:]+"#,
            false,
        )
    })
}

fn posix_abs_path_regex() -> &'static Regex {
    POSIX_ABS_PATH.get_or_init(|| {
        build_regex(
            r#"\/(?:[^\/\s"'`()\[\]{}<>:]+\/)*[^\/\s"'`()\[\]{}<>:]+"#,
            false,
        )
    })
}

fn node_errno_codes() -> &'static HashSet<&'static str> {
    static CODES: OnceLock<HashSet<&'static str>> = OnceLock::new();
    CODES.get_or_init(|| {
        [
            "E2BIG",
            "EACCES",
            "EADDRINUSE",
            "EADDRNOTAVAIL",
            "EAFNOSUPPORT",
            "EAGAIN",
            "EAI_ADDRFAMILY",
            "EAI_AGAIN",
            "EAI_BADFLAGS",
            "EAI_BADHINTS",
            "EAI_CANCELED",
            "EAI_FAIL",
            "EAI_FAMILY",
            "EAI_MEMORY",
            "EAI_NODATA",
            "EAI_NONAME",
            "EAI_OVERFLOW",
            "EAI_PROTOCOL",
            "EAI_SERVICE",
            "EAI_SOCKTYPE",
            "EALREADY",
            "EBADF",
            "EBUSY",
            "ECANCELED",
            "ECHARSET",
            "ECONNABORTED",
            "ECONNREFUSED",
            "ECONNRESET",
            "EDESTADDRREQ",
            "EEXIST",
            "EFAULT",
            "EFBIG",
            "EFTYPE",
            "EHOSTDOWN",
            "EHOSTUNREACH",
            "EILSEQ",
            "EINTR",
            "EINVAL",
            "EIO",
            "EISCONN",
            "EISDIR",
            "ELOOP",
            "EMFILE",
            "EMLINK",
            "EMSGSIZE",
            "ENAMETOOLONG",
            "ENETDOWN",
            "ENETUNREACH",
            "ENFILE",
            "ENOBUFS",
            "ENODATA",
            "ENODEV",
            "ENOENT",
            "ENOMEM",
            "ENONET",
            "ENOPROTOOPT",
            "ENOSPC",
            "ENOSYS",
            "ENOTCONN",
            "ENOTDIR",
            "ENOTEMPTY",
            "ENOTSOCK",
            "ENOTSUP",
            "ENOTTY",
            "ENXIO",
            "EOVERFLOW",
            "EPERM",
            "EPIPE",
            "EPROTO",
            "EPROTONOSUPPORT",
            "EPROTOTYPE",
            "ERANGE",
            "EREMOTEIO",
            "EROFS",
            "ESHUTDOWN",
            "ESOCKTNOSUPPORT",
            "ESPIPE",
            "ESRCH",
            "ETIMEDOUT",
            "ETXTBSY",
            "EXDEV",
            "EBADMSG",
            "ECHILD",
            "EDEADLK",
            "EDOM",
            "EDQUOT",
            "EIDRM",
            "EINPROGRESS",
            "EMULTIHOP",
            "ENETRESET",
            "ENOEXEC",
            "ENOLCK",
            "ENOLINK",
            "ENOMSG",
            "ENOSR",
            "ENOSTR",
            "EOPNOTSUPP",
            "ESTALE",
            "ETIME",
            "EUNATCH",
            "EWOULDBLOCK",
            "EADDRGETNETWORKPARAMS",
            "EBADFAMILY",
            "EBADFLAGS",
            "EBADHINTS",
            "EBADNAME",
            "EBADQUERY",
            "EBADRESP",
            "EBADSTR",
            "ECANCELLED",
            "EDESTRUCTION",
            "EFILE",
            "EFORMERR",
            "ELOADIPHLPAPI",
            "ENONAME",
            "ENOTFOUND",
            "ENOTIMP",
            "ENOTINITIALIZED",
            "EREFUSED",
            "ESERVFAIL",
            "ETIMEOUT",
        ]
        .into_iter()
        .collect()
    })
}

fn truncate_agent_crash_detail(value: &str) -> String {
    if value.chars().count() > AGENT_CRASH_ERROR_DETAIL_MAX_LENGTH {
        value
            .chars()
            .take(AGENT_CRASH_ERROR_DETAIL_MAX_LENGTH)
            .collect()
    } else {
        value.to_owned()
    }
}

fn redact_remaining_absolute_paths(value: &str) -> String {
    let placeholder_regex = KNOWN_PLACEHOLDER
        .get_or_init(|| build_regex(r#"<(?:workspace|home)>[^\s"'`()\[\]{}<>]*"#, false));
    let mut protected: Vec<String> = Vec::new();
    let protected_value = placeholder_regex.replace_all(value, |caps: &Captures| {
        let index = protected.len();
        protected.push(caps[0].to_owned());
        format!("WITCODE_REDACTED_PATH_{index}_TOKEN")
    });
    let after_windows = windows_abs_path_regex().replace_all(&protected_value, "<path>");
    let after_posix = posix_abs_path_regex().replace_all(&after_windows, "<path>");
    let mut result = after_posix.into_owned();
    for (index, item) in protected.iter().enumerate() {
        result = result.replace(&format!("WITCODE_REDACTED_PATH_{index}_TOKEN"), item);
    }
    result
}

fn replace_cookie_secrets(value: &str) -> String {
    let prefix_regex =
        COOKIE_PREFIX.get_or_init(|| build_regex(r#"["']?(?:set-)?cookie["']?\s*[:=]\s*"#, true));
    let mut output = String::new();
    let mut cursor = 0usize;
    let bytes = value.as_bytes();
    for caps in prefix_regex.captures_iter(value) {
        let Some(whole) = caps.get(0) else {
            continue;
        };
        if whole.start() < cursor {
            continue;
        }
        let prefix = whole.as_str();
        let value_start = whole.end();
        let mut quoted_end: Option<(usize, char)> = None;
        if let Some(&quote_byte) = bytes.get(value_start) {
            if quote_byte == b'"' || quote_byte == b'\'' {
                let quote = quote_byte as char;
                let mut index = value_start + 1;
                while index < bytes.len() {
                    let byte = bytes[index];
                    if byte == b'\\' {
                        index += 2;
                        continue;
                    }
                    if byte == quote_byte {
                        quoted_end = Some((index + 1, quote));
                        break;
                    }
                    index += 1;
                }
            }
        }
        output.push_str(&value[cursor..whole.start()]);
        if let Some((end, quote)) = quoted_end {
            output.push_str(prefix);
            output.push(quote);
            output.push_str("<redacted>");
            output.push(quote);
            cursor = end;
        } else {
            let line_end = value[value_start..]
                .find(['\r', '\n'])
                .map(|offset| value_start + offset)
                .unwrap_or(value.len());
            output.push_str(prefix);
            output.push_str("<redacted>");
            cursor = line_end;
        }
    }
    output.push_str(&value[cursor..]);
    output
}

pub(crate) fn redact_agent_diagnostic_secrets(value: &str) -> String {
    let auth_scheme =
        AUTH_SCHEME.get_or_init(|| build_regex(r"\b(Bearer|Basic)\s+[A-Za-z0-9._~+/=-]+", true));
    let after_auth = auth_scheme.replace_all(value, "${1} <redacted>");
    let after_cookie = replace_cookie_secrets(&after_auth);
    let assignment = SENSITIVE_ASSIGNMENT.get_or_init(|| {
        build_regex(
            r#"(["']?(?:api[-_]?key|authorization|cookie|credential|password|secret|token)["']?\s*[:=]\s*)(?:"[^"]*"|'[^']*'|[^\s,;}]+)"#,
            true,
        )
    });
    let after_assignment = assignment.replace_all(&after_cookie, |caps: &Captures| {
        let whole = caps.get(0).map(|m| m.as_str()).unwrap_or("");
        let prefix = caps.get(1).map(|m| m.as_str()).unwrap_or("");
        let quote = whole[prefix.len()..].chars().next();
        match quote {
            Some('"') => format!("{prefix}\"<redacted>\""),
            Some('\'') => format!("{prefix}'<redacted>'"),
            _ => format!("{prefix}<redacted>"),
        }
    });
    let api_key = API_KEY.get_or_init(|| build_regex(r"\b(sk-)[A-Za-z0-9_-]{16,}\b", true));
    api_key
        .replace_all(&after_assignment, "${1}<redacted>")
        .into_owned()
}

pub(crate) fn sanitize_agent_crash_detail(value: &str, workspace_path: &str) -> String {
    let without_workspace = if workspace_path.is_empty() {
        value.to_owned()
    } else {
        value.replace(workspace_path, "<workspace>")
    };
    let windows_home = WINDOWS_HOME.get_or_init(|| {
        build_regex(
            r#"\b[A-Za-z]:[\\/]+Users[\\/]+[^\\/\s"'`()\[\]{}<>]+"#,
            true,
        )
    });
    let posix_home =
        POSIX_HOME.get_or_init(|| build_regex(r#"/(?:Users|home)/[^/\s"'`()\[\]{}<>]+"#, false));
    let with_homes = windows_home.replace_all(&without_workspace, "<home>");
    let with_homes = posix_home.replace_all(&with_homes, "<home>");
    let with_paths = redact_remaining_absolute_paths(&with_homes);
    truncate_agent_crash_detail(&redact_agent_diagnostic_secrets(&with_paths))
}

fn normalize_agent_crash_fingerprint_source(value: &str) -> String {
    let uuid = UUID_PATTERN.get_or_init(|| {
        build_regex(
            r"\b[0-9a-f]{8}-[0-9a-f]{4}-[1-5][0-9a-f]{3}-[89ab][0-9a-f]{3}-[0-9a-f]{12}\b",
            true,
        )
    });
    let stack_location = STACK_LOCATION.get_or_init(|| build_regex(r":\d+:\d+", false));
    let pid = PID_PATTERN.get_or_init(|| build_regex(r"\bpid\s*[:=]\s*\d+\b", true));
    let whitespace = Regex::new(r"\s+").expect("whitespace regex");
    let step = value.replace('\\', "/");
    let step = uuid.replace_all(&step, "<uuid>");
    let step = stack_location.replace_all(&step, ":<line>:<column>");
    let step = pid.replace_all(&step, "pid=<pid>");
    let step = windows_abs_path_regex().replace_all(&step, "<path>");
    let step = posix_abs_path_regex().replace_all(&step, "<path>");
    let step = whitespace.replace_all(&step, " ");
    step.trim().chars().take(1000).collect()
}

pub(crate) fn create_agent_crash_fingerprint(parts: &[&str]) -> String {
    let joined = parts
        .iter()
        .map(|part| normalize_agent_crash_fingerprint_source(part))
        .collect::<Vec<_>>()
        .join("|");
    let digest = Sha256::digest(joined.as_bytes());
    digest
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect::<String>()
        .chars()
        .take(16)
        .collect()
}

fn normalize_agent_diagnostic_summary(value: &str) -> String {
    let replaced = value.replace('\\', "/");
    truncate_agent_crash_detail(replaced.trim())
}

fn is_agent_diagnostic_noise(line: &str) -> bool {
    static REGEXES: OnceLock<Vec<(Regex, bool)>> = OnceLock::new();
    let regexes = REGEXES.get_or_init(|| {
        vec![
            (build_regex(r"^(?:\[Object\]\s*,?\s*)+$", true), true),
            (build_regex(r"\[Object\]", true), true),
            (build_regex(r"^node:(?:events|internal)\b", true), true),
            (build_regex(r"^at\s+", true), true),
            (build_regex(r"^\d+:\s*0x[0-9a-f]+\b", true), true),
            (build_regex(r"^\[\d+:0x[0-9a-f]+\]", true), true),
            (build_regex(r"^<---.*--->$", false), false),
            (build_regex(r"^-+\s*(?:Native stack trace|JS stacktrace)\s*-+$", true), true),
            (build_regex(r"^\(node:\d+\)\s*ExperimentalWarning:", true), true),
            (build_regex(r"^\(Use `.*--trace-warnings.*\)$", false), false),
            (
                build_regex(
                    r#"^(?:throw er;|Emitted ['"]error['"] event on .* instance at:)$"#,
                    true,
                ),
                true,
            ),
            (build_regex(r"^[}\]]\s*,?$", false), false),
            (build_regex(r"^(?:\{|\[)$", false), false),
            (build_regex(r#"^["']?[\w-]+["']?\s*:\s*(?:\{|\[)$"#, false), false),
            (
                build_regex(
                    r#"^["']?[\w$-]+["']?\s*:\s*(?:'[^']*'|"[^"]*"|-?\d[\d.e+-]*|true|false|null|undefined|\*{3}REDACTED\*{3}|<[\w-]+>|\[[\w ]+\])\s*,?$"#,
                    true,
                ),
                true,
            ),
        ]
    });
    regexes.iter().any(|(regex, _)| regex.is_match(line))
}

fn is_known_implicit_error_code(code: &str) -> bool {
    node_errno_codes().contains(code) || code.contains("ERR_") || code.starts_with("SQLITE_")
}

fn extract_agent_error_code(value: &str) -> String {
    let explicit_regex =
        EXPLICIT_CODE.get_or_init(|| build_regex(r#"\bcode:\s*["']?([A-Z][A-Z0-9_]+)\b"#, true));
    if let Some(caps) = explicit_regex.captures(value) {
        if let Some(code) = caps.get(1) {
            let upper = code.as_str().to_ascii_uppercase();
            if !matches!(
                upper.as_str(),
                "ERROR" | "UNDEFINED" | "NULL" | "TRUE" | "FALSE"
            ) {
                return upper;
            }
        }
    }
    let implicit = IMPLICIT_CODE.get_or_init(|| {
        build_regex(
            r"\b(?:[A-Z]+_ERR_[A-Z0-9_]+|ERR_[A-Z0-9_]+|SQLITE_[A-Z0-9_]+|E[A-Z0-9_]{2,})\b",
            false,
        )
    });
    for found in implicit.find_iter(value) {
        if is_known_implicit_error_code(found.as_str()) {
            return found.as_str().to_owned();
        }
    }
    String::new()
}

fn is_errno_code(error_code: &str) -> bool {
    node_errno_codes().contains(error_code)
}

fn is_sqlite_diagnostic(value: &str, error_code: &str) -> bool {
    if error_code.len() >= 7 && error_code[..7].eq_ignore_ascii_case("SQLITE_") {
        return true;
    }
    let regex = SQLITE_DIAGNOSTIC.get_or_init(|| {
        build_regex(
            r#"\bSQLiteError\b|\bSQLite\s+(?:migration|database|initialization|lock)\b|\bdatabase (?:is locked|disk image is malformed)\b"#,
            true,
        )
    });
    regex.is_match(value)
}

fn classify_agent_diagnostic(
    value: &str,
    error_code: &str,
    has_useful_summary: bool,
) -> &'static str {
    let oom_regex = OOM_LINE.get_or_init(|| {
        build_regex(
            r"\b(?:JavaScript heap out of memory|Reached heap limit)\b",
            true,
        )
    });
    if oom_regex.is_match(value) {
        return "oom";
    }
    if is_sqlite_diagnostic(value, error_code) {
        return "sqlite";
    }
    if is_errno_code(error_code) {
        return "errno";
    }
    if has_useful_summary {
        "generic"
    } else {
        "none"
    }
}

fn format_exit_code(exit_code: f64) -> String {
    let unsigned = (exit_code.trunc().rem_euclid(4_294_967_296.0)) as u32;
    format!("0x{unsigned:08X}")
}

fn classify_native_oom(exit_code: Option<f64>) -> bool {
    match exit_code {
        Some(code) if code.is_finite() => {
            let unsigned = (code.trunc().rem_euclid(4_294_967_296.0)) as u32;
            unsigned == WINDOWS_NATIVE_OUT_OF_MEMORY_EXIT_CODE
        }
        _ => false,
    }
}

pub(crate) struct AgentCrashDiagnostic {
    pub error_name: String,
    pub error_code: String,
    pub error_message: String,
    pub error_stack: String,
    pub error_fingerprint: String,
    pub diagnostic_class: String,
}

impl AgentCrashDiagnostic {
    pub(crate) fn to_json(&self) -> Json {
        json!({
            "errorName": self.error_name,
            "errorCode": self.error_code,
            "errorMessage": self.error_message,
            "errorStack": self.error_stack,
            "errorFingerprint": self.error_fingerprint,
            "diagnosticClass": self.diagnostic_class,
        })
    }
}

pub(crate) fn parse_agent_process_exit_diagnostic(
    exit_code: Option<f64>,
    signal: Option<&str>,
    stderr_tail: &[String],
    workspace_path: &str,
) -> AgentCrashDiagnostic {
    let error_stack = sanitize_agent_crash_detail(&stderr_tail.join("\n"), workspace_path);
    if classify_native_oom(exit_code) {
        let error_message = format!(
            "Native memory allocation failed (exit code {})",
            format_exit_code(exit_code.unwrap_or(0.0))
        );
        let fingerprint = create_agent_crash_fingerprint(&[
            "AgentOutOfMemory",
            "ERR_OUT_OF_MEMORY",
            &error_message,
            "",
        ]);
        return AgentCrashDiagnostic {
            error_name: "AgentOutOfMemory".to_owned(),
            error_code: "ERR_OUT_OF_MEMORY".to_owned(),
            error_message,
            error_stack,
            error_fingerprint: fingerprint,
            diagnostic_class: "oom".to_owned(),
        };
    }
    let lines: Vec<String> = error_stack
        .split('\n')
        .map(|line| line.strip_suffix('\r').unwrap_or(line).trim().to_owned())
        .filter(|line| !line.is_empty())
        .collect();
    let useful_lines: Vec<&String> = lines
        .iter()
        .filter(|line| !is_agent_diagnostic_noise(line))
        .collect();
    let oom_regex = OOM_LINE.get_or_init(|| {
        build_regex(
            r"\b(?:JavaScript heap out of memory|Reached heap limit)\b",
            true,
        )
    });
    let oom_line = useful_lines
        .iter()
        .find(|line| oom_regex.is_match(line))
        .copied();
    let stack_error_code = extract_agent_error_code(&error_stack);
    let experimental = Regex::new(r"ExperimentalWarning:").expect("experimental regex");
    let sqlite_line = useful_lines
        .iter()
        .find(|line| !experimental.is_match(line) && is_sqlite_diagnostic(line, &stack_error_code))
        .copied();
    let errno_line = useful_lines
        .iter()
        .find(|line| is_errno_code(&extract_agent_error_code(line)))
        .copied();
    let error_name_regex =
        Regex::new(r"^(?:[A-Za-z_$][\w$]*Error|Error):\s*").expect("error name regex");
    let exception_regex = build_regex(r"\b(?:Exception|fatal|panic|process exited)\b", true);
    let error_line = oom_line
        .or(sqlite_line)
        .or(errno_line)
        .or_else(|| {
            useful_lines
                .iter()
                .find(|line| error_name_regex.is_match(line))
                .copied()
        })
        .or_else(|| {
            useful_lines
                .iter()
                .find(|line| exception_regex.is_match(line))
                .copied()
        })
        .or_else(|| useful_lines.first().copied());
    let error_match_regex =
        Regex::new(r"^([A-Za-z_$][\w$]*Error|Error):\s*(.*)$").expect("match regex");
    let error_match = error_line.and_then(|line| error_match_regex.captures(line));
    let error_name = if oom_line.is_some() {
        "AgentOutOfMemory".to_owned()
    } else {
        error_match
            .as_ref()
            .and_then(|caps| caps.get(1))
            .map(|m| m.as_str().to_owned())
            .unwrap_or_else(|| "AgentProcessExit".to_owned())
    };
    let exit_text = exit_code
        .map(format_js_number)
        .unwrap_or_else(|| "null".to_owned());
    let signal_text = signal.unwrap_or("null");
    let fallback_message =
        format!("Agent process exited unexpectedly (code={exit_text}, signal={signal_text})");
    let fatal_prefix = Regex::new(r"(?i)^FATAL ERROR:\s*").expect("fatal regex");
    let raw_message = if let Some(oom) = oom_line {
        let replaced = fatal_prefix.replace(oom, "");
        if replaced.is_empty() {
            fallback_message.clone()
        } else {
            replaced.into_owned()
        }
    } else if let Some(rest) = error_match
        .as_ref()
        .and_then(|caps| caps.get(2))
        .map(|m| m.as_str().trim())
        .filter(|value| !value.is_empty())
    {
        rest.to_owned()
    } else if let Some(line) = error_line {
        if line.is_empty() {
            fallback_message.clone()
        } else {
            line.clone()
        }
    } else {
        fallback_message.clone()
    };
    let error_message = normalize_agent_diagnostic_summary(&raw_message);
    let combined = format!("{error_message}\n{error_stack}");
    let error_code = if oom_line.is_some() {
        "ERR_OUT_OF_MEMORY".to_owned()
    } else {
        extract_agent_error_code(&combined)
    };
    let diagnostic_class = classify_agent_diagnostic(&combined, &error_code, error_line.is_some());
    let at_line = lines
        .iter()
        .find(|line| line.starts_with("at "))
        .map(String::as_str)
        .unwrap_or("");
    let fingerprint =
        create_agent_crash_fingerprint(&[&error_name, &error_code, &error_message, at_line]);
    AgentCrashDiagnostic {
        error_name,
        error_code,
        error_message,
        error_stack,
        error_fingerprint: fingerprint,
        diagnostic_class: diagnostic_class.to_owned(),
    }
}

fn format_js_number(value: f64) -> String {
    if value.is_finite() && value.fract() == 0.0 && value.abs() < 1e21 {
        format!("{}", value as i64)
    } else {
        format!("{value}")
    }
}
