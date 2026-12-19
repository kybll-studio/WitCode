//! Saved dynamic-workflow definitions (project `<workspace>/.witcode/workflows/*.dwf.ts`,
//! global `~/.witcode/workflows/*.dwf.ts`) and their frontmatter codec, plus the
//! `ListSavedWorkflows` / `SaveWorkflow` tools.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use async_trait::async_trait;
use serde_json::{json, Map, Value};

use crate::error::{CoreError, CoreErrorType, ToolError};
use crate::paths::{
    assert_no_symlink_between, is_protected_write_path, normalize_lexical, path_is_within,
    resolve_workspace_path,
};
use crate::tool::context::ToolContext;
use crate::tool::spec::{ToolHandler, ToolSpec};
use crate::types::{
    AskAllowAlways, RiskLevel, SideEffectScope, ToolMetadata, ToolPermissionPatternSource,
};

use super::file_common::write_text_file_checked;
use super::support::{
    check_allowed_fields, configuration_error, handler_failure, with_timeout, PermBuilder,
};

pub const SAVED_WORKFLOW_SENTINEL: &str = "/* witcode-workflow";
pub const SAVED_WORKFLOW_FILE_EXTENSION: &str = ".dwf.ts";
pub const SAVED_WORKFLOW_PROJECT_DIR: &str = ".witcode/workflows";
pub const SAVED_WORKFLOW_GLOBAL_DIR: &str = ".witcode/workflows";
pub const SAVED_WORKFLOW_MAX_NAME_CHARS: usize = 64;

pub const SAVE_WORKFLOW_TOOL_NAME: &str = "SaveWorkflow";
pub const LIST_SAVED_WORKFLOWS_TOOL_NAME: &str = "ListSavedWorkflows";

pub const SAVE_WORKFLOW_SOURCE_ERROR: &str =
    "Provide exactly one script source: `script` for the body inline, or `script_path` for the file holding it (a draft, usually). Passing both, or neither, is ambiguous.";
pub const SAVE_WORKFLOW_SENTINEL_IN_SCRIPT_ERROR: &str =
    "The `script` must be the workflow body only — it already starts with a `/* witcode-workflow` metadata block. Pass the metadata through the `description` / `whenToUse` / `args` fields instead; the block is written for you.";

const SAVE_WORKFLOW_FAILURE_CODE: i32 = 400;

const SAVE_WORKFLOW_TOOL_DESCRIPTION: &str = "Save a dynamic-workflow script with its metadata so it can be run again later by name (CreateWorkflow's `saved` source; ListSavedWorkflows lists them). The required `scope` decides whether it lives in this project or globally.\n\nNEVER call this tool unsolicited: saving writes a file into the user's repository, and that is their decision. When a workflow you just built looks reusable, suggest saving it in one sentence and wait; call SaveWorkflow only after the user agrees, or when the user asks directly.\n\nPass `script` (the body only) or `script_path` (a draft file, saved without re-emitting it), never both.";

const LIST_SAVED_WORKFLOWS_DESCRIPTION: &str = "Lists the dynamic workflows saved in this project (`.witcode/workflows/`, keyed on the session's working directory) and the global archive (`~/.witcode/workflows`, available from every project). These are workflow DEFINITIONS you can run, not past runs — for the run history use ListWorkflowRuns instead.\n\n- Each row gives the name, what the workflow does, when to reach for it, and the arguments it takes.\n- Run one by passing its name to CreateWorkflow as `saved: { name, args }`. The user still confirms the run.\n- Check here before writing a workflow from scratch: if the project already saved one that fits, running it beats rebuilding it.\n- `invalid` lists saved files that could not be read (usually a hand-edited metadata block). They are named so they can be fixed, not silently skipped.";

// -----------------------------------------------
// Name / path helpers
// -----------------------------------------------

pub(crate) fn is_valid_saved_workflow_name(name: &str) -> bool {
    if name.is_empty() || name.chars().count() > SAVED_WORKFLOW_MAX_NAME_CHARS {
        return false;
    }
    if !name
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '-'))
    {
        return false;
    }
    name.chars().any(|c| c != '.')
}

pub(crate) fn saved_workflow_roots(context: &ToolContext) -> Vec<(&'static str, PathBuf)> {
    let mut roots = vec![(
        "project",
        normalize_lexical(&context.working_directory.join(SAVED_WORKFLOW_PROJECT_DIR)),
    )];
    if let Some(home) = context.resolved_home_directory() {
        roots.push((
            "global",
            normalize_lexical(&home.join(SAVED_WORKFLOW_GLOBAL_DIR)),
        ));
    }
    roots
}

fn saved_workflow_path(root_dir: &Path, name: &str) -> PathBuf {
    root_dir.join(format!("{name}{SAVED_WORKFLOW_FILE_EXTENSION}"))
}

pub(crate) fn describe_workflow_script_path(absolute: &Path, cwd: &Path) -> String {
    let absolute = normalize_lexical(absolute);
    let cwd = normalize_lexical(cwd);
    if absolute == cwd || !path_is_within(&absolute, &cwd) {
        return absolute.to_string_lossy().to_string();
    }
    let rel = absolute.strip_prefix(&cwd).unwrap_or(&absolute);
    let joined = rel
        .components()
        .map(|component| component.as_os_str().to_string_lossy().to_string())
        .collect::<Vec<_>>()
        .join("/");
    if joined.is_empty() {
        absolute.to_string_lossy().to_string()
    } else {
        joined
    }
}

// -----------------------------------------------
// Minimal YAML subset codec
// -----------------------------------------------

#[derive(Debug, Clone)]
struct YamlLine {
    number: usize,
    indent: usize,
    content: String,
}

fn strip_yaml_comment(line: &str) -> String {
    let chars: Vec<char> = line.chars().collect();
    let mut out = String::new();
    let mut index = 0;
    let mut quote: Option<char> = None;
    while index < chars.len() {
        let current = chars[index];
        if let Some(active) = quote {
            out.push(current);
            if active == '"' {
                if current == '\\' && index + 1 < chars.len() {
                    out.push(chars[index + 1]);
                    index += 2;
                    continue;
                }
                if current == '"' {
                    quote = None;
                }
            } else if current == '\'' {
                if index + 1 < chars.len() && chars[index + 1] == '\'' {
                    out.push('\'');
                    index += 2;
                    continue;
                }
                quote = None;
            }
            index += 1;
            continue;
        }
        if current == '"' || current == '\'' {
            quote = Some(current);
            out.push(current);
            index += 1;
            continue;
        }
        if current == '#' && (index == 0 || chars[index - 1].is_whitespace()) {
            break;
        }
        out.push(current);
        index += 1;
    }
    out.trim_end().to_string()
}

fn preprocess_yaml_lines(text: &str) -> Result<Vec<YamlLine>, String> {
    let mut lines = Vec::new();
    for (line_index, raw_line) in text.split('\n').enumerate() {
        let raw_line = raw_line.trim_end_matches('\r');
        let stripped = strip_yaml_comment(raw_line);
        if stripped.trim().is_empty() {
            continue;
        }
        let leading = stripped
            .chars()
            .take_while(|c| *c == ' ' || *c == '\t')
            .collect::<String>();
        if leading.contains('\t') {
            return Err(format!(
                "line {}: tabs are not supported for YAML indentation",
                line_index + 1
            ));
        }
        let indent = leading.chars().count();
        let content = stripped[indent..].trim_end().to_string();
        if content.is_empty() {
            continue;
        }
        lines.push(YamlLine {
            number: line_index + 1,
            indent,
            content,
        });
    }
    Ok(lines)
}

fn split_mapping_entry(content: &str) -> Option<(String, String)> {
    let trimmed_start = content.trim_start();
    if trimmed_start.starts_with('{') || trimmed_start.starts_with('[') {
        return None;
    }
    let chars: Vec<char> = content.chars().collect();
    let mut quote: Option<char> = None;
    let mut index = 0;
    while index < chars.len() {
        let current = chars[index];
        if let Some(active) = quote {
            if active == '"' {
                if current == '\\' && index + 1 < chars.len() {
                    index += 2;
                    continue;
                }
                if current == '"' {
                    quote = None;
                }
            } else if current == '\'' {
                if index + 1 < chars.len() && chars[index + 1] == '\'' {
                    index += 2;
                    continue;
                }
                if current == '\'' {
                    quote = None;
                }
            }
            index += 1;
            continue;
        }
        if current == '"' || current == '\'' {
            quote = Some(current);
            index += 1;
            continue;
        }
        if current == ':' {
            let followed_by_boundary = index + 1 >= chars.len()
                || chars[index + 1].is_whitespace()
                || chars[index + 1] == '\0';
            if followed_by_boundary {
                let key: String = chars[..index].iter().collect();
                let rest: String = chars[index + 1..].iter().collect();
                return Some((key.trim().to_string(), rest.trim().to_string()));
            }
        }
        index += 1;
    }
    None
}

struct FlowParser {
    chars: Vec<char>,
    pos: usize,
}

impl FlowParser {
    fn new(text: &str) -> Self {
        Self {
            chars: text.chars().collect(),
            pos: 0,
        }
    }

    fn peek(&self) -> Option<char> {
        self.chars.get(self.pos).copied()
    }

    fn skip_ws(&mut self) {
        while matches!(
            self.peek(),
            Some(' ') | Some('\t') | Some('\r') | Some('\n')
        ) {
            self.pos += 1;
        }
    }

    fn parse_value(&mut self) -> Result<Value, String> {
        self.skip_ws();
        match self.peek() {
            Some('{') => self.parse_object(),
            Some('[') => self.parse_array(),
            Some('"') => self.parse_double_quoted().map(Value::String),
            Some('\'') => self.parse_single_quoted().map(Value::String),
            Some(_) => {
                let raw = self.parse_plain_until(&[',', ']', '}']);
                parse_plain_scalar(&raw)
            }
            None => Err("unexpected end of flow value".to_string()),
        }
    }

    fn parse_object(&mut self) -> Result<Value, String> {
        self.pos += 1; // {
        let mut map = Map::new();
        loop {
            self.skip_ws();
            match self.peek() {
                Some('}') => {
                    self.pos += 1;
                    return Ok(Value::Object(map));
                }
                None => return Err("unterminated flow mapping".to_string()),
                _ => {}
            }
            let key = match self.peek() {
                Some('"') => self.parse_double_quoted()?,
                Some('\'') => self.parse_single_quoted()?,
                _ => {
                    let raw = self.parse_plain_until(&[':', ',', '}', ']']);
                    if raw.trim().is_empty() {
                        return Err("empty flow mapping key".to_string());
                    }
                    raw.trim().to_string()
                }
            };
            self.skip_ws();
            if self.peek() != Some(':') {
                return Err(format!("expected `:` after flow mapping key `{key}`"));
            }
            self.pos += 1;
            let value = self.parse_value()?;
            map.insert(key, value);
            self.skip_ws();
            match self.peek() {
                Some(',') => {
                    self.pos += 1;
                }
                Some('}') => {
                    self.pos += 1;
                    return Ok(Value::Object(map));
                }
                Some(other) => {
                    return Err(format!("unexpected character `{other}` in flow mapping"))
                }
                None => return Err("unterminated flow mapping".to_string()),
            }
        }
    }

    fn parse_array(&mut self) -> Result<Value, String> {
        self.pos += 1; // [
        let mut items = Vec::new();
        loop {
            self.skip_ws();
            match self.peek() {
                Some(']') => {
                    self.pos += 1;
                    return Ok(Value::Array(items));
                }
                None => return Err("unterminated flow sequence".to_string()),
                _ => {}
            }
            items.push(self.parse_value()?);
            self.skip_ws();
            match self.peek() {
                Some(',') => {
                    self.pos += 1;
                }
                Some(']') => {
                    self.pos += 1;
                    return Ok(Value::Array(items));
                }
                Some(other) => {
                    return Err(format!("unexpected character `{other}` in flow sequence"))
                }
                None => return Err("unterminated flow sequence".to_string()),
            }
        }
    }

    fn parse_plain_until(&mut self, delimiters: &[char]) -> String {
        let start = self.pos;
        while let Some(current) = self.peek() {
            if delimiters.contains(&current) {
                break;
            }
            self.pos += 1;
        }
        self.chars[start..self.pos].iter().collect()
    }

    fn parse_double_quoted(&mut self) -> Result<String, String> {
        parse_double_quoted_from(&self.chars, &mut self.pos)
    }

    fn parse_single_quoted(&mut self) -> Result<String, String> {
        parse_single_quoted_from(&self.chars, &mut self.pos)
    }

    fn ensure_end(&mut self) -> Result<(), String> {
        self.skip_ws();
        if self.pos >= self.chars.len() {
            Ok(())
        } else {
            Err(format!(
                "unexpected trailing content `{}`",
                self.chars[self.pos..].iter().collect::<String>()
            ))
        }
    }
}

fn read_hex4(chars: &[char], pos: &mut usize) -> Result<u32, String> {
    if *pos + 4 > chars.len() {
        return Err("incomplete unicode escape".to_string());
    }
    let mut value: u32 = 0;
    for _ in 0..4 {
        let current = chars[*pos];
        *pos += 1;
        let digit = current
            .to_digit(16)
            .ok_or_else(|| format!("invalid hex digit `{current}` in unicode escape"))?;
        value = value * 16 + digit;
    }
    Ok(value)
}

fn parse_double_quoted_from(chars: &[char], pos: &mut usize) -> Result<String, String> {
    if chars.get(*pos) != Some(&'"') {
        return Err("expected a double-quoted string".to_string());
    }
    *pos += 1;
    let mut out = String::new();
    while *pos < chars.len() {
        let current = chars[*pos];
        *pos += 1;
        match current {
            '"' => return Ok(out),
            '\\' => {
                if *pos >= chars.len() {
                    return Err("unterminated escape in double-quoted string".to_string());
                }
                let escaped = chars[*pos];
                *pos += 1;
                match escaped {
                    '"' => out.push('"'),
                    '\\' => out.push('\\'),
                    '/' => out.push('/'),
                    'n' => out.push('\n'),
                    'r' => out.push('\r'),
                    't' => out.push('\t'),
                    'b' => out.push('\u{0008}'),
                    'f' => out.push('\u{000C}'),
                    '0' => out.push('\0'),
                    'u' => {
                        let code = read_hex4(chars, pos)?;
                        if (0xD800..=0xDBFF).contains(&code) {
                            if *pos + 1 < chars.len()
                                && chars[*pos] == '\\'
                                && chars[*pos + 1] == 'u'
                            {
                                *pos += 2;
                                let low = read_hex4(chars, pos)?;
                                if !(0xDC00..=0xDFFF).contains(&low) {
                                    return Err(
                                        "invalid low surrogate in unicode escape".to_string()
                                    );
                                }
                                let combined = 0x10000 + ((code - 0xD800) << 10) + (low - 0xDC00);
                                out.push(
                                    char::from_u32(combined)
                                        .ok_or_else(|| "invalid unicode scalar".to_string())?,
                                );
                            } else {
                                return Err("missing low surrogate in unicode escape".to_string());
                            }
                        } else {
                            out.push(
                                char::from_u32(code)
                                    .ok_or_else(|| "invalid unicode escape".to_string())?,
                            );
                        }
                    }
                    other => return Err(format!("invalid escape `\\{other}`")),
                }
            }
            other if (other as u32) < 0x20 => {
                return Err("control character in double-quoted string".to_string())
            }
            other => out.push(other),
        }
    }
    Err("unterminated double-quoted string".to_string())
}

fn parse_single_quoted_from(chars: &[char], pos: &mut usize) -> Result<String, String> {
    if chars.get(*pos) != Some(&'\'') {
        return Err("expected a single-quoted string".to_string());
    }
    *pos += 1;
    let mut out = String::new();
    while *pos < chars.len() {
        let current = chars[*pos];
        *pos += 1;
        if current == '\'' {
            if chars.get(*pos) == Some(&'\'') {
                out.push('\'');
                *pos += 1;
                continue;
            }
            return Ok(out);
        }
        out.push(current);
    }
    Err("unterminated single-quoted string".to_string())
}

fn looks_like_number(text: &str) -> bool {
    if text.is_empty() {
        return false;
    }
    let mut has_digit = false;
    for c in text.chars() {
        if c.is_ascii_digit() {
            has_digit = true;
        } else if !matches!(c, '+' | '-' | '.' | 'e' | 'E') {
            return false;
        }
    }
    has_digit
}

fn parse_plain_scalar(raw: &str) -> Result<Value, String> {
    let text = raw.trim();
    if text.is_empty() {
        return Ok(Value::Null);
    }
    match text {
        "~" | "null" | "Null" | "NULL" => return Ok(Value::Null),
        "true" | "True" | "TRUE" => return Ok(Value::Bool(true)),
        "false" | "False" | "FALSE" => return Ok(Value::Bool(false)),
        _ => {}
    }
    if looks_like_number(text) {
        if let Ok(integer) = text.parse::<i64>() {
            return Ok(json!(integer));
        }
        if let Ok(integer) = text.parse::<u64>() {
            return Ok(json!(integer));
        }
        if let Ok(float) = text.parse::<f64>() {
            if float.is_finite() {
                if let Some(number) = serde_json::Number::from_f64(float) {
                    return Ok(Value::Number(number));
                }
            }
        }
    }
    Ok(Value::String(text.to_string()))
}

fn parse_key_token(token: &str) -> Result<String, String> {
    let trimmed = token.trim();
    if trimmed.is_empty() {
        return Err("empty mapping key".to_string());
    }
    if trimmed.starts_with('"') {
        let chars: Vec<char> = trimmed.chars().collect();
        let mut pos = 0;
        let key = parse_double_quoted_from(&chars, &mut pos)?;
        if chars[pos..].iter().any(|c| !c.is_whitespace()) {
            return Err("unexpected trailing content after quoted key".to_string());
        }
        return Ok(key);
    }
    if trimmed.starts_with('\'') {
        let chars: Vec<char> = trimmed.chars().collect();
        let mut pos = 0;
        let key = parse_single_quoted_from(&chars, &mut pos)?;
        if chars[pos..].iter().any(|c| !c.is_whitespace()) {
            return Err("unexpected trailing content after quoted key".to_string());
        }
        return Ok(key);
    }
    Ok(trimmed.to_string())
}

fn parse_yaml_inline_value(rest: &str) -> Result<Value, String> {
    let trimmed = rest.trim();
    if trimmed.is_empty() {
        return Ok(Value::Null);
    }
    if trimmed.starts_with('{') || trimmed.starts_with('[') {
        let mut parser = FlowParser::new(trimmed);
        let value = parser.parse_value()?;
        parser.ensure_end()?;
        return Ok(value);
    }
    if trimmed.starts_with('"') {
        let chars: Vec<char> = trimmed.chars().collect();
        let mut pos = 0;
        let value = parse_double_quoted_from(&chars, &mut pos)?;
        if chars[pos..].iter().any(|c| !c.is_whitespace()) {
            return Err("unexpected trailing content after quoted string".to_string());
        }
        return Ok(Value::String(value));
    }
    if trimmed.starts_with('\'') {
        let chars: Vec<char> = trimmed.chars().collect();
        let mut pos = 0;
        let value = parse_single_quoted_from(&chars, &mut pos)?;
        if chars[pos..].iter().any(|c| !c.is_whitespace()) {
            return Err("unexpected trailing content after quoted string".to_string());
        }
        return Ok(Value::String(value));
    }
    parse_plain_scalar(trimmed)
}

fn parse_yaml_block(lines: &[YamlLine], index: &mut usize, indent: usize) -> Result<Value, String> {
    let Some(first) = lines.get(*index) else {
        return Ok(Value::Null);
    };
    if first.indent < indent {
        return Ok(Value::Null);
    }
    if first.content == "-" || first.content.starts_with("- ") {
        return parse_yaml_sequence(lines, index, indent);
    }
    let mut map = Map::new();
    while *index < lines.len() {
        let line = &lines[*index];
        if line.indent < indent {
            break;
        }
        if line.indent > indent {
            return Err(format!("line {}: unexpected indentation", line.number));
        }
        if line.content == "-" || line.content.starts_with("- ") {
            break;
        }
        let Some((key_token, rest)) = split_mapping_entry(&line.content) else {
            return Err(format!(
                "line {}: expected a `key: value` mapping entry",
                line.number
            ));
        };
        let key = parse_key_token(&key_token)
            .map_err(|error| format!("line {}: {error}", line.number))?;
        let rest = rest.trim().to_string();
        let line_number = line.number;
        *index += 1;
        let value = if rest.is_empty() {
            if *index < lines.len() && lines[*index].indent > indent {
                let child_indent = lines[*index].indent;
                parse_yaml_block(lines, index, child_indent)?
            } else {
                Value::Null
            }
        } else {
            let parsed = parse_yaml_inline_value(&rest)
                .map_err(|error| format!("line {line_number}: {error}"))?;
            if *index < lines.len() && lines[*index].indent > indent {
                return Err(format!(
                    "line {}: unexpected indentation",
                    lines[*index].number
                ));
            }
            parsed
        };
        if map.insert(key.clone(), value).is_some() {
            return Err(format!("line {line_number}: duplicate key `{key}`"));
        }
    }
    Ok(Value::Object(map))
}

fn parse_yaml_sequence(
    lines: &[YamlLine],
    index: &mut usize,
    indent: usize,
) -> Result<Value, String> {
    let mut items = Vec::new();
    while *index < lines.len() {
        let line = &lines[*index];
        if line.indent < indent {
            break;
        }
        if line.indent > indent {
            return Err(format!("line {}: unexpected indentation", line.number));
        }
        if !(line.content == "-" || line.content.starts_with("- ")) {
            break;
        }
        let rest = line.content[1..].trim().to_string();
        let line_number = line.number;
        *index += 1;
        if rest.is_empty() {
            if *index < lines.len() && lines[*index].indent > indent {
                let child_indent = lines[*index].indent;
                items.push(parse_yaml_block(lines, index, child_indent)?);
            } else {
                items.push(Value::Null);
            }
            continue;
        }
        if let Some((key_token, value_text)) = split_mapping_entry(&rest) {
            let key = parse_key_token(&key_token)
                .map_err(|error| format!("line {line_number}: {error}"))?;
            let mut item_map = Map::new();
            let value_text = value_text.trim().to_string();
            let value = if value_text.is_empty() {
                if *index < lines.len() && lines[*index].indent > indent {
                    let child_indent = lines[*index].indent;
                    parse_yaml_block(lines, index, child_indent)?
                } else {
                    Value::Null
                }
            } else {
                parse_yaml_inline_value(&value_text)
                    .map_err(|error| format!("line {line_number}: {error}"))?
            };
            item_map.insert(key, value);
            if *index < lines.len() && lines[*index].indent > indent {
                let child_indent = lines[*index].indent;
                let extra = parse_yaml_block(lines, index, child_indent)?;
                if let Value::Object(extra_map) = extra {
                    for (k, v) in extra_map {
                        item_map.insert(k, v);
                    }
                } else {
                    return Err(format!(
                        "line {}: sequence item mapping continuation must be a mapping",
                        lines[*index].number
                    ));
                }
            }
            items.push(Value::Object(item_map));
            continue;
        }
        let parsed = parse_yaml_inline_value(&rest)
            .map_err(|error| format!("line {line_number}: {error}"))?;
        if *index < lines.len() && lines[*index].indent > indent {
            return Err(format!(
                "line {}: unexpected indentation",
                lines[*index].number
            ));
        }
        items.push(parsed);
    }
    Ok(Value::Array(items))
}

fn parse_yaml_document(text: &str) -> Result<Value, String> {
    let lines = preprocess_yaml_lines(text)?;
    if lines.is_empty() {
        return Ok(Value::Null);
    }
    let mut index = 0;
    let base_indent = lines[0].indent;
    let value = parse_yaml_block(&lines, &mut index, base_indent)?;
    if index < lines.len() {
        return Err(format!(
            "line {}: unexpected content after document root",
            lines[index].number
        ));
    }
    Ok(value)
}

// -----------------------------------------------
// Frontmatter parse / serialize
// -----------------------------------------------

#[derive(Debug, Clone)]
pub(crate) struct SavedWorkflowParseError {
    pub reason: &'static str,
    pub detail: String,
}

impl SavedWorkflowParseError {
    pub(crate) fn message(&self) -> String {
        format!("{}: {}", self.reason, self.detail)
    }
}

#[derive(Debug, Clone)]
pub(crate) struct SavedWorkflowParsed {
    pub meta: Value,
    pub script: String,
    pub body_line_offset: usize,
}

fn yaml_key(key: &str) -> String {
    if !key.is_empty()
        && key
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '-'))
    {
        key.to_string()
    } else {
        serde_json::to_string(key).unwrap_or_else(|_| "\"\"".to_string())
    }
}

fn yaml_quote(value: &str) -> String {
    serde_json::to_string(value).unwrap_or_else(|_| "\"\"".to_string())
}

pub(crate) fn validate_args_declaration(args: &Value) -> Result<Map<String, Value>, String> {
    let Some(object) = args.as_object() else {
        return Err("args: Expected an object".to_string());
    };
    let mut normalized = Map::new();
    for (key, declaration) in object {
        let Some(decl_obj) = declaration.as_object() else {
            return Err(format!("args.{key}: Expected an object"));
        };
        for field in decl_obj.keys() {
            if !matches!(
                field.as_str(),
                "type" | "description" | "required" | "default"
            ) {
                return Err(format!("args.{key}.{field}: Unrecognized key"));
            }
        }
        let arg_type = match decl_obj.get("type") {
            Some(Value::String(value))
                if matches!(value.as_str(), "string" | "number" | "boolean" | "json") =>
            {
                value.clone()
            }
            Some(Value::String(_)) => {
                return Err(format!(
                    "args.{key}.type: Invalid enum value (expected string, number, boolean or json)"
                ))
            }
            Some(_) => return Err(format!("args.{key}.type: Expected string")),
            None => return Err(format!("args.{key}.type: Required")),
        };
        let mut normalized_decl = Map::new();
        normalized_decl.insert("type".to_string(), Value::String(arg_type));
        if let Some(description) = decl_obj.get("description") {
            match description {
                Value::String(text) => {
                    normalized_decl.insert("description".to_string(), Value::String(text.clone()));
                }
                _ => return Err(format!("args.{key}.description: Expected string")),
            }
        }
        if let Some(required) = decl_obj.get("required") {
            match required {
                Value::Bool(flag) => {
                    normalized_decl.insert("required".to_string(), Value::Bool(*flag));
                }
                _ => return Err(format!("args.{key}.required: Expected boolean")),
            }
        }
        if let Some(default) = decl_obj.get("default") {
            normalized_decl.insert("default".to_string(), default.clone());
        }
        normalized.insert(key.clone(), Value::Object(normalized_decl));
    }
    Ok(normalized)
}

pub(crate) fn validate_saved_workflow_meta(meta: &Value) -> Result<Value, String> {
    let Some(object) = meta.as_object() else {
        return Err("(root): Expected an object".to_string());
    };
    for key in object.keys() {
        if !matches!(key.as_str(), "description" | "whenToUse" | "args") {
            return Err(format!("{key}: Unrecognized key"));
        }
    }
    let description = match object.get("description") {
        Some(Value::String(text)) if !text.is_empty() => text.clone(),
        Some(Value::String(_)) => {
            return Err("description: String must contain at least 1 character(s)".to_string())
        }
        Some(_) => return Err("description: Expected string".to_string()),
        None => return Err("description: Required".to_string()),
    };
    let when_to_use = match object.get("whenToUse") {
        None => None,
        Some(Value::String(text)) if !text.is_empty() => Some(text.clone()),
        Some(Value::String(_)) => {
            return Err("whenToUse: String must contain at least 1 character(s)".to_string())
        }
        Some(_) => return Err("whenToUse: Expected string".to_string()),
    };
    let args = match object.get("args") {
        None => None,
        Some(value) => Some(validate_args_declaration(value)?),
    };
    let mut normalized = Map::new();
    normalized.insert("description".to_string(), Value::String(description));
    if let Some(when) = when_to_use {
        normalized.insert("whenToUse".to_string(), Value::String(when));
    }
    if let Some(args_map) = args {
        normalized.insert("args".to_string(), Value::Object(args_map));
    }
    Ok(Value::Object(normalized))
}

pub(crate) fn serialize_saved_workflow(meta: &Value, script: &str) -> String {
    let mut out = String::new();
    out.push_str(SAVED_WORKFLOW_SENTINEL);
    out.push('\n');
    let description = meta
        .get("description")
        .and_then(Value::as_str)
        .unwrap_or_default();
    out.push_str(&format!("description: {}\n", yaml_quote(description)));
    if let Some(when_to_use) = meta.get("whenToUse").and_then(Value::as_str) {
        out.push_str(&format!("whenToUse: {}\n", yaml_quote(when_to_use)));
    }
    if let Some(args) = meta.get("args").and_then(Value::as_object) {
        if args.is_empty() {
            out.push_str("args: {}\n");
        } else {
            out.push_str("args:\n");
            for (key, declaration) in args {
                out.push_str(&format!("  {}:\n", yaml_key(key)));
                if let Some(arg_type) = declaration.get("type").and_then(Value::as_str) {
                    out.push_str(&format!("    type: {}\n", yaml_key(arg_type)));
                }
                if let Some(description) = declaration.get("description").and_then(Value::as_str) {
                    out.push_str(&format!("    description: {}\n", yaml_quote(description)));
                }
                if let Some(required) = declaration.get("required").and_then(Value::as_bool) {
                    out.push_str(&format!(
                        "    required: {}\n",
                        if required { "true" } else { "false" }
                    ));
                }
                if let Some(default) = declaration.get("default") {
                    let serialized =
                        serde_json::to_string(default).unwrap_or_else(|_| "null".to_string());
                    out.push_str(&format!("    default: {}\n", serialized));
                }
            }
        }
    }
    out.push_str("*/\n");
    out.push_str(script);
    out
}

pub(crate) fn parse_saved_workflow(
    source: &str,
) -> Result<SavedWorkflowParsed, SavedWorkflowParseError> {
    let lines: Vec<&str> = source.split('\n').collect();
    let mut start = 0;
    while start < lines.len() && lines[start].trim().is_empty() {
        start += 1;
    }
    if start >= lines.len() || lines[start].trim() != SAVED_WORKFLOW_SENTINEL {
        return Err(SavedWorkflowParseError {
            reason: "missing_frontmatter",
            detail: format!(
                "file does not start with the `{SAVED_WORKFLOW_SENTINEL}` metadata block"
            ),
        });
    }
    let mut end = start + 1;
    while end < lines.len() && lines[end].trim() != "*/" {
        end += 1;
    }
    if end >= lines.len() {
        return Err(SavedWorkflowParseError {
            reason: "unterminated_frontmatter",
            detail: "metadata block is never closed with `*/`".to_string(),
        });
    }
    let body_text = lines[start + 1..end].join("\n");
    let script = lines[end + 1..].join("\n");
    let document = parse_yaml_document(&body_text).map_err(|error| SavedWorkflowParseError {
        reason: "invalid_yaml",
        detail: error,
    })?;
    let meta =
        validate_saved_workflow_meta(&document).map_err(|error| SavedWorkflowParseError {
            reason: "invalid_metadata",
            detail: error,
        })?;
    Ok(SavedWorkflowParsed {
        meta,
        script,
        body_line_offset: end + 1,
    })
}

// -----------------------------------------------
// Argument declaration validation / resolution
// -----------------------------------------------

fn describe_js_value(value: &Value) -> String {
    match value {
        Value::Null => "null".to_string(),
        Value::Bool(_) => "a boolean".to_string(),
        Value::Number(_) => "a number".to_string(),
        Value::String(_) => "a string".to_string(),
        Value::Array(_) => "an array".to_string(),
        Value::Object(_) => "a object".to_string(),
    }
}

fn arg_type_mismatch(key: &str, declaration: &Value, value: &Value, what: &str) -> Option<String> {
    let arg_type = declaration
        .get("type")
        .and_then(Value::as_str)
        .unwrap_or("");
    let matches = match arg_type {
        "string" => value.is_string(),
        "number" => value.as_f64().is_some_and(f64::is_finite),
        "boolean" => value.is_boolean(),
        "json" => true,
        _ => false,
    };
    if matches {
        return None;
    }
    let expected = match arg_type {
        "string" => "a string",
        "number" => "a finite number",
        "boolean" => "a boolean",
        "json" => "anything",
        _ => "a valid value",
    };
    Some(format!(
        "argument '{key}': expected {expected}, got {} ({what})",
        describe_js_value(value)
    ))
}

pub(crate) fn validate_saved_workflow_args(
    declaration: Option<&Value>,
    provided: Option<&Value>,
) -> Result<Value, Vec<String>> {
    let empty = Map::new();
    let declared = declaration.and_then(Value::as_object).unwrap_or(&empty);
    let mut given = Map::new();
    if let Some(value) = provided {
        if let Some(object) = value.as_object() {
            given = object.clone();
        } else if !value.is_null() {
            return Err(vec!["arguments must be an object".to_string()]);
        }
    }
    let mut errors = Vec::new();
    let declared_names: Vec<String> = declared.keys().cloned().collect();
    for key in given.keys() {
        if declared.contains_key(key) {
            continue;
        }
        if declared_names.is_empty() {
            errors.push(format!(
                "unknown argument '{key}': this workflow declares no arguments"
            ));
        } else {
            errors.push(format!(
                "unknown argument '{key}' (declared: {})",
                declared_names.join(", ")
            ));
        }
    }
    let mut args = Map::new();
    for (key, spec) in declared {
        match given.get(key) {
            None => {
                if let Some(default) = spec.get("default") {
                    match arg_type_mismatch(key, spec, default, "default value") {
                        None => {
                            args.insert(key.clone(), default.clone());
                        }
                        Some(error) => errors.push(error),
                    }
                    continue;
                }
                if spec.get("required").and_then(Value::as_bool) == Some(true) {
                    errors.push(format!("missing required argument '{key}'"));
                }
            }
            Some(supplied) => match arg_type_mismatch(key, spec, supplied, "value") {
                None => {
                    args.insert(key.clone(), supplied.clone());
                }
                Some(error) => errors.push(error),
            },
        }
    }
    if errors.is_empty() {
        Ok(Value::Object(args))
    } else {
        Err(errors)
    }
}

// -----------------------------------------------
// Store: resolve / list / save
// -----------------------------------------------

#[derive(Debug, Clone)]
pub(crate) struct ResolvedSavedWorkflow {
    pub name: String,
    pub path: PathBuf,
    pub scope: &'static str,
    pub meta: Value,
    pub script: String,
    pub body_line_offset: usize,
}

#[derive(Debug, Clone)]
pub(crate) enum ResolveSavedWorkflowError {
    InvalidName { detail: String },
    NotFound,
    ParseError { path: PathBuf, detail: String },
    ReadError { path: PathBuf, detail: String },
}

pub(crate) fn resolve_saved_workflow(
    context: &ToolContext,
    name: &str,
    scope: Option<&str>,
) -> Result<ResolvedSavedWorkflow, ResolveSavedWorkflowError> {
    if !is_valid_saved_workflow_name(name) {
        return Err(ResolveSavedWorkflowError::InvalidName {
            detail: format!(
                "workflow names may only contain letters, digits, '.', '-' and '_', and must be 1-{SAVED_WORKFLOW_MAX_NAME_CHARS} characters"
            ),
        });
    }
    let roots = saved_workflow_roots(context);
    for (root_scope, root_dir) in roots {
        if let Some(requested) = scope {
            if requested != root_scope {
                continue;
            }
        }
        let path = saved_workflow_path(&root_dir, name);
        let source = match fs::read_to_string(&path) {
            Ok(source) => source,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(error)
                if error.kind() == std::io::ErrorKind::NotADirectory
                    || error.raw_os_error() == Some(20) =>
            {
                continue;
            }
            Err(error) => {
                return Err(ResolveSavedWorkflowError::ReadError {
                    path,
                    detail: error.to_string(),
                })
            }
        };
        let parsed = parse_saved_workflow(&source).map_err(|error| {
            ResolveSavedWorkflowError::ParseError {
                path: path.clone(),
                detail: error.message(),
            }
        })?;
        return Ok(ResolvedSavedWorkflow {
            name: name.to_string(),
            path,
            scope: root_scope,
            meta: parsed.meta,
            script: parsed.script,
            body_line_offset: parsed.body_line_offset,
        });
    }
    Err(ResolveSavedWorkflowError::NotFound)
}

pub(crate) fn list_saved_workflows(context: &ToolContext) -> (Vec<Value>, Vec<Value>) {
    let mut entries = Vec::new();
    let mut invalid = Vec::new();
    let mut claimed: BTreeMap<String, ()> = BTreeMap::new();
    for (scope, root_dir) in saved_workflow_roots(context) {
        let read_dir = match fs::read_dir(&root_dir) {
            Ok(read_dir) => read_dir,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(error)
                if error.kind() == std::io::ErrorKind::NotADirectory
                    || error.raw_os_error() == Some(20) =>
            {
                continue;
            }
            Err(error) => {
                invalid.push(json!({
                    "path": root_dir.to_string_lossy().to_string(),
                    "reason": error.to_string()
                }));
                continue;
            }
        };
        let mut file_names: Vec<String> = read_dir
            .filter_map(|entry| entry.ok())
            .map(|entry| entry.file_name().to_string_lossy().to_string())
            .collect();
        file_names.sort();
        for file_name in file_names {
            let Some(name) = file_name.strip_suffix(SAVED_WORKFLOW_FILE_EXTENSION) else {
                continue;
            };
            let name = name.to_string();
            let path = root_dir.join(&file_name);
            let path_string = path.to_string_lossy().to_string();
            if !is_valid_saved_workflow_name(&name) {
                invalid.push(json!({
                    "path": path_string,
                    "reason": "file name is not a usable workflow name"
                }));
                continue;
            }
            if claimed.contains_key(&name) {
                continue;
            }
            let source = match fs::read_to_string(&path) {
                Ok(source) => source,
                Err(error) => {
                    invalid.push(json!({
                        "path": path_string,
                        "reason": error.to_string()
                    }));
                    continue;
                }
            };
            let parsed = match parse_saved_workflow(&source) {
                Ok(parsed) => parsed,
                Err(error) => {
                    invalid.push(json!({
                        "path": path_string,
                        "reason": error.message()
                    }));
                    continue;
                }
            };
            claimed.insert(name.clone(), ());
            let mut entry = Map::new();
            entry.insert("name".to_string(), Value::String(name));
            if let Some(description) = parsed.meta.get("description") {
                entry.insert("description".to_string(), description.clone());
            }
            if let Some(when_to_use) = parsed.meta.get("whenToUse") {
                entry.insert("whenToUse".to_string(), when_to_use.clone());
            }
            if let Some(args) = parsed.meta.get("args") {
                entry.insert("args".to_string(), args.clone());
            }
            entry.insert("scope".to_string(), Value::String(scope.to_string()));
            entry.insert("path".to_string(), Value::String(path_string));
            entries.push(Value::Object(entry));
        }
    }
    (entries, invalid)
}

// -----------------------------------------------
// Shared script file reader
// -----------------------------------------------

#[derive(Debug, Clone)]
pub(crate) struct WorkflowScriptFile {
    pub path: PathBuf,
    pub described: String,
    pub source: String,
    pub script: String,
    pub meta: Option<Value>,
    pub body_line_offset: usize,
}

fn starts_with_saved_sentinel(source: &str) -> bool {
    for line in source.split('\n') {
        if line.trim().is_empty() {
            continue;
        }
        return line.trim() == SAVED_WORKFLOW_SENTINEL;
    }
    false
}

pub(crate) fn read_workflow_script_file(
    context: &ToolContext,
    input_path: &str,
    parse_frontmatter: bool,
) -> Result<WorkflowScriptFile, String> {
    let cwd_string = context.working_directory.to_string_lossy().to_string();
    let workspace_string = context.workspace_root.to_string_lossy().to_string();
    let absolute = resolve_workspace_path(input_path, &cwd_string, &workspace_string, "read")
        .map_err(|error| error.message)?;
    let described = describe_workflow_script_path(&absolute, &context.working_directory);
    let source = match fs::read_to_string(&absolute) {
        Ok(source) => source,
        Err(error) => {
            return Err(format!(
                "The workflow script file {described} could not be read: {error}. Pass `path` for a file that exists, or submit the script inline."
            ))
        }
    };
    if !parse_frontmatter || !starts_with_saved_sentinel(&source) {
        return Ok(WorkflowScriptFile {
            path: absolute,
            described,
            source: source.clone(),
            script: source,
            meta: None,
            body_line_offset: 0,
        });
    }
    let parsed = parse_saved_workflow(&source).map_err(|error| {
        format!(
            "The workflow script file {described} starts with a `{SAVED_WORKFLOW_SENTINEL}` metadata block that could not be read ({}): {}. Fix the block in that file, or remove it and pass the script alone.",
            error.reason, error.detail
        )
    })?;
    Ok(WorkflowScriptFile {
        path: absolute,
        described,
        source,
        script: parsed.script,
        meta: Some(parsed.meta),
        body_line_offset: parsed.body_line_offset,
    })
}

// -----------------------------------------------
// Tool input parsing
// -----------------------------------------------

fn parse_save_workflow_input(input: &Value) -> Result<Value, String> {
    check_allowed_fields(
        input,
        &[
            "name",
            "description",
            "whenToUse",
            "args",
            "script",
            "script_path",
            "scope",
            "run_id",
            "path",
            "overwrite",
            "shadowing",
        ],
    )?;
    let object = input.as_object().expect("checked object");
    let name = match object.get("name") {
        Some(Value::String(value)) if !value.is_empty() => value.clone(),
        Some(Value::String(_)) => return Err("`name` must not be empty".to_string()),
        Some(_) => return Err("`name` must be a string".to_string()),
        None => return Err("`name` is required".to_string()),
    };
    let description = match object.get("description") {
        Some(Value::String(value)) if !value.is_empty() => value.clone(),
        Some(Value::String(_)) => return Err("`description` must not be empty".to_string()),
        Some(_) => return Err("`description` must be a string".to_string()),
        None => return Err("`description` is required".to_string()),
    };
    let when_to_use = match object.get("whenToUse") {
        None | Some(Value::Null) => None,
        Some(Value::String(value)) if !value.is_empty() => Some(value.clone()),
        Some(Value::String(_)) => return Err("`whenToUse` must not be empty".to_string()),
        Some(_) => return Err("`whenToUse` must be a string".to_string()),
    };
    let args = match object.get("args") {
        None | Some(Value::Null) => None,
        Some(value) => {
            let normalized = validate_args_declaration(value)
                .map_err(|error| format!("Invalid args declaration: {error}"))?;
            Some(Value::Object(normalized))
        }
    };
    let script = match object.get("script") {
        None | Some(Value::Null) => None,
        Some(Value::String(value)) => Some(value.clone()),
        Some(_) => return Err("`script` must be a string".to_string()),
    };
    let script_path = match object.get("script_path") {
        None | Some(Value::Null) => None,
        Some(Value::String(value)) if !value.is_empty() => Some(value.clone()),
        Some(Value::String(_)) => return Err("`script_path` must not be empty".to_string()),
        Some(_) => return Err("`script_path` must be a string".to_string()),
    };
    let scope = match object.get("scope") {
        Some(Value::String(value)) if value == "project" || value == "global" => value.clone(),
        Some(Value::String(_)) => {
            return Err("`scope` must be either \"project\" or \"global\"".to_string())
        }
        Some(_) => return Err("`scope` must be a string".to_string()),
        None => return Err("`scope` is required".to_string()),
    };
    let run_id = match object.get("run_id") {
        None | Some(Value::Null) => None,
        Some(Value::String(value)) if !value.is_empty() => Some(value.clone()),
        Some(Value::String(_)) => return Err("`run_id` must not be empty".to_string()),
        Some(_) => return Err("`run_id` must be a string".to_string()),
    };
    Ok(json!({
        "name": name,
        "description": description,
        "whenToUse": when_to_use,
        "args": args,
        "script": script,
        "script_path": script_path,
        "scope": scope,
        "run_id": run_id
    }))
}

fn save_workflow_meta(parsed: &Value) -> Value {
    let mut meta = Map::new();
    if let Some(description) = parsed.get("description").and_then(Value::as_str) {
        meta.insert(
            "description".to_string(),
            Value::String(description.to_string()),
        );
    }
    if let Some(when_to_use) = parsed.get("whenToUse").and_then(Value::as_str) {
        meta.insert(
            "whenToUse".to_string(),
            Value::String(when_to_use.to_string()),
        );
    }
    if let Some(args) = parsed.get("args").filter(|value| value.is_object()) {
        meta.insert("args".to_string(), args.clone());
    }
    Value::Object(meta)
}

fn validate_save_workflow_semantics(input: &Value) -> Result<(), String> {
    let parsed = match parse_save_workflow_input(input) {
        Ok(parsed) => parsed,
        Err(_) => return Ok(()),
    };
    let name = parsed.get("name").and_then(Value::as_str).unwrap_or("");
    if !is_valid_saved_workflow_name(name) {
        return Err(format!(
            "'{name}' is not a usable workflow name: names may only contain letters, digits, '.', '-' and '_', and must be 1-{SAVED_WORKFLOW_MAX_NAME_CHARS} characters."
        ));
    }
    let has_script = parsed.get("script").is_some_and(Value::is_string);
    let has_script_path = parsed.get("script_path").is_some_and(Value::is_string);
    if has_script == has_script_path {
        return Err(SAVE_WORKFLOW_SOURCE_ERROR.to_string());
    }
    if let Some(script) = parsed.get("script").and_then(Value::as_str) {
        if script.trim_start().starts_with(SAVED_WORKFLOW_SENTINEL) {
            return Err(SAVE_WORKFLOW_SENTINEL_IN_SCRIPT_ERROR.to_string());
        }
    }
    Ok(())
}

pub struct SaveWorkflowHandler;

#[async_trait]
impl ToolHandler for SaveWorkflowHandler {
    async fn handle(&self, input: Value, context: &ToolContext) -> Result<Value, ToolError> {
        let parsed = parse_save_workflow_input(&input)
            .map_err(|message| handler_failure(SAVE_WORKFLOW_FAILURE_CODE, message))?;
        let name = parsed
            .get("name")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        if !is_valid_saved_workflow_name(&name) {
            return Err(handler_failure(
                SAVE_WORKFLOW_FAILURE_CODE,
                format!(
                    "'{name}' is not a usable workflow name: names may only contain letters, digits, '.', '-' and '_', and must be 1-{SAVED_WORKFLOW_MAX_NAME_CHARS} characters."
                ),
            ));
        }
        let has_script = parsed.get("script").is_some_and(Value::is_string);
        let has_script_path = parsed.get("script_path").is_some_and(Value::is_string);
        if has_script == has_script_path {
            return Err(handler_failure(
                SAVE_WORKFLOW_FAILURE_CODE,
                SAVE_WORKFLOW_SOURCE_ERROR,
            ));
        }
        if let Some(script) = parsed.get("script").and_then(Value::as_str) {
            if script.trim_start().starts_with(SAVED_WORKFLOW_SENTINEL) {
                return Err(handler_failure(
                    SAVE_WORKFLOW_FAILURE_CODE,
                    SAVE_WORKFLOW_SENTINEL_IN_SCRIPT_ERROR,
                ));
            }
        }
        let script = if let Some(inline) = parsed.get("script").and_then(Value::as_str) {
            inline.to_string()
        } else {
            let script_path = parsed
                .get("script_path")
                .and_then(Value::as_str)
                .ok_or_else(|| {
                    handler_failure(SAVE_WORKFLOW_FAILURE_CODE, SAVE_WORKFLOW_SOURCE_ERROR)
                })?;
            read_workflow_script_file(context, script_path, true)
                .map_err(|message| handler_failure(SAVE_WORKFLOW_FAILURE_CODE, message))?
                .script
        };
        if script.trim().is_empty() {
            return Err(handler_failure(
                SAVE_WORKFLOW_FAILURE_CODE,
                "The workflow script has errors:\nThe script body is empty.",
            ));
        }
        let scope = parsed
            .get("scope")
            .and_then(Value::as_str)
            .unwrap_or("project")
            .to_string();
        let (root_dir, guard_base) = if scope == "global" {
            let home = context.resolved_home_directory().ok_or_else(|| {
                configuration_error("Cannot resolve the home directory for global saved workflows.")
            })?;
            (
                normalize_lexical(&home.join(SAVED_WORKFLOW_GLOBAL_DIR)),
                normalize_lexical(&home),
            )
        } else {
            (
                normalize_lexical(&context.working_directory.join(SAVED_WORKFLOW_PROJECT_DIR)),
                normalize_lexical(&context.working_directory),
            )
        };
        let target = saved_workflow_path(&root_dir, &name);
        let target_string = target.to_string_lossy().to_string();
        if is_protected_write_path(
            &target_string,
            Some(&context.working_directory),
            &context.protected_write_paths,
        ) {
            return Err(ToolError::Core(
                CoreError::new(
                    CoreErrorType::PermissionDenied,
                    format!("Write to protected path is denied: {target_string}"),
                )
                .code("rule.protectedPath")
                .recoverable(false)
                .retryable(false),
            ));
        }
        assert_no_symlink_between(&guard_base, &target).map_err(ToolError::Core)?;
        fs::create_dir_all(&root_dir).map_err(|error| {
            ToolError::Core(CoreError::tool_execution(format!(
                "Failed to create saved workflow directory {}: {error}",
                root_dir.display()
            )))
        })?;
        assert_no_symlink_between(&guard_base, &target).map_err(ToolError::Core)?;
        let overwritten = fs::metadata(&target)
            .map(|metadata| metadata.is_file())
            .unwrap_or(false);
        let meta = save_workflow_meta(&parsed);
        let serialized = serialize_saved_workflow(&meta, &script);
        write_text_file_checked(&target, &serialized, &context.working_directory, false)?;
        let response = if overwritten {
            if scope == "global" {
                format!("Replaced the saved global workflow '{name}' at {target_string}.")
            } else {
                format!("Replaced the saved workflow '{name}' at {target_string}.")
            }
        } else if scope == "global" {
            format!("Saved global workflow '{name}' to {target_string}.")
        } else {
            format!("Saved the workflow '{name}' to {target_string}.")
        };
        let response =
            format!("{response} Run it with CreateWorkflow using `saved: {{ name: \"{name}\" }}`.");
        Ok(json!({
            "diagnostics": [],
            "ok": true,
            "response": response,
            "name": name,
            "scope": scope,
            "path": target_string,
            "overwritten": overwritten
        }))
    }
}

pub fn format_save_workflow_model_content(output: &Value) -> String {
    match output.get("response").and_then(Value::as_str) {
        Some(response)
            if output.get("ok").is_some_and(Value::is_boolean)
                && output.get("diagnostics").is_some_and(Value::is_array)
                && output.get("name").and_then(Value::as_str).is_some()
                && output.get("scope").and_then(Value::as_str).is_some()
                && output.get("path").and_then(Value::as_str).is_some() =>
        {
            response.to_string()
        }
        _ => "SaveWorkflow returned an invalid result.".to_string(),
    }
}

fn strict_field_schema(properties: Value, required: &[&str]) -> Value {
    let mut object = Map::new();
    object.insert("type".to_string(), Value::String("object".to_string()));
    object.insert("properties".to_string(), properties);
    object.insert(
        "required".to_string(),
        Value::Array(
            required
                .iter()
                .map(|name| Value::String((*name).to_string()))
                .collect(),
        ),
    );
    object.insert("additionalProperties".to_string(), Value::Bool(false));
    Value::Object(object)
}

pub fn create_save_workflow_tool_spec() -> ToolSpec {
    let args_decl_schema = json!({
        "type": "object",
        "properties": {
            "type": {"type": "string", "enum": ["string", "number", "boolean", "json"]},
            "description": {"type": "string"},
            "required": {"type": "boolean"},
            "default": {}
        },
        "required": ["type"],
        "additionalProperties": false
    });
    let schema = strict_field_schema(
        json!({
            "name": {"type": "string", "minLength": 1, "maxLength": SAVED_WORKFLOW_MAX_NAME_CHARS},
            "description": {"type": "string", "minLength": 1},
            "whenToUse": {"type": "string", "minLength": 1},
            "args": {
                "type": "object",
                "additionalProperties": args_decl_schema
            },
            "script": {"type": "string"},
            "script_path": {"type": "string", "minLength": 1},
            "scope": {"type": "string", "enum": ["project", "global"]},
            "run_id": {"type": "string", "minLength": 1}
        }),
        &["name", "description", "scope"],
    );
    let metadata = ToolMetadata::new(
        SAVE_WORKFLOW_TOOL_NAME,
        false,
        false,
        false,
        SideEffectScope::Workspace,
        RiskLevel::Medium,
        true,
    )
    .description(SAVE_WORKFLOW_TOOL_DESCRIPTION)
    .timeout_ms(15_000)
    .max_output_bytes(24_000)
    .should_defer(true);
    let permission = PermBuilder::new(
        "saveWorkflow",
        "saveWorkflow.confirmation: user must confirm writing the workflow into the project",
    )
    .risk(RiskLevel::Medium)
    .scope(SideEffectScope::Workspace)
    .needs_approval(true)
    .patterns(&[ToolPermissionPatternSource::ToolName])
    .allow_patterns(&[ToolPermissionPatternSource::ToolName])
    .always_ask(true)
    .ask_allow_always(AskAllowAlways::False)
    .build();
    let mut spec = with_timeout(
        ToolSpec::new(
            metadata,
            "Typecheck a dynamic-workflow script and, once confirmed, save it into the project as a reusable definition",
            permission,
            Arc::new(SaveWorkflowHandler),
            schema,
        ),
        15_000,
        Some(15_000),
    );
    spec.validate_input = Some(Arc::new(|input, _ctx| {
        validate_save_workflow_semantics(input).map_err(|message| {
            crate::error::ToolHandlerFailure::new(i64::from(SAVE_WORKFLOW_FAILURE_CODE), message)
        })
    }));
    spec.format_model_content = Some(Arc::new(format_save_workflow_model_content));
    spec
}

// -----------------------------------------------
// ListSavedWorkflows
// -----------------------------------------------

fn escape_xml_attribute(value: &str) -> String {
    value
        .replace('&', "&amp;")
        .replace('"', "&quot;")
        .replace('<', "&lt;")
}

pub fn format_list_saved_workflows_model_content(output: &Value) -> String {
    let Some(workflows) = output.get("workflows").and_then(Value::as_array) else {
        return "ListSavedWorkflows returned an invalid result.".to_string();
    };
    let invalid = output.get("invalid").and_then(Value::as_array);
    if invalid.is_none() && output.get("invalid").is_some_and(|value| !value.is_null()) {
        return "ListSavedWorkflows returned an invalid result.".to_string();
    }
    if workflows.is_empty() && invalid.is_none() {
        return [
            "<saved_workflows count=\"0\">".to_string(),
            format!(
                "No workflows are saved in this project yet. Saved definitions live in {SAVED_WORKFLOW_PROJECT_DIR}/."
            ),
            "</saved_workflows>".to_string(),
        ]
        .join("\n");
    }
    let mut blocks = Vec::new();
    for workflow in workflows {
        let Some(name) = workflow.get("name").and_then(Value::as_str) else {
            return "ListSavedWorkflows returned an invalid result.".to_string();
        };
        let Some(scope) = workflow.get("scope").and_then(Value::as_str) else {
            return "ListSavedWorkflows returned an invalid result.".to_string();
        };
        let Some(description) = workflow.get("description").and_then(Value::as_str) else {
            return "ListSavedWorkflows returned an invalid result.".to_string();
        };
        let mut lines = vec![
            format!(
                "<workflow name=\"{}\" scope=\"{}\">",
                escape_xml_attribute(name),
                scope
            ),
            format!("  {description}"),
        ];
        if let Some(when_to_use) = workflow.get("whenToUse").and_then(Value::as_str) {
            lines.push(format!("  When to use: {when_to_use}"));
        }
        if let Some(args) = workflow.get("args").and_then(Value::as_object) {
            for (key, spec) in args {
                let mut notes = Vec::new();
                if let Some(arg_type) = spec.get("type").and_then(Value::as_str) {
                    notes.push(arg_type.to_string());
                }
                if spec.get("required").and_then(Value::as_bool) == Some(true) {
                    notes.push("required".to_string());
                }
                if let Some(default) = spec.get("default") {
                    notes.push(format!(
                        "default {}",
                        serde_json::to_string(default).unwrap_or_else(|_| "null".to_string())
                    ));
                }
                let description = spec
                    .get("description")
                    .and_then(Value::as_str)
                    .map(|text| format!(" — {text}"))
                    .unwrap_or_default();
                lines.push(format!("  arg {key} ({}){description}", notes.join(", ")));
            }
        }
        lines.push("</workflow>".to_string());
        blocks.push(lines.join("\n"));
    }
    let invalid_lines: Vec<String> = invalid
        .map(|entries| {
            entries
                .iter()
                .filter_map(|entry| {
                    let path = entry.get("path").and_then(Value::as_str)?;
                    let reason = entry.get("reason").and_then(Value::as_str)?;
                    Some(format!(
                        "<invalid path=\"{}\">{reason}</invalid>",
                        escape_xml_attribute(path)
                    ))
                })
                .collect()
        })
        .unwrap_or_default();
    let mut lines = vec![format!("<saved_workflows count=\"{}\">", workflows.len())];
    lines.extend(blocks);
    lines.extend(invalid_lines);
    lines.push("</saved_workflows>".to_string());
    lines.join("\n")
}

pub struct ListSavedWorkflowsHandler;

#[async_trait]
impl ToolHandler for ListSavedWorkflowsHandler {
    async fn handle(&self, input: Value, context: &ToolContext) -> Result<Value, ToolError> {
        check_allowed_fields(&input, &[]).map_err(|message| handler_failure(1, message))?;
        let (workflows, invalid) = list_saved_workflows(context);
        let mut object = Map::new();
        object.insert("workflows".to_string(), Value::Array(workflows));
        if !invalid.is_empty() {
            object.insert("invalid".to_string(), Value::Array(invalid));
        }
        Ok(Value::Object(object))
    }
}

pub fn create_list_saved_workflows_tool_spec() -> ToolSpec {
    let schema = json!({
        "type": "object",
        "properties": {},
        "additionalProperties": false
    });
    let metadata = ToolMetadata::new(
        LIST_SAVED_WORKFLOWS_TOOL_NAME,
        true,
        false,
        true,
        SideEffectScope::None,
        RiskLevel::Low,
        false,
    )
    .description(LIST_SAVED_WORKFLOWS_DESCRIPTION)
    .timeout_ms(10_000)
    .max_output_bytes(24_000)
    .should_defer(true);
    let permission = PermBuilder::new(
        "listSavedWorkflows",
        "ListSavedWorkflows reads the saved workflow definitions of the current project",
    )
    .risk(RiskLevel::Low)
    .scope(SideEffectScope::None)
    .needs_approval(false)
    .patterns(&[ToolPermissionPatternSource::ToolName])
    .allow_patterns(&[ToolPermissionPatternSource::ToolName])
    .build();
    let mut spec = with_timeout(
        ToolSpec::new(
            metadata,
            "List the reusable dynamic-workflow definitions saved in this project",
            permission,
            Arc::new(ListSavedWorkflowsHandler),
            schema,
        ),
        10_000,
        Some(10_000),
    );
    spec.validate_input = Some(Arc::new(|input, _ctx| {
        check_allowed_fields(input, &[])
            .map_err(|message| crate::error::ToolHandlerFailure::new(1, message))
    }));
    spec.format_model_content = Some(Arc::new(format_list_saved_workflows_model_content));
    spec
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tool::context::ToolContext;

    #[test]
    fn frontmatter_roundtrip_preserves_script_and_args() {
        let meta = json!({
            "description": "Review a pull request",
            "whenToUse": "when the user asks for a review",
            "args": {
                "pr": {"type": "number", "description": "PR number", "required": true, "default": 12},
                "deep": {"type": "boolean"},
                "label": {"type": "string", "default": "hi: there"},
                "payload": {"type": "json", "default": {"a": [1, 2]}}
            }
        });
        let script = "export default async function() {\n  return args.pr;\n}\n";
        let serialized = serialize_saved_workflow(&meta, script);
        assert!(
            serialized.starts_with("/* witcode-workflow\ndescription: \"Review a pull request\"\n")
        );
        let parsed = parse_saved_workflow(&serialized).expect("parse roundtrip");
        assert_eq!(parsed.script, script);
        assert_eq!(parsed.meta["description"], "Review a pull request");
        assert_eq!(parsed.meta["whenToUse"], "when the user asks for a review");
        let pr = &parsed.meta["args"]["pr"];
        assert_eq!(pr["type"], "number");
        assert_eq!(pr["description"], "PR number");
        assert_eq!(pr["required"], true);
        assert_eq!(pr["default"], 12);
        assert_eq!(parsed.meta["args"]["payload"]["default"]["a"][1], 2);
    }

    #[test]
    fn frontmatter_parses_hand_written_block_and_reports_errors() {
        let source = "\n  /* witcode-workflow\ndescription: Hand written\nwhenToUse: always\nargs:\n  target:\n    type: string\n    required: true\n*/\nbody();";
        let parsed = parse_saved_workflow(source).expect("hand written");
        assert_eq!(parsed.script, "body();");
        assert_eq!(parsed.meta["args"]["target"]["type"], "string");

        let missing = parse_saved_workflow("body();").unwrap_err();
        assert_eq!(missing.reason, "missing_frontmatter");
        let unterminated =
            parse_saved_workflow("/* witcode-workflow\ndescription: x\n").unwrap_err();
        assert_eq!(unterminated.reason, "unterminated_frontmatter");
        let invalid_meta =
            parse_saved_workflow("/* witcode-workflow\ndescription: x\nunknown: y\n*/\nbody();")
                .unwrap_err();
        assert_eq!(invalid_meta.reason, "invalid_metadata");
        let bad_yaml =
            parse_saved_workflow("/* witcode-workflow\ndescription: [unterminated\n*/\nbody();")
                .unwrap_err();
        assert_eq!(bad_yaml.reason, "invalid_yaml");
        let empty_args =
            parse_saved_workflow("/* witcode-workflow\ndescription: x\nargs: {}\n*/\nbody();")
                .expect("empty args");
        assert!(empty_args.meta["args"].as_object().unwrap().is_empty());
    }

    #[test]
    fn workflow_name_validation_rejects_traversal() {
        assert!(is_valid_saved_workflow_name("review-pr"));
        assert!(is_valid_saved_workflow_name("a.b_c-1"));
        assert!(!is_valid_saved_workflow_name(""));
        assert!(!is_valid_saved_workflow_name(".."));
        assert!(!is_valid_saved_workflow_name("."));
        assert!(!is_valid_saved_workflow_name("../escape"));
        assert!(!is_valid_saved_workflow_name("a/b"));
        assert!(!is_valid_saved_workflow_name(&"a".repeat(65)));
    }

    #[test]
    fn args_validation_fills_defaults_and_collects_errors() {
        let declaration = json!({
            "pr": {"type": "number", "required": true},
            "label": {"type": "string", "default": "auto"},
            "payload": {"type": "json"}
        });
        let ok = validate_saved_workflow_args(Some(&declaration), Some(&json!({"pr": 3})))
            .expect("valid args");
        assert_eq!(ok, json!({"pr": 3, "label": "auto"}));
        let errors = validate_saved_workflow_args(
            Some(&declaration),
            Some(&json!({"label": 4, "extra": true})),
        )
        .unwrap_err();
        assert!(errors
            .iter()
            .any(|e| e.contains("unknown argument 'extra'")));
        assert!(errors
            .iter()
            .any(|e| e.contains("missing required argument 'pr'")));
        assert!(errors
            .iter()
            .any(|e| e.contains("expected a string, got a number")));
        let no_args_err = validate_saved_workflow_args(None, Some(&json!({"x": 1}))).unwrap_err();
        assert!(no_args_err[0].contains("this workflow declares no arguments"));
    }

    #[tokio::test]
    async fn list_and_save_workflows_roundtrip_on_disk() {
        let dir = tempfile::tempdir().unwrap();
        let home = tempfile::tempdir().unwrap();
        let context = ToolContext::new(dir.path(), dir.path(), "session-saved")
            .with_home_directory(home.path());
        let handler = SaveWorkflowHandler;
        let saved = handler
            .handle(
                json!({
                    "name": "demo",
                    "description": "Demo workflow",
                    "scope": "project",
                    "script": "return 1;"
                }),
                &context,
            )
            .await
            .expect("save");
        assert_eq!(saved["ok"], true);
        assert_eq!(saved["overwritten"], false);
        assert!(saved["response"]
            .as_str()
            .unwrap()
            .contains("Saved the workflow 'demo'"));
        let target = dir.path().join(".witcode/workflows/demo.dwf.ts");
        let text = std::fs::read_to_string(&target).unwrap();
        assert!(text.contains("/* witcode-workflow"));
        assert!(text.ends_with("return 1;"));

        let saved_again = handler
            .handle(
                json!({
                    "name": "demo",
                    "description": "Demo workflow v2",
                    "scope": "project",
                    "script": "return 2;"
                }),
                &context,
            )
            .await
            .expect("resave");
        assert_eq!(saved_again["overwritten"], true);
        assert!(saved_again["response"]
            .as_str()
            .unwrap()
            .contains("Replaced the saved workflow 'demo'"));

        let listed = ListSavedWorkflowsHandler
            .handle(json!({}), &context)
            .await
            .expect("list");
        assert_eq!(listed["workflows"].as_array().unwrap().len(), 1);
        assert_eq!(listed["workflows"][0]["name"], "demo");
        assert_eq!(listed["workflows"][0]["description"], "Demo workflow v2");
        let formatted = format_list_saved_workflows_model_content(&listed);
        assert!(formatted.contains("<saved_workflows count=\"1\">"));
        assert!(formatted.contains("<workflow name=\"demo\" scope=\"project\">"));

        // Global scope uses the injected home directory.
        let global = handler
            .handle(
                json!({
                    "name": "shared",
                    "description": "Global workflow",
                    "scope": "global",
                    "script": "return 3;"
                }),
                &context,
            )
            .await
            .expect("save global");
        assert_eq!(global["scope"], "global");
        assert!(home
            .path()
            .join(".witcode/workflows/shared.dwf.ts")
            .exists());
    }

    #[tokio::test]
    async fn save_workflow_rejects_sentinel_and_invalid_sources() {
        let dir = tempfile::tempdir().unwrap();
        let context = ToolContext::new(dir.path(), dir.path(), "session-saved");
        let handler = SaveWorkflowHandler;
        let err = handler
            .handle(
                json!({"name": "x", "description": "d", "scope": "project", "script": "/* witcode-workflow\ndescription: x\n*/\nbody();"}),
                &context,
            )
            .await
            .unwrap_err();
        let ToolError::HandlerFailure(failure) = err else {
            panic!("expected handler failure");
        };
        assert_eq!(failure.message, SAVE_WORKFLOW_SENTINEL_IN_SCRIPT_ERROR);

        let err = handler
            .handle(
                json!({"name": "x", "description": "d", "scope": "project"}),
                &context,
            )
            .await
            .unwrap_err();
        let ToolError::HandlerFailure(failure) = err else {
            panic!("expected handler failure");
        };
        assert_eq!(failure.message, SAVE_WORKFLOW_SOURCE_ERROR);

        assert!(!dir.path().join(".witcode/workflows/x.dwf.ts").exists());
    }

    #[tokio::test]
    async fn save_workflow_respects_protected_paths_and_lists_invalid_files() {
        let dir = tempfile::tempdir().unwrap();
        let context = ToolContext::new(dir.path(), dir.path(), "session-saved")
            .with_protected_write_paths(vec![dir.path().join(".witcode/workflows")]);
        let err = SaveWorkflowHandler
            .handle(
                json!({"name": "x", "description": "d", "scope": "project", "script": "body();"}),
                &context,
            )
            .await
            .unwrap_err();
        match err {
            ToolError::Core(core) => {
                assert_eq!(core.error_type, CoreErrorType::PermissionDenied);
                assert_eq!(core.code.as_deref(), Some("rule.protectedPath"));
            }
            other => panic!("unexpected error: {other:?}"),
        }
        assert!(!dir.path().join(".witcode/workflows/x.dwf.ts").exists());

        // A hand-broken saved file is reported under `invalid`.
        let workflows_dir = dir.path().join(".witcode/workflows");
        std::fs::create_dir_all(&workflows_dir).unwrap();
        std::fs::write(workflows_dir.join("broken.dwf.ts"), "not a workflow").unwrap();
        let listed = list_saved_workflows(&context);
        assert!(listed.0.is_empty());
        assert_eq!(listed.1.len(), 1);
        let listed_path = listed.1[0]["path"].as_str().unwrap();
        assert_eq!(Path::new(listed_path), workflows_dir.join("broken.dwf.ts"));
    }

    #[test]
    fn saved_workflow_specs_carry_expected_metadata() {
        let save = create_save_workflow_tool_spec();
        assert_eq!(save.metadata.name, "SaveWorkflow");
        assert!(save.metadata.needs_approval);
        assert_eq!(save.metadata.side_effect_scope, SideEffectScope::Workspace);
        assert_eq!(save.metadata.risk_level, RiskLevel::Medium);
        let permission = save.permission.as_ref().unwrap();
        assert_eq!(permission.permission, "saveWorkflow");
        assert_eq!(permission.always_ask, Some(true));
        assert_eq!(
            permission
                .ask_options
                .as_ref()
                .map(|options| options.allow_always),
            Some(AskAllowAlways::False)
        );
        let list = create_list_saved_workflows_tool_spec();
        assert_eq!(list.metadata.name, "ListSavedWorkflows");
        assert!(list.metadata.read_only);
        assert!(!list.metadata.needs_approval);
        let permission = list.permission.as_ref().unwrap();
        assert_eq!(permission.permission, "listSavedWorkflows");
        assert_eq!(permission.always_ask, None);
    }
}
