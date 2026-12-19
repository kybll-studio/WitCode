//! Claude Code native session scan/import (mirrors upstream `claude-native/*`).
//!
//! Scans `~/.claude/projects` (plus injected roots for tests), parses the
//! JSONL transcript into user/assistant turns, copies the raw transcript under
//! `{appConfigDir}/agent-config/claude/{workspaceHash}/projects/...` and builds
//! the imported session source used by `importClaudeSessions`.

use std::collections::HashSet;
use std::fs;
use std::io::{BufRead, BufReader};
use std::path::{Component, Path, PathBuf};
use std::time::UNIX_EPOCH;

use chrono::{DateTime, NaiveDate, NaiveDateTime, Utc};
use serde_json::{json, Map, Value as Json};
use witcode_storage::paths::{workspace_hash, WitcodePaths};

use crate::wire::derive_session_title;

const CLAUDE_NATIVE_HEAD_MAX_LINES: usize = 16;
const IGNORED_TRANSCRIPT_DIRS: [&str; 3] = ["subagents", "worktree", "worktrees"];
const TASK_SEARCH_TEXT_MAX_CHARS: usize = 200_000;

#[derive(Debug, Clone)]
pub(crate) struct ImportableSessionCandidate {
    pub session_id: String,
    pub workspace_path: String,
    pub source_path: PathBuf,
    pub updated_at: i64,
    pub created_at: Option<i64>,
    pub preview_title: Option<String>,
}

impl ImportableSessionCandidate {
    pub(crate) fn to_json(&self) -> Json {
        let mut map = Map::new();
        map.insert("provider".to_string(), Json::String("claude".to_string()));
        map.insert(
            "sessionId".to_string(),
            Json::String(self.session_id.clone()),
        );
        map.insert(
            "workspacePath".to_string(),
            Json::String(self.workspace_path.clone()),
        );
        map.insert(
            "sourcePath".to_string(),
            Json::String(self.source_path.to_string_lossy().to_string()),
        );
        map.insert("updatedAt".to_string(), Json::from(self.updated_at));
        if let Some(created_at) = self.created_at {
            map.insert("createdAt".to_string(), Json::from(created_at));
        }
        if let Some(title) = &self.preview_title {
            if !title.is_empty() {
                map.insert("previewTitle".to_string(), Json::String(title.clone()));
            }
        }
        Json::Object(map)
    }
}

#[derive(Debug, Clone)]
pub(crate) struct ImportedSessionMessage {
    pub role: String,
    pub content: String,
    pub timestamp: i64,
    pub model: Option<String>,
    pub turn_index: i64,
}

impl ImportedSessionMessage {
    pub(crate) fn to_json(&self) -> Json {
        let mut map = Map::new();
        map.insert("role".to_string(), Json::String(self.role.clone()));
        map.insert("content".to_string(), Json::String(self.content.clone()));
        map.insert("timestamp".to_string(), Json::from(self.timestamp));
        if let Some(model) = &self.model {
            map.insert("model".to_string(), Json::String(model.clone()));
        }
        map.insert("turnIndex".to_string(), Json::from(self.turn_index));
        Json::Object(map)
    }
}

#[derive(Debug, Clone)]
pub(crate) struct ImportedClaudeSessionSource {
    pub workspace_path: String,
    pub created_at: i64,
    pub updated_at: i64,
    pub title: String,
    pub model: Option<String>,
    pub messages: Vec<ImportedSessionMessage>,
}

#[derive(Debug, Clone)]
pub(crate) struct CopiedSessionFile {
    pub created_output_paths: Vec<PathBuf>,
}

#[derive(Debug, Clone)]
struct HeadInfo {
    workspace_path: Option<String>,
    preview_title: Option<String>,
    created_at: Option<i64>,
}

// ---- path helpers ---------------------------------------------------------

fn lexical_normalize(path: &Path) -> PathBuf {
    let mut normalized = PathBuf::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                normalized.pop();
            }
            other => normalized.push(other.as_os_str()),
        }
    }
    normalized
}

pub(crate) fn normalize_path_for_comparison(path: &str) -> String {
    let raw = Path::new(path);
    let absolute = if raw.is_absolute() {
        raw.to_path_buf()
    } else {
        std::env::current_dir()
            .unwrap_or_else(|_| PathBuf::from("."))
            .join(raw)
    };
    let normalized = lexical_normalize(&absolute)
        .to_string_lossy()
        .replace('\\', "/");
    #[cfg(windows)]
    {
        normalized.to_lowercase()
    }
    #[cfg(not(windows))]
    {
        normalized
    }
}

pub(crate) fn is_claude_worktree_workspace_path(path: &str) -> bool {
    let raw = Path::new(path);
    let absolute = if raw.is_absolute() {
        raw.to_path_buf()
    } else {
        std::env::current_dir()
            .unwrap_or_else(|_| PathBuf::from("."))
            .join(raw)
    };
    let normalized = lexical_normalize(&absolute)
        .to_string_lossy()
        .replace('\\', "/");
    let segments: Vec<String> = normalized
        .split('/')
        .map(|segment| segment.to_lowercase())
        .collect();
    segments.iter().enumerate().any(|(index, segment)| {
        segment == ".claude"
            && matches!(
                segments.get(index + 1).map(String::as_str),
                Some("worktree") | Some("worktrees")
            )
    })
}

fn should_ignore_transcript_dir(name: &str) -> bool {
    IGNORED_TRANSCRIPT_DIRS.contains(&name.to_lowercase().as_str())
}

fn os_home_dir() -> Option<PathBuf> {
    #[cfg(windows)]
    {
        if let Some(profile) = std::env::var_os("USERPROFILE") {
            if !profile.is_empty() {
                return Some(PathBuf::from(profile));
            }
        }
    }
    if let Some(home) = std::env::var_os("HOME") {
        if !home.is_empty() {
            return Some(PathBuf::from(home));
        }
    }
    None
}

pub(crate) fn default_claude_projects_roots(paths: &WitcodePaths) -> Vec<PathBuf> {
    let mut homes: Vec<PathBuf> = Vec::new();
    if let Some(home) = os_home_dir() {
        homes.push(home);
    }
    if let Ok(env_home) = std::env::var("HOME") {
        let trimmed = env_home.trim();
        if !trimmed.is_empty() {
            let candidate = PathBuf::from(trimmed);
            if !homes.contains(&candidate) {
                homes.push(candidate);
            }
        }
    }
    let data_base = paths.data_base_dir().to_path_buf();
    if !homes.contains(&data_base) {
        homes.push(data_base);
    }
    homes
        .into_iter()
        .map(|home| home.join(".claude").join("projects"))
        .collect()
}

fn collect_jsonl_files(root: &Path, files: &mut Vec<PathBuf>) {
    let Ok(entries) = fs::read_dir(root) else {
        return;
    };
    let mut entries: Vec<_> = entries.flatten().collect();
    entries.sort_by_key(|entry| entry.file_name());
    for entry in entries {
        let path = entry.path();
        let Ok(file_type) = entry.file_type() else {
            continue;
        };
        let name = entry.file_name().to_string_lossy().to_string();
        if file_type.is_dir() {
            if should_ignore_transcript_dir(&name) {
                continue;
            }
            collect_jsonl_files(&path, files);
        } else if file_type.is_file() && name.ends_with(".jsonl") {
            files.push(path);
        }
    }
}

fn find_session_file(root: &Path, session_id: &str) -> Option<PathBuf> {
    let target_name = format!("{session_id}.jsonl");
    let entries = fs::read_dir(root).ok()?;
    let mut entries: Vec<_> = entries.flatten().collect();
    entries.sort_by_key(|entry| entry.file_name());
    for entry in entries {
        let path = entry.path();
        let Ok(file_type) = entry.file_type() else {
            continue;
        };
        let name = entry.file_name().to_string_lossy().to_string();
        if file_type.is_dir() {
            if should_ignore_transcript_dir(&name) {
                continue;
            }
            if let Some(found) = find_session_file(&path, session_id) {
                return Some(found);
            }
            continue;
        }
        if file_type.is_file() && name == target_name {
            return Some(path);
        }
    }
    None
}

fn file_mtime_ms(path: &Path) -> Option<i64> {
    let metadata = fs::metadata(path).ok()?;
    let modified = metadata.modified().ok()?;
    let duration = modified.duration_since(UNIX_EPOCH).ok()?;
    Some(duration.as_millis() as i64)
}

fn file_birth_ms(path: &Path) -> Option<i64> {
    let metadata = fs::metadata(path).ok()?;
    let created = metadata.created().ok()?;
    let duration = created.duration_since(UNIX_EPOCH).ok()?;
    Some(duration.as_millis() as i64)
}

// ---- JSONL reading ---------------------------------------------------------

fn parse_json_line(path: &Path, line: &str, line_number: usize) -> Result<Json, String> {
    serde_json::from_str::<Json>(line).map_err(|error| {
        format!(
            "[claude-native] 解析 JSONL 失败 {}:{line_number} {error}",
            path.display()
        )
    })
}

fn read_json_lines_file_head(path: &Path, max_lines: usize) -> Result<Vec<Json>, String> {
    if max_lines == 0 {
        return Ok(Vec::new());
    }
    let file = fs::File::open(path)
        .map_err(|error| format!("[claude-native] 无法读取 {}: {error}", path.display()))?;
    let reader = BufReader::new(file);
    let mut records = Vec::new();
    let mut line_number = 0usize;
    for line in reader.lines() {
        line_number += 1;
        let line = line.map_err(|error| {
            format!(
                "[claude-native] 读取 {}:{line_number} 失败: {error}",
                path.display()
            )
        })?;
        if line.trim().is_empty() {
            continue;
        }
        records.push(parse_json_line(path, &line, line_number)?);
        if records.len() >= max_lines {
            break;
        }
    }
    Ok(records)
}

fn read_json_lines_file(path: &Path) -> Result<Vec<Json>, String> {
    let raw = fs::read_to_string(path)
        .map_err(|error| format!("[claude-native] 无法读取 {}: {error}", path.display()))?;
    let mut records = Vec::new();
    let mut index = 0usize;
    for line in raw.split('\n') {
        index += 1;
        let trimmed = line.trim_end_matches('\r');
        if trimmed.trim().is_empty() {
            continue;
        }
        records.push(parse_json_line(path, trimmed, index)?);
    }
    Ok(records)
}

// ---- JSON record helpers ---------------------------------------------------

fn trimmed_string(value: Option<&Json>) -> Option<String> {
    let text = value?.as_str()?;
    let trimmed = text.trim();
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed.to_string())
    }
}

fn nested_object<'a>(entry: &'a Json, key: &str) -> Option<&'a Map<String, Json>> {
    entry.get(key).and_then(Json::as_object)
}

fn to_timestamp_ms(value: &Json) -> Option<i64> {
    match value {
        Json::Number(number) => {
            let number = number.as_f64()?;
            if !number.is_finite() {
                return None;
            }
            if number > 1_000_000_000_000.0 {
                return Some(number.trunc() as i64);
            }
            if number > 1_000_000_000.0 {
                return Some((number * 1000.0).trunc() as i64);
            }
            None
        }
        Json::String(text) => {
            let normalized = text.trim();
            if normalized.is_empty() {
                return None;
            }
            if let Ok(number) = normalized.parse::<f64>() {
                if number.is_finite() {
                    return to_timestamp_ms(&Json::from(number));
                }
            }
            parse_date_string(normalized)
        }
        _ => None,
    }
}

fn parse_date_string(text: &str) -> Option<i64> {
    if let Ok(parsed) = DateTime::parse_from_rfc3339(text) {
        return Some(parsed.timestamp_millis());
    }
    if let Ok(naive) = NaiveDateTime::parse_from_str(text, "%Y-%m-%dT%H:%M:%S%.f") {
        return Some(naive.and_utc().timestamp_millis());
    }
    if let Ok(naive) = NaiveDateTime::parse_from_str(text, "%Y-%m-%d %H:%M:%S") {
        return Some(naive.and_utc().timestamp_millis());
    }
    if let Ok(date) = NaiveDate::parse_from_str(text, "%Y-%m-%d") {
        return Some(date.and_hms_opt(0, 0, 0)?.and_utc().timestamp_millis());
    }
    let _ = Utc::now();
    None
}

fn read_entry_timestamp(entry: &Json) -> Option<i64> {
    let message = nested_object(entry, "message");
    let request = nested_object(entry, "request");
    let candidates = [
        entry.get("timestamp"),
        entry.get("createdAt"),
        entry.get("updatedAt"),
        entry.get("created_at"),
        entry.get("updated_at"),
        entry.get("time"),
        message.and_then(|message| message.get("timestamp")),
        message.and_then(|message| message.get("createdAt")),
        message.and_then(|message| message.get("updatedAt")),
        request.and_then(|request| request.get("timestamp")),
    ];
    for candidate in candidates.into_iter().flatten() {
        if let Some(timestamp) = to_timestamp_ms(candidate) {
            return Some(timestamp);
        }
    }
    None
}

fn read_entry_workspace_path(entry: &Json) -> Option<String> {
    let message = nested_object(entry, "message");
    let request = nested_object(entry, "request");
    trimmed_string(entry.get("cwd"))
        .or_else(|| trimmed_string(message.and_then(|message| message.get("cwd"))))
        .or_else(|| trimmed_string(request.and_then(|request| request.get("cwd"))))
}

fn read_entry_model(entry: &Json) -> Option<String> {
    let message = nested_object(entry, "message");
    trimmed_string(entry.get("model"))
        .or_else(|| trimmed_string(message.and_then(|message| message.get("model"))))
}

fn is_sidechain_entry(entry: &Json) -> bool {
    let message = nested_object(entry, "message");
    let request = nested_object(entry, "request");
    entry.get("isSidechain").and_then(Json::as_bool) == Some(true)
        || message
            .and_then(|message| message.get("isSidechain"))
            .and_then(Json::as_bool)
            == Some(true)
        || request
            .and_then(|request| request.get("isSidechain"))
            .and_then(Json::as_bool)
            == Some(true)
}

fn has_sidechain_marker(entries: &[Json]) -> bool {
    entries.iter().any(is_sidechain_entry)
}

// ---- text sanitization without regex --------------------------------------

fn find_ci(haystack: &str, needle: &str, from: usize) -> Option<usize> {
    if from > haystack.len() || needle.is_empty() {
        return None;
    }
    let hay = haystack.as_bytes();
    let ndl = needle.as_bytes();
    let ndl_lower: Vec<u8> = ndl.iter().map(u8::to_ascii_lowercase).collect();
    let mut index = from;
    while index + ndl.len() <= hay.len() {
        if hay[index..index + ndl.len()]
            .iter()
            .map(u8::to_ascii_lowercase)
            .eq(ndl_lower.iter().copied())
        {
            return Some(index);
        }
        index += 1;
    }
    None
}

fn remove_ide_blocks(text: &str) -> String {
    const OPEN: &str = "<ide_opened_file>";
    const CLOSE: &str = "</ide_opened_file>";
    let mut output = String::with_capacity(text.len());
    let mut cursor = 0usize;
    while let Some(start) = find_ci(text, OPEN, cursor) {
        let Some(close_start) = find_ci(text, CLOSE, start + OPEN.len()) else {
            break;
        };
        let end = close_start + CLOSE.len();
        output.push_str(&text[cursor..start]);
        output.push(' ');
        cursor = end;
    }
    output.push_str(&text[cursor..]);
    output
}

fn remove_command_blocks(text: &str) -> String {
    const OPENERS: [&str; 2] = ["<local-command-", "<command-"];
    const CLOSERS: [&str; 2] = ["</local-command-", "</command-"];
    let mut output = String::with_capacity(text.len());
    let mut cursor = 0usize;
    loop {
        let openers: Vec<Option<usize>> = OPENERS
            .iter()
            .map(|opener| find_ci(text, opener, cursor))
            .collect();
        let Some(open_start) = openers.into_iter().flatten().min() else {
            break;
        };
        let Some(open_end_rel) = text[open_start..].find('>') else {
            break;
        };
        let open_end = open_start + open_end_rel + 1;
        let closers: Vec<Option<usize>> = CLOSERS
            .iter()
            .map(|closer| find_ci(text, closer, open_end))
            .collect();
        let Some(close_start) = closers.into_iter().flatten().min() else {
            break;
        };
        let Some(close_end_rel) = text[close_start..].find('>') else {
            break;
        };
        let close_end = close_start + close_end_rel + 1;
        output.push_str(&text[cursor..open_start]);
        output.push(' ');
        cursor = close_end;
    }
    output.push_str(&text[cursor..]);
    output
}

pub(crate) fn sanitize_claude_visible_text(text: &str) -> String {
    let without_ide = remove_ide_blocks(text);
    let without_commands = remove_command_blocks(&without_ide);
    without_commands.replace("\r\n", "\n").trim().to_string()
}

pub(crate) fn strip_no_response_placeholder(text: &str) -> String {
    let trimmed = text.trim_end();
    const PLACEHOLDER: &str = "No response requested.";
    if let Some(without) = trimmed.strip_suffix(PLACEHOLDER) {
        without.trim_end().to_string()
    } else {
        trimmed.to_string()
    }
}

fn extract_text_field(value: &Json) -> String {
    if let Json::String(text) = value {
        return text.clone();
    }
    let Some(object) = value.as_object() else {
        return String::new();
    };
    trimmed_string(object.get("text"))
        .or_else(|| trimmed_string(object.get("content")))
        .unwrap_or_default()
}

fn extract_claude_user_text(entry: &Json) -> Option<String> {
    if entry.get("type").and_then(Json::as_str) != Some("user") {
        return None;
    }
    let message = nested_object(entry, "message");
    if entry.get("isMeta").and_then(Json::as_bool) == Some(true)
        || message
            .and_then(|message| message.get("isMeta"))
            .and_then(Json::as_bool)
            == Some(true)
    {
        return None;
    }
    let content = message
        .and_then(|message| message.get("content"))
        .filter(|value| !value.is_null())
        .or_else(|| {
            nested_object(entry, "request")
                .and_then(|request| request.get("prompt"))
                .filter(|value| !value.is_null())
        });
    let content = content?;
    match content {
        Json::String(text) => {
            let normalized = sanitize_claude_visible_text(text);
            if normalized.is_empty() {
                None
            } else {
                Some(normalized)
            }
        }
        Json::Array(items) => {
            let mut parts = Vec::new();
            for item in items {
                if let Json::String(text) = item {
                    let normalized = sanitize_claude_visible_text(text);
                    if !normalized.is_empty() {
                        parts.push(normalized);
                    }
                    continue;
                }
                let Some(object) = item.as_object() else {
                    continue;
                };
                if object.get("type").and_then(Json::as_str) == Some("tool_result") {
                    continue;
                }
                let normalized = sanitize_claude_visible_text(&extract_text_field(item));
                if !normalized.is_empty() {
                    parts.push(normalized);
                }
            }
            if parts.is_empty() {
                None
            } else {
                Some(parts.join("\n\n"))
            }
        }
        _ => None,
    }
}

fn extract_claude_assistant_text(entry: &Json, head_mode: bool) -> Option<String> {
    if entry.get("type").and_then(Json::as_str) != Some("assistant") {
        return None;
    }
    let message = nested_object(entry, "message");
    let entry_api_error = entry.get("isApiErrorMessage").and_then(Json::as_bool) == Some(true);
    let message_api_error = message
        .and_then(|message| message.get("isApiErrorMessage"))
        .and_then(Json::as_bool)
        == Some(true);
    let synthetic = read_entry_model(entry).as_deref() == Some("<synthetic>");
    let non_visible = if head_mode {
        entry_api_error || message_api_error || synthetic
    } else {
        synthetic && !entry_api_error && !message_api_error
    };
    if non_visible {
        return None;
    }
    let content = message.and_then(|message| message.get("content"))?;
    let text = match content {
        Json::String(text) => {
            let normalized = sanitize_claude_visible_text(text);
            if normalized.is_empty() {
                return None;
            }
            normalized
        }
        Json::Array(items) => {
            let mut parts = Vec::new();
            for item in items {
                if let Json::String(text) = item {
                    let normalized = sanitize_claude_visible_text(text);
                    if !normalized.is_empty() {
                        parts.push(normalized);
                    }
                    continue;
                }
                let Some(object) = item.as_object() else {
                    continue;
                };
                if object.get("type").and_then(Json::as_str) != Some("text") {
                    continue;
                }
                let normalized = sanitize_claude_visible_text(&extract_text_field(item));
                if !normalized.is_empty() {
                    parts.push(normalized);
                }
            }
            parts.concat()
        }
        _ => return None,
    };
    if text.is_empty() {
        return None;
    }
    if head_mode {
        Some(text)
    } else {
        let visible = strip_no_response_placeholder(&text);
        if visible.is_empty() {
            None
        } else {
            Some(visible)
        }
    }
}

fn extract_head_info(entries: &[Json]) -> HeadInfo {
    let mut workspace_path: Option<String> = None;
    for entry in entries {
        let user_text = extract_claude_user_text(entry);
        let assistant_text = extract_claude_assistant_text(entry, true);
        if workspace_path.is_none() && (user_text.is_some() || assistant_text.is_some()) {
            workspace_path = read_entry_workspace_path(entry);
        }
        let Some(user_text) = user_text else {
            continue;
        };
        return HeadInfo {
            workspace_path,
            preview_title: Some(derive_session_title(&user_text, &[])),
            created_at: read_entry_timestamp(entry),
        };
    }
    HeadInfo {
        workspace_path,
        preview_title: None,
        created_at: None,
    }
}

// ---- scan/find -------------------------------------------------------------

pub(crate) fn scan_importable_sessions(
    roots: &[PathBuf],
    workspace_path: Option<&str>,
    modified_since: Option<i64>,
    limit: Option<i64>,
) -> Vec<ImportableSessionCandidate> {
    let workspace_key = workspace_path.map(normalize_path_for_comparison);
    let mut files: Vec<PathBuf> = Vec::new();
    for root in roots {
        collect_jsonl_files(root, &mut files);
    }
    let mut seen: HashSet<PathBuf> = HashSet::new();
    let mut candidates = Vec::new();
    for file_path in files {
        if !seen.insert(file_path.clone()) {
            continue;
        }
        let Some(updated_at) = file_mtime_ms(&file_path) else {
            continue;
        };
        if let Some(modified_since) = modified_since {
            if updated_at < modified_since {
                continue;
            }
        }
        let head_records = match read_json_lines_file_head(&file_path, CLAUDE_NATIVE_HEAD_MAX_LINES)
        {
            Ok(records) => records,
            Err(error) => {
                tracing::warn!(path = %file_path.display(), "扫描 Claude 原生 session 失败: {error}");
                continue;
            }
        };
        if has_sidechain_marker(&head_records) {
            continue;
        }
        let head_info = extract_head_info(&head_records);
        let Some(candidate_workspace) = head_info.workspace_path.clone() else {
            continue;
        };
        if is_claude_worktree_workspace_path(&candidate_workspace) {
            continue;
        }
        if let Some(key) = &workspace_key {
            if &normalize_path_for_comparison(&candidate_workspace) != key {
                continue;
            }
        }
        let session_id = file_path
            .file_stem()
            .map(|stem| stem.to_string_lossy().to_string())
            .unwrap_or_default();
        if session_id.is_empty() {
            continue;
        }
        candidates.push(ImportableSessionCandidate {
            session_id,
            workspace_path: candidate_workspace,
            source_path: file_path,
            updated_at,
            created_at: head_info.created_at,
            preview_title: head_info.preview_title,
        });
    }
    candidates.sort_by_key(|candidate| std::cmp::Reverse(candidate.updated_at));
    if let Some(limit) = limit.filter(|limit| *limit > 0) {
        candidates.truncate(limit as usize);
    }
    candidates
}

pub(crate) fn find_importable_session(
    roots: &[PathBuf],
    workspace_path: Option<&str>,
    session_id: &str,
) -> Option<ImportableSessionCandidate> {
    let workspace_key = workspace_path.map(normalize_path_for_comparison);
    for root in roots {
        let Some(file_path) = find_session_file(root, session_id) else {
            continue;
        };
        let Some(updated_at) = file_mtime_ms(&file_path) else {
            continue;
        };
        let head_records = match read_json_lines_file_head(&file_path, CLAUDE_NATIVE_HEAD_MAX_LINES)
        {
            Ok(records) => records,
            Err(error) => {
                tracing::warn!(session_id, "查找 Claude 原生 session 失败: {error}");
                continue;
            }
        };
        if has_sidechain_marker(&head_records) {
            return None;
        }
        let head_info = extract_head_info(&head_records);
        let Some(candidate_workspace) = head_info.workspace_path.clone() else {
            continue;
        };
        if is_claude_worktree_workspace_path(&candidate_workspace) {
            return None;
        }
        if let Some(key) = &workspace_key {
            if &normalize_path_for_comparison(&candidate_workspace) != key {
                continue;
            }
        }
        return Some(ImportableSessionCandidate {
            session_id: session_id.to_string(),
            workspace_path: candidate_workspace,
            source_path: file_path,
            updated_at,
            created_at: head_info.created_at,
            preview_title: head_info.preview_title,
        });
    }
    None
}

// ---- full parse ------------------------------------------------------------

pub(crate) fn parse_claude_native_session_file(
    file_path: &Path,
    workspace_path: &str,
    session_id: &str,
) -> Result<ImportedClaudeSessionSource, String> {
    let records = read_json_lines_file(file_path)?;
    let fallback_created_at = file_birth_ms(file_path);
    let fallback_updated_at = file_mtime_ms(file_path);
    parse_claude_native_session_records(
        &records,
        workspace_path,
        session_id,
        fallback_created_at,
        fallback_updated_at,
    )
}

pub(crate) fn parse_claude_native_session_records(
    records: &[Json],
    workspace_path: &str,
    session_id: &str,
    fallback_created_at: Option<i64>,
    fallback_updated_at: Option<i64>,
) -> Result<ImportedClaudeSessionSource, String> {
    let mut messages: Vec<ImportedSessionMessage> = Vec::new();
    let mut detected_workspace_path: Option<String> = None;
    let mut first_visible_user_timestamp: Option<i64> = None;
    let mut updated_at = fallback_updated_at;
    let mut current_turn_index: i64 = -1;
    let mut model: Option<String> = None;
    let mut pending_assistant_content = String::new();
    let mut pending_assistant_timestamp: Option<i64> = None;
    let now_fallback = || {
        std::time::SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|duration| duration.as_millis() as i64)
            .unwrap_or(0)
    };

    let flush_pending_assistant = |messages: &mut Vec<ImportedSessionMessage>,
                                   pending_content: &mut String,
                                   pending_timestamp: &mut Option<i64>,
                                   updated_at: &mut Option<i64>,
                                   current_turn_index: i64,
                                   model: &Option<String>| {
        if pending_content.is_empty() || current_turn_index < 0 {
            pending_content.clear();
            *pending_timestamp = None;
            return;
        }
        messages.push(ImportedSessionMessage {
            role: "assistant".to_string(),
            content: pending_content.clone(),
            timestamp: pending_timestamp.unwrap_or_else(|| updated_at.unwrap_or_else(now_fallback)),
            model: model.clone(),
            turn_index: current_turn_index,
        });
        *updated_at =
            Some(pending_timestamp.unwrap_or_else(|| updated_at.unwrap_or_else(now_fallback)));
        pending_content.clear();
        *pending_timestamp = None;
    };

    for entry in records {
        let user_text = extract_claude_user_text(entry);
        if detected_workspace_path.is_none() && user_text.is_some() {
            detected_workspace_path = read_entry_workspace_path(entry);
        }
        if let Some(user_text) = user_text {
            flush_pending_assistant(
                &mut messages,
                &mut pending_assistant_content,
                &mut pending_assistant_timestamp,
                &mut updated_at,
                current_turn_index,
                &model,
            );
            current_turn_index += 1;
            let timestamp = read_entry_timestamp(entry)
                .or(updated_at)
                .unwrap_or_else(now_fallback);
            if first_visible_user_timestamp.is_none() {
                first_visible_user_timestamp = Some(timestamp);
            }
            updated_at = Some(timestamp);
            messages.push(ImportedSessionMessage {
                role: "user".to_string(),
                content: user_text,
                timestamp,
                model: None,
                turn_index: current_turn_index,
            });
            continue;
        }
        let assistant_text = extract_claude_assistant_text(entry, false);
        if detected_workspace_path.is_none() && assistant_text.is_some() {
            detected_workspace_path = read_entry_workspace_path(entry);
        }
        let Some(assistant_text) = assistant_text else {
            continue;
        };
        if current_turn_index < 0 {
            continue;
        }
        if model.is_none() {
            model = read_entry_model(entry);
        }
        pending_assistant_content.push_str(&assistant_text);
        pending_assistant_timestamp = read_entry_timestamp(entry)
            .or(pending_assistant_timestamp)
            .or(updated_at);
        updated_at = pending_assistant_timestamp.or(updated_at);
    }
    flush_pending_assistant(
        &mut messages,
        &mut pending_assistant_content,
        &mut pending_assistant_timestamp,
        &mut updated_at,
        current_turn_index,
        &model,
    );
    if messages.is_empty() {
        return Err(format!(
            "[claude-native] Claude 原生 session {session_id} 没有可导入的可见消息"
        ));
    }
    let now = now_fallback();
    let created_at = first_visible_user_timestamp
        .or(fallback_created_at)
        .or(updated_at)
        .unwrap_or(now);
    let final_updated_at = updated_at
        .or(first_visible_user_timestamp)
        .or(fallback_created_at)
        .unwrap_or(now);
    let first_user_content = messages
        .iter()
        .find(|message| message.role == "user")
        .map(|message| message.content.as_str())
        .unwrap_or("");
    Ok(ImportedClaudeSessionSource {
        workspace_path: detected_workspace_path.unwrap_or_else(|| workspace_path.to_string()),
        created_at,
        updated_at: final_updated_at,
        title: derive_session_title(first_user_content, &[]),
        model,
        messages,
    })
}

// ---- copy transcript -------------------------------------------------------

fn relative_projects_path(source_path: &Path) -> Result<PathBuf, String> {
    let raw = source_path.to_string_lossy().replace('\\', "/");
    let marker = "/projects/";
    let Some(index) = raw.rfind(marker) else {
        return Err(format!(
            "[claude-native] Claude 原生 session 路径非法: {}",
            source_path.display()
        ));
    };
    let relative = &raw[index + marker.len()..];
    let mut result = PathBuf::new();
    for component in Path::new(relative).components() {
        match component {
            Component::Normal(part) => result.push(part),
            _ => {
                return Err(format!(
                    "[claude-native] Claude 原生 session 路径非法: {}",
                    source_path.display()
                ))
            }
        }
    }
    if result.as_os_str().is_empty() {
        return Err(format!(
            "[claude-native] Claude 原生 session 路径非法: {}",
            source_path.display()
        ));
    }
    Ok(result)
}

pub(crate) fn copy_session_file_to_workspace(
    app_config_dir: &Path,
    workspace_path: &str,
    workspace_identity: Option<&str>,
    source_path: &Path,
) -> Result<CopiedSessionFile, String> {
    let relative = relative_projects_path(source_path)?;
    let output_path = app_config_dir
        .join("agent-config")
        .join("claude")
        .join(workspace_hash(workspace_path, workspace_identity))
        .join("projects")
        .join(relative);
    let output_dir = output_path
        .parent()
        .ok_or_else(|| "[claude-native] 输出目录非法".to_string())?;
    fs::create_dir_all(output_dir)
        .map_err(|error| format!("[claude-native] 创建输出目录失败: {error}"))?;
    let existed_before = output_path.exists();
    if existed_before {
        // Never overwrite an existing imported transcript copy.
        return Ok(CopiedSessionFile {
            created_output_paths: Vec::new(),
        });
    }
    let suffix = uuid::Uuid::new_v4().simple().to_string();
    let file_name = output_path
        .file_name()
        .map(|name| name.to_string_lossy().to_string())
        .unwrap_or_else(|| "session.jsonl".to_string());
    let temp_path = output_dir.join(format!("{file_name}.{}.{suffix}.tmp", std::process::id()));
    fs::copy(source_path, &temp_path)
        .map_err(|error| format!("[claude-native] 复制 session 文件失败: {error}"))?;
    if let Err(error) = fs::rename(&temp_path, &output_path) {
        let _ = fs::remove_file(&temp_path);
        if output_path.exists() {
            return Ok(CopiedSessionFile {
                created_output_paths: Vec::new(),
            });
        }
        return Err(format!("[claude-native] 写入 session 文件失败: {error}"));
    }
    Ok(CopiedSessionFile {
        created_output_paths: vec![output_path],
    })
}

// ---- helpers for import ----------------------------------------------------

pub(crate) fn build_searchable_text_from_messages(messages: &[Json]) -> String {
    let mut output = String::new();
    let mut total = 0usize;
    for message in messages {
        let content = message
            .get("content")
            .and_then(Json::as_str)
            .map(str::trim)
            .unwrap_or("");
        if content.is_empty() {
            continue;
        }
        let next = if total > 0 {
            format!("\n{content}")
        } else {
            content.to_string()
        };
        let next_chars = next.chars().count();
        if total + next_chars > TASK_SEARCH_TEXT_MAX_CHARS {
            let remaining = TASK_SEARCH_TEXT_MAX_CHARS.saturating_sub(total);
            output.extend(next.chars().take(remaining));
            break;
        }
        output.push_str(&next);
        total += next_chars;
    }
    output
}

/// Builds the legacy snapshot backup file (filters out `meta.mode`,
/// `meta.model`, `meta.provider` and `messages[].model`).
pub(crate) fn build_imported_claude_task_file(
    source: &ImportedClaudeSessionSource,
    task_id: &str,
    workspace_identity: Option<&str>,
) -> Json {
    let trace_id = format!("witcode-{task_id}");
    let created_at = source.created_at;
    let updated_at = source.updated_at.max(created_at);
    let mut meta = Map::new();
    meta.insert("taskId".to_string(), Json::String(task_id.to_string()));
    meta.insert("traceId".to_string(), Json::String(trace_id));
    meta.insert("title".to_string(), Json::String(source.title.clone()));
    meta.insert(
        "workspacePath".to_string(),
        Json::String(source.workspace_path.clone()),
    );
    if let Some(identity) = workspace_identity {
        meta.insert(
            "workspaceIdentity".to_string(),
            Json::String(identity.to_string()),
        );
    }
    meta.insert("createdAt".to_string(), Json::from(created_at));
    meta.insert("updatedAt".to_string(), Json::from(updated_at));
    meta.insert("mode".to_string(), Json::String("default".to_string()));
    meta.insert(
        "migrationSource".to_string(),
        Json::String("claudeCode".to_string()),
    );
    meta.insert("status".to_string(), Json::String("completed".to_string()));
    if let Some(model) = &source.model {
        meta.insert("model".to_string(), Json::String(model.clone()));
    }
    let mut messages: Vec<Json> = source
        .messages
        .iter()
        .map(|message| {
            let mut map = Map::new();
            map.insert("role".to_string(), Json::String(message.role.clone()));
            map.insert("content".to_string(), Json::String(message.content.clone()));
            map.insert("timestamp".to_string(), Json::from(message.timestamp));
            if let Some(model) = &message.model {
                map.insert("model".to_string(), Json::String(model.clone()));
            }
            map.insert("turnIndex".to_string(), Json::from(message.turn_index));
            Json::Object(map)
        })
        .collect();
    // DEFAULT_IMPORTED_CLAUDE_TASK_FILTER_PATHS
    meta.remove("mode");
    meta.remove("model");
    meta.remove("provider");
    for message in &mut messages {
        if let Some(object) = message.as_object_mut() {
            object.remove("model");
        }
    }
    json!({
        "meta": Json::Object(meta),
        "messages": Json::Array(messages),
    })
}

pub(crate) fn write_json_file_atomic(path: &Path, value: &Json) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(|error| {
            format!("[claude-native] 创建目录失败 {}: {error}", parent.display())
        })?;
    }
    let suffix = uuid::Uuid::new_v4().simple().to_string();
    let file_name = path
        .file_name()
        .map(|name| name.to_string_lossy().to_string())
        .unwrap_or_else(|| "snapshot.json".to_string());
    let parent = path.parent().unwrap_or_else(|| Path::new("."));
    let temp_path = parent.join(format!("{file_name}.{}.{suffix}.tmp", std::process::id()));
    let serialized = serde_json::to_string_pretty(value)
        .map_err(|error| format!("[claude-native] 序列化失败: {error}"))?;
    fs::write(&temp_path, format!("{serialized}\n"))
        .map_err(|error| format!("[claude-native] 写入临时文件失败: {error}"))?;
    if let Err(error) = fs::rename(&temp_path, path) {
        let _ = fs::remove_file(&temp_path);
        return Err(format!("[claude-native] 写入快照文件失败: {error}"));
    }
    Ok(())
}
