//! Read tool handler (text files). Images, video, PDF and notebooks are
//! explicitly reported as unsupported in this build instead of being faked.

use std::fs;
use std::path::Path;
use std::sync::Arc;

use async_trait::async_trait;
use chrono::Utc;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::error::{CoreError, CoreErrorType, ToolError, ToolHandlerFailure};
use crate::paths::resolve_workspace_path;
use crate::tool::context::{ToolContext, ToolValidationContext};
use crate::tool::read_state::{
    find_latest_read_file_state, normalize_read_file_state_mtime_ms, requested_path_field,
    set_read_file_state_entry, ReadFileStateEntry,
};
use crate::tool::spec::{ToolHandler, ToolSpec};
use crate::types::{
    DenyPriority, RiskLevel, SideEffectScope, ToolMetadata, ToolPermissionPatternSource,
    ToolPermissionSpec,
};

use super::file_common::{
    decode_utf8_text, find_similar_filename, format_file_size, handler_failure, metadata_mtime_ms,
    normalize_lf, path_to_string, revision_id_for,
};

pub const READ_MAX_FILE_SIZE_BYTES: u64 = 256 * 1024;
pub const READ_MAX_OUTPUT_TOKENS: usize = 25_000;
pub const READ_DEFAULT_MAX_LINES: u64 = 2_000;
pub const READ_FILE_UNCHANGED_STUB: &str =
    "Wasted call — file unchanged since your last Read. Refer to that earlier tool_result instead.";

const UNSUPPORTED_BINARY_EXTENSIONS: &[&str] = &[
    ".7z", ".a", ".bin", ".bz2", ".class", ".dll", ".dmg", ".dylib", ".exe", ".gz", ".jar", ".o",
    ".pyc", ".rar", ".so", ".tar", ".tgz", ".wasm", ".zip",
];
const BLOCKING_DEVICE_PATHS: &[&str] = &[
    "/dev/console",
    "/dev/fd/0",
    "/dev/fd/1",
    "/dev/fd/2",
    "/dev/full",
    "/dev/random",
    "/dev/stderr",
    "/dev/stdin",
    "/dev/stdout",
    "/dev/tty",
    "/dev/urandom",
    "/dev/zero",
];
const IMAGE_EXTENSIONS: &[&str] = &[
    ".png", ".jpg", ".jpeg", ".gif", ".webp", ".bmp", ".ico", ".tif", ".tiff", ".avif", ".heic",
    ".heif",
];
const VIDEO_EXTENSIONS: &[&str] = &[
    ".mp4", ".mov", ".webm", ".mkv", ".m4v", ".avi", ".mpeg", ".mpg", ".wmv", ".flv",
];

#[derive(Debug, Clone)]
pub struct ReadInput {
    pub file_path: String,
    pub offset: Option<u64>,
    pub limit: Option<u64>,
    pub pages: Option<String>,
}

fn coerce_number_field(value: &Value) -> Value {
    let unwrapped = match value {
        Value::Array(items) if items.len() == 1 => &items[0],
        other => other,
    };
    if let Some(text) = unwrapped.as_str() {
        let trimmed = text.trim();
        let valid_shape = {
            let digits = trimmed.strip_prefix(['+', '-']).unwrap_or(trimmed);
            match digits.split_once('.') {
                Some((left, right)) => {
                    !left.is_empty()
                        && left.chars().all(|c| c.is_ascii_digit())
                        && !right.is_empty()
                        && right.chars().all(|c| c.is_ascii_digit())
                }
                None => !digits.is_empty() && digits.chars().all(|c| c.is_ascii_digit()),
            }
        };
        if valid_shape {
            if let Ok(parsed) = trimmed.parse::<f64>() {
                if parsed.is_finite() {
                    if parsed.fract() == 0.0 && parsed.abs() <= 9_007_199_254_740_991.0 {
                        return json!(parsed as i64);
                    }
                    return json!(parsed);
                }
            }
        }
    }
    unwrapped.clone()
}

/// Coerce and validate Read input (upstream `coerceReadInput` + provider schema).
pub fn parse_read_input(input: &Value) -> Result<ReadInput, String> {
    let Some(object) = input.as_object() else {
        return Err("Read input must be an object".to_string());
    };
    let Some(file_path) = object.get("file_path").and_then(Value::as_str) else {
        return Err("`file_path` must be a string".to_string());
    };
    let offset_value = object.get("offset").map(coerce_number_field);
    let mut limit_value = object.get("limit").map(coerce_number_field);
    let length_value = object.get("length").map(coerce_number_field);
    if let Some(Value::Number(n)) = &offset_value {
        if n.as_f64().is_some_and(|v| v < 0.0) {
            // negative offset is dropped
        }
    }
    let offset = match offset_value {
        None | Some(Value::Null) => None,
        Some(Value::Number(n)) => {
            let v = n.as_f64().unwrap_or(-1.0);
            if v < 0.0 {
                None
            } else if v.fract() != 0.0 {
                return Err("`offset` must be an integer".to_string());
            } else {
                Some(v as u64)
            }
        }
        Some(_) => return Err("`offset` must be a number".to_string()),
    };
    if let Some(Value::Number(n)) = &limit_value {
        if n.as_f64().is_some_and(|v| v <= 0.0) {
            limit_value = None;
        }
    }
    let mut limit = match limit_value {
        None | Some(Value::Null) => None,
        Some(Value::Number(n)) => {
            let v = n.as_f64().unwrap_or(0.0);
            if v.fract() != 0.0 {
                return Err("`limit` must be an integer".to_string());
            }
            Some(v as u64)
        }
        Some(_) => return Err("`limit` must be a number".to_string()),
    };
    if limit.is_none() {
        if let Some(Value::Number(n)) = length_value {
            let v = n.as_f64().unwrap_or(0.0);
            if v > 0.0 {
                if v.fract() != 0.0 {
                    return Err("`length` must be an integer".to_string());
                }
                limit = Some(v as u64);
            }
        }
    }
    let pages = match object.get("pages") {
        None | Some(Value::Null) => None,
        Some(Value::String(s)) => Some(s.clone()),
        Some(_) => return Err("`pages` must be a string".to_string()),
    };
    Ok(ReadInput {
        file_path: file_path.to_string(),
        offset,
        limit,
        pages,
    })
}

fn read_file_extension(lower_path: &str) -> Option<String> {
    let last_slash = lower_path.rfind(['/', '\\']);
    let basename = match last_slash {
        Some(index) => &lower_path[index + 1..],
        None => lower_path,
    };
    let dot = basename.rfind('.')?;
    if dot == 0 {
        return None;
    }
    Some(basename[dot..].to_string())
}

fn validate_pdf_pages(pages: &str) -> Result<(), (i64, String)> {
    let normalized = pages.trim();
    let invalid_message = format!(
        "Invalid pages parameter \"{pages}\". Use a page number (e.g. \"3\"), a range (e.g. \"1-5\"), or an open range (e.g. \"10-\")."
    );
    let (first, last): (u64, Option<u64>) = if let Some(rest) = normalized.strip_suffix('-') {
        let Ok(first) = rest.parse::<u64>() else {
            return Err((7, invalid_message));
        };
        (first, None)
    } else if let Some((left, right)) = normalized.split_once('-') {
        let (Ok(first), Ok(last)) = (left.parse::<u64>(), right.parse::<u64>()) else {
            return Err((7, invalid_message));
        };
        if last < first {
            return Err((7, invalid_message));
        }
        (first, Some(last))
    } else {
        let Ok(first) = normalized.parse::<u64>() else {
            return Err((7, invalid_message));
        };
        (first, Some(first))
    };
    if first < 1 {
        return Err((7, invalid_message));
    }
    if let Some(last) = last {
        if last - first + 1 > 20 {
            return Err((
                8,
                format!(
                    "Page range \"{pages}\" exceeds maximum of 20 pages per request. Please use a smaller range."
                ),
            ));
        }
    }
    Ok(())
}

/// Upstream `getReadInputValidationFailure`.
pub fn get_read_input_validation_failure(
    file_path: &str,
    pages: Option<&str>,
) -> Option<(i64, String)> {
    let lower_path = file_path.to_lowercase();
    let extension = read_file_extension(&lower_path);
    if extension.as_deref() == Some(".pdf") {
        if let Some(pages) = pages {
            if let Err(failure) = validate_pdf_pages(pages) {
                return Some(failure);
            }
        }
    }
    if let Some(ext) = extension.as_deref() {
        if UNSUPPORTED_BINARY_EXTENSIONS.contains(&ext) {
            return Some((
                4,
                format!(
                    "This tool cannot read binary files. The file appears to be a binary {ext} file. Use a skill for this file type if one is available, or a shell command or script that can read the format."
                ),
            ));
        }
    }
    if BLOCKING_DEVICE_PATHS.contains(&lower_path.as_str()) {
        return Some((
            9,
            format!(
                "Cannot read '{file_path}': this path names a device or process file that this tool does not read."
            ),
        ));
    }
    None
}

fn validate_read_input(
    input: &Value,
    _ctx: &ToolValidationContext,
) -> Result<(), ToolHandlerFailure> {
    let parsed = parse_read_input(input).map_err(|message| ToolHandlerFailure::new(1, message))?;
    if let Some((error_code, message)) =
        get_read_input_validation_failure(&parsed.file_path, parsed.pages.as_deref())
    {
        return Err(ToolHandlerFailure::new(error_code, message));
    }
    Ok(())
}

/// Estimate tokens: Chinese characters count double; divide by 4.
pub fn estimate_tokens(text: &str) -> usize {
    let chinese = text
        .chars()
        .filter(|c| ('\u{4e00}'..='\u{9fff}').contains(c))
        .count();
    let other = text.chars().count().saturating_sub(chinese);
    (chinese * 2 + other).div_ceil(4)
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ReadTextOutput {
    #[serde(rename = "type")]
    pub output_type: String,
    pub file_path: String,
    pub content: String,
    pub num_lines: u64,
    pub start_line: u64,
    pub total_lines: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub size_bytes: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub bytes_read: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub truncated: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub truncated_by_token_cap: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub partial_view_notice: Option<String>,
}

fn add_read_line_numbers(content: &str, start_line: u64) -> String {
    content
        .split('\n')
        .enumerate()
        .map(|(index, line)| format!("{}\t{}", start_line + index as u64, line))
        .collect::<Vec<_>>()
        .join("\n")
}

fn format_read_tool_result_warning(body: &str) -> String {
    format!("<system-reminder>{body}</system-reminder>")
}

fn format_read_text_output(output: &ReadTextOutput) -> String {
    let partial_prefix = match &output.partial_view_notice {
        Some(notice) => format!("{}\n\n", format_read_tool_result_warning(notice)),
        None => String::new(),
    };
    if output.content.is_empty() {
        if output.num_lines >= 1 && output.total_lines > 1 {
            return format!(
                "{partial_prefix}{}",
                add_read_line_numbers("", output.start_line)
            );
        }
        let warning = if output.num_lines >= 1 || output.total_lines == 0 {
            format_read_tool_result_warning("Warning: the file exists but the contents are empty.")
        } else {
            format_read_tool_result_warning(&format!(
                "Warning: the file exists but is shorter than the provided offset ({}). The file has {} lines.",
                output.start_line, output.total_lines
            ))
        };
        return format!("{partial_prefix}{warning}");
    }
    format!(
        "{partial_prefix}{}",
        add_read_line_numbers(&output.content, output.start_line)
    )
}

pub fn format_read_model_content(output: &Value) -> String {
    match output.get("type").and_then(Value::as_str) {
        Some("file_unchanged") => READ_FILE_UNCHANGED_STUB.to_string(),
        Some("text") => match serde_json::from_value::<ReadTextOutput>(output.clone()) {
            Ok(parsed) => format_read_text_output(&parsed),
            Err(_) => output.to_string(),
        },
        _ => output.to_string(),
    }
}

fn is_unsupported_media_extension(ext: &str) -> Option<&'static str> {
    if ext == ".pdf" {
        return Some("PDF");
    }
    if ext == ".ipynb" {
        return Some("notebook");
    }
    if IMAGE_EXTENSIONS.contains(&ext) {
        return Some("image");
    }
    if VIDEO_EXTENSIONS.contains(&ext) {
        return Some("video");
    }
    None
}

fn normalized_line_endings_fast(content: &str) -> String {
    normalize_lf(content)
}

struct TokenCapView {
    content: String,
    num_lines: u64,
    start_line: u64,
    total_lines: u64,
    size_bytes: u64,
    bytes_read: u64,
    partial_view_notice: String,
}

fn create_token_cap_partial_view(
    content: &str,
    token_count: usize,
    file_path: &str,
    start_line: u64,
    total_lines: u64,
    size_bytes: u64,
    bytes_read: u64,
) -> Option<TokenCapView> {
    let lines: Vec<&str> = content.split('\n').collect();
    if lines.is_empty() {
        return None;
    }
    let char_count = content.chars().count();
    let chars_per_token = (char_count as f64 / token_count as f64).max(0.5);
    let fits = |text: &str| estimate_tokens(text) <= READ_MAX_OUTPUT_TOKENS;
    let mut line_count = ((lines.len() as f64 * READ_MAX_OUTPUT_TOKENS as f64 / token_count as f64)
        * 0.85)
        .floor()
        .max(1.0)
        .min(lines.len() as f64) as usize;
    let mut view = lines[..line_count].join("\n");
    for _ in 0..6 {
        if fits(&view) || line_count <= 1 {
            break;
        }
        line_count = ((line_count as f64) * 0.7).floor().max(1.0) as usize;
        view = lines[..line_count].join("\n");
    }
    let mut by_characters = false;
    if !fits(&view) || view.trim().is_empty() {
        let mut char_limit = ((READ_MAX_OUTPUT_TOKENS as f64 * chars_per_token) * 0.85)
            .floor()
            .max(1.0) as usize;
        for _ in 0..6 {
            view = content.chars().take(char_limit).collect();
            if fits(&view) {
                break;
            }
            char_limit = ((char_limit as f64) * 0.7).floor().max(1.0) as usize;
        }
        if !fits(&view) {
            return None;
        }
        by_characters = true;
    }
    let shown_lines = if by_characters {
        view.split('\n').count() as u64
    } else {
        line_count as u64
    };
    let last_shown_line = start_line + shown_lines.saturating_sub(1);
    let tokens = format!("{token_count} tokens, cap {READ_MAX_OUTPUT_TOKENS}");
    let partial_view_notice = if !by_characters && last_shown_line < total_lines {
        format!(
            "[Truncated: PARTIAL view \u{2014} {file_path}: showing lines {start_line}-{last_shown_line} of {total_lines} total ({tokens}). Call Read with offset={} limit={shown_lines} for the next page, or Grep to find a specific section. Do NOT answer from this page alone if the answer may be further in the file.]",
            last_shown_line + 1
        )
    } else {
        format!(
            "[Truncated: PARTIAL view \u{2014} {file_path}: showing the first {} of {} characters ({tokens}); this file has very long lines and cannot be paginated by line. Use Grep to find a specific section, or Read with offset/limit to page through it. Do NOT answer from this excerpt alone if the answer may be elsewhere in the file.]",
            view.chars().count(),
            char_count
        )
    };
    Some(TokenCapView {
        content: view,
        num_lines: shown_lines,
        start_line,
        total_lines,
        size_bytes,
        bytes_read,
        partial_view_notice,
    })
}

pub struct ReadHandler;

#[async_trait]
impl ToolHandler for ReadHandler {
    async fn handle(&self, input: Value, context: &ToolContext) -> Result<Value, ToolError> {
        let parsed = parse_read_input(&input).map_err(|message| handler_failure(1, message))?;
        if let Some((error_code, message)) =
            get_read_input_validation_failure(&parsed.file_path, parsed.pages.as_deref())
        {
            return Err(handler_failure(error_code, message));
        }
        let working_directory = path_to_string(&context.working_directory);
        let workspace_root = path_to_string(&context.workspace_root);
        let file_path = resolve_workspace_path(
            &parsed.file_path,
            &working_directory,
            &workspace_root,
            "read",
        )?;
        let resolved_display = path_to_string(&file_path);
        let lower_resolved = resolved_display.to_lowercase();
        let extension = read_file_extension(&lower_resolved).unwrap_or_default();
        if let Some(kind) = is_unsupported_media_extension(&extension) {
            let message = match kind {
                "PDF" => "PDF reading is not supported in this build (no PDF adapter is configured). Read the file with a shell command instead.",
                "image" => "Image reading is not supported in this build (no image adapter is configured). Use a shell command or another tool to inspect this file.",
                "video" => "Video reading is not supported in this build (no video adapter is configured).",
                _ => "Jupyter notebook reading is not supported in this build. Read the notebook JSON with a shell command instead.",
            };
            return Err(super::file_common::tool_execution_error(
                message,
                "read_media_unsupported",
            ));
        }

        let meta = match fs::metadata(&file_path) {
            Ok(meta) => meta,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                let message = super::file_common::missing_file_message(
                    &file_path,
                    &context.working_directory,
                );
                return Err(ToolError::Core(
                    CoreError::new(CoreErrorType::ToolExecutionFailed, message)
                        .code("read_file_not_found")
                        .recoverable(true),
                ));
            }
            Err(error) => {
                return Err(ToolError::Core(CoreError::tool_execution(format!(
                    "Failed to stat {}: {error}",
                    file_path.display()
                ))))
            }
        };
        if meta.is_dir() {
            return Err(ToolError::Core(
                CoreError::tool_execution(format!(
                    "Cannot read directory as text file: {resolved_display}"
                ))
                .code("is_directory"),
            ));
        }
        if !meta.is_file() {
            return Err(ToolError::Core(
                CoreError::tool_execution(format!(
                    "Cannot read non-file path as text: {resolved_display}"
                ))
                .code("not_file"),
            ));
        }
        let size_bytes = meta.len();
        let mtime_ms = metadata_mtime_ms(&meta);
        let revision_id = revision_id_for(mtime_ms, size_bytes);

        // Cache check: identical view and unchanged file.
        let cache_offset = parsed.offset.unwrap_or(1);
        {
            let state = context
                .read_file_state
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            if let Some(entry) = find_latest_read_file_state(&state, &resolved_display) {
                let source_ok = entry
                    .source_tool
                    .as_deref()
                    .map(|tool| tool == "Read")
                    .unwrap_or(true);
                let same_view = source_ok
                    && entry.offset.unwrap_or(1) == cache_offset
                    && entry.limit == parsed.limit;
                if same_view && !entry.is_partial_view {
                    let mtime_same = match (
                        normalize_read_file_state_mtime_ms(entry.mtime_ms.map(|v| v as f64)),
                        normalize_read_file_state_mtime_ms(Some(mtime_ms as f64)),
                    ) {
                        (Some(a), Some(b)) => a == b && entry.size_bytes == Some(size_bytes),
                        _ => {
                            entry.revision_id.as_deref() == Some(revision_id.as_str())
                                || entry.size_bytes == Some(size_bytes)
                        }
                    };
                    if mtime_same {
                        return Ok(json!({
                            "type": "file_unchanged",
                            "filePath": resolved_display
                        }));
                    }
                }
            }
        }

        if parsed.limit.is_none() && size_bytes > READ_MAX_FILE_SIZE_BYTES {
            return Err(ToolError::Core(
                CoreError::new(
                    CoreErrorType::ToolExecutionFailed,
                    format!(
                        "File content ({}) exceeds maximum allowed size ({}). Use offset and limit parameters to read specific portions of the file, or search for specific content instead of reading the whole file.",
                        format_file_size(size_bytes),
                        format_file_size(READ_MAX_FILE_SIZE_BYTES)
                    ),
                )
                .code("read_file_too_large")
                .context(json!({
                    "code": "read_file_too_large",
                    "filePath": resolved_display,
                    "maxBytes": READ_MAX_FILE_SIZE_BYTES
                }))
                .recoverable(true),
            ));
        }

        let raw_bytes = fs::read(&file_path).map_err(|error| {
            ToolError::Core(CoreError::tool_execution(format!(
                "Failed to read {}: {error}",
                file_path.display()
            )))
        })?;
        let raw_text = match decode_utf8_text(&raw_bytes) {
            Some(text) => text,
            None => {
                return Err(ToolError::Core(
                    CoreError::new(
                        CoreErrorType::ToolExecutionFailed,
                        "File is not valid UTF-8 text (legacy GB encodings and other encodings are not supported in this build).",
                    )
                    .code("read_unsupported_encoding")
                    .recoverable(true),
                ))
            }
        };
        let normalized = normalized_line_endings_fast(&raw_text);
        let lines: Vec<&str> = if normalized.is_empty() {
            Vec::new()
        } else {
            normalized.split('\n').collect()
        };
        let total_lines = lines.len() as u64;
        let offset_line = match parsed.offset {
            Some(offset) if offset > 1 => (offset - 1) as usize,
            _ => 0,
        };
        let selected: Vec<&str> = match parsed.limit {
            Some(limit) => lines
                .iter()
                .skip(offset_line)
                .take(limit as usize)
                .copied()
                .collect(),
            None => lines.iter().skip(offset_line).copied().collect(),
        };
        let selected_content = selected.join("\n");
        let read_start_line = offset_line as u64 + 1;
        let output_start_line = if parsed.offset == Some(0) {
            0
        } else {
            read_start_line
        };
        let token_count = estimate_tokens(&selected_content);
        let allow_partial_fallback =
            parsed.offset.map(|o| o <= 1).unwrap_or(true) && parsed.limit.is_none();
        let mut output = ReadTextOutput {
            output_type: "text".to_string(),
            file_path: resolved_display.clone(),
            content: selected_content.clone(),
            num_lines: selected.len() as u64,
            start_line: output_start_line,
            total_lines,
            size_bytes: Some(size_bytes),
            bytes_read: Some(raw_bytes.len() as u64),
            truncated: Some(false),
            truncated_by_token_cap: None,
            partial_view_notice: None,
        };
        if token_count > READ_MAX_OUTPUT_TOKENS {
            if !allow_partial_fallback {
                return Err(ToolError::Core(
                    CoreError::new(
                        CoreErrorType::ToolExecutionFailed,
                        format!(
                            "File content ({token_count} tokens) exceeds maximum allowed tokens ({READ_MAX_OUTPUT_TOKENS}). Use offset and limit parameters to read specific portions of the file, or search for specific content instead of reading the whole file."
                        ),
                    )
                    .code("read_output_too_many_tokens")
                    .context(json!({
                        "code": "read_output_too_many_tokens",
                        "filePath": resolved_display,
                        "maxTokens": READ_MAX_OUTPUT_TOKENS,
                        "tokenCount": token_count
                    }))
                    .recoverable(true),
                ));
            }
            let Some(partial) = create_token_cap_partial_view(
                &selected_content,
                token_count,
                &resolved_display,
                read_start_line,
                total_lines,
                size_bytes,
                raw_bytes.len() as u64,
            ) else {
                return Err(ToolError::Core(
                    CoreError::new(
                        CoreErrorType::ToolExecutionFailed,
                        format!(
                            "File content ({token_count} tokens) exceeds maximum allowed tokens ({READ_MAX_OUTPUT_TOKENS}). Use offset and limit parameters to read specific portions of the file, or search for specific content instead of reading the whole file."
                        ),
                    )
                    .code("read_output_too_many_tokens")
                    .recoverable(true),
                ));
            };
            output.content = partial.content;
            output.num_lines = partial.num_lines;
            output.start_line = partial.start_line;
            output.total_lines = partial.total_lines;
            output.size_bytes = Some(partial.size_bytes);
            output.bytes_read = Some(partial.bytes_read);
            output.truncated = Some(true);
            output.truncated_by_token_cap = Some(true);
            output.partial_view_notice = Some(partial.partial_view_notice);
        } else if output.content.is_empty()
            && output.num_lines == 0
            && output.start_line == 1
            && output.total_lines == 0
        {
            output.num_lines = 1;
            output.total_lines = 1;
        }

        {
            let mut state = context
                .read_file_state
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            let entry = ReadFileStateEntry {
                path: resolved_display.clone(),
                requested_path: requested_path_field(Some(&parsed.file_path), &resolved_display),
                content: Some(output.content.clone()),
                content_sha256: None,
                offset: parsed.offset,
                limit: parsed.limit,
                is_partial_view: output.truncated_by_token_cap == Some(true),
                read_at: Utc::now(),
                source_tool: Some("Read".to_string()),
                revision_id: Some(revision_id),
                mtime_ms: Some(mtime_ms),
                size_bytes: Some(size_bytes),
            };
            set_read_file_state_entry(&mut state, entry);
        }
        serde_json::to_value(output)
            .map_err(|e| ToolError::Core(CoreError::tool_execution(e.to_string())))
    }
}

pub fn create_read_tool_spec() -> ToolSpec {
    let metadata = ToolMetadata::new(
        "Read",
        true,
        false,
        true,
        SideEffectScope::None,
        RiskLevel::Low,
        false,
    )
    .description(
        "Reads a text file from the local filesystem.\n\n- `file_path` must be an absolute path.\n- Reads up to 2000 lines by default.\n- Results are returned using cat -n format, with line numbers starting at 1.\n- Reading a directory, a missing file, or an empty file returns an error or system reminder rather than content.",
    )
    .timeout_ms(30_000)
    .max_output_bytes(READ_MAX_FILE_SIZE_BYTES as usize);
    let permission = ToolPermissionSpec {
        permission: "read".to_string(),
        reason: "Read only inspects file content and has no external side effects".to_string(),
        risk_level: RiskLevel::Low,
        side_effect_scope: SideEffectScope::None,
        needs_approval: false,
        pattern_sources: vec![ToolPermissionPatternSource::Path],
        always_allow_pattern_sources: vec![ToolPermissionPatternSource::Path],
        deny_priority: DenyPriority::BeforeAsk,
        always_ask: None,
        ask_options: None,
        confirmation_handled_by_tool: None,
    };
    let input_schema = json!({
        "type": "object",
        "properties": {
            "file_path": {"type": "string", "description": "The absolute path to the file to read"},
            "offset": {"type": ["number", "string"], "description": "The line number to start reading from."},
            "limit": {"type": ["number", "string"], "description": "The number of lines to read."},
            "pages": {"type": "string", "description": "Page range for PDF files."}
        },
        "required": ["file_path"]
    });
    let mut spec = ToolSpec::new(
        metadata,
        "read",
        permission,
        Arc::new(ReadHandler),
        input_schema,
    );
    spec.validate_input = Some(Arc::new(validate_read_input));
    spec.format_model_content = Some(Arc::new(format_read_model_content));
    spec
}

// Keep helper referenced for potential external callers/tests.
#[allow(dead_code)]
fn _missing_file_suggestion(path: &Path) -> Option<String> {
    find_similar_filename(path)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tool::context::ToolContext;

    fn ctx(dir: &Path) -> ToolContext {
        ToolContext::new(dir, dir, "session-test")
    }

    #[tokio::test]
    async fn reads_text_with_line_numbers_and_tracks_state() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("hello.txt");
        fs::write(&file, "alpha\nbeta\ngamma\n").unwrap();
        let context = ctx(dir.path());
        let output = ReadHandler
            .handle(json!({"file_path": file.to_string_lossy()}), &context)
            .await
            .unwrap();
        assert_eq!(output["type"], "text");
        assert_eq!(output["content"], "alpha\nbeta\ngamma\n");
        assert_eq!(output["numLines"], 4);
        assert_eq!(output["totalLines"], 4);
        assert_eq!(output["startLine"], 1);
        let formatted = format_read_model_content(&output);
        assert_eq!(formatted, "1\talpha\n2\tbeta\n3\tgamma\n4\t");

        // Same view unchanged -> file_unchanged stub.
        let cached = ReadHandler
            .handle(json!({"file_path": file.to_string_lossy()}), &context)
            .await
            .unwrap();
        assert_eq!(cached["type"], "file_unchanged");
        assert_eq!(format_read_model_content(&cached), READ_FILE_UNCHANGED_STUB);

        // Range read yields line numbers starting at offset.
        let range = ReadHandler
            .handle(
                json!({"file_path": file.to_string_lossy(), "offset": "2", "limit": [2]}),
                &context,
            )
            .await
            .unwrap();
        assert_eq!(range["content"], "beta\ngamma");
        assert_eq!(range["startLine"], 2);
        assert_eq!(range["numLines"], 2);
        assert_eq!(format_read_model_content(&range), "2\tbeta\n3\tgamma");
    }

    #[tokio::test]
    async fn read_errors_for_missing_and_binary_and_directory() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("real.txt"), "x").unwrap();
        fs::write(dir.path().join("blob.bin"), [0u8, 1, 2]).unwrap();
        let context = ctx(dir.path());
        let missing = dir.path().join("rael.txt");
        let error = ReadHandler
            .handle(json!({"file_path": missing.to_string_lossy()}), &context)
            .await
            .unwrap_err();
        let ToolError::Core(core) = error else {
            panic!("expected core error");
        };
        assert_eq!(core.code.as_deref(), Some("read_file_not_found"));
        assert!(core.message.contains("Did you mean real.txt?"));

        let binary = ReadHandler
            .handle(
                json!({"file_path": dir.path().join("blob.bin").to_string_lossy()}),
                &context,
            )
            .await
            .unwrap_err();
        match binary {
            ToolError::HandlerFailure(failure) => {
                assert_eq!(failure.error_code, 4);
                assert!(failure.message.contains("cannot read binary files"));
            }
            other => panic!("expected handler failure, got {other:?}"),
        }

        let dir_error = ReadHandler
            .handle(json!({"file_path": dir.path().to_string_lossy()}), &context)
            .await
            .unwrap_err();
        match dir_error {
            ToolError::Core(core) => assert_eq!(core.code.as_deref(), Some("is_directory")),
            other => panic!("expected core error, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn read_token_cap_creates_partial_view() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("big.txt");
        let content = "x".repeat(120_000);
        fs::write(&file, &content).unwrap();
        let context = ctx(dir.path());
        let output = ReadHandler
            .handle(json!({"file_path": file.to_string_lossy()}), &context)
            .await
            .unwrap();
        assert_eq!(output["truncated"], true);
        assert_eq!(output["truncatedByTokenCap"], true);
        assert!(output["partialViewNotice"]
            .as_str()
            .unwrap()
            .contains("PARTIAL view"));
        let state = context.read_file_state.lock().unwrap();
        let entry = find_latest_read_file_state(&state, &file.to_string_lossy()).unwrap();
        assert!(entry.is_partial_view);
    }
}
