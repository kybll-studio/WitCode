//! Subagent Markdown parsing/serialization and model selection helpers, ported
//! from upstream `packages/services/src/subagents/subagentMarkdown.ts` and
//! `packages/shared/src/{model-selection,subagent-markdown-selection,
//! subagent-profile-frontmatter,custom-model-value}.ts`.

use serde::{Deserialize, Serialize};
use serde_json::{Map, Number, Value as Json};

const VALID_COLORS: [&str; 8] = [
    "red", "blue", "green", "yellow", "purple", "orange", "pink", "cyan",
];
const VALID_PERMISSION_MODES: [&str; 6] = [
    "acceptEdits",
    "auto",
    "bypassPermissions",
    "default",
    "dontAsk",
    "plan",
];
const BUILT_IN_AGENT_NAMES_LOWERCASE: [&str; 2] = ["general-purpose", "explore"];

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct ModelSelectionOptions {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reasoning_level: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct ModelSelection {
    pub provider_id: String,
    pub model_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub options: Option<ModelSelectionOptions>,
}

impl ModelSelection {
    pub fn reasoning_level(&self) -> Option<&str> {
        self.options
            .as_ref()
            .and_then(|options| options.reasoning_level.as_deref())
    }
}

#[derive(Debug, Clone, Serialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct AgentSummary {
    pub id: String,
    pub name: String,
    pub description: String,
    pub system_prompt: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub color: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub model_selection: Option<ModelSelection>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub default_model_selection: Option<ModelSelection>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub model_selection_override: Option<ModelSelection>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub inherit_parent_model: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tools: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub disallowed_tools: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub inject_agents_md: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub skills: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub permission_mode: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_turns: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_tokens: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub timeout_ms: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub background: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mcp_servers: Option<Vec<Json>>,
    pub path: String,
    pub scope: String,
    pub source: String,
    pub enabled: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub read_only: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub project_path: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub plugin_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub plugin_name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub diagnostics: Option<Vec<AgentDiagnostic>>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct AgentDiagnostic {
    pub code: String,
    pub message: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
}

/// Input config for `createAgent` / `updateAgent`.
#[derive(Debug, Clone, Default)]
pub struct SubAgentConfigInput {
    pub name: String,
    pub description: String,
    pub system_prompt: String,
    pub color: Option<String>,
    pub model_selection: Option<Json>,
    pub tools: Option<Vec<String>>,
    pub disallowed_tools: Option<Vec<String>>,
    pub inject_agents_md: Option<bool>,
    pub skills: Option<Vec<String>>,
    pub permission_mode: Option<String>,
    pub max_turns: Option<u32>,
    pub max_tokens: Option<u64>,
    pub timeout_ms: Option<u64>,
    pub background: Option<bool>,
    pub mcp_servers: Option<Vec<Json>>,
}

/// Normalized config written to Markdown.
#[derive(Debug, Clone, PartialEq)]
pub struct NormalizedSubAgentConfig {
    pub name: String,
    pub description: String,
    pub system_prompt: String,
    pub color: Option<String>,
    pub model_selection: Option<ModelSelection>,
    pub tools: Option<Vec<String>>,
    pub disallowed_tools: Option<Vec<String>>,
    pub inject_agents_md: Option<bool>,
    pub skills: Option<Vec<String>>,
    pub permission_mode: Option<String>,
    pub max_turns: Option<u32>,
    pub max_tokens: Option<u64>,
    pub timeout_ms: Option<u64>,
    pub background: Option<bool>,
    pub mcp_servers: Option<Vec<Json>>,
}

pub fn create_agent_state_id(name: &str, scope: &str, source: &str) -> String {
    format!("{source}:{scope}:{}", name.trim().to_lowercase())
}

pub fn create_plugin_agent_state_id(plugin_id: &str, agent_name: &str) -> String {
    format!("plugin:{plugin_id}:{}", agent_name.trim().to_lowercase())
}

impl NormalizedSubAgentConfig {
    /// Agent summary produced right after serialization (parseSavedAgent).
    pub fn to_agent_summary(&self, path: &str, scope: &str) -> AgentSummary {
        let source = if scope == "built-in" {
            "built-in"
        } else {
            "user"
        };
        AgentSummary {
            id: create_agent_state_id(&self.name, scope, source),
            name: self.name.clone(),
            description: self.description.clone(),
            system_prompt: self.system_prompt.clone(),
            color: self.color.clone(),
            model_selection: self.model_selection.clone(),
            default_model_selection: None,
            model_selection_override: None,
            inherit_parent_model: None,
            tools: self.tools.clone(),
            disallowed_tools: self.disallowed_tools.clone(),
            inject_agents_md: self.inject_agents_md,
            skills: self.skills.clone(),
            permission_mode: self.permission_mode.clone(),
            max_turns: self.max_turns,
            max_tokens: self.max_tokens,
            timeout_ms: self.timeout_ms,
            background: self.background,
            mcp_servers: self.mcp_servers.clone(),
            path: path.to_owned(),
            scope: scope.to_owned(),
            source: source.to_owned(),
            enabled: true,
            read_only: Some(scope == "built-in"),
            project_path: None,
            plugin_id: None,
            plugin_name: None,
            diagnostics: None,
        }
    }
}

// ── Model selection normalization ───────────────────────────────────────────

fn trimmed_nonempty(value: &Json) -> Option<String> {
    match value {
        Json::String(text) => {
            let trimmed = text.trim();
            if trimmed.is_empty() {
                None
            } else {
                Some(trimmed.to_owned())
            }
        }
        _ => None,
    }
}

/// Mirrors `normalizeSubagentModelSelection`: constructs a fresh object with
/// only `providerId`, `modelId` and `options.reasoningLevel`, then runs the
/// strict schema rules (trimmed, non-empty).
pub fn normalize_model_selection(value: Option<&Json>) -> Result<Option<ModelSelection>, String> {
    let Some(value) = value else {
        return Ok(None);
    };
    if value.is_null() {
        return Ok(None);
    }
    let Json::Object(object) = value else {
        return Err("modelSelection must be an object".to_owned());
    };
    let provider_id = object
        .get("providerId")
        .and_then(trimmed_nonempty)
        .ok_or_else(|| "modelSelection.providerId must be a non-empty string".to_owned())?;
    let model_id = object
        .get("modelId")
        .and_then(trimmed_nonempty)
        .ok_or_else(|| "modelSelection.modelId must be a non-empty string".to_owned())?;
    let mut options = None;
    if let Some(options_value) = object.get("options") {
        if !options_value.is_null() {
            let Json::Object(options_object) = options_value else {
                return Err("modelSelection.options must be an object".to_owned());
            };
            if let Some(reasoning) = options_object.get("reasoningLevel") {
                if !reasoning.is_null() {
                    let level = trimmed_nonempty(reasoning).ok_or_else(|| {
                        "modelSelection.options.reasoningLevel must be a non-empty string"
                            .to_owned()
                    })?;
                    options = Some(ModelSelectionOptions {
                        reasoning_level: Some(level),
                    });
                }
            }
        }
    }
    Ok(Some(ModelSelection {
        provider_id,
        model_id,
        options,
    }))
}

/// Strict `modelSelectionSchema.safeParse(...).data` used when reading state.
pub fn parse_model_selection_strict(value: &Json) -> Option<ModelSelection> {
    let Json::Object(object) = value else {
        return None;
    };
    let allowed: [&str; 3] = ["providerId", "modelId", "options"];
    if object.keys().any(|key| !allowed.contains(&key.as_str())) {
        return None;
    }
    let provider_id = object.get("providerId").and_then(trimmed_nonempty)?;
    let model_id = object.get("modelId").and_then(trimmed_nonempty)?;
    let mut options = None;
    if let Some(options_value) = object.get("options") {
        let Json::Object(options_object) = options_value else {
            return None;
        };
        if options_object.keys().any(|key| key != "reasoningLevel") {
            return None;
        }
        match options_object.get("reasoningLevel") {
            None => {}
            Some(reasoning) => {
                let level = trimmed_nonempty(reasoning)?;
                options = Some(ModelSelectionOptions {
                    reasoning_level: Some(level),
                });
            }
        }
    }
    Some(ModelSelection {
        provider_id,
        model_id,
        options,
    })
}

// ── Model picker / custom model values ──────────────────────────────────────

const CUSTOM_MODEL_VALUE_PREFIX: &str = "custom:";
const MODEL_REASONING_SEPARATOR: char = '$';

fn safe_decode_uri_component(value: &str) -> String {
    let bytes = value.as_bytes();
    let mut out: Vec<u8> = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'%' && index + 2 < bytes.len() {
            let hex = &value[index + 1..index + 3];
            if let Ok(byte) = u8::from_str_radix(hex, 16) {
                out.push(byte);
                index += 3;
                continue;
            }
        }
        out.push(bytes[index]);
        index += 1;
    }
    String::from_utf8(out).unwrap_or_else(|_| value.to_owned())
}

fn encode_uri_component(value: &str) -> String {
    let mut out = String::new();
    for byte in value.as_bytes() {
        let ch = *byte as char;
        if ch.is_ascii_alphanumeric()
            || matches!(ch, '-' | '_' | '.' | '!' | '~' | '*' | '\'' | '(' | ')')
        {
            out.push(ch);
        } else {
            use std::fmt::Write as _;
            let _ = write!(out, "%{byte:02X}");
        }
    }
    out
}

pub fn encode_custom_model_value(provider_id: &str, model_name: Option<&str>) -> String {
    let encoded_provider = encode_uri_component(provider_id);
    match model_name {
        None => format!("{CUSTOM_MODEL_VALUE_PREFIX}{encoded_provider}"),
        Some(model_name) => format!(
            "{CUSTOM_MODEL_VALUE_PREFIX}{encoded_provider}:{}",
            encode_uri_component(model_name)
        ),
    }
}

pub fn decode_custom_model_value(value: &str) -> Option<(String, Option<String>)> {
    let body = value.strip_prefix(CUSTOM_MODEL_VALUE_PREFIX)?;
    let Some(separator_index) = body.find(':') else {
        return Some((safe_decode_uri_component(body), None));
    };
    let parts: Vec<&str> = body.split(':').collect();
    if parts.len() >= 3 && parts[0] == "builtin" {
        return Some((
            format!("builtin:{}", parts[1]),
            Some(safe_decode_uri_component(&parts[2..].join(":"))),
        ));
    }
    let provider_id = safe_decode_uri_component(&body[..separator_index]);
    let model_name = safe_decode_uri_component(&body[separator_index + 1..]);
    Some((provider_id, Some(model_name)))
}

fn parse_model_picker_value(value: &str) -> Option<ModelSelection> {
    let normalized = value.trim();
    let separator = normalized.find('/')?;
    if separator == 0 {
        return None;
    }
    let provider_id = &normalized[..separator];
    let raw_model_id = &normalized[separator + 1..];
    let reasoning_index = raw_model_id.find(MODEL_REASONING_SEPARATOR);
    match reasoning_index {
        Some(index) if index > 0 && index < raw_model_id.len() - 1 => {
            let model_id = &raw_model_id[..index];
            let reasoning = &raw_model_id[index + 1..];
            if provider_id.is_empty() || model_id.trim().is_empty() || reasoning.trim().is_empty() {
                return None;
            }
            Some(ModelSelection {
                provider_id: provider_id.trim().to_owned(),
                model_id: model_id.trim().to_owned(),
                options: Some(ModelSelectionOptions {
                    reasoning_level: Some(reasoning.trim().to_owned()),
                }),
            })
        }
        _ => {
            if raw_model_id.trim().is_empty() {
                return None;
            }
            Some(ModelSelection {
                provider_id: provider_id.trim().to_owned(),
                model_id: raw_model_id.trim().to_owned(),
                options: None,
            })
        }
    }
}

const INHERIT_MODEL_NAMES: [&str; 5] = ["inherit", "main", "sonnet", "opus", "haiku"];

pub fn parse_subagent_markdown_selection(
    frontmatter: &Map<String, Json>,
) -> Option<ModelSelection> {
    let model = frontmatter.get("model")?;
    let Json::String(model) = model else {
        return None;
    };
    let value = model.trim();
    if value.is_empty() || INHERIT_MODEL_NAMES.contains(&value) {
        return None;
    }
    let mut selection = if let Some((provider_id, model_name)) = decode_custom_model_value(value) {
        let provider_id = provider_id.trim().to_owned();
        let model_name = model_name.unwrap_or_default();
        let model_name = model_name.trim().to_owned();
        if provider_id.is_empty() || model_name.is_empty() {
            return None;
        }
        ModelSelection {
            provider_id,
            model_id: model_name,
            options: None,
        }
    } else {
        parse_model_picker_value(value)?
    };
    let reasoning_level = frontmatter
        .get("thoughtLevel")
        .and_then(Json::as_str)
        .map(str::trim)
        .unwrap_or("");
    if !reasoning_level.is_empty() {
        selection.options = Some(ModelSelectionOptions {
            reasoning_level: Some(reasoning_level.to_owned()),
        });
    }
    Some(selection)
}

pub fn format_subagent_markdown_model(selection: &ModelSelection) -> String {
    if selection.provider_id.starts_with("custom:")
        || selection.provider_id.contains('/')
        || selection.model_id.contains('$')
    {
        encode_custom_model_value(&selection.provider_id, Some(&selection.model_id))
    } else {
        format!("{}/{}", selection.provider_id, selection.model_id)
    }
}

// ── Frontmatter loose parser ────────────────────────────────────────────────

pub fn split_markdown_frontmatter(content: &str) -> (String, Option<String>) {
    let normalized = content
        .strip_prefix('\u{FEFF}')
        .unwrap_or(content)
        .replace("\r\n", "\n");
    if !normalized.starts_with("---") {
        return (normalized, None);
    }
    let lines: Vec<&str> = normalized.split('\n').collect();
    if lines.first().map(|line| line.trim()) != Some("---") {
        return (normalized, None);
    }
    let Some(end_index) = lines
        .iter()
        .enumerate()
        .skip(1)
        .find(|(_, line)| line.trim() == "---")
        .map(|(index, _)| index)
    else {
        return (normalized, None);
    };
    let frontmatter = lines[1..end_index].join("\n");
    let body = lines[end_index + 1..].join("\n");
    (body, Some(frontmatter))
}

/// Mirrors `parseRuntimeCompatibleFrontmatter` using the loose reader (the
/// native port has no YAML dependency; the loose reader is the authoritative
/// runtime-compatible fallback).
pub fn parse_runtime_compatible_frontmatter(frontmatter: &str) -> Map<String, Json> {
    let mut values: Map<String, Json> = Map::new();
    let mut pending_list_key: Option<String> = None;
    for raw_line in frontmatter.split('\n') {
        let line = raw_line.trim_end();
        let trimmed = line.trim_start();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        if let Some(item) = parse_loose_list_item(line) {
            if let Some(key) = pending_list_key.clone() {
                let mut existing = match values.remove(&key) {
                    Some(Json::Array(items)) => items,
                    _ => Vec::new(),
                };
                existing.push(parse_scalar_value(&item));
                values.insert(key, Json::Array(existing));
                continue;
            }
        }
        pending_list_key = None;
        if let Some((key, raw_value)) = parse_loose_key_value(line) {
            if raw_value.trim().is_empty() {
                values.insert(key.clone(), Json::Array(Vec::new()));
                pending_list_key = Some(key);
                continue;
            }
            values.insert(key, parse_scalar_value(&raw_value));
        }
    }
    values
}

/// Matches `/^\s*-\s+(.*)$/` and returns the captured item.
fn parse_loose_list_item(line: &str) -> Option<String> {
    let trimmed_start = line.trim_start();
    let rest = trimmed_start.strip_prefix('-')?;
    let mut chars = rest.chars();
    let first = chars.next()?;
    if !first.is_whitespace() {
        return None;
    }
    let after_ws = rest.trim_start();
    Some(after_ws.to_owned())
}

/// Matches `/^([A-Za-z][A-Za-z0-9_-]*)\s*:\s*(.*)$/`.
fn parse_loose_key_value(line: &str) -> Option<(String, String)> {
    let mut chars = line.char_indices().peekable();
    let mut end = 0;
    let mut first = true;
    while let Some((index, ch)) = chars.peek().copied() {
        if first {
            if !ch.is_ascii_alphabetic() {
                return None;
            }
            first = false;
            end = index + ch.len_utf8();
            chars.next();
            continue;
        }
        if ch.is_ascii_alphanumeric() || ch == '_' || ch == '-' {
            end = index + ch.len_utf8();
            chars.next();
        } else {
            break;
        }
    }
    if end == 0 {
        return None;
    }
    let key = line[..end].to_owned();
    let rest = line[end..].trim_start();
    let rest = rest.strip_prefix(':')?;
    Some((key, rest.trim_start().to_owned()))
}

fn strip_inline_comment(value: &str) -> String {
    let chars: Vec<char> = value.chars().collect();
    let mut quote: Option<char> = None;
    for (index, ch) in chars.iter().copied().enumerate() {
        if (ch == '"' || ch == '\'') && (index == 0 || chars[index - 1] != '\\') {
            if quote == Some(ch) {
                quote = None;
            } else if quote.is_none() {
                quote = Some(ch);
            }
        }
        if quote.is_none() && ch == '#' && index > 0 && chars[index - 1].is_whitespace() {
            return chars[..index]
                .iter()
                .collect::<String>()
                .trim_end()
                .to_owned();
        }
    }
    value.to_owned()
}

fn unquote_scalar(value: &str) -> String {
    if (value.starts_with('"') && value.ends_with('"') && value.len() >= 2)
        || (value.starts_with('\'') && value.ends_with('\'') && value.len() >= 2)
    {
        value[1..value.len() - 1].to_owned()
    } else {
        value.to_owned()
    }
}

fn parse_scalar_value(raw_value: &str) -> Json {
    let value = strip_inline_comment(raw_value.trim());
    if value == "true" {
        return Json::Bool(true);
    }
    if value == "false" {
        return Json::Bool(false);
    }
    if !value.is_empty() && value.bytes().all(|byte| byte.is_ascii_digit()) {
        if let Ok(parsed) = value.parse::<u64>() {
            return Json::Number(Number::from(parsed));
        }
    }
    if value.starts_with('[') && value.ends_with(']') && value.len() >= 2 {
        let inner = &value[1..value.len() - 1];
        return Json::Array(
            split_top_level_list(inner)
                .into_iter()
                .map(|item| Json::String(unquote_scalar(&strip_inline_comment(item.trim()))))
                .collect(),
        );
    }
    if value.starts_with('{') && value.ends_with('}') {
        if let Ok(parsed) = serde_json::from_str::<Json>(&value) {
            return parsed;
        }
        return Json::String(value);
    }
    Json::String(unquote_scalar(&value))
}

fn split_top_level_list(value: &str) -> Vec<String> {
    let mut items = Vec::new();
    let mut current = String::new();
    let mut quote: Option<char> = None;
    let mut paren_depth = 0usize;
    for ch in value.chars() {
        if (ch == '"' || ch == '\'') && quote.is_none() {
            quote = Some(ch);
            current.push(ch);
            continue;
        }
        if quote == Some(ch) {
            quote = None;
            current.push(ch);
            continue;
        }
        if quote.is_none() && ch == '(' {
            paren_depth += 1;
        }
        if quote.is_none() && ch == ')' {
            paren_depth = paren_depth.saturating_sub(1);
        }
        if quote.is_none() && paren_depth == 0 && ch == ',' {
            if !current.trim().is_empty() {
                items.push(current.trim().to_owned());
            }
            current.clear();
            continue;
        }
        current.push(ch);
    }
    if !current.trim().is_empty() {
        items.push(current.trim().to_owned());
    }
    items
}

// ── parseSubagentMarkdown ───────────────────────────────────────────────────

pub struct ParseSubagentMarkdownInput<'a> {
    pub content: &'a str,
    pub path: &'a str,
    pub scope: &'a str,
}

pub struct ParseSubagentMarkdownResult {
    pub agent: Option<AgentSummary>,
    pub diagnostic: Option<AgentDiagnostic>,
}

fn scalar_string(value: Option<&Json>) -> Option<String> {
    let Json::String(text) = value? else {
        return None;
    };
    let trimmed = text.trim();
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed.to_owned())
    }
}

fn normalize_enum(value: Option<&Json>, valid: &[&str]) -> Option<String> {
    let raw = scalar_string(value)?;
    valid
        .iter()
        .find(|item| **item == raw)
        .map(|item| (*item).to_owned())
}

fn parse_optional_boolean(value: Option<&Json>) -> Option<bool> {
    match value {
        Some(Json::Bool(flag)) => Some(*flag),
        Some(Json::String(text)) => {
            if text.eq_ignore_ascii_case("true") {
                Some(true)
            } else if text.eq_ignore_ascii_case("false") {
                Some(false)
            } else {
                None
            }
        }
        _ => None,
    }
}

fn normalize_positive_integer(value: Option<&Json>) -> Option<u32> {
    match value {
        Some(Json::Number(number)) => {
            if let Some(integer) = number.as_i64() {
                if integer > 0 {
                    return u32::try_from(integer).ok();
                }
                return None;
            }
            let float = number.as_f64()?;
            if float.is_finite() && float.fract() == 0.0 && float > 0.0 && float <= u32::MAX as f64
            {
                Some(float as u32)
            } else {
                None
            }
        }
        Some(Json::String(text)) => {
            if !text.is_empty() && text.bytes().all(|byte| byte.is_ascii_digit()) {
                text.parse::<u32>().ok().filter(|value| *value > 0)
            } else {
                None
            }
        }
        _ => None,
    }
}

/// Strict positive integer parser for the explicit subagent budget fields
/// (`maxTokens` / `timeoutMs`). Unlike the legacy `normalize_positive_integer`
/// used by `maxTurns`, this rejects numeric strings, floats, booleans, zero
/// and negative values; any invalid input yields `None`.
fn normalize_strict_positive_u64(value: Option<&Json>) -> Option<u64> {
    match value {
        Some(Json::Number(number)) => number.as_u64().filter(|value| *value > 0),
        _ => None,
    }
}

fn frontmatter_first<'a>(
    frontmatter: &'a Map<String, Json>,
    camel_key: &str,
    snake_key: &str,
) -> Option<&'a Json> {
    frontmatter
        .get(camel_key)
        .or_else(|| frontmatter.get(snake_key))
}

fn parse_string_list(value: Option<&Json>) -> Option<Vec<String>> {
    let items: Vec<String> = match value {
        Some(Json::Array(items)) => items
            .iter()
            .filter_map(|item| item.as_str().map(|text| text.trim().to_owned()))
            .collect(),
        Some(Json::String(text)) => text
            .split(|ch: char| ch == ',' || ch.is_whitespace())
            .map(|item| item.trim().to_owned())
            .filter(|item| !item.is_empty())
            .collect(),
        _ => return None,
    };
    non_empty_list(items)
}

fn parse_tool_spec_list(value: Option<&Json>) -> Option<Vec<String>> {
    match value {
        Some(Json::Array(items)) => {
            let values: Vec<String> = items
                .iter()
                .filter_map(|item| item.as_str().map(|text| text.trim().to_owned()))
                .collect();
            non_empty_list(values)
        }
        Some(Json::String(text)) => {
            let mut result: Vec<String> = Vec::new();
            let mut current = String::new();
            let mut paren_depth = 0usize;
            for ch in text.chars() {
                if ch == '(' {
                    paren_depth += 1;
                }
                if ch == ')' {
                    paren_depth = paren_depth.saturating_sub(1);
                }
                if paren_depth == 0 && (ch == ',' || ch.is_whitespace()) {
                    if !current.trim().is_empty() {
                        result.push(current.trim().to_owned());
                    }
                    current.clear();
                    continue;
                }
                current.push(ch);
            }
            if !current.trim().is_empty() {
                result.push(current.trim().to_owned());
            }
            non_empty_list(result)
        }
        _ => None,
    }
}

fn non_empty_list(values: Vec<String>) -> Option<Vec<String>> {
    let filtered: Vec<String> = values.into_iter().filter(|item| !item.is_empty()).collect();
    if filtered.is_empty() {
        None
    } else {
        Some(filtered)
    }
}

fn missing_required_diagnostic(field: &str, path: &str) -> AgentDiagnostic {
    AgentDiagnostic {
        code: "agent_missing_required_frontmatter".to_owned(),
        message: format!("Agent frontmatter must include {field}: {path}"),
        path: Some(path.to_owned()),
    }
}

pub fn parse_subagent_markdown(
    input: ParseSubagentMarkdownInput<'_>,
) -> ParseSubagentMarkdownResult {
    let (body, frontmatter) = split_markdown_frontmatter(input.content);
    let Some(frontmatter_text) = frontmatter else {
        return ParseSubagentMarkdownResult {
            agent: None,
            diagnostic: Some(AgentDiagnostic {
                code: "agent_missing_frontmatter".to_owned(),
                message: format!("Agent Markdown must include frontmatter: {}", input.path),
                path: Some(input.path.to_owned()),
            }),
        };
    };
    let frontmatter = parse_runtime_compatible_frontmatter(&frontmatter_text);
    let name = scalar_string(frontmatter.get("name"));
    let description =
        scalar_string(frontmatter.get("description")).map(|value| value.replace("\\n", "\n"));
    let Some(name) = name else {
        return ParseSubagentMarkdownResult {
            agent: None,
            diagnostic: Some(missing_required_diagnostic("name", input.path)),
        };
    };
    let Some(description) = description else {
        return ParseSubagentMarkdownResult {
            agent: None,
            diagnostic: Some(missing_required_diagnostic("description", input.path)),
        };
    };

    let source = if input.scope == "built-in" {
        "built-in"
    } else {
        "user"
    };
    let model_selection = parse_subagent_markdown_selection(&frontmatter);
    let color = normalize_enum(frontmatter.get("color"), &VALID_COLORS);
    let permission_mode =
        normalize_enum(frontmatter.get("permissionMode"), &VALID_PERMISSION_MODES);
    let max_turns = normalize_positive_integer(frontmatter.get("maxTurns"));
    let max_tokens =
        normalize_strict_positive_u64(frontmatter_first(&frontmatter, "maxTokens", "max_tokens"));
    let timeout_ms =
        normalize_strict_positive_u64(frontmatter_first(&frontmatter, "timeoutMs", "timeout_ms"));
    let tools = parse_tool_spec_list(frontmatter.get("tools"));
    let disallowed_tools = parse_tool_spec_list(frontmatter.get("disallowedTools"));
    let skills = parse_string_list(frontmatter.get("skills"));
    let background = parse_optional_boolean(frontmatter.get("background"));
    let inject_agents_md = parse_optional_boolean(frontmatter.get("injectAgentsMd"));
    let mcp_servers = match frontmatter.get("mcpServers") {
        Some(Json::Array(items)) => Some(items.clone()),
        _ => None,
    };
    let agent = AgentSummary {
        id: create_agent_state_id(&name, input.scope, source),
        name,
        description,
        system_prompt: body.trim().to_owned(),
        color,
        model_selection,
        default_model_selection: None,
        model_selection_override: None,
        inherit_parent_model: None,
        tools,
        disallowed_tools,
        inject_agents_md,
        skills,
        permission_mode,
        max_turns,
        max_tokens,
        timeout_ms,
        background,
        mcp_servers,
        path: input.path.to_owned(),
        scope: input.scope.to_owned(),
        source: source.to_owned(),
        enabled: true,
        read_only: Some(input.scope == "built-in"),
        project_path: None,
        plugin_id: None,
        plugin_name: None,
        diagnostics: None,
    };
    ParseSubagentMarkdownResult {
        agent: Some(agent),
        diagnostic: None,
    }
}

// ── serializeSubagentMarkdown ───────────────────────────────────────────────

fn escape_yaml_string(value: &str) -> String {
    value
        .replace('\\', "\\\\")
        .replace('"', "\\\"")
        .replace('\n', "\\n")
        .replace('\r', "\\r")
}

fn is_number_like(value: &str) -> bool {
    let bytes = value.as_bytes();
    if bytes.is_empty() {
        return false;
    }
    let mut index = 0;
    if matches!(bytes[index], b'+' | b'-') {
        index += 1;
    }
    if index >= bytes.len() {
        return false;
    }
    let mut digits_before = 0;
    while index < bytes.len() && bytes[index].is_ascii_digit() {
        digits_before += 1;
        index += 1;
    }
    let mut digits_after = 0;
    if index < bytes.len() && bytes[index] == b'.' {
        index += 1;
        while index < bytes.len() && bytes[index].is_ascii_digit() {
            digits_after += 1;
            index += 1;
        }
    }
    if digits_before == 0 && digits_after == 0 {
        return false;
    }
    if index < bytes.len() && (bytes[index] == b'e' || bytes[index] == b'E') {
        index += 1;
        if index < bytes.len() && matches!(bytes[index], b'+' | b'-') {
            index += 1;
        }
        let mut exponent_digits = 0;
        while index < bytes.len() && bytes[index].is_ascii_digit() {
            exponent_digits += 1;
            index += 1;
        }
        if exponent_digits == 0 {
            return false;
        }
    }
    index == bytes.len()
}

fn is_safe_plain_yaml_scalar(value: &str) -> bool {
    if value.is_empty() || value.trim() != value {
        return false;
    }
    let lower = value.to_ascii_lowercase();
    if matches!(lower.as_str(), "false" | "null" | "true" | "~") {
        return false;
    }
    if is_number_like(value) {
        return false;
    }
    let mut chars = value.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    let forbidden_first = [
        '*', '?', ':', ',', '[', ']', '{', '}', '&', '!', '|', '>', '\'', '"', '%', '@', '`', '-',
    ];
    if forbidden_first.contains(&first) {
        return false;
    }
    if value.contains('#') || value.contains(": ") {
        return false;
    }
    let first_ok = first.is_ascii_alphanumeric() || matches!(first, '_' | '.' | '/' | '@' | '*');
    if !first_ok {
        return false;
    }
    chars.all(|ch| {
        ch.is_ascii_alphanumeric()
            || matches!(ch, '_' | '.' | '/' | '@' | '*' | '(' | ')' | '-')
            || ch.is_whitespace()
    })
}

fn format_yaml_scalar(value: &str) -> String {
    if is_safe_plain_yaml_scalar(value) {
        value.to_owned()
    } else {
        format!("\"{}\"", escape_yaml_string(value))
    }
}

fn append_scalar(lines: &mut Vec<String>, key: &str, value: Option<&String>) {
    if let Some(value) = value {
        if !value.is_empty() {
            lines.push(format!("{key}: {}", format_yaml_scalar(value)));
        }
    }
}

fn append_list(lines: &mut Vec<String>, key: &str, values: Option<&Vec<String>>) {
    let Some(values) = values else {
        return;
    };
    if values.is_empty() {
        return;
    }
    lines.push(format!("{key}:"));
    for value in values {
        lines.push(format!("  - {}", format_yaml_scalar(value)));
    }
}

fn yaml_scalar_for_json(value: &Json) -> String {
    match value {
        Json::Null => "null".to_owned(),
        Json::Bool(flag) => flag.to_string(),
        Json::Number(number) => number.to_string(),
        Json::String(text) => format_yaml_scalar(text),
        other => serde_json::to_string(other).unwrap_or_else(|_| "null".to_owned()),
    }
}

fn yaml_lines_for_value(value: &Json, indent: usize, out: &mut Vec<String>) {
    let pad = " ".repeat(indent);
    match value {
        Json::Object(map) => {
            if map.is_empty() {
                out.push("{}".to_owned());
                return;
            }
            for (index, (key, entry)) in map.iter().enumerate() {
                let prefix = if index == 0 {
                    String::new()
                } else {
                    pad.clone()
                };
                match entry {
                    Json::Object(nested) if !nested.is_empty() => {
                        out.push(format!("{prefix}{key}:"));
                        let mut nested_lines = Vec::new();
                        yaml_lines_for_value(entry, indent + 2, &mut nested_lines);
                        out.extend(nested_lines);
                    }
                    Json::Array(items) if !items.is_empty() => {
                        out.push(format!("{prefix}{key}:"));
                        let mut array_lines = Vec::new();
                        yaml_lines_for_value(entry, indent + 2, &mut array_lines);
                        out.extend(array_lines);
                    }
                    _ => out.push(format!("{prefix}{key}: {}", yaml_scalar_for_json(entry))),
                }
            }
        }
        Json::Array(items) => {
            for item in items {
                match item {
                    Json::Object(map) if !map.is_empty() => {
                        let mut first = true;
                        let mut item_lines = Vec::new();
                        for (key, entry) in map {
                            match entry {
                                Json::Object(nested) if !nested.is_empty() => {
                                    if first {
                                        item_lines.push(format!("{pad}- {key}:"));
                                        first = false;
                                    } else {
                                        item_lines.push(format!("{pad}  {key}:"));
                                    }
                                    let mut nested_lines = Vec::new();
                                    yaml_lines_for_value(entry, indent + 4, &mut nested_lines);
                                    item_lines.extend(nested_lines);
                                }
                                Json::Array(nested) if !nested.is_empty() => {
                                    if first {
                                        item_lines.push(format!("{pad}- {key}:"));
                                        first = false;
                                    } else {
                                        item_lines.push(format!("{pad}  {key}:"));
                                    }
                                    let mut nested_lines = Vec::new();
                                    yaml_lines_for_value(entry, indent + 4, &mut nested_lines);
                                    item_lines.extend(nested_lines);
                                }
                                _ => {
                                    if first {
                                        item_lines.push(format!(
                                            "{pad}- {key}: {}",
                                            yaml_scalar_for_json(entry)
                                        ));
                                        first = false;
                                    } else {
                                        item_lines.push(format!(
                                            "{pad}  {key}: {}",
                                            yaml_scalar_for_json(entry)
                                        ));
                                    }
                                }
                            }
                        }
                        out.extend(item_lines);
                    }
                    Json::Array(nested) if !nested.is_empty() => {
                        out.push(format!("{pad}-"));
                        let mut nested_lines = Vec::new();
                        yaml_lines_for_value(item, indent + 2, &mut nested_lines);
                        out.extend(nested_lines);
                    }
                    _ => out.push(format!("{pad}- {}", yaml_scalar_for_json(item))),
                }
            }
        }
        _ => out.push(format!("{pad}{}", yaml_scalar_for_json(value))),
    }
}

fn append_unknown_list(lines: &mut Vec<String>, key: &str, values: Option<&Vec<Json>>) {
    let Some(values) = values else {
        return;
    };
    if values.is_empty() {
        return;
    }
    if values.iter().all(Json::is_string) {
        lines.push(format!("{key}:"));
        for value in values {
            if let Json::String(text) = value {
                lines.push(format!("  - {}", format_yaml_scalar(text)));
            }
        }
        return;
    }
    lines.push(format!("{key}:"));
    let mut serializer_lines = Vec::new();
    yaml_lines_for_value(&Json::Array(values.clone()), 2, &mut serializer_lines);
    lines.extend(serializer_lines);
}

fn format_body(system_prompt: &str) -> String {
    let body = system_prompt.trim();
    if body.is_empty() {
        "\n".to_owned()
    } else {
        format!("\n{body}\n")
    }
}

pub fn serialize_subagent_markdown(config: &NormalizedSubAgentConfig) -> String {
    let mut lines: Vec<String> = vec![
        format!("name: \"{}\"", escape_yaml_string(&config.name)),
        format!(
            "description: \"{}\"",
            escape_yaml_string(&config.description)
        ),
    ];
    append_scalar(&mut lines, "color", config.color.as_ref());
    if let Some(selection) = &config.model_selection {
        append_scalar(
            &mut lines,
            "model",
            Some(&format_subagent_markdown_model(selection)),
        );
        if let Some(level) = selection.reasoning_level() {
            append_scalar(&mut lines, "thoughtLevel", Some(&level.to_owned()));
        }
    }
    append_list(&mut lines, "tools", config.tools.as_ref());
    append_list(
        &mut lines,
        "disallowedTools",
        config.disallowed_tools.as_ref(),
    );
    append_list(&mut lines, "skills", config.skills.as_ref());
    append_scalar(
        &mut lines,
        "permissionMode",
        config.permission_mode.as_ref(),
    );
    if let Some(max_turns) = config.max_turns {
        lines.push(format!("maxTurns: {max_turns}"));
    }
    if let Some(max_tokens) = config.max_tokens {
        lines.push(format!("maxTokens: {max_tokens}"));
    }
    if let Some(timeout_ms) = config.timeout_ms {
        lines.push(format!("timeoutMs: {timeout_ms}"));
    }
    if let Some(background) = config.background {
        lines.push(format!(
            "background: {}",
            if background { "true" } else { "false" }
        ));
    }
    if let Some(inject_agents_md) = config.inject_agents_md {
        lines.push(format!(
            "injectAgentsMd: {}",
            if inject_agents_md { "true" } else { "false" }
        ));
    }
    append_unknown_list(&mut lines, "mcpServers", config.mcp_servers.as_ref());
    format!(
        "---\n{}\n---\n{}",
        lines.join("\n"),
        format_body(&config.system_prompt)
    )
}

/// Validates user config and trims fields (upstream `validateUserAgentConfig`
/// plus `assertNotBuiltInName`, then `normalizeConfig`).
pub fn validate_and_normalize_config(
    config: &SubAgentConfigInput,
    strict_builtin_check: bool,
) -> Result<NormalizedSubAgentConfig, String> {
    let trimmed_name = config.name.trim().to_owned();
    let name_len = trimmed_name.encode_utf16().count();
    if !(3..=50).contains(&name_len) {
        return Err("Name must be between 3 and 50 characters".to_owned());
    }
    if !trimmed_name
        .chars()
        .all(|ch| ch.is_ascii_alphanumeric() || ch == '-')
    {
        return Err("Name can only contain letters, numbers, and hyphens".to_owned());
    }
    if config.description.trim().is_empty() {
        return Err("Description is required".to_owned());
    }
    if config.system_prompt.trim().is_empty() {
        return Err("System prompt is required".to_owned());
    }
    if strict_builtin_check
        && BUILT_IN_AGENT_NAMES_LOWERCASE.contains(&trimmed_name.to_lowercase().as_str())
    {
        return Err(format!(
            "Agent name \"{trimmed_name}\" is reserved by a built-in agent"
        ));
    }
    let model_selection = normalize_model_selection(config.model_selection.as_ref())?;
    Ok(NormalizedSubAgentConfig {
        name: trimmed_name,
        description: config.description.trim().to_owned(),
        system_prompt: config.system_prompt.trim().to_owned(),
        color: config.color.clone(),
        model_selection,
        tools: config.tools.clone(),
        disallowed_tools: config.disallowed_tools.clone(),
        inject_agents_md: config.inject_agents_md,
        skills: config.skills.clone(),
        permission_mode: config.permission_mode.clone(),
        max_turns: config.max_turns,
        max_tokens: config.max_tokens,
        timeout_ms: config.timeout_ms,
        background: config.background,
        mcp_servers: config.mcp_servers.clone(),
    })
}

pub fn parse_saved_agent(
    content: &str,
    path: &str,
    scope: &str,
    workspace_path: Option<&str>,
) -> Result<AgentSummary, String> {
    let parsed = parse_subagent_markdown(ParseSubagentMarkdownInput {
        content,
        path,
        scope,
    });
    if let Some(diagnostic) = parsed.diagnostic {
        return Err(diagnostic.message);
    }
    let Some(mut agent) = parsed.agent else {
        return Err(format!("Failed to parse saved agent: {path}"));
    };
    agent.project_path = if scope == "workspace" {
        workspace_path.map(ToOwned::to_owned)
    } else {
        None
    };
    Ok(agent)
}
