//! Grep tool handler: content search with a ripgrep-compatible regex engine
//! (`regex` crate), glob/type filters, context lines, pagination and output modes.

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use async_trait::async_trait;
use regex::{Regex, RegexBuilder};
use serde_json::{json, Value};

use crate::error::{CoreError, CoreErrorType, ToolError, ToolHandlerFailure};
use crate::paths::{resolve_tool_working_directory, resolve_workspace_path};
use crate::tool::cancel::CancelToken;
use crate::tool::context::ToolContext;
use crate::tool::spec::{ToolHandler, ToolSpec};
use crate::types::{
    DenyPriority, RiskLevel, SideEffectScope, ToolMetadata, ToolPermissionPatternSource,
    ToolPermissionSpec,
};

use super::glob::{to_display_path, walk_files_controlled, GlobMatcher, WalkLimits, WalkOutcome};

pub const DEFAULT_GREP_TIMEOUT_MS: u64 = 30_000;
pub const DEFAULT_GREP_HEAD_LIMIT: usize = 250;
/// Total active time budget for the whole blocking Grep search (candidate walk
/// plus file reads/regex matching). Kept well below the 30s tool timeout so a
/// partial, honestly-truncated result is returned before the executor deadline.
const DEFAULT_GREP_SEARCH_TIME_BUDGET: Duration = Duration::from_secs(15);
/// Check cancellation/time budget every N lines or regex matches so even very
/// large files stay responsive to cancellation.
const SEARCH_CHECK_INTERVAL: usize = 256;

#[derive(Debug, Clone, Copy)]
pub(crate) struct GrepLimits {
    pub walk: WalkLimits,
    pub max_duration: Duration,
}

impl Default for GrepLimits {
    fn default() -> Self {
        Self {
            walk: WalkLimits::default(),
            max_duration: DEFAULT_GREP_SEARCH_TIME_BUDGET,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SearchInterrupt {
    Cancelled,
    BudgetExhausted,
}

fn check_search_interrupt(cancel: &CancelToken, deadline: Instant) -> Option<SearchInterrupt> {
    if cancel.is_cancelled() {
        return Some(SearchInterrupt::Cancelled);
    }
    if Instant::now() >= deadline {
        return Some(SearchInterrupt::BudgetExhausted);
    }
    None
}

fn grep_cancelled_error() -> ToolError {
    ToolError::Core(
        CoreError::new(CoreErrorType::ToolCancelled, "Grep was cancelled").recoverable(true),
    )
}

const TYPE_EXTENSION_MAP: &[(&str, &[&str])] = &[
    ("c", &[".c", ".h"]),
    ("cpp", &[".cc", ".cpp", ".cxx", ".hpp", ".hh", ".hxx"]),
    ("csharp", &[".cs"]),
    ("css", &[".css"]),
    ("go", &[".go"]),
    ("html", &[".html", ".htm"]),
    ("java", &[".java"]),
    ("js", &[".js", ".jsx", ".mjs", ".cjs"]),
    ("json", &[".json", ".jsonc"]),
    ("markdown", &[".md", ".markdown"]),
    ("md", &[".md", ".markdown"]),
    ("py", &[".py"]),
    ("python", &[".py"]),
    ("rs", &[".rs"]),
    ("rust", &[".rs"]),
    ("sh", &[".sh", ".bash", ".zsh"]),
    ("ts", &[".ts", ".tsx", ".mts", ".cts"]),
    ("tsx", &[".tsx"]),
    ("txt", &[".txt"]),
    ("yaml", &[".yaml", ".yml"]),
];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GrepMode {
    Content,
    FilesWithMatches,
    Count,
}

impl GrepMode {
    fn as_str(self) -> &'static str {
        match self {
            Self::Content => "content",
            Self::FilesWithMatches => "files_with_matches",
            Self::Count => "count",
        }
    }

    fn parse(value: &str) -> Option<Self> {
        match value {
            "content" => Some(Self::Content),
            "files_with_matches" => Some(Self::FilesWithMatches),
            "count" => Some(Self::Count),
            _ => None,
        }
    }
}

#[derive(Debug, Clone)]
pub struct GrepInput {
    pub pattern: String,
    pub path: Option<String>,
    pub glob: Option<String>,
    pub output_mode: GrepMode,
    pub before_context: Option<i64>,
    pub after_context: Option<i64>,
    pub context: Option<i64>,
    pub show_line_numbers: Option<bool>,
    pub ignore_case: bool,
    pub only_matching: bool,
    pub file_type: Option<String>,
    pub head_limit: Option<i64>,
    pub offset: Option<i64>,
    pub multiline: bool,
}

fn optional_string(
    object: &serde_json::Map<String, Value>,
    key: &str,
) -> Result<Option<String>, String> {
    match object.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(s)) => Ok(Some(s.clone())),
        Some(_) => Err(format!("`{key}` must be a string")),
    }
}

fn optional_bool(
    object: &serde_json::Map<String, Value>,
    key: &str,
) -> Result<Option<bool>, String> {
    match object.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Bool(b)) => Ok(Some(*b)),
        Some(_) => Err(format!("`{key}` must be a boolean")),
    }
}

fn optional_number(
    object: &serde_json::Map<String, Value>,
    key: &str,
) -> Result<Option<f64>, String> {
    match object.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Number(n)) => n
            .as_f64()
            .filter(|v| v.is_finite())
            .map(Some)
            .ok_or_else(|| format!("`{key}` must be a finite number")),
        Some(_) => Err(format!("`{key}` must be a number")),
    }
}

pub fn parse_grep_input(input: &Value) -> Result<GrepInput, String> {
    let Some(object) = input.as_object() else {
        return Err("Grep input must be an object".to_string());
    };
    let Some(pattern) = object.get("pattern").and_then(Value::as_str) else {
        return Err("`pattern` must be a string".to_string());
    };
    let output_mode = match object.get("output_mode") {
        None | Some(Value::Null) => GrepMode::FilesWithMatches,
        Some(Value::String(s)) => GrepMode::parse(s).ok_or_else(|| {
            "`output_mode` must be content, files_with_matches or count".to_string()
        })?,
        Some(_) => return Err("`output_mode` must be a string".to_string()),
    };
    let context_number = |key: &str| -> Result<Option<i64>, String> {
        Ok(optional_number(object, key)?.map(|v| v.trunc().max(0.0) as i64))
    };
    Ok(GrepInput {
        pattern: pattern.to_string(),
        path: optional_string(object, "path")?,
        glob: optional_string(object, "glob")?,
        output_mode,
        before_context: context_number("-B")?,
        after_context: context_number("-A")?,
        context: match context_number("-C")? {
            Some(value) => Some(value),
            None => context_number("context")?,
        },
        show_line_numbers: optional_bool(object, "-n")?,
        ignore_case: optional_bool(object, "-i")?.unwrap_or(false),
        only_matching: optional_bool(object, "-o")?.unwrap_or(false),
        file_type: optional_string(object, "type")?,
        head_limit: context_number("head_limit")?,
        offset: context_number("offset")?,
        multiline: optional_bool(object, "multiline")?.unwrap_or(false),
    })
}

fn validate_grep_input(input: &Value) -> Result<(), ToolHandlerFailure> {
    parse_grep_input(input)
        .map(|_| ())
        .map_err(|message| ToolHandlerFailure::new(1, message))
}

fn matches_file_type(path: &Path, file_type: &str) -> bool {
    let normalized = file_type.to_lowercase();
    let normalized = normalized.strip_prefix('.').unwrap_or(&normalized);
    let extension = path
        .extension()
        .map(|ext| format!(".{}", ext.to_string_lossy().to_lowercase()))
        .unwrap_or_default();
    if let Some((_, extensions)) = TYPE_EXTENSION_MAP
        .iter()
        .find(|(name, _)| *name == normalized)
    {
        return extensions.contains(&extension.as_str());
    }
    extension == format!(".{normalized}")
}

fn split_search_lines(content: &str) -> Vec<&str> {
    if content.is_empty() {
        return Vec::new();
    }
    // Strip one trailing line ending (\n or \r\n).
    let stripped = content
        .strip_suffix("\r\n")
        .or_else(|| content.strip_suffix('\n'))
        .unwrap_or(content);
    // Manual mixed-endings split (LF or CRLF):
    let bytes = stripped.as_bytes();
    let mut lines = Vec::new();
    let mut start = 0usize;
    let mut index = 0usize;
    while index < bytes.len() {
        if bytes[index] == b'\n' {
            let end = if index > start && bytes[index - 1] == b'\r' {
                index - 1
            } else {
                index
            };
            lines.push(&stripped[start..end]);
            start = index + 1;
        }
        index += 1;
    }
    lines.push(&stripped[start..]);
    lines
}

fn line_number_for_index(content: &str, byte_index: usize) -> usize {
    content.as_bytes()[..byte_index.min(content.len())]
        .iter()
        .filter(|b| **b == b'\n')
        .count()
        + 1
}

#[derive(Debug, Clone)]
struct SearchEntry {
    path: PathBuf,
    line_number: Option<usize>,
    text: String,
}

fn first_line(value: &str) -> &str {
    value.split('\n').next().unwrap_or("")
}

fn only_matching_entries(path: &Path, line_number: usize, text: &str) -> Vec<SearchEntry> {
    if text.is_empty() {
        return vec![SearchEntry {
            path: path.to_path_buf(),
            line_number: Some(line_number),
            text: String::new(),
        }];
    }
    text.split('\n')
        .enumerate()
        .filter(|(_, line)| !line.is_empty())
        .map(|(index, line)| SearchEntry {
            path: path.to_path_buf(),
            line_number: Some(line_number + index),
            text: line.strip_suffix('\r').unwrap_or(line).to_string(),
        })
        .collect()
}

struct FileSearchOutcome {
    match_count: usize,
    entries: Vec<SearchEntry>,
}

fn search_single_line(
    path: &Path,
    content: &str,
    regex: &Regex,
    input: &GrepInput,
    mode: GrepMode,
    cancel: &CancelToken,
    deadline: Instant,
) -> Result<FileSearchOutcome, SearchInterrupt> {
    let lines = split_search_lines(content);
    if input.only_matching && mode == GrepMode::Content {
        let mut entries = Vec::new();
        let mut matching_lines = 0usize;
        let context = input.context.unwrap_or(0) as usize;
        let before = input.before_context.unwrap_or(context as i64) as usize;
        let after = input.after_context.unwrap_or(context as i64) as usize;
        let mut matched_line_indexes: Vec<usize> = Vec::new();
        let mut matches_by_line: std::collections::BTreeMap<usize, Vec<SearchEntry>> =
            std::collections::BTreeMap::new();
        for (index, line) in lines.iter().enumerate() {
            if index % SEARCH_CHECK_INTERVAL == 0 {
                if let Some(interrupt) = check_search_interrupt(cancel, deadline) {
                    return Err(interrupt);
                }
            }
            let mut line_entries = Vec::new();
            for (found_index, found) in regex.find_iter(line).enumerate() {
                if found_index % SEARCH_CHECK_INTERVAL == 0 {
                    if let Some(interrupt) = check_search_interrupt(cancel, deadline) {
                        return Err(interrupt);
                    }
                }
                line_entries.extend(only_matching_entries(path, index + 1, found.as_str()));
            }
            if !line_entries.is_empty() {
                matching_lines += 1;
                matched_line_indexes.push(index);
                matches_by_line.insert(index, line_entries);
            }
        }
        let mut context_indexes = std::collections::BTreeSet::new();
        for index in &matched_line_indexes {
            let start = index.saturating_sub(before);
            let end = (*index + after).min(lines.len().saturating_sub(1));
            for context_index in start..=end {
                context_indexes.insert(context_index);
            }
        }
        for (position, context_index) in context_indexes.into_iter().enumerate() {
            if position % SEARCH_CHECK_INTERVAL == 0 {
                if let Some(interrupt) = check_search_interrupt(cancel, deadline) {
                    return Err(interrupt);
                }
            }
            if let Some(line_entries) = matches_by_line.remove(&context_index) {
                entries.extend(line_entries);
            } else if let Some(line) = lines.get(context_index) {
                entries.push(SearchEntry {
                    path: path.to_path_buf(),
                    line_number: Some(context_index + 1),
                    text: (*line).to_string(),
                });
            }
        }
        return Ok(FileSearchOutcome {
            match_count: matching_lines,
            entries,
        });
    }
    let mut matching_indexes: Vec<usize> = Vec::new();
    for (index, line) in lines.iter().enumerate() {
        if index % SEARCH_CHECK_INTERVAL == 0 {
            if let Some(interrupt) = check_search_interrupt(cancel, deadline) {
                return Err(interrupt);
            }
        }
        if regex.is_match(line) {
            matching_indexes.push(index);
        }
    }
    if matching_indexes.is_empty() {
        return Ok(FileSearchOutcome {
            match_count: 0,
            entries: Vec::new(),
        });
    }
    let context = input.context.unwrap_or(0) as usize;
    let before = input.before_context.unwrap_or(context as i64) as usize;
    let after = input.after_context.unwrap_or(context as i64) as usize;
    let mut indexes = std::collections::BTreeSet::new();
    for index in &matching_indexes {
        let start = index.saturating_sub(before);
        let end = (*index + after).min(lines.len().saturating_sub(1));
        for context_index in start..=end {
            indexes.insert(context_index);
        }
    }
    let mut entries = Vec::new();
    for (position, index) in indexes.into_iter().enumerate() {
        if position % SEARCH_CHECK_INTERVAL == 0 {
            if let Some(interrupt) = check_search_interrupt(cancel, deadline) {
                return Err(interrupt);
            }
        }
        if let Some(line) = lines.get(index) {
            entries.push(SearchEntry {
                path: path.to_path_buf(),
                line_number: Some(index + 1),
                text: (*line).to_string(),
            });
        }
    }
    Ok(FileSearchOutcome {
        match_count: matching_indexes.len(),
        entries,
    })
}

fn search_multiline(
    path: &Path,
    content: &str,
    regex: &Regex,
    input: &GrepInput,
    cancel: &CancelToken,
    deadline: Instant,
) -> Result<FileSearchOutcome, SearchInterrupt> {
    let mut entries = Vec::new();
    let mut match_count = 0usize;
    for (position, found) in regex.find_iter(content).enumerate() {
        if position % SEARCH_CHECK_INTERVAL == 0 {
            if let Some(interrupt) = check_search_interrupt(cancel, deadline) {
                return Err(interrupt);
            }
        }
        let line_number = line_number_for_index(content, found.start());
        let text = found.as_str();
        if input.only_matching {
            entries.extend(only_matching_entries(path, line_number, text));
        } else {
            entries.push(SearchEntry {
                path: path.to_path_buf(),
                line_number: Some(line_number),
                text: first_line(text)
                    .strip_suffix('\r')
                    .unwrap_or(first_line(text))
                    .to_string(),
            });
        }
        match_count += 1;
    }
    Ok(FileSearchOutcome {
        match_count,
        entries,
    })
}

fn apply_head_limit<T: Clone>(
    items: &[T],
    head_limit: Option<usize>,
    offset: usize,
) -> (Vec<T>, bool, Option<usize>, Option<usize>) {
    let applied_offset = if offset > 0 { Some(offset) } else { None };
    if head_limit == Some(0) {
        return (
            items.iter().skip(offset).cloned().collect(),
            false,
            None,
            applied_offset,
        );
    }
    let effective = head_limit.unwrap_or(DEFAULT_GREP_HEAD_LIMIT);
    let end = offset.saturating_add(effective).min(items.len());
    let sliced: Vec<T> = if offset >= items.len() {
        Vec::new()
    } else {
        items[offset..end].to_vec()
    };
    let truncated = items.len().saturating_sub(offset) > effective;
    let applied_limit = if truncated { Some(effective) } else { None };
    (sliced, truncated, applied_limit, applied_offset)
}

struct GrepSearchOutcome {
    matching_files: Vec<(PathBuf, u128)>,
    content_entries: Vec<SearchEntry>,
    count_entries: Vec<(PathBuf, usize)>,
    num_matches: usize,
    search_truncated: bool,
}

fn run_grep_search(
    parsed: GrepInput,
    regex: Regex,
    glob_matcher: Option<GlobMatcher>,
    search_path: PathBuf,
    cancel: CancelToken,
    limits: GrepLimits,
) -> Result<GrepSearchOutcome, ToolError> {
    if cancel.is_cancelled() {
        return Err(grep_cancelled_error());
    }
    let search_started = Instant::now();
    let active_budget = limits.max_duration.min(Duration::from_secs(24 * 60 * 60));
    let search_deadline = search_started + active_budget;
    let root_meta = fs::metadata(&search_path).map_err(|error| {
        ToolError::Core(
            CoreError::tool_execution(format!(
                "Cannot access search path {}: {error}",
                search_path.display()
            ))
            .code("grep_invalid_path")
            .recoverable(true),
        )
    })?;
    let root_for_filter = if root_meta.is_dir() {
        search_path.clone()
    } else {
        search_path
            .parent()
            .map(Path::to_path_buf)
            .unwrap_or_else(|| search_path.clone())
    };

    let mut search_truncated = false;
    let mut candidates: Vec<PathBuf> = Vec::new();
    let mut consider = |file_path: PathBuf| {
        let relative = file_path
            .strip_prefix(&root_for_filter)
            .map(|p| p.to_string_lossy().replace('\\', "/"))
            .unwrap_or_else(|_| file_path.to_string_lossy().replace('\\', "/"));
        let file_name = file_path
            .file_name()
            .map(|name| name.to_string_lossy().to_string())
            .unwrap_or_default();
        if let Some(matcher) = &glob_matcher {
            if !matcher.is_match(&relative, &file_name) {
                return;
            }
        }
        if let Some(file_type) = &parsed.file_type {
            if !matches_file_type(&file_path, file_type) {
                return;
            }
        }
        candidates.push(file_path);
    };
    if root_meta.is_file() {
        consider(search_path.clone());
    } else if root_meta.is_dir() {
        let remaining = search_deadline.saturating_duration_since(Instant::now());
        let walk_limits = WalkLimits {
            max_entries: limits.walk.max_entries,
            max_duration: limits.walk.max_duration.min(remaining),
        };
        match walk_files_controlled(
            &search_path,
            &cancel,
            walk_limits,
            &mut |file_path, _meta| consider(file_path),
        ) {
            WalkOutcome::Cancelled => return Err(grep_cancelled_error()),
            WalkOutcome::BudgetExhausted => search_truncated = true,
            WalkOutcome::Completed => {}
        }
    }

    let mut content_entries: Vec<SearchEntry> = Vec::new();
    let mut count_entries: Vec<(PathBuf, usize)> = Vec::new();
    let mut matching_files: Vec<(PathBuf, u128)> = Vec::new();
    let mut num_matches = 0usize;
    for candidate in candidates {
        if cancel.is_cancelled() {
            return Err(grep_cancelled_error());
        }
        if Instant::now() >= search_deadline {
            search_truncated = true;
            break;
        }
        let bytes = match fs::read(&candidate) {
            Ok(bytes) => bytes,
            Err(_) => continue,
        };
        if cancel.is_cancelled() {
            return Err(grep_cancelled_error());
        }
        if Instant::now() >= search_deadline {
            search_truncated = true;
            break;
        }
        if bytes.contains(&0) {
            continue;
        }
        let content = String::from_utf8_lossy(&bytes).to_string();
        let outcome = if parsed.multiline {
            search_multiline(
                &candidate,
                &content,
                &regex,
                &parsed,
                &cancel,
                search_deadline,
            )
        } else {
            search_single_line(
                &candidate,
                &content,
                &regex,
                &parsed,
                parsed.output_mode,
                &cancel,
                search_deadline,
            )
        };
        let outcome = match outcome {
            Ok(outcome) => outcome,
            Err(SearchInterrupt::Cancelled) => return Err(grep_cancelled_error()),
            Err(SearchInterrupt::BudgetExhausted) => {
                search_truncated = true;
                break;
            }
        };
        if outcome.match_count == 0 {
            continue;
        }
        num_matches += outcome.match_count;
        let mtime = fs::metadata(&candidate)
            .ok()
            .and_then(|meta| meta.modified().ok())
            .and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok())
            .map(|duration| duration.as_millis())
            .unwrap_or(0);
        matching_files.push((candidate.clone(), mtime));
        match parsed.output_mode {
            GrepMode::Content => content_entries.extend(outcome.entries),
            GrepMode::Count => count_entries.push((candidate, outcome.match_count)),
            GrepMode::FilesWithMatches => {}
        }
    }
    matching_files.sort_by(|left, right| {
        right
            .1
            .cmp(&left.1)
            .then_with(|| left.0.to_string_lossy().cmp(&right.0.to_string_lossy()))
    });
    Ok(GrepSearchOutcome {
        matching_files,
        content_entries,
        count_entries,
        num_matches,
        search_truncated,
    })
}

pub struct GrepHandler;

impl GrepHandler {
    pub(crate) async fn handle_with_limits(
        &self,
        input: Value,
        context: &ToolContext,
        limits: GrepLimits,
    ) -> Result<Value, ToolError> {
        let mut parsed = parse_grep_input(&input)
            .map_err(|message| ToolError::HandlerFailure(ToolHandlerFailure::new(1, message)))?;
        let started = Instant::now();
        let pattern = parsed.pattern.trim();
        if pattern.is_empty() {
            return Err(ToolError::Core(
                CoreError::tool_execution("Grep pattern must not be empty")
                    .code("grep_invalid_pattern")
                    .recoverable(true),
            ));
        }
        // Basic search (host preference `nativeSearchEnhancementsEnabled =
        // false`): literal substring matching only. Multiline matching and
        // context lines are unavailable; glob/type/output_mode/pagination keep
        // working because they are applied after matching.
        if !context.native_search_enhancements {
            parsed.pattern = regex::escape(pattern);
            parsed.multiline = false;
            parsed.before_context = None;
            parsed.after_context = None;
            parsed.context = None;
        }
        let pattern = parsed.pattern.trim();
        let regex = RegexBuilder::new(pattern)
            .case_insensitive(parsed.ignore_case)
            .dot_matches_new_line(parsed.multiline)
            .build()
            .map_err(|_| {
                ToolError::Core(
                    CoreError::tool_execution(format!(
                        "Invalid grep regular expression: {pattern}"
                    ))
                    .code("grep_invalid_pattern")
                    .recoverable(true),
                )
            })?;
        let glob_matcher = match &parsed.glob {
            Some(glob) => Some(GlobMatcher::new(glob).map_err(|message| {
                ToolError::Core(
                    CoreError::tool_execution(message)
                        .code("grep_invalid_pattern")
                        .recoverable(true),
                )
            })?),
            None => None,
        };
        let working_directory = context.working_directory.to_string_lossy().to_string();
        let workspace_root = context.workspace_root.to_string_lossy().to_string();
        let search_path = match &parsed.path {
            Some(path) => {
                resolve_workspace_path(path, &working_directory, &workspace_root, "read")?
            }
            None => {
                resolve_tool_working_directory(None, &working_directory, &workspace_root, "read")?
            }
        };
        let output_mode = parsed.output_mode;
        let head_limit = parsed.head_limit.map(|v| v.max(0) as usize);
        let offset = parsed.offset.map(|v| v.max(0) as usize).unwrap_or(0);
        let show_line_numbers = parsed.show_line_numbers.unwrap_or(true);

        if context.cancel.is_cancelled() {
            return Err(grep_cancelled_error());
        }
        let cancel = context.cancel.clone();
        let cancel_waiter = context.cancel.clone();
        // Directory traversal, file reads and regex matching all stay off the
        // async worker thread.
        let mut blocking = tokio::task::spawn_blocking(move || {
            run_grep_search(parsed, regex, glob_matcher, search_path, cancel, limits)
        });
        let joined = tokio::select! {
            biased;
            joined = &mut blocking => Some(joined),
            _ = cancel_waiter.cancelled() => None,
        };
        let joined = match joined {
            Some(joined) => joined,
            None => {
                // Wait for the blocking task to observe cancellation and exit
                // so no worker thread is left behind.
                let _ = blocking.await;
                return Err(grep_cancelled_error());
            }
        };
        let outcome = joined.map_err(|error| {
            ToolError::Core(CoreError::tool_execution(format!(
                "Grep search task failed: {error}"
            )))
        })??;
        let GrepSearchOutcome {
            matching_files,
            content_entries,
            count_entries,
            num_matches,
            search_truncated,
        } = outcome;
        let duration_ms = started.elapsed().as_millis() as u64;
        let all_filenames: Vec<String> = matching_files
            .iter()
            .map(|(path, _)| to_display_path(path, &context.working_directory))
            .collect();

        let mut output = serde_json::Map::new();
        output.insert("mode".to_string(), json!(output_mode.as_str()));
        output.insert("durationMs".to_string(), json!(duration_ms));
        match output_mode {
            GrepMode::FilesWithMatches => {
                let (items, truncated, applied_limit, applied_offset) =
                    apply_head_limit(&all_filenames, head_limit, offset);
                output.insert("numFiles".to_string(), json!(items.len()));
                output.insert("filenames".to_string(), json!(items));
                output.insert("numMatches".to_string(), json!(num_matches));
                output.insert(
                    "truncated".to_string(),
                    json!(truncated || search_truncated),
                );
                if let Some(limit) = applied_limit {
                    output.insert("appliedLimit".to_string(), json!(limit));
                }
                if let Some(applied_offset) = applied_offset {
                    output.insert("appliedOffset".to_string(), json!(applied_offset));
                }
            }
            GrepMode::Content => {
                let (items, truncated, applied_limit, applied_offset) =
                    apply_head_limit(&content_entries, head_limit, offset);
                let lines: Vec<String> = items
                    .iter()
                    .map(|entry| {
                        let path = to_display_path(&entry.path, &context.working_directory);
                        if show_line_numbers {
                            if let Some(line_number) = entry.line_number {
                                return format!("{path}:{line_number}:{}", entry.text);
                            }
                        }
                        format!("{path}:{}", entry.text)
                    })
                    .collect();
                output.insert("numFiles".to_string(), json!(all_filenames.len()));
                output.insert("filenames".to_string(), json!([]));
                output.insert("content".to_string(), json!(lines.join("\n")));
                output.insert("numLines".to_string(), json!(items.len()));
                output.insert("numMatches".to_string(), json!(num_matches));
                output.insert(
                    "truncated".to_string(),
                    json!(truncated || search_truncated),
                );
                if let Some(limit) = applied_limit {
                    output.insert("appliedLimit".to_string(), json!(limit));
                }
                if let Some(applied_offset) = applied_offset {
                    output.insert("appliedOffset".to_string(), json!(applied_offset));
                }
            }
            GrepMode::Count => {
                let (items, truncated, applied_limit, applied_offset) =
                    apply_head_limit(&count_entries, head_limit, offset);
                let lines: Vec<String> = items
                    .iter()
                    .map(|(path, count)| {
                        format!(
                            "{}:{count}",
                            to_display_path(path, &context.working_directory)
                        )
                    })
                    .collect();
                output.insert("numFiles".to_string(), json!(all_filenames.len()));
                output.insert("filenames".to_string(), json!([]));
                output.insert("content".to_string(), json!(lines.join("\n")));
                output.insert("numMatches".to_string(), json!(num_matches));
                output.insert(
                    "truncated".to_string(),
                    json!(truncated || search_truncated),
                );
                if let Some(limit) = applied_limit {
                    output.insert("appliedLimit".to_string(), json!(limit));
                }
                if let Some(applied_offset) = applied_offset {
                    output.insert("appliedOffset".to_string(), json!(applied_offset));
                }
            }
        }
        Ok(Value::Object(output))
    }
}

#[async_trait]
impl ToolHandler for GrepHandler {
    async fn handle(&self, input: Value, context: &ToolContext) -> Result<Value, ToolError> {
        self.handle_with_limits(input, context, GrepLimits::default())
            .await
    }
}

fn format_limit_info(applied_limit: Option<u64>, applied_offset: Option<u64>) -> String {
    let mut parts: Vec<String> = Vec::new();
    if let Some(limit) = applied_limit {
        parts.push(format!("limit: {limit}"));
    }
    if let Some(offset) = applied_offset {
        parts.push(format!("offset: {offset}"));
    }
    parts.join(", ")
}

fn plural(count: u64, noun: &str) -> String {
    if count == 1 {
        noun.to_string()
    } else {
        format!("{noun}s")
    }
}

pub fn format_grep_model_content(output: &Value) -> String {
    let mode = output
        .get("mode")
        .and_then(Value::as_str)
        .unwrap_or("files_with_matches");
    let applied_limit = output.get("appliedLimit").and_then(Value::as_u64);
    let applied_offset = output.get("appliedOffset").and_then(Value::as_u64);
    let limit_info = format_limit_info(applied_limit, applied_offset);
    let content = output.get("content").and_then(Value::as_str).unwrap_or("");
    let truncated = output
        .get("truncated")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let budget_truncated = truncated && limit_info.is_empty();
    let formatted = match mode {
        "content" => {
            let content = if content.is_empty() {
                "No matches found"
            } else {
                content
            };
            if limit_info.is_empty() {
                content.to_string()
            } else {
                format!("{content}\n\n[Showing results with pagination = {limit_info}]")
            }
        }
        "count" => {
            let content = if content.is_empty() {
                "No matches found"
            } else {
                content
            };
            let matches = output
                .get("numMatches")
                .and_then(Value::as_u64)
                .unwrap_or(0);
            let files = output.get("numFiles").and_then(Value::as_u64).unwrap_or(0);
            let summary = format!(
                "Found {matches} total {} across {files} {}.",
                plural(matches, "occurrence"),
                plural(files, "file")
            );
            if limit_info.is_empty() {
                format!("{content}\n\n{summary}")
            } else {
                format!("{content}\n\n{summary} with pagination = {limit_info}")
            }
        }
        _ => {
            let filenames: Vec<&str> = output
                .get("filenames")
                .and_then(Value::as_array)
                .map(|items| items.iter().filter_map(Value::as_str).collect())
                .unwrap_or_default();
            let file_count = output
                .get("numFiles")
                .and_then(Value::as_u64)
                .unwrap_or(filenames.len() as u64);
            if file_count == 0 {
                "No files found".to_string()
            } else {
                let suffix = if limit_info.is_empty() {
                    String::new()
                } else {
                    format!(" {limit_info}")
                };
                format!(
                    "Found {file_count} {}{suffix}\n{}",
                    plural(file_count, "file"),
                    filenames.join("\n")
                )
            }
        }
    };
    if budget_truncated {
        format!("{formatted}\n\n[Results are truncated because the search budget was exhausted.]")
    } else {
        formatted
    }
}

pub fn create_grep_tool_spec() -> ToolSpec {
    let metadata = ToolMetadata::new(
        "Grep",
        true,
        false,
        true,
        SideEffectScope::None,
        RiskLevel::Low,
        false,
    )
    .description(
        "Content search built on ripgrep-compatible regular expressions. Prefer this over `grep`/`rg` via Bash.\n\n- Full regex syntax (e.g. \"log.*Error\", \"function\\\\s+\\\\w+\").\n- Filter with `glob` (e.g. \"**/*.tsx\") or `type` (e.g. \"js\", \"py\", \"rust\").\n- `output_mode`: \"content\" (matching lines), \"files_with_matches\" (paths only, default), or \"count\".\n- `multiline: true` for patterns that span lines.",
    )
    .timeout_ms(DEFAULT_GREP_TIMEOUT_MS)
    .max_output_bytes(20_000);
    let permission = ToolPermissionSpec {
        permission: "read".to_string(),
        reason: "Grep only searches file contents and has no external side effects".to_string(),
        risk_level: RiskLevel::Low,
        side_effect_scope: SideEffectScope::None,
        needs_approval: false,
        pattern_sources: vec![
            ToolPermissionPatternSource::Path,
            ToolPermissionPatternSource::Input,
        ],
        always_allow_pattern_sources: vec![
            ToolPermissionPatternSource::Path,
            ToolPermissionPatternSource::Input,
        ],
        deny_priority: DenyPriority::BeforeAsk,
        always_ask: None,
        ask_options: None,
        confirmation_handled_by_tool: None,
    };
    let input_schema = json!({
        "type": "object",
        "properties": {
            "pattern": {"type": "string"},
            "path": {"type": "string"},
            "glob": {"type": "string"},
            "output_mode": {"type": "string", "enum": ["content", "files_with_matches", "count"]},
            "-B": {"type": "number"},
            "-A": {"type": "number"},
            "-C": {"type": "number"},
            "context": {"type": "number"},
            "-n": {"type": "boolean"},
            "-i": {"type": "boolean"},
            "-o": {"type": "boolean"},
            "type": {"type": "string"},
            "head_limit": {"type": "number"},
            "offset": {"type": "number"},
            "multiline": {"type": "boolean"}
        },
        "required": ["pattern"],
        "additionalProperties": false
    });
    let mut spec = ToolSpec::new(
        metadata,
        "grep",
        permission,
        Arc::new(GrepHandler),
        input_schema,
    );
    spec.validate_input = Some(Arc::new(|input, _ctx| validate_grep_input(input)));
    spec.format_model_content = Some(Arc::new(format_grep_model_content));
    spec
}

#[cfg(test)]
mod tests {
    use super::*;

    fn context(dir: &Path) -> ToolContext {
        ToolContext::new(dir, dir, "session-grep")
    }

    #[tokio::test]
    async fn grep_modes_and_pagination() {
        let dir = tempfile::tempdir().unwrap();
        fs::create_dir_all(dir.path().join("src")).unwrap();
        fs::write(
            dir.path().join("src/a.ts"),
            "const foo = 1;\nlet bar = 2;\nfunction fooBar() {}\n",
        )
        .unwrap();
        fs::write(dir.path().join("src/b.js"), "foo();\nfoo();\n").unwrap();
        fs::write(dir.path().join("src/c.txt"), "nothing here\n").unwrap();
        let ctx = context(dir.path());

        let files = GrepHandler
            .handle(json!({"pattern": "foo"}), &ctx)
            .await
            .unwrap();
        assert_eq!(files["mode"], "files_with_matches");
        assert_eq!(files["numFiles"], 2);
        assert_eq!(files["numMatches"], 4);
        let mut names: Vec<&str> = files["filenames"]
            .as_array()
            .unwrap()
            .iter()
            .map(|v| v.as_str().unwrap())
            .collect();
        names.sort();
        assert_eq!(names, vec!["src/a.ts", "src/b.js"]);
        assert!(format_grep_model_content(&files).starts_with("Found 2 files"));

        let content = GrepHandler
            .handle(
                json!({"pattern": "foo", "output_mode": "content", "path": "src/a.ts"}),
                &ctx,
            )
            .await
            .unwrap();
        assert_eq!(
            content["content"],
            "src/a.ts:1:const foo = 1;\nsrc/a.ts:3:function fooBar() {}"
        );
        assert_eq!(content["numLines"], 2);
        assert_eq!(content["numMatches"], 2);

        let count = GrepHandler
            .handle(
                json!({"pattern": "foo", "output_mode": "count", "type": "ts"}),
                &ctx,
            )
            .await
            .unwrap();
        assert_eq!(count["content"], "src/a.ts:2");
        assert_eq!(count["numFiles"], 1);
        assert!(
            format_grep_model_content(&count).contains("Found 2 total occurrences across 1 file.")
        );

        let filtered = GrepHandler
            .handle(json!({"pattern": "foo", "glob": "*.js"}), &ctx)
            .await
            .unwrap();
        assert_eq!(filtered["filenames"], json!(["src/b.js"]));

        let ignored_case = GrepHandler
            .handle(json!({"pattern": "FOO", "-i": true}), &ctx)
            .await
            .unwrap();
        assert_eq!(ignored_case["numFiles"], 2);

        let limited = GrepHandler
            .handle(
                json!({"pattern": "foo", "output_mode": "content", "head_limit": 1, "offset": 1}),
                &ctx,
            )
            .await
            .unwrap();
        assert_eq!(limited["numLines"], 1);
        assert_eq!(limited["truncated"], true);
        assert_eq!(limited["appliedLimit"], 1);
        assert_eq!(limited["appliedOffset"], 1);
        assert!(format_grep_model_content(&limited).contains("limit: 1, offset: 1"));
    }

    #[tokio::test]
    async fn grep_context_only_matching_and_multiline() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("ctx.txt");
        fs::write(&file, "l1\nl2\nmatch here\nl4\nl5\n").unwrap();
        let ctx = context(dir.path());

        let with_context = GrepHandler
            .handle(
                json!({"pattern": "match", "output_mode": "content", "path": "ctx.txt", "-C": 1, "-n": false}),
                &ctx,
            )
            .await
            .unwrap();
        assert_eq!(
            with_context["content"],
            "ctx.txt:l2\nctx.txt:match here\nctx.txt:l4"
        );

        let only = GrepHandler
            .handle(
                json!({"pattern": "m[a-z]+ch", "output_mode": "content", "path": "ctx.txt", "-o": true}),
                &ctx,
            )
            .await
            .unwrap();
        assert_eq!(only["content"], "ctx.txt:3:match");

        fs::write(&file, "start\nend\n").unwrap();
        let multiline = GrepHandler
            .handle(
                json!({"pattern": "start\\nend", "output_mode": "content", "path": "ctx.txt", "multiline": true}),
                &ctx,
            )
            .await
            .unwrap();
        assert_eq!(multiline["content"], "ctx.txt:1:start");
        assert_eq!(multiline["numMatches"], 1);

        let invalid = GrepHandler
            .handle(json!({"pattern": "(", "path": "ctx.txt"}), &ctx)
            .await
            .unwrap_err();
        match invalid {
            ToolError::Core(core) => assert_eq!(core.code.as_deref(), Some("grep_invalid_pattern")),
            other => panic!("unexpected {other:?}"),
        }
    }

    #[tokio::test]
    async fn grep_basic_search_is_literal_and_ignores_context_and_multiline() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("basic.txt"), "a.b here\naxb here\nm1\nm2\n").unwrap();

        // Enhanced (default): `a.b` is a regex, so both lines match.
        let enhanced = context(dir.path());
        let regex_hits = GrepHandler
            .handle(
                json!({"pattern": "a.b", "output_mode": "content", "path": "basic.txt"}),
                &enhanced,
            )
            .await
            .unwrap();
        assert_eq!(regex_hits["numLines"], 2);

        // Basic: `a.b` is a literal, only the literal line matches.
        let basic = context(dir.path()).with_native_search_enhancements(false);
        let literal_hits = GrepHandler
            .handle(
                json!({"pattern": "a.b", "output_mode": "content", "path": "basic.txt"}),
                &basic,
            )
            .await
            .unwrap();
        assert_eq!(literal_hits["content"], "basic.txt:1:a.b here");
        assert_eq!(literal_hits["numMatches"], 1);

        // Basic: `-C` is ignored (matching line only).
        let no_context = GrepHandler
            .handle(
                json!({"pattern": "m1", "output_mode": "content", "path": "basic.txt", "-C": 1}),
                &basic,
            )
            .await
            .unwrap();
        assert_eq!(no_context["content"], "basic.txt:3:m1");

        // Basic: `multiline` is ignored; the literal `m1\nm2` never matches a
        // line, while the same pattern matches one multi-line regex span in
        // enhanced mode.
        let no_multiline = GrepHandler
            .handle(
                json!({"pattern": "m1\nm2", "output_mode": "content", "path": "basic.txt", "multiline": true}),
                &basic,
            )
            .await
            .unwrap();
        assert_eq!(no_multiline["numFiles"], 0);
        let enhanced_multiline = GrepHandler
            .handle(
                json!({"pattern": "m1\nm2", "output_mode": "content", "path": "basic.txt", "multiline": true}),
                &enhanced,
            )
            .await
            .unwrap();
        assert_eq!(enhanced_multiline["numMatches"], 1);
    }

    #[tokio::test]
    async fn grep_budget_exhaustion_marks_truncated_honestly() {
        let dir = tempfile::tempdir().unwrap();
        for part in 0..2 {
            let sub = dir.path().join(format!("part_{part:02}"));
            fs::create_dir_all(&sub).unwrap();
            for file in 0..10 {
                fs::write(sub.join(format!("f_{file:02}.txt")), "needle line\n").unwrap();
            }
        }
        let ctx = context(dir.path());
        let started = Instant::now();
        let output = GrepHandler
            .handle_with_limits(
                json!({"pattern": "needle"}),
                &ctx,
                GrepLimits {
                    walk: WalkLimits {
                        max_entries: 8,
                        max_duration: Duration::from_secs(60),
                    },
                    max_duration: Duration::from_secs(60),
                },
            )
            .await
            .unwrap();
        assert!(started.elapsed() < Duration::from_secs(2));
        assert_eq!(output["truncated"], true);
        let model = format_grep_model_content(&output);
        assert!(model.contains("truncated"), "model content: {model}");
        let partial_files = output["numFiles"].as_u64().unwrap();
        assert!(
            partial_files > 0 && partial_files < 20,
            "expected honest partial results, got {partial_files}"
        );
        assert!(output["numMatches"].as_u64().unwrap() >= partial_files);

        // Exhausting the total time budget marks truncated instead of claiming
        // a complete, empty result.
        let time_limited = GrepHandler
            .handle_with_limits(
                json!({"pattern": "needle"}),
                &ctx,
                GrepLimits {
                    walk: WalkLimits::default(),
                    max_duration: Duration::ZERO,
                },
            )
            .await
            .unwrap();
        assert_eq!(time_limited["truncated"], true);
        assert_eq!(time_limited["numFiles"], 0);
        assert_eq!(time_limited["numMatches"], 0);
        assert!(format_grep_model_content(&time_limited).contains("truncated"));
    }

    #[test]
    fn search_single_line_honors_cancellation_and_deadline() {
        let regex = Regex::new("needle").unwrap();
        let input =
            parse_grep_input(&json!({"pattern": "needle", "output_mode": "content"})).unwrap();
        let content = "needle\n".repeat(10);
        let path = Path::new("file.txt");

        let cancel = CancelToken::new();
        cancel.cancel();
        let deadline = Instant::now() + Duration::from_secs(60);
        let cancelled = search_single_line(
            path,
            &content,
            &regex,
            &input,
            GrepMode::Content,
            &cancel,
            deadline,
        );
        assert_eq!(cancelled.err(), Some(SearchInterrupt::Cancelled));

        let cancel = CancelToken::new();
        let expired = search_single_line(
            path,
            &content,
            &regex,
            &input,
            GrepMode::Content,
            &cancel,
            Instant::now(),
        );
        assert_eq!(expired.err(), Some(SearchInterrupt::BudgetExhausted));
    }
}
