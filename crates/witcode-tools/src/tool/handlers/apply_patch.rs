//! ApplyPatch: structured multi-file patch editing with full verification
//! before any write (ported from upstream `patch-parser.ts` / `patch-apply.ts`).

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use async_trait::async_trait;
use serde_json::{json, Value};

use crate::error::{CoreError, CoreErrorType, ToolError, ToolHandlerFailure};
use crate::paths::{is_protected_write_path, resolve_workspace_path};
use crate::tool::context::ToolContext;
use crate::tool::diff::{count_patch_lines, create_structured_patch};
use crate::tool::edit_matchers::normalize_line_endings;
use crate::tool::spec::{ToolHandler, ToolSpec};
use crate::types::{RiskLevel, SideEffectScope, ToolMetadata, ToolPermissionPatternSource};

use super::file_common::{
    apply_line_endings, handler_failure, path_to_string, read_existing_text,
    record_post_write_state, write_text_file_checked,
};
use super::support::{with_timeout, PermBuilder};

const BEGIN_MARKER: &str = "*** Begin Patch";
const END_MARKER: &str = "*** End Patch";
const ADD_HEADER: &str = "*** Add File:";
const DELETE_HEADER: &str = "*** Delete File:";
const UPDATE_HEADER: &str = "*** Update File:";
const MOVE_HEADER: &str = "*** Move to:";
const END_OF_FILE_MARKER: &str = "*** End of File";

#[derive(Debug, Clone)]
struct PatchChunk {
    old_lines: Vec<String>,
    new_lines: Vec<String>,
    change_context: Option<String>,
    end_of_file: bool,
}

#[derive(Debug, Clone)]
enum ParsedPatch {
    Add {
        path: String,
        contents: String,
    },
    Delete {
        path: String,
    },
    Update {
        path: String,
        move_path: Option<String>,
        chunks: Vec<PatchChunk>,
    },
}

fn strip_heredoc(input: &str) -> String {
    let trimmed = input.trim();
    let header_end = match trimmed.find('\n') {
        Some(index) => index,
        None => return input.to_string(),
    };
    let header = trimmed[..header_end].trim();
    let body = &trimmed[header_end + 1..];
    let rest = match header.strip_prefix("cat") {
        Some(rest) if rest.starts_with(char::is_whitespace) => rest.trim_start(),
        _ => header,
    };
    let Some(after_open) = rest.strip_prefix("<<") else {
        return input.to_string();
    };
    let after_open = after_open.trim_start();
    let mut chars = after_open.chars();
    let quote = match chars.next() {
        Some('\'') | Some('"') => after_open.chars().next(),
        _ => None,
    };
    let after_quote = match quote {
        Some(mark) => &after_open[mark.len_utf8()..],
        None => after_open,
    };
    let delimiter_len = after_quote
        .chars()
        .take_while(|ch| ch.is_ascii_alphanumeric() || *ch == '_')
        .map(char::len_utf8)
        .sum::<usize>();
    if delimiter_len == 0 {
        return input.to_string();
    }
    let delimiter = &after_quote[..delimiter_len];
    let mut trailing = &after_quote[delimiter_len..];
    if let Some(mark) = quote {
        match trailing.strip_prefix(mark) {
            Some(rest) => trailing = rest,
            None => return input.to_string(),
        }
    }
    if !trailing.trim().is_empty() {
        return input.to_string();
    }
    let body = body.trim_end_matches(['\r', '\n']);
    let Some(last_newline) = body.rfind('\n') else {
        return input.to_string();
    };
    let last_line = body[last_newline + 1..].trim();
    if last_line != delimiter {
        return input.to_string();
    }
    body[..last_newline].to_string()
}

fn is_section_header(line: &str) -> bool {
    line.starts_with(ADD_HEADER)
        || line.starts_with(DELETE_HEADER)
        || line.starts_with(UPDATE_HEADER)
        || line.trim() == END_MARKER
}

fn starts_next_hunk_or_section(line: &str) -> bool {
    line.starts_with("@@") || is_section_header(line)
}

fn read_header_path(line: &str, prefix: &str) -> Result<String, String> {
    let value = line[prefix.len()..].trim();
    if value.is_empty() {
        return Err(format!("Missing path for {prefix}"));
    }
    Ok(value.to_string())
}

fn parse_add_file(
    lines: &[String],
    start_index: usize,
    end_index: usize,
) -> Result<(String, usize), String> {
    let mut contents = Vec::new();
    let mut index = start_index;
    while index < end_index && !is_section_header(&lines[index]) {
        let line = &lines[index];
        let Some(rest) = line.strip_prefix('+') else {
            return Err(format!("Invalid add file line: {line}"));
        };
        contents.push(rest.to_string());
        index += 1;
    }
    Ok((format!("{}\n", contents.join("\n")), index))
}

fn parse_update_chunks(
    lines: &[String],
    start_index: usize,
    end_index: usize,
) -> Result<(Vec<PatchChunk>, usize), String> {
    let mut chunks = Vec::new();
    let mut index = start_index;
    while index < end_index && !is_section_header(&lines[index]) {
        let header = &lines[index];
        if !header.starts_with("@@") {
            if header.trim().is_empty() {
                index += 1;
                continue;
            }
            return Err(format!("Invalid update hunk header: {header}"));
        }
        let change_context = {
            let value = header[2..].trim();
            if value.is_empty() {
                None
            } else {
                Some(value.to_string())
            }
        };
        index += 1;
        let mut old_lines = Vec::new();
        let mut new_lines = Vec::new();
        let mut end_of_file = false;
        while index < end_index && !starts_next_hunk_or_section(&lines[index]) {
            let line = &lines[index];
            if line == END_OF_FILE_MARKER {
                end_of_file = true;
                index += 1;
                break;
            }
            if let Some(rest) = line.strip_prefix(' ') {
                old_lines.push(rest.to_string());
                new_lines.push(rest.to_string());
            } else if let Some(rest) = line.strip_prefix('-') {
                old_lines.push(rest.to_string());
            } else if let Some(rest) = line.strip_prefix('+') {
                new_lines.push(rest.to_string());
            } else {
                return Err(format!("Invalid update hunk line: {line}"));
            }
            index += 1;
        }
        chunks.push(PatchChunk {
            old_lines,
            new_lines,
            change_context,
            end_of_file,
        });
    }
    Ok((chunks, index))
}

fn parse_structured_patch(patch_text: &str) -> Result<Vec<ParsedPatch>, String> {
    let normalized = strip_heredoc(patch_text)
        .replace("\r\n", "\n")
        .replace('\r', "\n");
    let trimmed = normalized.trim();
    let lines: Vec<String> = trimmed.split('\n').map(|line| line.to_string()).collect();
    let begin_index = lines.iter().position(|line| line.trim() == BEGIN_MARKER);
    let end_index = lines.iter().position(|line| line.trim() == END_MARKER);
    let (Some(begin_index), Some(end_index)) = (begin_index, end_index) else {
        return Err("Invalid patch format: missing Begin/End markers".to_string());
    };
    if begin_index >= end_index {
        return Err("Invalid patch format: missing Begin/End markers".to_string());
    }
    let mut sections = Vec::new();
    let mut index = begin_index + 1;
    while index < end_index {
        let line = &lines[index];
        if let Some(rest) = line.strip_prefix(ADD_HEADER) {
            let path = read_header_path(line, ADD_HEADER)?;
            let _ = rest;
            let (contents, next_index) = parse_add_file(&lines, index + 1, end_index)?;
            sections.push(ParsedPatch::Add { path, contents });
            index = next_index;
            continue;
        }
        if line.starts_with(DELETE_HEADER) {
            sections.push(ParsedPatch::Delete {
                path: read_header_path(line, DELETE_HEADER)?,
            });
            index += 1;
            continue;
        }
        if line.starts_with(UPDATE_HEADER) {
            let path = read_header_path(line, UPDATE_HEADER)?;
            let mut move_path = None;
            index += 1;
            if index < end_index && lines[index].starts_with(MOVE_HEADER) {
                move_path = Some(read_header_path(&lines[index], MOVE_HEADER)?);
                index += 1;
            }
            let (chunks, next_index) = parse_update_chunks(&lines, index, end_index)?;
            sections.push(ParsedPatch::Update {
                path,
                move_path,
                chunks,
            });
            index = next_index;
            continue;
        }
        if line.trim().is_empty() {
            index += 1;
            continue;
        }
        return Err(format!("Invalid patch section header: {line}"));
    }
    Ok(sections)
}

fn normalize_unicode(value: &str) -> String {
    value
        .chars()
        .map(|character| match character {
            '\u{2018}' | '\u{2019}' | '\u{201A}' | '\u{201B}' => '\'',
            '\u{201C}' | '\u{201D}' | '\u{201E}' | '\u{201F}' => '"',
            '\u{2010}' | '\u{2011}' | '\u{2012}' | '\u{2013}' | '\u{2014}' | '\u{2015}' => '-',
            '\u{00A0}' => ' ',
            other => other,
        })
        .collect::<String>()
        .replace('\u{2026}', "...")
}

#[derive(Clone, Copy)]
enum Comparator {
    Exact,
    TrimEnd,
    Trim,
    Normalized,
}

fn compare_lines(actual: &str, expected: &str, comparator: Comparator) -> bool {
    match comparator {
        Comparator::Exact => actual == expected,
        Comparator::TrimEnd => actual.trim_end() == expected.trim_end(),
        Comparator::Trim => actual.trim() == expected.trim(),
        Comparator::Normalized => {
            normalize_unicode(actual.trim()) == normalize_unicode(expected.trim())
        }
    }
}

fn lines_match(lines: &[String], pattern: &[String], start: usize, comparator: Comparator) -> bool {
    for (offset, expected) in pattern.iter().enumerate() {
        let Some(actual) = lines.get(start + offset) else {
            return false;
        };
        if !compare_lines(actual, expected, comparator) {
            return false;
        }
    }
    true
}

fn try_match(
    lines: &[String],
    pattern: &[String],
    start_index: usize,
    comparator: Comparator,
    eof: bool,
) -> Option<usize> {
    if eof && lines.len() >= pattern.len() {
        let from_end = lines.len() - pattern.len();
        if from_end >= start_index && lines_match(lines, pattern, from_end, comparator) {
            return Some(from_end);
        }
    }
    if pattern.len() > lines.len() {
        return None;
    }
    (start_index..=(lines.len() - pattern.len()))
        .find(|&index| lines_match(lines, pattern, index, comparator))
}

fn seek_sequence(
    lines: &[String],
    pattern: &[String],
    start_index: usize,
    eof: bool,
) -> Option<usize> {
    if pattern.is_empty() {
        return None;
    }
    for comparator in [
        Comparator::Exact,
        Comparator::TrimEnd,
        Comparator::Trim,
        Comparator::Normalized,
    ] {
        if let Some(index) = try_match(lines, pattern, start_index, comparator, eof) {
            return Some(index);
        }
    }
    None
}

fn split_logical_lines(content: &str) -> Vec<String> {
    let mut lines: Vec<String> = content.split('\n').map(|line| line.to_string()).collect();
    if lines.last().is_some_and(|line| line.is_empty()) {
        lines.pop();
    }
    lines
}

fn derive_patched_content(content: &str, chunks: &[PatchChunk]) -> Result<String, String> {
    let normalized = normalize_line_endings(content);
    let lines = split_logical_lines(&normalized);
    let mut replacements: Vec<(usize, usize, Vec<String>)> = Vec::new();
    let mut line_index = 0usize;
    for chunk in chunks {
        if let Some(change_context) = &chunk.change_context {
            let context_pattern = vec![change_context.clone()];
            let Some(context_index) = seek_sequence(&lines, &context_pattern, line_index, false)
            else {
                return Err(format!("Failed to find context '{change_context}'"));
            };
            line_index = context_index + 1;
        }
        if chunk.old_lines.is_empty() {
            let insertion_index = if lines.last().is_some_and(|line| line.is_empty()) {
                lines.len() - 1
            } else {
                lines.len()
            };
            replacements.push((insertion_index, 0, chunk.new_lines.clone()));
            continue;
        }
        let mut pattern = chunk.old_lines.clone();
        let mut replacement = chunk.new_lines.clone();
        let mut found = seek_sequence(&lines, &pattern, line_index, chunk.end_of_file);
        if found.is_none() && pattern.last().is_some_and(|line| line.is_empty()) {
            pattern.pop();
            if replacement.last().is_some_and(|line| line.is_empty()) {
                replacement.pop();
            }
            found = seek_sequence(&lines, &pattern, line_index, chunk.end_of_file);
        }
        let Some(found_index) = found else {
            return Err(format!(
                "Failed to find expected lines:\n{}",
                chunk.old_lines.join("\n")
            ));
        };
        replacements.push((found_index, pattern.len(), replacement));
        line_index = found_index + pattern.len();
    }
    replacements.sort_by_key(|(start, _, _)| *start);
    let mut next_lines = lines;
    for (start_index, old_count, new_lines) in replacements.into_iter().rev() {
        next_lines.splice(start_index..start_index + old_count, new_lines);
    }
    if next_lines.is_empty()
        || next_lines
            .last()
            .map(|line| !line.is_empty())
            .unwrap_or(true)
    {
        next_lines.push(String::new());
    }
    Ok(next_lines.join("\n"))
}

fn patch_error(code: &str, message: impl Into<String>, file_path: Option<&str>) -> ToolError {
    let mut context = serde_json::Map::new();
    context.insert("code".into(), json!(code));
    context.insert("toolName".into(), json!("ApplyPatch"));
    if let Some(file_path) = file_path {
        context.insert("filePath".into(), json!(file_path));
    }
    ToolError::Core(
        CoreError::new(CoreErrorType::ToolExecutionFailed, message.into())
            .code(code)
            .recoverable(true)
            .context(Value::Object(context)),
    )
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ChangeKind {
    Add,
    Update,
    Delete,
    Move,
}

impl ChangeKind {
    fn as_str(self) -> &'static str {
        match self {
            Self::Add => "add",
            Self::Update => "update",
            Self::Delete => "delete",
            Self::Move => "move",
        }
    }
}

struct VerifiedChange {
    resolved: PathBuf,
    kind: ChangeKind,
    move_resolved: Option<PathBuf>,
    old_content: String,
    new_content: String,
    line_endings: &'static str,
}

fn resolve_patch_path(input_path: &str, context: &ToolContext) -> Result<PathBuf, ToolError> {
    let working_directory = path_to_string(&context.working_directory);
    let workspace_root = path_to_string(&context.workspace_root);
    resolve_workspace_path(input_path, &working_directory, &workspace_root, "write")
        .map_err(ToolError::Core)
}

fn ensure_not_protected(path: &Path, context: &ToolContext) -> Result<(), ToolError> {
    let display = path_to_string(path);
    if is_protected_write_path(
        &display,
        Some(&context.working_directory),
        &context.protected_write_paths,
    ) {
        return Err(ToolError::Core(
            CoreError::new(
                CoreErrorType::PermissionDenied,
                format!("Write to protected path is denied: {display}"),
            )
            .code("rule.protectedPath")
            .recoverable(false),
        ));
    }
    Ok(())
}

fn ensure_symlink_safe(path: &Path, context: &ToolContext) -> Result<(), ToolError> {
    if crate::paths::path_is_within(path, &context.workspace_root) {
        crate::paths::assert_no_symlink_between(&context.workspace_root, path)
            .map_err(ToolError::Core)?;
    }
    Ok(())
}

fn verify_sections(
    sections: Vec<ParsedPatch>,
    context: &ToolContext,
) -> Result<Vec<VerifiedChange>, ToolError> {
    let mut changes = Vec::with_capacity(sections.len());
    for section in sections {
        match section {
            ParsedPatch::Add { path, contents } => {
                let resolved = resolve_patch_path(&path, context)?;
                ensure_not_protected(&resolved, context)?;
                ensure_symlink_safe(&resolved, context)?;
                let display = path_to_string(&resolved);
                if fs::symlink_metadata(&resolved).is_ok() {
                    return Err(patch_error(
                        "apply_patch_file_exists",
                        format!("File already exists: {display}"),
                        Some(&display),
                    ));
                }
                changes.push(VerifiedChange {
                    resolved,
                    kind: ChangeKind::Add,
                    move_resolved: None,
                    old_content: String::new(),
                    new_content: contents,
                    line_endings: "LF",
                });
            }
            ParsedPatch::Delete { path } => {
                let resolved = resolve_patch_path(&path, context)?;
                ensure_not_protected(&resolved, context)?;
                ensure_symlink_safe(&resolved, context)?;
                let display = path_to_string(&resolved);
                let Some(snapshot) = read_existing_text(&resolved)? else {
                    return Err(patch_error(
                        "apply_patch_file_not_exist",
                        format!("File not found: {display}"),
                        Some(&display),
                    ));
                };
                changes.push(VerifiedChange {
                    resolved,
                    kind: ChangeKind::Delete,
                    move_resolved: None,
                    old_content: snapshot.content,
                    new_content: String::new(),
                    line_endings: snapshot.line_endings,
                });
            }
            ParsedPatch::Update {
                path,
                move_path,
                chunks,
            } => {
                if chunks.is_empty() {
                    return Err(patch_error(
                        "apply_patch_invalid_patch",
                        "Update file section has no hunks",
                        Some(&path),
                    ));
                }
                let resolved = resolve_patch_path(&path, context)?;
                ensure_not_protected(&resolved, context)?;
                let display = path_to_string(&resolved);
                let Some(snapshot) = read_existing_text(&resolved)? else {
                    return Err(patch_error(
                        "apply_patch_file_not_exist",
                        format!("File not found: {display}"),
                        Some(&display),
                    ));
                };
                let patched =
                    derive_patched_content(&snapshot.content, &chunks).map_err(|message| {
                        patch_error("apply_patch_hunk_not_found", message, Some(&display))
                    })?;
                let (kind, move_resolved) = if let Some(move_path) = move_path {
                    let resolved_move = resolve_patch_path(&move_path, context)?;
                    ensure_not_protected(&resolved_move, context)?;
                    ensure_symlink_safe(&resolved_move, context)?;
                    (ChangeKind::Move, Some(resolved_move))
                } else {
                    ensure_symlink_safe(&resolved, context)?;
                    (ChangeKind::Update, None)
                };
                changes.push(VerifiedChange {
                    resolved,
                    kind,
                    move_resolved,
                    old_content: snapshot.content,
                    new_content: patched,
                    line_endings: snapshot.line_endings,
                });
            }
        }
    }
    Ok(changes)
}

struct FileOutputChange {
    file_path: String,
    change_type: &'static str,
    move_path: Option<String>,
    structured_patch: Vec<crate::tool::diff::DiffHunk>,
    additions: usize,
    deletions: usize,
}

fn build_file_output(change: &VerifiedChange) -> FileOutputChange {
    let structured_patch = create_structured_patch(&change.old_content, &change.new_content);
    let (additions, deletions) = count_patch_lines(&structured_patch);
    FileOutputChange {
        file_path: path_to_string(&change.resolved),
        change_type: change.kind.as_str(),
        move_path: change
            .move_resolved
            .as_ref()
            .map(|path| path_to_string(path)),
        structured_patch,
        additions,
        deletions,
    }
}

fn output_change_json(change: &FileOutputChange) -> Value {
    let mut object = serde_json::Map::new();
    object.insert("filePath".into(), json!(change.file_path));
    object.insert("type".into(), json!(change.change_type));
    if let Some(move_path) = &change.move_path {
        object.insert("movePath".into(), json!(move_path));
    }
    object.insert(
        "structuredPatch".into(),
        serde_json::to_value(&change.structured_patch).unwrap_or(Value::Array(Vec::new())),
    );
    object.insert("additions".into(), json!(change.additions));
    object.insert("deletions".into(), json!(change.deletions));
    Value::Object(object)
}

fn apply_change(change: &VerifiedChange, context: &ToolContext) -> Result<(), ToolError> {
    match change.kind {
        ChangeKind::Delete => {
            fs::remove_file(&change.resolved).map_err(|error| {
                patch_error(
                    "apply_patch_io_error",
                    format!("Failed to delete {}: {error}", change.resolved.display()),
                    Some(&path_to_string(&change.resolved)),
                )
            })?;
        }
        ChangeKind::Add | ChangeKind::Update | ChangeKind::Move => {
            let target = change.move_resolved.as_ref().unwrap_or(&change.resolved);
            let disk_content = apply_line_endings(&change.new_content, change.line_endings);
            let meta =
                write_text_file_checked(target, &disk_content, &context.working_directory, true)?;
            {
                let mut state = context
                    .read_file_state
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                record_post_write_state(
                    &mut state,
                    &path_to_string(target),
                    target.to_string_lossy().as_ref(),
                    &change.new_content,
                    "ApplyPatch",
                    &meta,
                );
            }
            if change.kind == ChangeKind::Move {
                fs::remove_file(&change.resolved).map_err(|error| {
                    patch_error(
                        "apply_patch_io_error",
                        format!("Failed to move from {}: {error}", change.resolved.display()),
                        Some(&path_to_string(&change.resolved)),
                    )
                })?;
            }
        }
    }
    Ok(())
}

pub struct ApplyPatchHandler;

#[async_trait]
impl ToolHandler for ApplyPatchHandler {
    async fn handle(&self, input: Value, context: &ToolContext) -> Result<Value, ToolError> {
        let Some(object) = input.as_object() else {
            return Err(handler_failure(1, "ApplyPatch input must be an object"));
        };
        for key in object.keys() {
            if key != "patch_text" {
                return Err(handler_failure(
                    1,
                    format!("Unknown ApplyPatch input field: {key}"),
                ));
            }
        }
        let Some(patch_text) = object.get("patch_text").and_then(Value::as_str) else {
            return Err(handler_failure(1, "`patch_text` must be a string"));
        };
        let sections = parse_structured_patch(patch_text)
            .map_err(|message| patch_error("apply_patch_invalid_patch", message, None))?;
        if sections.is_empty() {
            return Err(patch_error(
                "apply_patch_empty_patch",
                "patch rejected: empty patch",
                None,
            ));
        }
        let changes = verify_sections(sections, context)?;
        for change in &changes {
            apply_change(change, context)?;
        }
        let files: Vec<FileOutputChange> = changes.iter().map(build_file_output).collect();
        let mut flat_patch = Vec::new();
        for file in &files {
            flat_patch.extend(file.structured_patch.clone());
        }
        let summary = files
            .iter()
            .map(|file| {
                format!(
                    "{} {}",
                    match file.change_type {
                        "add" => "A",
                        "delete" => "D",
                        _ => "M",
                    },
                    file.move_path.as_deref().unwrap_or(&file.file_path)
                )
            })
            .collect::<Vec<_>>()
            .join("\n");
        Ok(json!({
            "files": files.iter().map(output_change_json).collect::<Vec<_>>(),
            "structuredPatch": flat_patch,
            "summary": summary,
        }))
    }
}

pub fn format_apply_patch_model_content(output: &Value) -> String {
    match output.get("summary").and_then(Value::as_str) {
        Some(summary) => format!("Patch applied successfully.\n{summary}"),
        None => "Patch applied successfully.".to_string(),
    }
}

fn validate_apply_patch_input(input: &Value) -> Result<(), ToolHandlerFailure> {
    let Some(object) = input.as_object() else {
        return Err(ToolHandlerFailure::new(
            1,
            "ApplyPatch input must be an object",
        ));
    };
    for key in object.keys() {
        if key != "patch_text" {
            return Err(ToolHandlerFailure::new(
                1,
                format!("Unknown ApplyPatch input field: {key}"),
            ));
        }
    }
    match object.get("patch_text") {
        Some(Value::String(_)) => Ok(()),
        _ => Err(ToolHandlerFailure::new(1, "`patch_text` must be a string")),
    }
}

pub fn create_apply_patch_tool_spec() -> ToolSpec {
    let metadata = ToolMetadata::new(
        "ApplyPatch",
        false,
        false,
        false,
        SideEffectScope::Workspace,
        RiskLevel::Medium,
        true,
    )
    .description("Apply structured file patches with verification before writing.")
    .timeout_ms(30_000)
    .max_output_bytes(1_000_000);
    let permission = PermBuilder::new(
        "edit",
        "ApplyPatch modifies file contents through the file-system adapter",
    )
    .risk(RiskLevel::Medium)
    .scope(SideEffectScope::Workspace)
    .needs_approval(true)
    .patterns(&[ToolPermissionPatternSource::Input])
    .allow_patterns(&[ToolPermissionPatternSource::Input])
    .build();
    let schema = json!({
        "type": "object",
        "properties": {
            "patch_text": {"type": "string", "description": "The full structured patch text to apply"}
        },
        "required": ["patch_text"],
        "additionalProperties": false
    });
    let mut spec = with_timeout(
        ToolSpec::new(
            metadata,
            "Apply a structured patch through the file-system adapter",
            permission,
            Arc::new(ApplyPatchHandler),
            schema,
        ),
        30_000,
        Some(30_000),
    );
    spec.validate_input = Some(Arc::new(|input, _ctx| validate_apply_patch_input(input)));
    spec.format_model_content = Some(Arc::new(format_apply_patch_model_content));
    spec
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn apply_patch_adds_updates_moves_and_deletes() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        std::fs::write(root.join("hello.txt"), "line1\nline2\nline3\n").unwrap();
        std::fs::write(root.join("old.txt"), "move me\n").unwrap();
        let ctx = ToolContext::new(root, root, "session-patch");
        let patch = "*** Begin Patch\n*** Add File: new.txt\n+alpha\n+beta\n*** Update File: hello.txt\n@@\n line1\n-line2\n+LINE2\n line3\n*** Update File: old.txt\n*** Move to: moved.txt\n@@\n-move me\n+move me now\n*** Delete File: gone.txt\n*** End Patch";
        std::fs::write(root.join("gone.txt"), "bye\n").unwrap();
        let output = ApplyPatchHandler
            .handle(json!({"patch_text": patch}), &ctx)
            .await
            .unwrap();
        let expected_summary = format!(
            "A {}\nM {}\nM {}\nD {}",
            path_to_string(&root.join("new.txt")),
            path_to_string(&root.join("hello.txt")),
            path_to_string(&root.join("moved.txt")),
            path_to_string(&root.join("gone.txt")),
        );
        assert_eq!(output["summary"], expected_summary);
        assert_eq!(output["files"].as_array().unwrap().len(), 4);
        assert_eq!(
            std::fs::read_to_string(root.join("new.txt")).unwrap(),
            "alpha\nbeta\n"
        );
        assert_eq!(
            std::fs::read_to_string(root.join("hello.txt")).unwrap(),
            "line1\nLINE2\nline3\n"
        );
        assert!(!root.join("old.txt").exists());
        assert_eq!(
            std::fs::read_to_string(root.join("moved.txt")).unwrap(),
            "move me now\n"
        );
        assert!(!root.join("gone.txt").exists());
        let move_file = &output["files"][2];
        assert_eq!(move_file["type"], "move");
        assert_eq!(
            move_file["movePath"],
            path_to_string(&root.join("moved.txt"))
        );
        assert_eq!(move_file["additions"], 1);
        assert_eq!(move_file["deletions"], 1);
        assert!(
            format_apply_patch_model_content(&output).starts_with("Patch applied successfully.")
        );
    }

    #[tokio::test]
    async fn apply_patch_verifies_all_sections_before_writing() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        std::fs::write(root.join("a.txt"), "one\n").unwrap();
        let ctx = ToolContext::new(root, root, "session-patch");
        let patch = "*** Begin Patch\n*** Add File: created.txt\n+ok\n*** Update File: a.txt\n@@\n-missing\n+x\n*** End Patch";
        let error = ApplyPatchHandler
            .handle(json!({"patch_text": patch}), &ctx)
            .await
            .unwrap_err();
        match error {
            ToolError::Core(core) => {
                assert_eq!(core.code.as_deref(), Some("apply_patch_hunk_not_found"))
            }
            other => panic!("unexpected {other:?}"),
        }
        assert!(!root.join("created.txt").exists());
        assert_eq!(
            std::fs::read_to_string(root.join("a.txt")).unwrap(),
            "one\n"
        );
    }

    #[tokio::test]
    async fn apply_patch_rejects_invalid_and_empty_patches() {
        let dir = tempfile::tempdir().unwrap();
        let ctx = ToolContext::new(dir.path(), dir.path(), "session-patch");
        let error = ApplyPatchHandler
            .handle(json!({"patch_text": "not a patch"}), &ctx)
            .await
            .unwrap_err();
        assert!(matches!(error, ToolError::Core(_)));
        let empty = "*** Begin Patch\n*** End Patch";
        let error = ApplyPatchHandler
            .handle(json!({"patch_text": empty}), &ctx)
            .await
            .unwrap_err();
        match error {
            ToolError::Core(core) => {
                assert_eq!(core.code.as_deref(), Some("apply_patch_empty_patch"))
            }
            other => panic!("unexpected {other:?}"),
        }
        assert!(ApplyPatchHandler
            .handle(json!({"patch_text": empty, "extra": 1}), &ctx)
            .await
            .is_err());
    }

    #[test]
    fn apply_patch_parser_handles_heredoc_and_eof_chunks() {
        let patch = "cat <<'EOF'\n*** Begin Patch\n*** Update File: a.txt\n@@ ctx\n-old\n+new\n*** End of File\n*** End Patch\nEOF";
        let sections = parse_structured_patch(patch).unwrap();
        assert_eq!(sections.len(), 1);
        let derived = derive_patched_content(
            "head\nold\n",
            &[PatchChunk {
                old_lines: vec!["old".into()],
                new_lines: vec!["new".into()],
                change_context: None,
                end_of_file: true,
            }],
        )
        .unwrap();
        assert_eq!(derived, "head\nnew\n");
    }

    #[tokio::test]
    async fn apply_patch_rejects_protected_paths() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let protected = root.join("secret");
        std::fs::create_dir_all(&protected).unwrap();
        std::fs::write(protected.join("keep.txt"), "keep\n").unwrap();
        let ctx = ToolContext::new(root, root, "session-patch-protected")
            .with_protected_write_paths(vec![protected.clone()]);
        let error = ApplyPatchHandler
            .handle(
                json!({"patch_text": "*** Begin Patch\n*** Update File: secret/keep.txt\n@@\n-keep\n+changed\n*** End Patch"}),
                &ctx,
            )
            .await
            .unwrap_err();
        match error {
            ToolError::Core(core) => assert_eq!(core.code.as_deref(), Some("rule.protectedPath")),
            other => panic!("unexpected {other:?}"),
        }
        assert_eq!(
            std::fs::read_to_string(protected.join("keep.txt")).unwrap(),
            "keep\n"
        );
    }
}
