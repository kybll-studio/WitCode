//! Port of `feedbackLogArchive.ts` and `compactLogArchive.ts`: bounded,
//! whitelisted diagnostic log collection with redaction and a store-only ZIP.

use std::fs::{self, File};
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};
use std::time::UNIX_EPOCH;

use futures_util::future::BoxFuture;
use regex::Regex;
use serde_json::{Map, Value as Json};
use witcode_storage::paths::{WitcodePaths, DATA_ROOT_DIR_NAME};

use crate::error::ServiceResult;
use crate::settings::{WITCODE_COMMIT, WITCODE_VERSION};
use crate::tz::local_day_bounds;

use super::crash::{parse_agent_process_exit_diagnostic, AgentCrashDiagnostic};
use super::device::{node_arch, node_platform, os_release};
use super::json_lite::JsonLite;
use super::log_redaction::redact_diagnostic_log_text;
use super::memory::sanitize_cli_memory_diagnostic;
use super::privacy::redact_feedback_text;
use super::zip::write_zip_file;

const MAX_FILE_BYTES: i64 = 8 * 1024 * 1024;
const MAX_TOTAL_BYTES: i64 = 32 * 1024 * 1024;
const CLI_MEMORY_MAX_FILES: usize = 16;
const CLI_MEMORY_MAX_FILE_BYTES: i64 = 64 * 1024;
const MAX_DEPTH: usize = 4;
const MAX_VISITED: i64 = 2000;

pub type ProgressCallback = Arc<dyn Fn(u64, u64) + Send + Sync>;
pub type FullArchiveHook = Arc<
    dyn Fn(
            PathBuf,
            Option<ProgressCallback>,
        ) -> BoxFuture<'static, ServiceResult<PreparedLogArchive>>
        + Send
        + Sync,
>;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[allow(dead_code)]
pub(crate) enum ContentPolicy {
    Diagnostic,
    ModelIo,
    CliConfig,
    CliMemory,
}

#[derive(Debug, Clone)]
pub(crate) struct FeedbackLogSource {
    pub directory: PathBuf,
    pub archive_prefix: String,
    pub exit_logs_only: bool,
    pub include_file_names: Option<Vec<String>>,
    pub only_current_day: Option<bool>,
    pub content_policy: ContentPolicy,
}

#[derive(Debug, Clone)]
pub struct PreparedLogArchive {
    pub path: PathBuf,
    pub size: u64,
}

impl PreparedLogArchive {
    pub(crate) fn to_json(&self) -> Json {
        serde_json::json!({
            "path": self.path.to_string_lossy(),
            "size": self.size,
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Encoding {
    Utf8,
    Utf16Le,
    Utf16Be,
}

fn detect_encoding(buffer: &[u8]) -> Encoding {
    if buffer.first() == Some(&0xff) && buffer.get(1) == Some(&0xfe) {
        Encoding::Utf16Le
    } else if buffer.first() == Some(&0xfe) && buffer.get(1) == Some(&0xff) {
        Encoding::Utf16Be
    } else {
        Encoding::Utf8
    }
}

fn has_disallowed_control(text: &str) -> bool {
    text.chars()
        .any(|character| (character as u32) < 32 && !matches!(character as u32, 9 | 10 | 13))
}

#[allow(clippy::chunks_exact_to_as_chunks)]
fn decode_utf16(buffer: &[u8], little_endian: bool) -> Option<String> {
    if !buffer.len().is_multiple_of(2) {
        return None;
    }
    let units: Vec<u16> = buffer
        .chunks_exact(2)
        .map(|chunk| {
            if little_endian {
                u16::from_le_bytes([chunk[0], chunk[1]])
            } else {
                u16::from_be_bytes([chunk[0], chunk[1]])
            }
        })
        .collect();
    let text: String = char::decode_utf16(units)
        .collect::<Result<String, _>>()
        .ok()?;
    Some(text)
}

fn decode_diagnostic_log(buffer: &[u8], encoding: Encoding) -> Option<String> {
    let text = match encoding {
        Encoding::Utf8 => {
            let decoded = std::str::from_utf8(buffer).ok()?;
            decoded.to_owned()
        }
        Encoding::Utf16Le => decode_utf16(buffer, true)?,
        Encoding::Utf16Be => decode_utf16(buffer, false)?,
    };
    let text = text.strip_prefix('\u{feff}').unwrap_or(&text).to_owned();
    if has_disallowed_control(&text) {
        return None;
    }
    Some(text)
}

fn find_subslice(haystack: &[u8], needle: &[u8], from: usize) -> Option<usize> {
    if needle.is_empty() || from > haystack.len() {
        return None;
    }
    haystack[from..]
        .windows(needle.len())
        .position(|window| window == needle)
        .map(|offset| from + offset)
}

fn split_regex<'a>(text: &'a str, regex: &Regex) -> Vec<&'a str> {
    regex.split(text).collect()
}

fn log_header_regex() -> &'static Regex {
    static REGEX: OnceLock<Regex> = OnceLock::new();
    REGEX.get_or_init(|| {
        Regex::new(r"(?i)^\[\d{4}-\d{2}-\d{2}[ T][^\]]+\] \[(?:debug|info|warn|error)\]")
            .expect("log header regex")
    })
}

fn newline_split_regex() -> &'static Regex {
    static REGEX: OnceLock<Regex> = OnceLock::new();
    REGEX.get_or_init(|| Regex::new(r"\r?\n").expect("newline split regex"))
}

fn decode_diagnostic_tail(buffer: &[u8], encoding: Encoding, json_lines: bool) -> Option<String> {
    let newline: &[u8] = match encoding {
        Encoding::Utf8 => &[10],
        Encoding::Utf16Le => &[10, 0],
        Encoding::Utf16Be => &[0, 10],
    };
    let width = newline.len();
    let mut first: i64 = -1;
    let mut last: i64 = -1;
    let mut search_from = 0usize;
    while let Some(position) = find_subslice(buffer, newline, search_from) {
        if position % width == 0 {
            if first < 0 {
                first = position as i64;
            }
            last = position as i64;
        }
        search_from = position + width;
    }
    if first < 0 || last <= first {
        return Some(String::new());
    }
    let slice_start = (first as usize) + width;
    let slice_end = (last as usize) + width;
    if slice_end > buffer.len() || slice_start > slice_end {
        return None;
    }
    let text = decode_diagnostic_log(&buffer[slice_start..slice_end], encoding)?;
    let mut output = String::new();
    for line in split_regex(&text, newline_split_regex()) {
        let keep = if log_header_regex().is_match(line) {
            true
        } else if !json_lines || !line.starts_with('{') {
            false
        } else {
            JsonLite::parse(line)
                .map(|value| matches!(value, JsonLite::Object(_)))
                .unwrap_or(false)
        };
        if keep {
            output.push_str(line);
            output.push('\n');
        }
    }
    Some(output)
}

// ── CLI config projection ───────────────────────────────────────────────────

fn pick_safe_section(
    value: Option<&Json>,
    scalar_fields: &[(&str, &str)],
    string_array_fields: &[&str],
    boolean_map_fields: &[&str],
) -> Option<Json> {
    let object = value?.as_object()?;
    let mut result = Map::new();
    for (key, expected) in scalar_fields {
        let Some(candidate) = object.get(*key) else {
            continue;
        };
        let matches_type = match *expected {
            "string" => candidate.is_string(),
            "number" => candidate.is_number(),
            "boolean" => candidate.is_boolean(),
            _ => false,
        };
        if matches_type {
            result.insert((*key).to_owned(), candidate.clone());
        }
    }
    for key in string_array_fields {
        if let Some(candidate) = object.get(*key).and_then(Json::as_array) {
            if candidate.iter().all(Json::is_string) {
                result.insert((*key).to_owned(), Json::Array(candidate.clone()));
            }
        }
    }
    for key in boolean_map_fields {
        if let Some(candidate) = object.get(*key).and_then(Json::as_object) {
            if candidate.values().all(Json::is_boolean) {
                result.insert((*key).to_owned(), Json::Object(candidate.clone()));
            }
        }
    }
    if result.is_empty() {
        None
    } else {
        Some(Json::Object(result))
    }
}

fn sanitize_cli_config(text: &str) -> Option<String> {
    let parsed: Json = serde_json::from_str(text).ok()?;
    let object = parsed.as_object()?;
    type ProjectionSection<'a> = (&'a str, Vec<(&'a str, &'a str)>, Vec<&'a str>, Vec<&'a str>);
    let mut projection = Map::new();
    if let Some(Json::Object(entries)) =
        pick_safe_section(Some(&parsed), &[("model", "string")], &[], &[])
    {
        for (key, value) in entries {
            projection.insert(key, value);
        }
    }
    let sections: Vec<ProjectionSection> = vec![
        (
            "modelStream",
            vec![("idleTimeoutMs", "number")],
            vec![],
            vec![],
        ),
        (
            "permission",
            vec![
                ("mode", "string"),
                ("autoApproveHighRisk", "boolean"),
                ("allowMediumRiskInAuto", "boolean"),
            ],
            vec!["allowedTools", "disallowedTools"],
            vec![],
        ),
        (
            "features",
            vec![
                ("compact", "boolean"),
                ("rewind", "boolean"),
                ("subagent", "boolean"),
                ("memory", "boolean"),
                ("skill", "boolean"),
                ("mcp", "boolean"),
            ],
            vec![],
            vec![],
        ),
        ("memory", vec![("use", "boolean")], vec![], vec![]),
        (
            "plugins",
            vec![("enabled", "boolean")],
            vec!["suppressedBuiltins"],
            vec!["enabledPlugins"],
        ),
        (
            "skills",
            vec![
                ("enabled", "boolean"),
                ("includeInstructions", "boolean"),
                ("metadataBudget", "number"),
            ],
            vec![],
            vec![],
        ),
        (
            "logging",
            vec![("level", "string"), ("format", "string")],
            vec![],
            vec![],
        ),
        (
            "ui",
            vec![("locale", "string"), ("theme", "string")],
            vec![],
            vec![],
        ),
        (
            "toolConcurrency",
            vec![("maxConcurrency", "number")],
            vec![],
            vec![],
        ),
        (
            "modelAnomalyGuard",
            vec![
                ("toolCallWarningThreshold", "number"),
                ("repeatedToolCallWarningThreshold", "number"),
                ("maxBudgetWarningsPerTurn", "number"),
            ],
            vec![],
            vec![],
        ),
    ];
    for (key, scalars, arrays, maps) in sections {
        if let Some(section) = pick_safe_section(object.get(key), &scalars, &arrays, &maps) {
            projection.insert(key.to_owned(), section);
        }
    }
    let pretty = serde_json::to_string_pretty(&Json::Object(projection)).ok()?;
    Some(redact_diagnostic_log_text(&pretty))
}

fn sanitize_cli_memory(text: &str) -> Option<String> {
    let parsed: Json = serde_json::from_str(text).ok()?;
    let record = sanitize_cli_memory_diagnostic(&parsed)?;
    let mut output = serde_json::to_string(&record).ok()?;
    output.push('\n');
    Some(output)
}

// ── Diagnostic log projection ───────────────────────────────────────────────

fn crash_line_regex() -> &'static Regex {
    static REGEX: OnceLock<Regex> = OnceLock::new();
    REGEX.get_or_init(|| {
        Regex::new(
            r"^(\[\d{4}-\d{2}-\d{2}[ T][^\]]+\] \[error\].*?WitCode agent process exited unexpectedly[^{}]*)(\{.*\})$",
        )
        .expect("crash line regex")
    })
}

fn native_frame_regex() -> &'static Regex {
    static REGEX: OnceLock<Regex> = OnceLock::new();
    REGEX.get_or_init(|| {
        Regex::new(
            r"(?i)^([ \t]*\d+:[ \t]*[0-9a-f]{16}[ \t]+)([A-Za-z_$~][A-Za-z0-9_:$~<>.]*\+\d+)(?:[ \t\r]|$)",
        )
        .expect("native frame regex")
    })
}

fn stack_line_regex() -> &'static Regex {
    static REGEX: OnceLock<Regex> = OnceLock::new();
    REGEX.get_or_init(|| {
        Regex::new(
            r"(?i)^(?:FATAL ERROR:|(?:[A-Za-z_$][A-Za-z0-9_$]*Error|Error):|[ \t]+at[ \t]+|[ \t]*\d+:[ \t]*0x[0-9a-f]+)",
        )
        .expect("stack line regex")
    })
}

fn without_context(value: &str) -> String {
    static REGEX: OnceLock<Regex> = OnceLock::new();
    let regex = REGEX.get_or_init(|| {
        Regex::new(r#"(^|[ \t]+)["']?[A-Za-z0-9_.-]+["']?[ \t]*(?:=|:[ \t]+)[^\r\n]*"#)
            .expect("without context regex")
    });
    regex.replace_all(value, "${1}[REDACTED]").into_owned()
}

fn header_line_regex() -> &'static Regex {
    static REGEX: OnceLock<Regex> = OnceLock::new();
    REGEX.get_or_init(|| {
        Regex::new(r"(?i)^((?:FATAL ERROR|[A-Za-z_$][A-Za-z0-9_$]*Error|Error):[ \t]*)(.*)$")
            .expect("header line regex")
    })
}

fn json_lite_from_crash(
    agent_crash: &AgentCrashDiagnostic,
    error_message: String,
    error_stack: String,
) -> JsonLite {
    let _ = agent_crash.to_json();
    JsonLite::Object(vec![
        (
            "errorName".to_owned(),
            JsonLite::String(agent_crash.error_name.clone()),
        ),
        (
            "errorCode".to_owned(),
            JsonLite::String(agent_crash.error_code.clone()),
        ),
        ("errorMessage".to_owned(), JsonLite::String(error_message)),
        ("errorStack".to_owned(), JsonLite::String(error_stack)),
        (
            "diagnosticClass".to_owned(),
            JsonLite::String(agent_crash.diagnostic_class.clone()),
        ),
        (
            "errorFingerprint".to_owned(),
            JsonLite::String(agent_crash.error_fingerprint.clone()),
        ),
    ])
}

fn project_crash_record(prefix: &str, raw_json: &str) -> String {
    let dropped = format!("{prefix}[REDACTED]");
    let Some(record) = JsonLite::parse(raw_json) else {
        return dropped;
    };
    let Some(entries) = record.as_object() else {
        return dropped;
    };
    let stderr = record.get("stderr");
    let Some(stderr_object) = stderr.and_then(JsonLite::as_object) else {
        return dropped;
    };
    let tail_value = stderr_object
        .iter()
        .find(|(key, _)| key == "tail")
        .map(|(_, value)| value);
    let Some(JsonLite::Array(tail_items)) = tail_value else {
        return dropped;
    };
    let exit_code = match record.get("code") {
        Some(JsonLite::Null) => None,
        Some(JsonLite::Number(raw)) => match raw.parse::<f64>() {
            Ok(value) if value.is_finite() => Some(value),
            _ => return dropped,
        },
        _ => return dropped,
    };
    let signal = match record.get("signal") {
        Some(JsonLite::Null) => None,
        Some(JsonLite::String(text)) => Some(text.as_str()),
        _ => return dropped,
    };
    let mut tail_filtered: Vec<String> = Vec::new();
    for item in tail_items
        .iter()
        .rev()
        .take(20)
        .collect::<Vec<_>>()
        .into_iter()
        .rev()
    {
        let Some(text) = item.as_str() else {
            continue;
        };
        let bounded: String = text.chars().take(1000).collect();
        if let Some(caps) = native_frame_regex().captures(&bounded) {
            let first = caps.get(1).map(|m| m.as_str()).unwrap_or("");
            let second = caps.get(2).map(|m| m.as_str()).unwrap_or("");
            tail_filtered.push(format!("{first}{second}"));
        } else if stack_line_regex().is_match(&bounded) {
            tail_filtered.push(bounded);
        }
    }
    let agent_crash = parse_agent_process_exit_diagnostic(exit_code, signal, &tail_filtered, "");
    let error_stack = split_regex(&agent_crash.error_stack, newline_split_regex())
        .into_iter()
        .map(|line| {
            if let Some(caps) = header_line_regex().captures(line) {
                let first = caps.get(1).map(|m| m.as_str()).unwrap_or("");
                let second = caps.get(2).map(|m| m.as_str()).unwrap_or("");
                format!("{first}{}", without_context(second))
            } else {
                line.to_owned()
            }
        })
        .collect::<Vec<_>>()
        .join("\n");
    let agent_crash_value = json_lite_from_crash(
        &agent_crash,
        without_context(&agent_crash.error_message),
        error_stack,
    );
    let mut rebuilt: Vec<(String, JsonLite)> = Vec::with_capacity(entries.len() + 2);
    let mut has_agent_crash = false;
    for (key, value) in entries {
        if key == "stderr" {
            rebuilt.push((key.clone(), JsonLite::String("[REDACTED]".to_owned())));
        } else if key == "agentCrash" {
            has_agent_crash = true;
            rebuilt.push((key.clone(), agent_crash_value.clone()));
        } else {
            rebuilt.push((key.clone(), value.clone()));
        }
    }
    if !has_agent_crash {
        rebuilt.push(("agentCrash".to_owned(), agent_crash_value));
    }
    format!("{prefix}{}", JsonLite::Object(rebuilt).stringify(true))
}

fn sanitize_diagnostic_log(text: &str) -> String {
    let projected: String = split_regex(text, newline_split_regex())
        .into_iter()
        .map(|line| {
            let Some(caps) = crash_line_regex().captures(line) else {
                return line.to_owned();
            };
            let prefix = caps.get(1).map(|m| m.as_str()).unwrap_or("");
            let raw_json = caps.get(2).map(|m| m.as_str()).unwrap_or("");
            project_crash_record(prefix, raw_json)
        })
        .collect::<Vec<_>>()
        .join("\n");
    redact_diagnostic_log_text(&projected)
}

// ── Archive collection ──────────────────────────────────────────────────────

struct ArchiveState {
    entries: Vec<(String, Vec<u8>)>,
    skipped_by_reason: Vec<(String, i64)>,
    truncated_log_files: i64,
    total_bytes: i64,
    visited: i64,
    budget: i64,
}

impl ArchiveState {
    fn skip(&mut self, reason: &str) {
        if let Some(entry) = self
            .skipped_by_reason
            .iter_mut()
            .find(|(name, _)| name == reason)
        {
            entry.1 += 1;
        } else {
            self.skipped_by_reason.push((reason.to_owned(), 1));
        }
    }
}

fn is_log_file_name(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    if lower.ends_with(".jsonl") || lower.ends_with(".ndjson") || lower.ends_with(".log") {
        return true;
    }
    if let Some(index) = lower.rfind(".log.") {
        let suffix = &lower[index + 5..];
        if !suffix.is_empty() && suffix.bytes().all(|byte| byte.is_ascii_digit()) {
            return true;
        }
    }
    false
}

fn is_cli_memory_file_name(name: &str) -> bool {
    let Some(rest) = name.strip_prefix("memory-") else {
        return false;
    };
    let Some(rest) = rest.strip_suffix(".jsonl") else {
        return false;
    };
    Some(rest)
        .and_then(|rest| rest.split_once('-'))
        .map(|(digits, uuid)| {
            !digits.is_empty()
                && digits.bytes().all(|byte| byte.is_ascii_digit())
                && uuid.len() == 36
                && uuid.bytes().all(|byte| {
                    byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte) || byte == b'-'
                })
        })
        .unwrap_or(false)
}

fn normalize_path_lexical(path: &Path) -> String {
    let text = path.to_string_lossy();
    let stripped = text.strip_prefix(r"\\?\").unwrap_or(&text).to_owned();
    #[cfg(windows)]
    {
        stripped.to_ascii_lowercase()
    }
    #[cfg(not(windows))]
    {
        stripped
    }
}

fn normalize_path_for_compare(path: &Path) -> String {
    let canonical = fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    normalize_path_lexical(&canonical)
}

fn mtime_ms(metadata: &fs::Metadata) -> i64 {
    metadata
        .modified()
        .ok()
        .and_then(|time| time.duration_since(UNIX_EPOCH).ok())
        .map(|duration| duration.as_millis() as i64)
        .unwrap_or(0)
}

#[cfg(unix)]
fn nlink_of(metadata: &fs::Metadata) -> u64 {
    use std::os::unix::fs::MetadataExt;
    metadata.nlink()
}

#[cfg(not(unix))]
fn nlink_of(_metadata: &fs::Metadata) -> u64 {
    1
}

#[cfg(unix)]
fn same_inode(left: &fs::Metadata, right: &fs::Metadata) -> bool {
    use std::os::unix::fs::MetadataExt;
    left.ino() == right.ino() && left.dev() == right.dev()
}

#[cfg(not(unix))]
fn same_inode(_left: &fs::Metadata, _right: &fs::Metadata) -> bool {
    true
}

fn is_today(mtime: i64, day_start: i64, day_end: i64) -> bool {
    mtime >= day_start && mtime < day_end
}

fn process_source(
    state: &mut ArchiveState,
    source: &FeedbackLogSource,
    _root: &Path,
    source_byte_limit: i64,
    source_visit_limit: i64,
    day_start: i64,
    day_end: i64,
) -> ServiceResult<()> {
    let _ = _root;
    let mut memory_files = 0usize;
    walk_directory(
        state,
        source,
        _root,
        &source.archive_prefix,
        0,
        source_byte_limit,
        source_visit_limit,
        day_start,
        day_end,
        &mut memory_files,
    )
}

#[allow(clippy::too_many_arguments)]
fn walk_directory(
    state: &mut ArchiveState,
    source: &FeedbackLogSource,
    directory: &Path,
    prefix: &str,
    depth: usize,
    source_byte_limit: i64,
    source_visit_limit: i64,
    day_start: i64,
    day_end: i64,
    memory_files: &mut usize,
) -> ServiceResult<()> {
    if depth > MAX_DEPTH || state.visited >= source_visit_limit {
        return Ok(());
    }
    let mut entries: Vec<(String, PathBuf, fs::FileType)> = Vec::new();
    if let Ok(read_dir) = fs::read_dir(directory) {
        for entry in read_dir.flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            if let Ok(file_type) = entry.file_type() {
                entries.push((name, entry.path(), file_type));
            }
        }
    }
    entries.sort_by(|left, right| left.0.cmp(&right.0));
    for (entry_name, absolute_path, file_type) in entries {
        if state.visited >= source_visit_limit {
            return Ok(());
        }
        state.visited += 1;
        if file_type.is_symlink() {
            continue;
        }
        let name = format!("{prefix}/{entry_name}");
        let is_explicit_file_source = source.include_file_names.is_some();
        if file_type.is_dir()
            && !source.exit_logs_only
            && !is_explicit_file_source
            && source.content_policy != ContentPolicy::CliMemory
        {
            walk_directory(
                state,
                source,
                &absolute_path,
                &name,
                depth + 1,
                source_byte_limit,
                source_visit_limit,
                day_start,
                day_end,
                memory_files,
            )?;
            continue;
        }
        let name_matches = if let Some(included) = &source.include_file_names {
            included.iter().any(|candidate| candidate == &entry_name)
        } else if source.exit_logs_only {
            entry_name.ends_with(".exit.log")
        } else {
            is_log_file_name(&entry_name)
        };
        if !file_type.is_file() || !name_matches {
            continue;
        }
        if source.content_policy == ContentPolicy::CliMemory
            && (!is_cli_memory_file_name(&entry_name) || *memory_files >= CLI_MEMORY_MAX_FILES)
        {
            continue;
        }
        let real_path = normalize_path_for_compare(&absolute_path);
        let expected_path = normalize_path_lexical(&absolute_path);
        if real_path != expected_path {
            state.skip("unsafe-path");
            continue;
        }
        let Ok(info) = fs::symlink_metadata(&absolute_path) else {
            state.skip("not-regular-file");
            continue;
        };
        let metadata_failure = if !info.is_file() {
            Some("not-regular-file")
        } else if nlink_of(&info) != 1 {
            Some("hard-link")
        } else if source.only_current_day != Some(false)
            && !is_today(mtime_ms(&info), day_start, day_end)
        {
            Some("not-current-day")
        } else {
            None
        };
        if let Some(reason) = metadata_failure {
            state.skip(reason);
            continue;
        }
        let Ok(mut handle) = File::open(&absolute_path) else {
            state.skip("open-failed");
            continue;
        };
        let Ok(opened) = handle.metadata() else {
            state.skip("open-failed");
            continue;
        };
        if !opened.is_file()
            || nlink_of(&opened) != 1
            || !same_inode(&opened, &info)
            || (source.only_current_day != Some(false)
                && !is_today(mtime_ms(&opened), day_start, day_end))
        {
            state.skip("opened-file-policy");
            continue;
        }
        let size = opened.len() as i64;
        let file_limit = if source.content_policy == ContentPolicy::CliMemory {
            CLI_MEMORY_MAX_FILE_BYTES
        } else {
            MAX_FILE_BYTES
        };
        let limit = file_limit.min(source_byte_limit - state.total_bytes);
        if limit <= 0
            || (matches!(
                source.content_policy,
                ContentPolicy::CliConfig | ContentPolicy::CliMemory
            ) && size > limit)
        {
            let reason = if limit >= file_limit {
                "file-size-limit"
            } else if source_byte_limit < state.budget {
                "source-size-limit"
            } else {
                "total-size-limit"
            };
            state.skip(reason);
            continue;
        }
        let mut offset = (size - limit).max(0);
        let mut encoding = Encoding::Utf8;
        if offset > 0 {
            let mut header = [0u8; 2];
            let read = handle.read(&mut header).unwrap_or(0);
            let bytes = &header[..read];
            encoding = detect_encoding(bytes);
            if encoding != Encoding::Utf8 && offset % 2 != 0 {
                offset += 1;
            }
        }
        let byte_count = (size - offset).max(0) as usize;
        if handle.seek(SeekFrom::Start(offset as u64)).is_err() {
            state.skip("short-read");
            continue;
        }
        let mut buffer = vec![0u8; byte_count];
        let mut length = 0usize;
        while length < buffer.len() {
            match handle.read(&mut buffer[length..]) {
                Ok(0) => break,
                Ok(read) => length += read,
                Err(_) => break,
            }
        }
        if length != buffer.len() {
            state.skip("short-read");
            continue;
        }
        let text = if offset > 0 {
            decode_diagnostic_tail(
                &buffer,
                encoding,
                entry_name.to_ascii_lowercase().ends_with(".jsonl")
                    || entry_name.to_ascii_lowercase().ends_with(".ndjson"),
            )
        } else {
            let detected = detect_encoding(&buffer);
            decode_diagnostic_log(&buffer, detected)
        };
        let Some(text) = text else {
            state.skip("unsupported-text");
            continue;
        };
        if offset > 0 && text.is_empty() {
            state.skip("no-complete-record");
            continue;
        }
        let sanitized = match source.content_policy {
            ContentPolicy::CliMemory => sanitize_cli_memory(&text),
            ContentPolicy::CliConfig => sanitize_cli_config(&text),
            ContentPolicy::ModelIo => Some(redact_feedback_text(&text, true)),
            ContentPolicy::Diagnostic => Some(sanitize_diagnostic_log(&text)),
        };
        let Some(sanitized) = sanitized else {
            state.skip(if source.content_policy == ContentPolicy::CliMemory {
                "invalid-memory-diagnostic"
            } else {
                "invalid-config"
            });
            continue;
        };
        let mut data = sanitized.into_bytes();
        let output_truncated = data.len() as i64 > limit
            && !matches!(
                source.content_policy,
                ContentPolicy::CliConfig | ContentPolicy::CliMemory
            );
        if output_truncated {
            let start = (data.len() as i64 - limit - 1).max(0) as usize;
            if let Some(relative) = data[start..].iter().position(|byte| *byte == 10) {
                let boundary = start + relative;
                data = data[boundary + 1..].to_vec();
            }
        }
        if data.is_empty() || data.len() as i64 > limit {
            state.skip("redacted-size-limit");
            continue;
        }
        if source.content_policy == ContentPolicy::CliMemory {
            *memory_files += 1;
        }
        state.entries.push((name, data));
        if offset > 0 || output_truncated {
            state.truncated_log_files += 1;
        }
        state.total_bytes += (length as i64).max(
            state
                .entries
                .last()
                .map(|(_, data)| data.len() as i64)
                .unwrap_or(0),
        );
    }
    Ok(())
}

fn format_iso_millis(ms: i64) -> String {
    chrono::DateTime::<chrono::Utc>::from_timestamp_millis(ms)
        .map(|datetime| datetime.format("%Y-%m-%dT%H:%M:%S%.3fZ").to_string())
        .unwrap_or_else(|| "1970-01-01T00:00:00.000Z".to_owned())
}

fn skipped_reasons_json(skipped: &[(String, i64)]) -> String {
    let mut output = String::from("{");
    for (index, (key, value)) in skipped.iter().enumerate() {
        if index > 0 {
            output.push(',');
        }
        let mut quoted = String::new();
        super::json_lite::write_json_string(&mut quoted, key);
        output.push_str(&quoted);
        output.push(':');
        output.push_str(&value.to_string());
    }
    output.push('}');
    output
}

fn create_unique_archive_dir(output_root: &Path) -> std::io::Result<PathBuf> {
    for attempt in 0..100u32 {
        let uuid = uuid::Uuid::new_v4().simple().to_string();
        let suffix = format!("{}{}", &uuid[..6], attempt);
        let candidate = output_root.join(format!("archive-{suffix}"));
        match fs::create_dir(&candidate) {
            Ok(()) => return Ok(candidate),
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(error) => return Err(error),
        }
    }
    Err(std::io::Error::new(
        std::io::ErrorKind::AlreadyExists,
        "unable to create archive directory",
    ))
}

pub(crate) fn create_feedback_diagnostic_archive(
    sources: Vec<FeedbackLogSource>,
    output_root_dir: &Path,
    now_ms: i64,
    max_total_bytes: Option<i64>,
    on_progress: Option<ProgressCallback>,
) -> ServiceResult<PreparedLogArchive> {
    let now = chrono::DateTime::<chrono::Local>::from(
        chrono::DateTime::<chrono::Utc>::from_timestamp_millis(now_ms)
            .unwrap_or_else(chrono::Utc::now),
    );
    let (day_start, day_end) = local_day_bounds(now);
    fs::create_dir_all(output_root_dir)?;
    let output_dir = create_unique_archive_dir(output_root_dir)?;
    let archive_path = output_dir.join("witcode-diagnostic-logs.zip");
    let result = (|| -> ServiceResult<PreparedLogArchive> {
        if let Some(progress) = &on_progress {
            progress(0, 0);
        }
        let mut available: Vec<(FeedbackLogSource, PathBuf)> = Vec::new();
        for source in sources {
            let Ok(root) = fs::canonicalize(&source.directory) else {
                continue;
            };
            let Ok(meta) = fs::metadata(&source.directory) else {
                continue;
            };
            if !meta.is_dir() {
                continue;
            }
            available.push((source, PathBuf::from(normalize_path_for_compare(&root))));
        }
        available.sort_by_key(|(source, _)| {
            (
                if source.content_policy == ContentPolicy::CliMemory {
                    0
                } else {
                    1
                },
                if source.include_file_names.is_some() || source.exit_logs_only {
                    0
                } else {
                    1
                },
            )
        });
        let budget = max_total_bytes
            .unwrap_or(MAX_TOTAL_BYTES)
            .min(MAX_TOTAL_BYTES);
        let mut state = ArchiveState {
            entries: Vec::new(),
            skipped_by_reason: Vec::new(),
            truncated_log_files: 0,
            total_bytes: 0,
            visited: 0,
            budget,
        };
        let total_sources = available.len();
        for (source_index, (source, root)) in available.iter().enumerate() {
            let remaining_sources = (total_sources - source_index) as i64;
            let source_byte_limit =
                state.total_bytes + (budget - state.total_bytes) / remaining_sources;
            let source_visit_limit =
                state.visited + (MAX_VISITED - state.visited) / remaining_sources;
            process_source(
                &mut state,
                source,
                root,
                source_byte_limit,
                source_visit_limit,
                day_start,
                day_end,
            )?;
        }

        let skipped_total: i64 = state
            .skipped_by_reason
            .iter()
            .map(|(_, count)| *count)
            .sum();
        let skipped_json = skipped_reasons_json(&state.skipped_by_reason);
        let about = [
            "WitCode diagnostic logs".to_owned(),
            format!("timestamp: {}", format_iso_millis(now_ms)),
            format!("appVersion: {WITCODE_VERSION}"),
            format!("commit: {WITCODE_COMMIT}"),
            "node: unknown".to_owned(),
            format!("os: {} {} ({})", node_platform(), os_release(), node_arch()),
            format!("includedLogFiles: {}", state.entries.len()),
            format!("truncatedLogFiles: {}", state.truncated_log_files),
            format!("skippedLogFiles: {skipped_total}"),
            format!("skippedLogFilesByReason: {skipped_json}"),
            "Scope: diagnostic text logs modified today (oversized logs retain complete tail records), bounded CLI memory evidence and a non-sensitive CLI config projection; credentials redacted, model I/O payloads removed.".to_owned(),
        ]
        .join("\n");
        let mut zip_entries = state.entries;
        zip_entries.push(("about.txt".to_owned(), about.into_bytes()));
        write_zip_file(&archive_path, &zip_entries)?;
        let size = fs::metadata(&archive_path)?.len();
        if let Some(progress) = &on_progress {
            progress(size, size);
        }
        Ok(PreparedLogArchive {
            path: archive_path.clone(),
            size,
        })
    })();
    if result.is_err() {
        let _ = fs::remove_dir_all(&output_dir);
    }
    result
}

pub(crate) fn default_log_sources(paths: &WitcodePaths) -> Vec<FeedbackLogSource> {
    vec![
        FeedbackLogSource {
            directory: paths
                .os_home_dir()
                .join(DATA_ROOT_DIR_NAME)
                .join("cli")
                .join("memory-diagnostics"),
            archive_prefix: format!("{DATA_ROOT_DIR_NAME}/cli/memory-diagnostics"),
            exit_logs_only: false,
            include_file_names: None,
            only_current_day: Some(false),
            content_policy: ContentPolicy::CliMemory,
        },
        FeedbackLogSource {
            directory: paths.app_config_dir().join("logs"),
            archive_prefix: "logs".to_owned(),
            exit_logs_only: false,
            include_file_names: None,
            only_current_day: None,
            content_policy: ContentPolicy::Diagnostic,
        },
    ]
}

pub(crate) async fn prepare_compact_log_archive(
    paths: &WitcodePaths,
    full: bool,
    create_full_archive: Option<FullArchiveHook>,
    on_progress: Option<ProgressCallback>,
    now_ms: i64,
) -> ServiceResult<PreparedLogArchive> {
    if full {
        if let Some(hook) = create_full_archive {
            return hook(paths.app_config_dir(), on_progress).await;
        }
    }
    let max_total = if full { None } else { Some(2 * 1024 * 1024) };
    create_feedback_diagnostic_archive(
        default_log_sources(paths),
        &paths.feedback_log_archive_dir(),
        now_ms,
        max_total,
        on_progress,
    )
}

pub(crate) fn cleanup_log_archive(path: &Path) {
    if let Some(parent) = path.parent() {
        let _ = fs::remove_dir_all(parent);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn crash_line_regex_matches_current_brand() {
        let line = r#"[2026-01-02T03:04:05Z] [error] fatal: WitCode agent process exited unexpectedly (code=1, signal=none) {"exitCode":1}"#;
        let regex = crash_line_regex();
        assert!(regex.is_match(line), "WitCode log line must match");
    }
}
