//! Agent browser tools (G8 Q5-1a): specs, strict validation, approval
//! metadata, handler wiring to `BrowserToolPort`, error mapping and bounded
//! model output formatting.
//!
//! Security invariants:
//! - Missing `BrowserToolPort` fails closed with `browser_not_available`
//!   before any browser action is attempted.
//! - Host-injected routing/ownership fields (`workspaceKey`,
//!   `remoteSessionId`, trusted window, browserId/generation, session id)
//!   never come from model input; they are built from [`ToolContext`].
//! - All navigation/write tools require approval; screenshot requires user
//!   interaction (asks even in Yolo); read-only tabs/snapshot stay read-only.
//! - Outputs are bounded (tabs <= 8 KiB, snapshot <= 16 KiB) and sanitized;
//!   a validated screenshot PNG is attached as a bounded `ToolModelContentBlock::Image`
//!   (<= 1.5 MiB base64) alongside the bounded metadata text summary. Error
//!   and cancellation paths never carry image bytes.

use std::sync::Arc;

use async_trait::async_trait;
use serde_json::{json, Map, Value};
use url::Url;

use crate::error::{CoreError, CoreErrorType, ToolError, ToolHandlerFailure};
use crate::tool::context::ToolContext;
use crate::tool::executor::ToolModelContentBlock;
use crate::tool::ports::{
    BrowserCloseResult, BrowserNavigationResult, BrowserNavigationStatus, BrowserPageState,
    BrowserScreenshotClip, BrowserScreenshotResult, BrowserSnapshotElement, BrowserSnapshotResult,
    BrowserTabSummary, BrowserTabsAction, BrowserTabsResult, BrowserToolAction, BrowserToolError,
    BrowserToolRequest, BrowserToolResponse, BrowserToolRoute,
};
use crate::tool::spec::{ToolHandler, ToolHandlerOutput, ToolSpec};
use crate::types::{RiskLevel, SideEffectScope, ToolMetadata, ToolPermissionPatternSource};

use super::support::{check_allowed_fields, handler_failure, with_timeout, PermBuilder};

pub const BROWSER_TABS_TOOL_NAME: &str = "browser_tabs";
pub const BROWSER_OPEN_TOOL_NAME: &str = "browser_open";
pub const BROWSER_NAVIGATE_TOOL_NAME: &str = "browser_navigate";
pub const BROWSER_BACK_TOOL_NAME: &str = "browser_back";
pub const BROWSER_FORWARD_TOOL_NAME: &str = "browser_forward";
pub const BROWSER_RELOAD_TOOL_NAME: &str = "browser_reload";
pub const BROWSER_SNAPSHOT_TOOL_NAME: &str = "browser_snapshot";
pub const BROWSER_SCREENSHOT_TOOL_NAME: &str = "browser_screenshot";
pub const BROWSER_CLOSE_TOOL_NAME: &str = "browser_close";

pub const MAX_BROWSER_URL_CHARS: usize = 2048;
pub const MAX_BROWSER_URL_BYTES: usize = 8 * 1024;
pub const MAX_TAB_ID_CHARS: usize = 256;
pub const MAX_TITLE_CHARS: usize = 512;
pub const MAX_TAB_TITLE_CHARS: usize = 200;
pub const MAX_TAB_URL_CHARS: usize = 1024;
pub const MAX_RESIDENCY_CHARS: usize = 64;
pub const MAX_SNAPSHOT_ID_CHARS: usize = 128;
pub const MAX_ELEMENT_REF_CHARS: usize = 64;
pub const MAX_ELEMENT_ROLE_CHARS: usize = 64;
pub const MAX_ELEMENT_NAME_CHARS: usize = 256;
pub const MAX_ELEMENT_VALUE_CHARS: usize = 256;
pub const MAX_IMAGE_REF_CHARS: usize = 128;
pub const MAX_ERROR_MESSAGE_CHARS: usize = 1000;
const MAX_ROUTE_FIELD_CHARS: usize = 256;

pub const DEFAULT_SNAPSHOT_MAX_ELEMENTS: u32 = 200;
pub const MAX_SNAPSHOT_MAX_ELEMENTS: u32 = 500;
pub const DEFAULT_SNAPSHOT_MAX_TEXT_CHARS: u32 = 16_384;
pub const MAX_SNAPSHOT_MAX_TEXT_CHARS: u32 = 16_384;

pub const MAX_TABS_OUTPUT_BYTES: usize = 8 * 1024;
pub const MAX_SNAPSHOT_OUTPUT_BYTES: usize = 16 * 1024;
pub const MAX_BROWSER_SMALL_OUTPUT_BYTES: usize = 8 * 1024;
pub const MAX_BROWSER_CLOSE_OUTPUT_BYTES: usize = 4 * 1024;

pub const MAX_SCREENSHOT_WIDTH_PX: u32 = 1920;
pub const MAX_SCREENSHOT_HEIGHT_PX: u32 = 1080;
/// Maximum declared/estimated raw PNG size accepted from the browser port.
pub const MAX_SCREENSHOT_BYTES: u64 = 5 * 1024 * 1024;
/// Maximum base64 characters attached to the model as an image block
/// (1.5 MiB, design §2.3). Bounds per-call model context growth; it is
/// separate from the text `max_output_bytes` budget and is never expanded.
pub const MAX_SCREENSHOT_MODEL_BASE64_CHARS: usize = 1_572_864;
pub const MAX_CLIP_DIMENSION: f64 = 7680.0;

const INVALID_RESPONSE_CODE: &str = "browser_invalid_response";
const INVALID_ROUTE_CODE: &str = "browser_invalid_route";
const CLOSE_FAILED_CODE: &str = "browser_close_failed";

const ALLOWED_STATE_RESIDENCY_VALUES: &[&str] = &[
    "liveVisible",
    "liveBackground",
    "suspendPending",
    "suspended",
    "restoring",
    "live-visible",
    "live-background",
    "suspend-pending",
];

const UNIX_LOCAL_PATH_PREFIXES: &[&str] = &[
    "/Users/",
    "/users/",
    "/home/",
    "/root/",
    "/opt/",
    "/mnt/",
    "/srv/",
    "/var/",
    "/tmp/",
    "/private/",
    "/etc/",
    "/Volumes/",
    "/workspace/",
    "/usr/",
    "/Library/",
    "/Applications/",
];

// -----------------------------------------------
// Input parsing and validation
// -----------------------------------------------

fn object_of(input: &Value) -> Result<&Map<String, Value>, String> {
    input
        .as_object()
        .ok_or_else(|| "Tool input must be an object".to_string())
}

fn parse_optional_bool(
    object: &Map<String, Value>,
    key: &str,
    default: bool,
) -> Result<bool, String> {
    match object.get(key) {
        None => Ok(default),
        Some(Value::Bool(value)) => Ok(*value),
        Some(_) => Err(format!("`{key}` must be a boolean")),
    }
}

fn validate_tab_id_value(raw: &str) -> Result<String, String> {
    if raw.trim().is_empty() {
        return Err("`tabId` must be a non-empty string".to_string());
    }
    if raw.chars().count() > MAX_TAB_ID_CHARS {
        return Err(format!(
            "`tabId` must be at most {MAX_TAB_ID_CHARS} characters"
        ));
    }
    if raw.chars().any(char::is_control) {
        return Err("`tabId` must not contain control characters".to_string());
    }
    Ok(raw.to_string())
}

fn parse_optional_tab_id(object: &Map<String, Value>) -> Result<Option<String>, String> {
    match object.get("tabId") {
        None => Ok(None),
        Some(Value::String(raw)) => validate_tab_id_value(raw).map(Some),
        Some(_) => Err("`tabId` must be a string".to_string()),
    }
}

fn parse_required_tab_id(object: &Map<String, Value>) -> Result<String, String> {
    match object.get("tabId") {
        None => Err("`tabId` is required".to_string()),
        Some(Value::String(raw)) => validate_tab_id_value(raw),
        Some(_) => Err("`tabId` must be a string".to_string()),
    }
}

/// Validate and normalize a browser navigation URL at the tool boundary.
///
/// Full URL policy (including workspace/preview rules) is enforced again by
/// the host `BrowserToolPort`, which owns `UrlPolicy`. This check fails fast
/// on unsupported schemes/credentials so the model gets a correctable error
/// before approval is requested.
fn parse_browser_url(raw: &str) -> Result<String, String> {
    if raw.chars().count() > MAX_BROWSER_URL_CHARS {
        return Err(format!(
            "`url` must be at most {MAX_BROWSER_URL_CHARS} characters"
        ));
    }
    if raw.chars().any(char::is_control) {
        return Err("`url` must not contain control characters".to_string());
    }
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("`url` must be a non-empty string".to_string());
    }
    if trimmed.eq_ignore_ascii_case("about:blank") {
        return Ok("about:blank".to_string());
    }
    let parsed = Url::parse(trimmed)
        .map_err(|_| "`url` must be a valid absolute http:// or https:// URL".to_string())?;
    match parsed.scheme() {
        "http" | "https" => {}
        other => {
            return Err(format!(
                "URL scheme `{other}:` is blocked; only http://, https:// and about:blank are allowed"
            ));
        }
    }
    if !parsed.username().is_empty() || parsed.password().is_some() {
        return Err("URLs with embedded credentials are blocked".to_string());
    }
    if parsed.host_str().map(str::is_empty).unwrap_or(true) {
        return Err("`url` must include a host".to_string());
    }
    let normalized = parsed.to_string();
    if normalized.chars().count() > MAX_BROWSER_URL_CHARS {
        return Err(format!(
            "`url` must be at most {MAX_BROWSER_URL_CHARS} characters after normalization"
        ));
    }
    if normalized.len() > MAX_BROWSER_URL_BYTES {
        return Err(format!(
            "`url` must be at most {MAX_BROWSER_URL_BYTES} bytes after normalization"
        ));
    }
    Ok(normalized)
}

fn parse_open_input(input: &Value) -> Result<(String, bool), String> {
    check_allowed_fields(input, &["url", "activate"])?;
    let object = object_of(input)?;
    let url = match object.get("url") {
        Some(Value::String(raw)) => parse_browser_url(raw)?,
        Some(_) => return Err("`url` must be a string".to_string()),
        None => return Err("`url` is required".to_string()),
    };
    let activate = parse_optional_bool(object, "activate", false)?;
    Ok((url, activate))
}

fn parse_navigate_input(input: &Value) -> Result<(Option<String>, String, bool), String> {
    check_allowed_fields(input, &["url", "tabId", "activate"])?;
    let object = object_of(input)?;
    let url = match object.get("url") {
        Some(Value::String(raw)) => parse_browser_url(raw)?,
        Some(_) => return Err("`url` must be a string".to_string()),
        None => return Err("`url` is required".to_string()),
    };
    let tab_id = parse_optional_tab_id(object)?;
    let activate = parse_optional_bool(object, "activate", false)?;
    Ok((tab_id, url, activate))
}

fn parse_tabs_input(input: &Value) -> Result<(BrowserTabsAction, Option<String>), String> {
    check_allowed_fields(input, &["action", "tabId"])?;
    let object = object_of(input)?;
    let action = match object.get("action") {
        None => BrowserTabsAction::List,
        Some(Value::String(raw)) => match raw.as_str() {
            "list" => BrowserTabsAction::List,
            "state" => BrowserTabsAction::State,
            _ => return Err("`action` must be \"list\" or \"state\"".to_string()),
        },
        Some(_) => return Err("`action` must be a string".to_string()),
    };
    let tab_id = parse_optional_tab_id(object)?;
    if action == BrowserTabsAction::List && tab_id.is_some() {
        return Err("`tabId` is only valid when `action` is \"state\"".to_string());
    }
    Ok((action, tab_id))
}

fn parse_tab_target_input(input: &Value, tool: &str) -> Result<Option<String>, String> {
    check_allowed_fields(input, &["tabId"])?;
    let object = object_of(input)?;
    let tab_id = parse_optional_tab_id(object)?;
    if tool == BROWSER_CLOSE_TOOL_NAME && tab_id.is_none() {
        return Err("`tabId` is required".to_string());
    }
    Ok(tab_id)
}

fn parse_close_input(input: &Value) -> Result<String, String> {
    check_allowed_fields(input, &["tabId"])?;
    let object = object_of(input)?;
    parse_required_tab_id(object)
}

fn parse_integer_in_range(
    object: &Map<String, Value>,
    key: &str,
    default: u32,
    min: u32,
    max: u32,
) -> Result<u32, String> {
    match object.get(key) {
        None => Ok(default),
        Some(value) => {
            let Some(number) = value.as_u64() else {
                return Err(format!(
                    "`{key}` must be an integer between {min} and {max}"
                ));
            };
            if !(u64::from(min)..=u64::from(max)).contains(&number) {
                return Err(format!(
                    "`{key}` must be an integer between {min} and {max}"
                ));
            }
            Ok(number as u32)
        }
    }
}

fn parse_snapshot_input(input: &Value) -> Result<(Option<String>, u32, bool, u32), String> {
    check_allowed_fields(
        input,
        &["tabId", "maxElements", "includeText", "maxTextChars"],
    )?;
    let object = object_of(input)?;
    let tab_id = parse_optional_tab_id(object)?;
    let max_elements = parse_integer_in_range(
        object,
        "maxElements",
        DEFAULT_SNAPSHOT_MAX_ELEMENTS,
        1,
        MAX_SNAPSHOT_MAX_ELEMENTS,
    )?;
    let include_text = parse_optional_bool(object, "includeText", true)?;
    let max_text_chars = parse_integer_in_range(
        object,
        "maxTextChars",
        DEFAULT_SNAPSHOT_MAX_TEXT_CHARS,
        1,
        MAX_SNAPSHOT_MAX_TEXT_CHARS,
    )?;
    Ok((tab_id, max_elements, include_text, max_text_chars))
}

fn parse_clip_value(value: &Value) -> Result<BrowserScreenshotClip, String> {
    let Some(object) = value.as_object() else {
        return Err("`clip` must be an object with x, y, width and height".to_string());
    };
    for key in object.keys() {
        if !["x", "y", "width", "height"].contains(&key.as_str()) {
            return Err(format!("Unknown input field: clip.{key}"));
        }
    }
    let number = |key: &str| -> Result<f64, String> {
        match object.get(key) {
            Some(Value::Number(number)) => number
                .as_f64()
                .filter(|value| value.is_finite())
                .ok_or_else(|| format!("`clip.{key}` must be a finite number")),
            Some(_) => Err(format!("`clip.{key}` must be a number")),
            None => Err(format!("`clip.{key}` is required")),
        }
    };
    let x = number("x")?;
    let y = number("y")?;
    let width = number("width")?;
    let height = number("height")?;
    if x < 0.0 || y < 0.0 {
        return Err("`clip.x` and `clip.y` must be >= 0".to_string());
    }
    if x > MAX_CLIP_DIMENSION || y > MAX_CLIP_DIMENSION {
        return Err(format!(
            "`clip.x` and `clip.y` must be <= {MAX_CLIP_DIMENSION}"
        ));
    }
    if width <= 0.0 || height <= 0.0 {
        return Err("`clip.width` and `clip.height` must be > 0".to_string());
    }
    if width > MAX_CLIP_DIMENSION || height > MAX_CLIP_DIMENSION {
        return Err(format!(
            "`clip.width` and `clip.height` must be <= {MAX_CLIP_DIMENSION}"
        ));
    }
    Ok(BrowserScreenshotClip {
        x,
        y,
        width,
        height,
    })
}

fn parse_screenshot_input(
    input: &Value,
) -> Result<(Option<String>, Option<BrowserScreenshotClip>, bool), String> {
    check_allowed_fields(input, &["tabId", "clip", "fullPage"])?;
    let object = object_of(input)?;
    let tab_id = parse_optional_tab_id(object)?;
    let clip = match object.get("clip") {
        None => None,
        Some(value) => Some(parse_clip_value(value)?),
    };
    if clip.is_some() && object.get("fullPage") == Some(&json!(true)) {
        return Err("`clip` cannot be combined with `fullPage: true`".to_string());
    }
    let full_page = parse_optional_bool(object, "fullPage", false)?;
    Ok((tab_id, clip, full_page))
}

// -----------------------------------------------
// Error mapping (model-safe, structured)
// -----------------------------------------------

fn is_path_boundary(previous: Option<char>) -> bool {
    match previous {
        None => true,
        Some(character) => {
            !(character.is_alphanumeric()
                || character == '_'
                || character == '.'
                || character == '-')
        }
    }
}

fn is_path_stop(character: char) -> bool {
    matches!(
        character,
        '"' | '\'' | '`' | '<' | '>' | '|' | ',' | ';' | ')' | ']' | '}' | '\r' | '\n'
    )
}

fn path_prefix_len(chars: &[char], index: usize) -> Option<usize> {
    let previous = index.checked_sub(1).and_then(|i| chars.get(i)).copied();
    if !is_path_boundary(previous) {
        return None;
    }
    let remaining = &chars[index..];
    if remaining.len() >= 3
        && remaining[0].is_ascii_alphabetic()
        && remaining[1] == ':'
        && (remaining[2] == '\\' || remaining[2] == '/')
    {
        return Some(3);
    }
    if remaining.len() >= 3
        && remaining[0] == '\\'
        && remaining[1] == '\\'
        && remaining[2] != '\\'
        && !remaining[2].is_whitespace()
    {
        return Some(2);
    }
    if remaining.first() == Some(&'/') {
        let candidate: String = remaining.iter().take(32).collect();
        for prefix in UNIX_LOCAL_PATH_PREFIXES {
            if candidate.starts_with(prefix) {
                return Some(prefix.chars().count());
            }
        }
    }
    None
}

fn path_continues_after_space(previous: char, next_token: &str) -> bool {
    if previous == '/' || previous == '\\' {
        return true;
    }
    !next_token.is_empty()
        && (next_token.contains('/') || next_token.contains('\\') || next_token.contains('.'))
}

/// Redact local filesystem paths (drive, UNC and common Unix roots) from
/// error text, including paths with spaces, without touching ordinary prose.
fn redact_local_paths(text: &str) -> String {
    let chars: Vec<char> = text.chars().collect();
    let mut output = String::with_capacity(text.len());
    let mut index = 0usize;
    while index < chars.len() {
        let Some(prefix_len) = path_prefix_len(&chars, index) else {
            output.push(chars[index]);
            index += 1;
            continue;
        };
        let mut end = index + prefix_len;
        while end < chars.len() {
            let character = chars[end];
            if is_path_stop(character) {
                break;
            }
            if character == ' ' || character == '\t' {
                let previous = chars[end - 1];
                let mut next = end + 1;
                while next < chars.len() && (chars[next] == ' ' || chars[next] == '\t') {
                    next += 1;
                }
                if next >= chars.len() || is_path_stop(chars[next]) {
                    break;
                }
                let mut token_end = next;
                while token_end < chars.len()
                    && !is_path_stop(chars[token_end])
                    && chars[token_end] != ' '
                    && chars[token_end] != '\t'
                {
                    token_end += 1;
                }
                let token: String = chars[next..token_end].iter().collect();
                if !path_continues_after_space(previous, &token) {
                    break;
                }
                end = next;
                continue;
            }
            end += 1;
        }
        output.push_str("<path>");
        index = end;
    }
    output
}

fn sanitize_error_code(raw: &str) -> String {
    let trimmed = raw.trim();
    let valid = !trimmed.is_empty()
        && trimmed.len() <= 64
        && trimmed.as_bytes()[0].is_ascii_lowercase()
        && trimmed
            .bytes()
            .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'_');
    if valid {
        trimmed.to_string()
    } else {
        "browser_error".to_string()
    }
}

fn sanitize_error_message(raw: &str) -> String {
    let mut cleaned = String::with_capacity(raw.len().min(MAX_ERROR_MESSAGE_CHARS * 4));
    for character in raw.chars().take(MAX_ERROR_MESSAGE_CHARS * 16) {
        if character.is_control() {
            cleaned.push(' ');
        } else {
            cleaned.push(character);
        }
    }
    let redacted = redact_local_paths(cleaned.trim());
    if redacted.chars().count() > MAX_ERROR_MESSAGE_CHARS {
        let mut truncated: String = redacted.chars().take(MAX_ERROR_MESSAGE_CHARS).collect();
        truncated.push_str("...");
        truncated
    } else {
        redacted
    }
}

/// Sanitize host-provided structured details: only a small object of scalar
/// values survives (string values are path-redacted and bounded).
fn sanitize_error_details(details: &Value) -> Option<Value> {
    let object = details.as_object()?;
    if object.is_empty() || object.len() > 16 {
        return None;
    }
    let mut clean = Map::new();
    for (key, value) in object.iter().take(16) {
        let key_ok = !key.is_empty()
            && key.len() <= 40
            && key.chars().all(|character| {
                character.is_ascii_alphanumeric() || character == '_' || character == '-'
            });
        if !key_ok {
            continue;
        }
        let clean_value = match value {
            Value::Null => Value::Null,
            Value::Bool(boolean) => Value::Bool(*boolean),
            Value::Number(number) => Value::Number(number.clone()),
            Value::String(text) => {
                let mut clipped = sanitize_error_message(text);
                if clipped.chars().count() > 256 {
                    clipped = clipped.chars().take(256).collect();
                }
                Value::String(clipped)
            }
            _ => continue,
        };
        clean.insert(key.clone(), clean_value);
    }
    if clean.is_empty() {
        None
    } else {
        Some(Value::Object(clean))
    }
}

fn map_browser_error(error: BrowserToolError) -> ToolError {
    let code = sanitize_error_code(&error.code);
    let mut message = sanitize_error_message(&error.message);
    if message.is_empty() {
        message = "browser tool execution failed".to_string();
    }
    let error_type = match code.as_str() {
        BrowserToolError::BROWSER_NOT_AVAILABLE | INVALID_ROUTE_CODE => {
            CoreErrorType::ConfigurationError
        }
        BrowserToolError::CANCELLED => CoreErrorType::ToolCancelled,
        BrowserToolError::ACTION_TIMEOUT | BrowserToolError::ATTACH_TIMEOUT => {
            CoreErrorType::ToolTimeout
        }
        BrowserToolError::PERMISSION_DENIED => CoreErrorType::PermissionDenied,
        _ => CoreErrorType::ToolExecutionFailed,
    };
    let recoverable = if error_type == CoreErrorType::ConfigurationError {
        false
    } else {
        error
            .recoverable
            .unwrap_or(!matches!(error_type, CoreErrorType::ConfigurationError))
    };
    let retryable = error.retryable.unwrap_or(false);
    let mut browser_context = Map::new();
    browser_context.insert("code".to_string(), Value::String(code.clone()));
    if let Some(details) = error.details.as_ref().and_then(sanitize_error_details) {
        browser_context.insert("details".to_string(), details);
    }
    let full_message = format!("{code}: {message}");
    let core = CoreError::new(error_type, full_message)
        .code(code)
        .recoverable(recoverable)
        .retryable(retryable)
        .context(json!({ "browserToolError": Value::Object(browser_context) }));
    ToolError::Core(core)
}

fn browser_invalid_response(tool: &str, detail: &str) -> ToolError {
    map_browser_error(BrowserToolError::new(
        INVALID_RESPONSE_CODE,
        format!("{tool} received an invalid result from the browser runtime: {detail}"),
    ))
}

// -----------------------------------------------
// Request routing and execution
// -----------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum BrowserToolKind {
    Tabs,
    Open,
    Navigate,
    Back,
    Forward,
    Reload,
    Snapshot,
    Screenshot,
    Close,
}

impl BrowserToolKind {
    fn tool_name(self) -> &'static str {
        match self {
            Self::Tabs => BROWSER_TABS_TOOL_NAME,
            Self::Open => BROWSER_OPEN_TOOL_NAME,
            Self::Navigate => BROWSER_NAVIGATE_TOOL_NAME,
            Self::Back => BROWSER_BACK_TOOL_NAME,
            Self::Forward => BROWSER_FORWARD_TOOL_NAME,
            Self::Reload => BROWSER_RELOAD_TOOL_NAME,
            Self::Snapshot => BROWSER_SNAPSHOT_TOOL_NAME,
            Self::Screenshot => BROWSER_SCREENSHOT_TOOL_NAME,
            Self::Close => BROWSER_CLOSE_TOOL_NAME,
        }
    }

    fn parse_action(self, input: &Value) -> Result<BrowserToolAction, String> {
        match self {
            Self::Tabs => {
                let (action, tab_id) = parse_tabs_input(input)?;
                Ok(BrowserToolAction::Tabs { action, tab_id })
            }
            Self::Open => {
                let (url, activate) = parse_open_input(input)?;
                Ok(BrowserToolAction::Open { url, activate })
            }
            Self::Navigate => {
                let (tab_id, url, activate) = parse_navigate_input(input)?;
                Ok(BrowserToolAction::Navigate {
                    tab_id,
                    url,
                    activate,
                })
            }
            Self::Back => {
                let tab_id = parse_tab_target_input(input, self.tool_name())?;
                Ok(BrowserToolAction::Back { tab_id })
            }
            Self::Forward => {
                let tab_id = parse_tab_target_input(input, self.tool_name())?;
                Ok(BrowserToolAction::Forward { tab_id })
            }
            Self::Reload => {
                let tab_id = parse_tab_target_input(input, self.tool_name())?;
                Ok(BrowserToolAction::Reload { tab_id })
            }
            Self::Snapshot => {
                let (tab_id, max_elements, include_text, max_text_chars) =
                    parse_snapshot_input(input)?;
                Ok(BrowserToolAction::Snapshot {
                    tab_id,
                    max_elements,
                    include_text,
                    max_text_chars,
                })
            }
            Self::Screenshot => {
                let (tab_id, clip, full_page) = parse_screenshot_input(input)?;
                Ok(BrowserToolAction::Screenshot {
                    tab_id,
                    clip,
                    full_page,
                })
            }
            Self::Close => {
                let tab_id = parse_close_input(input)?;
                Ok(BrowserToolAction::Close { tab_id })
            }
        }
    }

    fn validate_input(self, input: &Value) -> Result<(), ToolHandlerFailure> {
        self.parse_action(input)
            .map(|_| ())
            .map_err(|message| ToolHandlerFailure::new(1, message))
    }
}

fn browser_invalid_route(field: &str) -> ToolError {
    map_browser_error(BrowserToolError::new(
        INVALID_ROUTE_CODE,
        format!("browser tool route field `{field}` is missing or invalid"),
    ))
}

fn normalize_route_field(field: &str, raw: &str) -> Result<String, ToolError> {
    let trimmed = raw.trim();
    if trimmed.is_empty()
        || trimmed.chars().any(char::is_control)
        || trimmed.chars().count() > MAX_ROUTE_FIELD_CHARS
    {
        return Err(browser_invalid_route(field));
    }
    Ok(trimmed.to_string())
}

fn build_route(context: &ToolContext) -> Result<BrowserToolRoute, ToolError> {
    let workspace_key = context
        .browser_workspace_key
        .as_deref()
        .ok_or_else(|| browser_invalid_route("workspaceKey"))
        .and_then(|raw| normalize_route_field("workspaceKey", raw))?;
    let remote_session_id = match context.browser_remote_session_id.as_deref() {
        Some(raw) => Some(normalize_route_field("remoteSessionId", raw)?),
        None => None,
    };
    let trusted_window_label = match context.browser_trusted_window_label.as_deref() {
        Some(raw) => Some(normalize_route_field("trustedWindowLabel", raw)?),
        None => None,
    };
    Ok(BrowserToolRoute {
        session_id: context.session_id.clone(),
        workspace_root: context.workspace_root.to_string_lossy().into_owned(),
        workspace_key: Some(workspace_key),
        remote_session_id,
        trusted_window_label,
        turn_id: context.turn_id.clone(),
        tool_call_id: context.tool_call_id.clone(),
        trace_id: context.trace_id.clone(),
    })
}

fn cancelled_error() -> ToolError {
    map_browser_error(BrowserToolError::new(
        BrowserToolError::CANCELLED,
        "Browser tool execution was cancelled",
    ))
}

struct BrowserToolHandler {
    kind: BrowserToolKind,
}

#[async_trait]
impl ToolHandler for BrowserToolHandler {
    async fn handle(&self, input: Value, context: &ToolContext) -> Result<Value, ToolError> {
        let action = self
            .kind
            .parse_action(&input)
            .map_err(|message| handler_failure(1, message))?;
        execute_browser_action(self.kind, action, context)
            .await
            .map(|result| result.output)
    }

    async fn handle_with_content(
        &self,
        input: Value,
        context: &ToolContext,
    ) -> Result<ToolHandlerOutput, ToolError> {
        let action = self
            .kind
            .parse_action(&input)
            .map_err(|message| handler_failure(1, message))?;
        execute_browser_action(self.kind, action, context).await
    }
}

async fn execute_browser_action(
    kind: BrowserToolKind,
    action: BrowserToolAction,
    context: &ToolContext,
) -> Result<ToolHandlerOutput, ToolError> {
    // Fail closed before touching the runtime when no host port is injected.
    let Some(port) = context.ports.browser.clone() else {
        return Err(map_browser_error(BrowserToolError::browser_not_available()));
    };
    if context.cancel.is_cancelled() {
        return Err(cancelled_error());
    }
    let route = build_route(context)?;
    let action_snapshot = action.clone();
    let request = BrowserToolRequest { route, action };
    let response = tokio::select! {
        biased;
        _ = context.cancel.cancelled() => return Err(cancelled_error()),
        result = port.execute(request, context) => result.map_err(map_browser_error)?,
    };
    render_tool_response(kind, &action_snapshot, response)
}

// -----------------------------------------------
// Output formatting, sanitization and budgets
// -----------------------------------------------

fn clamp_single_line(raw: &str, max_chars: usize, truncated: &mut bool) -> String {
    let mut output = String::with_capacity(raw.len().min(max_chars.saturating_mul(4)));
    let mut count = 0usize;
    for character in raw.chars() {
        if count >= max_chars {
            *truncated = true;
            break;
        }
        match character {
            '\n' | '\r' | '\t' => output.push(' '),
            _ if character.is_control() => continue,
            _ => output.push(character),
        }
        count += 1;
    }
    output
}

fn clamp_text(raw: &str, max_chars: usize, truncated: &mut bool) -> String {
    let mut output = String::with_capacity(raw.len().min(max_chars.saturating_mul(4)));
    let mut count = 0usize;
    for character in raw.chars() {
        if count >= max_chars {
            *truncated = true;
            break;
        }
        match character {
            '\n' | '\r' | '\t' => output.push(character),
            _ if character.is_control() => continue,
            _ => output.push(character),
        }
        count += 1;
    }
    output
}

fn residency_value(raw: &str, truncated: &mut bool) -> Option<String> {
    let cleaned = clamp_single_line(raw, MAX_RESIDENCY_CHARS, truncated);
    let trimmed = cleaned.trim();
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed.to_string())
    }
}

fn render_page_state(state: &BrowserPageState, truncated: &mut bool) -> Value {
    let mut object = Map::new();
    object.insert(
        "url".to_string(),
        json!(clamp_single_line(
            &state.url,
            MAX_BROWSER_URL_CHARS,
            truncated
        )),
    );
    object.insert(
        "title".to_string(),
        json!(clamp_single_line(&state.title, MAX_TITLE_CHARS, truncated)),
    );
    object.insert("loading".to_string(), json!(state.loading));
    if let Some(residency) = state.residency.as_deref() {
        if let Some(cleaned) = residency_value(residency, truncated) {
            object.insert("residency".to_string(), json!(cleaned));
        }
    }
    if let Some(can_go_back) = state.can_go_back {
        object.insert("canGoBack".to_string(), json!(can_go_back));
    }
    if let Some(can_go_forward) = state.can_go_forward {
        object.insert("canGoForward".to_string(), json!(can_go_forward));
    }
    Value::Object(object)
}

fn navigation_status_str(status: BrowserNavigationStatus) -> &'static str {
    match status {
        BrowserNavigationStatus::Started => "started",
        BrowserNavigationStatus::Completed => "completed",
        BrowserNavigationStatus::Timeout => "timeout",
    }
}

fn validate_response_id(
    tool: &str,
    field: &str,
    raw: &str,
    max_chars: usize,
) -> Result<String, ToolError> {
    if raw.trim().is_empty() {
        return Err(browser_invalid_response(tool, &format!("missing {field}")));
    }
    if raw.chars().any(char::is_control) {
        return Err(browser_invalid_response(
            tool,
            &format!("{field} contains control characters"),
        ));
    }
    if raw.chars().count() > max_chars {
        return Err(browser_invalid_response(
            tool,
            &format!("{field} exceeds {max_chars} characters"),
        ));
    }
    Ok(raw.to_string())
}

fn resolve_tab_id(
    tool: &str,
    response_tab_id: &str,
    requested_tab_id: Option<&str>,
) -> Result<String, ToolError> {
    let cleaned = validate_response_id(tool, "tab id", response_tab_id, MAX_TAB_ID_CHARS)?;
    if let Some(requested) = requested_tab_id {
        if cleaned != requested {
            return Err(browser_invalid_response(
                tool,
                "tab id does not match the requested tab",
            ));
        }
    }
    Ok(cleaned)
}

fn is_allowed_state_residency(value: &str) -> bool {
    ALLOWED_STATE_RESIDENCY_VALUES.contains(&value)
}

fn validate_page_state(tool: &str, state: &BrowserPageState) -> Result<(), ToolError> {
    let url = state.url.trim();
    if url.is_empty()
        || state.url.chars().any(char::is_control)
        || !(url.eq_ignore_ascii_case("about:blank") || {
            Url::parse(url).is_ok_and(|parsed| {
                matches!(parsed.scheme(), "http" | "https")
                    && parsed.host_str().is_some_and(|host| !host.is_empty())
            })
        })
    {
        return Err(browser_invalid_response(
            tool,
            "missing or invalid state url",
        ));
    }
    let Some(residency) = state.residency.as_deref() else {
        return Err(browser_invalid_response(tool, "missing state residency"));
    };
    let trimmed = residency.trim();
    if trimmed.is_empty()
        || residency.chars().any(char::is_control)
        || !is_allowed_state_residency(trimmed)
    {
        return Err(browser_invalid_response(tool, "invalid state residency"));
    }
    Ok(())
}

fn render_navigation_result(
    tool: &str,
    requested_tab_id: Option<&str>,
    result: BrowserNavigationResult,
    require_navigation: bool,
) -> Result<Value, ToolError> {
    let mut truncated = false;
    let tab_id = resolve_tab_id(tool, &result.tab_id, requested_tab_id)?;
    validate_page_state(tool, &result.state)?;
    if require_navigation && result.navigation.is_none() {
        return Err(browser_invalid_response(tool, "missing navigation status"));
    }
    let mut object = Map::new();
    object.insert("ok".to_string(), json!(true));
    object.insert("tabId".to_string(), json!(tab_id));
    object.insert(
        "state".to_string(),
        render_page_state(&result.state, &mut truncated),
    );
    if let Some(status) = result.navigation {
        object.insert(
            "navigation".to_string(),
            json!({ "status": navigation_status_str(status) }),
        );
    }
    if let Some(visible) = result.visible {
        object.insert("visible".to_string(), json!(visible));
    }
    if truncated {
        object.insert("truncated".to_string(), json!(true));
    }
    let mut value = Value::Object(object);
    let mut serialized = serialize_json(&value);
    for _ in 0..256 {
        if serialized.len() <= MAX_BROWSER_SMALL_OUTPUT_BYTES {
            break;
        }
        let mut changed = false;
        if let Some(state) = value.get_mut("state").and_then(Value::as_object_mut) {
            changed = shrink_json_string_field(state, "url", 0).is_some()
                || shrink_json_string_field(state, "title", 0).is_some();
        }
        if !changed {
            break;
        }
        if let Some(object) = value.as_object_mut() {
            object.insert("truncated".to_string(), json!(true));
        }
        serialized = serialize_json(&value);
    }
    if serialized.len() > MAX_BROWSER_SMALL_OUTPUT_BYTES {
        return Err(browser_invalid_response(
            tool,
            "navigation result exceeded the output budget",
        ));
    }
    Ok(value)
}

fn render_tabs_output(
    action: BrowserTabsAction,
    requested_tab_id: Option<&str>,
    result: BrowserTabsResult,
) -> Result<Value, ToolError> {
    let mut truncated = false;
    let mut object = Map::new();
    object.insert("ok".to_string(), json!(true));
    if let Some(active_tab_id) = result.active_tab_id.as_deref() {
        let cleaned = validate_response_id(
            BROWSER_TABS_TOOL_NAME,
            "active tab id",
            active_tab_id,
            MAX_TAB_ID_CHARS,
        )?;
        object.insert("activeTabId".to_string(), json!(cleaned));
    }
    if action == BrowserTabsAction::State {
        let Some(response_tab_id) = result.tab_id.as_deref() else {
            return Err(browser_invalid_response(
                BROWSER_TABS_TOOL_NAME,
                "missing tab id for action=state",
            ));
        };
        let cleaned = resolve_tab_id(BROWSER_TABS_TOOL_NAME, response_tab_id, requested_tab_id)?;
        object.insert("tabId".to_string(), json!(cleaned));
        let Some(state) = result.state else {
            return Err(browser_invalid_response(
                BROWSER_TABS_TOOL_NAME,
                "missing tab state for action=state",
            ));
        };
        validate_page_state(BROWSER_TABS_TOOL_NAME, &state)?;
        object.insert(
            "state".to_string(),
            render_page_state(&state, &mut truncated),
        );
    }
    let mut tabs = Vec::with_capacity(result.tabs.len());
    for tab in result.tabs {
        tabs.push(render_tab_summary(tab, &mut truncated));
    }
    object.insert("tabs".to_string(), Value::Array(tabs));
    if truncated {
        object.insert("truncated".to_string(), json!(true));
    }
    let mut value = Value::Object(object);
    finalize_tabs_budget(&mut value);
    Ok(value)
}

fn render_tab_summary(tab: BrowserTabSummary, truncated: &mut bool) -> Value {
    let tab_id = clamp_single_line(&tab.tab_id, MAX_TAB_ID_CHARS, truncated);
    let title = clamp_single_line(&tab.title, MAX_TAB_TITLE_CHARS, truncated);
    let url = clamp_single_line(&tab.url, MAX_TAB_URL_CHARS, truncated);
    let mut object = Map::new();
    object.insert("tabId".to_string(), json!(tab_id));
    object.insert("title".to_string(), json!(title));
    object.insert("url".to_string(), json!(url));
    object.insert("loading".to_string(), json!(tab.loading));
    if let Some(residency) = tab.residency.as_deref() {
        if let Some(cleaned) = residency_value(residency, truncated) {
            object.insert("residency".to_string(), json!(cleaned));
        }
    }
    object.insert("selected".to_string(), json!(tab.selected));
    object.insert("active".to_string(), json!(tab.active));
    Value::Object(object)
}

fn serialize_json(value: &Value) -> String {
    serde_json::to_string(value).unwrap_or_else(|_| "{}".to_string())
}

fn json_byte_len(value: &Value) -> usize {
    serialize_json(value).len()
}

fn json_string_len(text: &str) -> usize {
    serde_json::to_string(text)
        .map(|serialized| serialized.len())
        .unwrap_or_else(|_| text.len() + 2)
}

/// Halve a JSON string field (never below `min_chars`), returning the exact
/// number of serialized bytes saved so budget loops do not need to re-encode
/// the whole document on every step.
fn shrink_json_string_field(
    object: &mut Map<String, Value>,
    key: &str,
    min_chars: usize,
) -> Option<usize> {
    let Value::String(text) = object.get_mut(key)? else {
        return None;
    };
    let chars = text.chars().count();
    if chars <= min_chars {
        return None;
    }
    let next_len = if min_chars == 0 && chars > 0 {
        chars / 2
    } else {
        (chars / 2).max(min_chars)
    };
    if next_len >= chars {
        return None;
    }
    let old_len = json_string_len(text);
    *text = text.chars().take(next_len).collect();
    let new_len = json_string_len(text);
    Some(old_len.saturating_sub(new_len))
}

fn shrink_last_tab_field(value: &mut Value) -> Option<usize> {
    let object = value.as_object_mut()?;
    let Value::Array(tabs) = object.get_mut("tabs")? else {
        return None;
    };
    let tab = tabs.last_mut()?.as_object_mut()?;
    for key in ["title", "url"] {
        if let Some(saved) = shrink_json_string_field(tab, key, 0) {
            return Some(saved);
        }
    }
    None
}

fn shrink_tabs_state_field(value: &mut Value) -> Option<usize> {
    let object = value.as_object_mut()?;
    if let Some(state) = object.get_mut("state").and_then(Value::as_object_mut) {
        for key in ["url", "title"] {
            if let Some(saved) = shrink_json_string_field(state, key, 0) {
                return Some(saved);
            }
        }
    }
    shrink_json_string_field(object, "activeTabId", 0)
}

fn budget_tabs_output(value: &mut Value, budget: usize) -> bool {
    let mut modified = false;
    let mut length = json_byte_len(value);
    if length <= budget {
        return false;
    }
    for _ in 0..2048 {
        if length <= budget {
            break;
        }
        let mut popped = None;
        if let Some(object) = value.as_object_mut() {
            if let Some(Value::Array(tabs)) = object.get_mut("tabs") {
                if tabs.len() > 1 {
                    if let Some(removed) = tabs.pop() {
                        let removed_len = serde_json::to_string(&removed)
                            .map(|serialized| serialized.len())
                            .unwrap_or(0);
                        popped = Some(removed_len + 1);
                    }
                }
            }
        }
        if let Some(saved) = popped {
            length = length.saturating_sub(saved);
            modified = true;
            continue;
        }
        if let Some(saved) = shrink_last_tab_field(value) {
            length = length.saturating_sub(saved);
            modified = true;
            continue;
        }
        if let Some(saved) = shrink_tabs_state_field(value) {
            length = length.saturating_sub(saved);
            modified = true;
            continue;
        }
        let mut cleared = false;
        if let Some(object) = value.as_object_mut() {
            if let Some(Value::Array(tabs)) = object.get_mut("tabs") {
                if !tabs.is_empty() {
                    tabs.clear();
                    cleared = true;
                }
            }
        }
        if cleared {
            length = json_byte_len(value);
            modified = true;
            continue;
        }
        break;
    }
    modified
}

fn finalize_tabs_budget(value: &mut Value) {
    if budget_tabs_output(value, MAX_TABS_OUTPUT_BYTES) {
        if let Some(object) = value.as_object_mut() {
            object.insert("truncated".to_string(), json!(true));
        }
        let _ = budget_tabs_output(value, MAX_TABS_OUTPUT_BYTES);
    }
}

fn render_snapshot_output(
    tool: &str,
    requested_tab_id: Option<&str>,
    max_elements: u32,
    include_text: bool,
    max_text_chars: u32,
    result: BrowserSnapshotResult,
) -> Result<Value, ToolError> {
    let mut truncated = result.truncated;
    let tab_id = resolve_tab_id(tool, &result.tab_id, requested_tab_id)?;
    let snapshot_id = validate_response_id(
        tool,
        "snapshotId",
        &result.snapshot_id,
        MAX_SNAPSHOT_ID_CHARS,
    )?;
    let element_limit = (max_elements as usize).min(MAX_SNAPSHOT_MAX_ELEMENTS as usize);
    let text_limit = (max_text_chars as usize).min(MAX_SNAPSHOT_MAX_TEXT_CHARS as usize);
    if result.elements.len() > element_limit {
        truncated = true;
    }
    let mut elements = Vec::new();
    for element in result.elements.into_iter().take(element_limit) {
        if let Some(cleaned) = render_snapshot_element(tool, element, &mut truncated)? {
            elements.push(cleaned);
        }
    }
    let mut object = Map::new();
    object.insert("ok".to_string(), json!(true));
    object.insert("tabId".to_string(), json!(tab_id));
    object.insert(
        "url".to_string(),
        json!(clamp_single_line(
            &result.url,
            MAX_BROWSER_URL_CHARS,
            &mut truncated
        )),
    );
    object.insert(
        "title".to_string(),
        json!(clamp_single_line(
            &result.title,
            MAX_TITLE_CHARS,
            &mut truncated
        )),
    );
    if include_text {
        object.insert(
            "text".to_string(),
            json!(clamp_text(&result.text, text_limit, &mut truncated)),
        );
    }
    object.insert("elements".to_string(), Value::Array(elements));
    object.insert("snapshotId".to_string(), json!(snapshot_id));
    object.insert("truncated".to_string(), json!(truncated));
    let mut value = Value::Object(object);
    finalize_snapshot_budget(&mut value);
    Ok(value)
}

fn is_sensitive_snapshot_field(role: &str, name: &str) -> bool {
    let role_lower = role.trim().to_ascii_lowercase();
    let name_lower = name.trim().to_ascii_lowercase();
    let role_sensitive = role_lower == "password"
        || role_lower.starts_with("password")
        || role_lower.contains("password")
        || role_lower == "passwd";
    let name_sensitive = name_lower.contains("password")
        || name_lower.contains("passwd")
        || name_lower.contains("passcode")
        || name_lower.contains("passphrase")
        || name_lower.contains("contrase")
        || name_lower.contains("passwort")
        || name_lower.contains("senha")
        || name_lower.contains("пароль")
        || name.contains("密码")
        || name.contains("口令")
        || name.contains("密碼")
        || name.contains("パスワード");
    role_sensitive || name_sensitive
}

fn render_snapshot_element(
    tool: &str,
    element: BrowserSnapshotElement,
    truncated: &mut bool,
) -> Result<Option<Value>, ToolError> {
    if element.ref_id.trim().is_empty() {
        return Ok(None);
    }
    let ref_id = validate_response_id(tool, "element ref", &element.ref_id, MAX_ELEMENT_REF_CHARS)?;
    let role = clamp_single_line(&element.role, MAX_ELEMENT_ROLE_CHARS, truncated);
    let name = clamp_single_line(&element.name, MAX_ELEMENT_NAME_CHARS, truncated);
    let mut object = Map::new();
    object.insert("ref".to_string(), json!(ref_id));
    object.insert("role".to_string(), json!(role.clone()));
    object.insert("name".to_string(), json!(name.clone()));
    // Defense in depth: never surface password field values even if the host
    // snapshot script failed to mask them.
    if let Some(value) = element.value {
        if !is_sensitive_snapshot_field(&role, &name) {
            let cleaned = clamp_single_line(&value, MAX_ELEMENT_VALUE_CHARS, truncated);
            object.insert("value".to_string(), json!(cleaned));
        }
    }
    if let Some(bounds) = element.bounds {
        if bounds.x.is_finite()
            && bounds.y.is_finite()
            && bounds.width.is_finite()
            && bounds.height.is_finite()
        {
            object.insert(
                "bounds".to_string(),
                json!({
                    "x": bounds.x,
                    "y": bounds.y,
                    "width": bounds.width,
                    "height": bounds.height
                }),
            );
        }
    }
    if let Some(enabled) = element.enabled {
        object.insert("enabled".to_string(), json!(enabled));
    }
    Ok(Some(Value::Object(object)))
}

fn shrink_snapshot_once(value: &mut Value) -> Option<usize> {
    let object = value.as_object_mut()?;
    let text_chars = object
        .get("text")
        .and_then(Value::as_str)
        .map(|text| text.chars().count())
        .unwrap_or(0);
    if text_chars > 1024 {
        if let Some(Value::String(text)) = object.get_mut("text") {
            let next_len = (text_chars / 2).max(1024);
            let old_len = json_string_len(text);
            *text = text.chars().take(next_len).collect();
            let new_len = json_string_len(text);
            return Some(old_len.saturating_sub(new_len));
        }
    }
    if let Some(Value::Array(elements)) = object.get_mut("elements") {
        if !elements.is_empty() {
            let was_single = elements.len() == 1;
            let removed = elements.pop()?;
            let removed_len = serde_json::to_string(&removed)
                .map(|serialized| serialized.len())
                .unwrap_or(0);
            return Some(if was_single {
                removed_len
            } else {
                removed_len + 1
            });
        }
    }
    if text_chars > 0 {
        if let Some(saved) = shrink_json_string_field(object, "text", 0) {
            return Some(saved);
        }
    }
    for key in ["title", "url"] {
        if let Some(saved) = shrink_json_string_field(object, key, 0) {
            return Some(saved);
        }
    }
    None
}

fn budget_snapshot_output(value: &mut Value, budget: usize) -> bool {
    let mut modified = false;
    let mut length = json_byte_len(value);
    if length <= budget {
        return false;
    }
    for _ in 0..4096 {
        if length <= budget {
            break;
        }
        let Some(saved) = shrink_snapshot_once(value) else {
            break;
        };
        length = length.saturating_sub(saved);
        modified = true;
    }
    modified
}

fn finalize_snapshot_budget(value: &mut Value) {
    if budget_snapshot_output(value, MAX_SNAPSHOT_OUTPUT_BYTES) {
        if let Some(object) = value.as_object_mut() {
            object.insert("truncated".to_string(), json!(true));
        }
        let _ = budget_snapshot_output(value, MAX_SNAPSHOT_OUTPUT_BYTES);
    }
}

fn is_plausible_base64(data: &str) -> bool {
    if data.is_empty() || data.len() % 4 == 1 {
        return false;
    }
    let eq_start = data.find('=').unwrap_or(data.len());
    let padding = data.len() - eq_start;
    if padding > 2 || !data[eq_start..].bytes().all(|byte| byte == b'=') {
        return false;
    }
    data[..eq_start]
        .bytes()
        .all(|byte| byte.is_ascii_alphanumeric() || byte == b'+' || byte == b'/')
}

fn is_safe_image_ref(value: &str) -> bool {
    let bytes = value.as_bytes();
    !bytes.is_empty()
        && bytes.len() <= MAX_IMAGE_REF_CHARS
        && bytes[0].is_ascii_alphanumeric()
        && bytes
            .iter()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b'-'))
}

fn parse_downscale_ref(raw: &str) -> Option<(u32, u32, f64)> {
    let rest = raw.strip_prefix("downscaled_")?;
    let (size, permille) = rest.rsplit_once("_p")?;
    let (width, height) = size.split_once('x')?;
    let width: u32 = width.parse().ok()?;
    let height: u32 = height.parse().ok()?;
    let permille: u32 = permille.parse().ok()?;
    if width == 0 || height == 0 || permille == 0 || permille > 1000 {
        return None;
    }
    Some((width, height, f64::from(permille) / 1000.0))
}

fn render_screenshot_output(
    tool: &str,
    requested_tab_id: Option<&str>,
    clip: Option<BrowserScreenshotClip>,
    result: BrowserScreenshotResult,
) -> Result<ToolHandlerOutput, ToolError> {
    let tab_id = resolve_tab_id(tool, &result.tab_id, requested_tab_id)?;
    let mime_type = result.mime_type.trim().to_ascii_lowercase();
    if mime_type != "image/png" {
        return Err(browser_invalid_response(
            tool,
            "unsupported screenshot MIME type (expected image/png)",
        ));
    }
    if result.width == 0 || result.height == 0 {
        return Err(browser_invalid_response(
            tool,
            "screenshot dimensions must be positive",
        ));
    }
    if result.width > MAX_SCREENSHOT_WIDTH_PX || result.height > MAX_SCREENSHOT_HEIGHT_PX {
        return Err(map_browser_error(BrowserToolError::new(
            BrowserToolError::SCREENSHOT_TOO_LARGE,
            format!(
                "screenshot is {}x{} CSS pixels; the maximum is {}x{}",
                result.width, result.height, MAX_SCREENSHOT_WIDTH_PX, MAX_SCREENSHOT_HEIGHT_PX
            ),
        )));
    }
    let mut estimated_bytes: Option<u64> = None;
    if let Some(data) = result.data_base64.as_deref() {
        // Bound the model-facing payload before scanning or copying it: never
        // expand a single screenshot beyond the documented base64 budget.
        if data.len() > MAX_SCREENSHOT_MODEL_BASE64_CHARS {
            return Err(map_browser_error(BrowserToolError::new(
                BrowserToolError::SCREENSHOT_TOO_LARGE,
                format!(
                    "screenshot image data is {} base64 characters; the maximum attached to the model is {MAX_SCREENSHOT_MODEL_BASE64_CHARS} characters",
                    data.len()
                ),
            )));
        }
        if !is_plausible_base64(data) {
            return Err(browser_invalid_response(
                tool,
                "screenshot data is not valid base64",
            ));
        }
        let payload_chars = data.find('=').unwrap_or(data.len());
        let estimate = ((payload_chars / 4) as u64)
            .saturating_mul(3)
            .saturating_add(match payload_chars % 4 {
                2 => 1,
                3 => 2,
                _ => 0,
            });
        estimated_bytes = Some(estimate);
    }
    let size = result.size.max(estimated_bytes.unwrap_or(0));
    if size > MAX_SCREENSHOT_BYTES {
        return Err(map_browser_error(BrowserToolError::new(
            BrowserToolError::SCREENSHOT_TOO_LARGE,
            format!(
                "screenshot is {size} bytes; the maximum allowed PNG size is {MAX_SCREENSHOT_BYTES} bytes"
            ),
        )));
    }
    let image_ref = result
        .image_ref
        .as_deref()
        .map(str::trim)
        .filter(|value| is_safe_image_ref(value))
        .map(str::to_string);
    if result.data_base64.is_none() && image_ref.is_none() {
        return Err(browser_invalid_response(
            tool,
            "screenshot contained neither image data nor an image reference",
        ));
    }
    let image_included = result.data_base64.is_some();
    let mut object = Map::new();
    object.insert("ok".to_string(), json!(true));
    object.insert("tabId".to_string(), json!(tab_id));
    object.insert("mimeType".to_string(), json!("image/png"));
    object.insert("width".to_string(), json!(result.width));
    object.insert("height".to_string(), json!(result.height));
    object.insert("size".to_string(), json!(size));
    if let Some(ref image_ref) = image_ref {
        object.insert("imageRef".to_string(), json!(image_ref));
    }
    if let Some(clip) = clip {
        object.insert(
            "clip".to_string(),
            json!({ "x": clip.x, "y": clip.y, "width": clip.width, "height": clip.height }),
        );
    }
    if result.truncated == Some(true) {
        object.insert("truncated".to_string(), json!(true));
    }
    // Truthful reporting: `imageIncluded` is true only when the validated PNG
    // bytes are actually attached below as an image content block.
    object.insert("imageIncluded".to_string(), json!(image_included));
    let downscale_note = image_ref
        .as_deref()
        .and_then(parse_downscale_ref)
        .map(|(width, height, scale)| {
            format!(
                " Full-page capture was downscaled from {width}x{height} CSS pixels at scale {scale:.3} to fit the PNG/base64 budget; width/height below are the delivered pixel dimensions."
            )
        })
        .unwrap_or_else(|| {
            if result.truncated == Some(true) {
                " Full-page capture was downscaled proportionally to fit the PNG/base64 budget; width/height below are the delivered pixel dimensions.".to_owned()
            } else {
                String::new()
            }
        });
    let note = format!(
        "{}{}",
        if image_included {
            "Screenshot captured. The validated PNG image is attached to this tool result as an image content block; this text JSON carries the metadata summary."
        } else {
            "Screenshot captured. Only image metadata and an image reference are available in this runtime; no image bytes were attached to the model context."
        },
        downscale_note
    );
    object.insert("note".to_string(), json!(note));
    let output = Value::Object(object);
    match result.data_base64 {
        Some(data_base64) => {
            // Text summary matches the executor's `format_model_content` output
            // (the same formatter runs on the same JSON value).
            let summary = format_browser_model_content(&output);
            let blocks = vec![
                ToolModelContentBlock::text(summary),
                ToolModelContentBlock::image("image/png", data_base64, None),
            ];
            Ok(ToolHandlerOutput::with_blocks(output, blocks))
        }
        None => Ok(ToolHandlerOutput::text(output)),
    }
}

fn render_close_output(
    tool: &str,
    requested_tab_id: &str,
    result: BrowserCloseResult,
) -> Result<Value, ToolError> {
    let tab_id = resolve_tab_id(tool, &result.tab_id, Some(requested_tab_id))?;
    if !result.closed {
        return Err(map_browser_error(BrowserToolError::new(
            CLOSE_FAILED_CODE,
            "The browser tab could not be closed",
        )));
    }
    Ok(json!({
        "ok": true,
        "tabId": tab_id,
        "closed": true,
    }))
}

fn render_tool_response(
    kind: BrowserToolKind,
    action: &BrowserToolAction,
    response: BrowserToolResponse,
) -> Result<ToolHandlerOutput, ToolError> {
    let tool = kind.tool_name();
    match (kind, action, response) {
        (
            BrowserToolKind::Tabs,
            BrowserToolAction::Tabs { action, tab_id },
            BrowserToolResponse::Tabs(result),
        ) => render_tabs_output(*action, tab_id.as_deref(), result).map(ToolHandlerOutput::text),
        (
            BrowserToolKind::Open,
            BrowserToolAction::Open { .. },
            BrowserToolResponse::Open(result),
        ) => render_navigation_result(tool, None, result, false).map(ToolHandlerOutput::text),
        (
            BrowserToolKind::Navigate,
            BrowserToolAction::Navigate { tab_id, .. },
            BrowserToolResponse::Navigate(result),
        ) => render_navigation_result(tool, tab_id.as_deref(), result, true)
            .map(ToolHandlerOutput::text),
        (
            BrowserToolKind::Back,
            BrowserToolAction::Back { tab_id },
            BrowserToolResponse::Back(result),
        ) => render_navigation_result(tool, tab_id.as_deref(), result, true)
            .map(ToolHandlerOutput::text),
        (
            BrowserToolKind::Forward,
            BrowserToolAction::Forward { tab_id },
            BrowserToolResponse::Forward(result),
        ) => render_navigation_result(tool, tab_id.as_deref(), result, true)
            .map(ToolHandlerOutput::text),
        (
            BrowserToolKind::Reload,
            BrowserToolAction::Reload { tab_id },
            BrowserToolResponse::Reload(result),
        ) => render_navigation_result(tool, tab_id.as_deref(), result, true)
            .map(ToolHandlerOutput::text),
        (
            BrowserToolKind::Snapshot,
            BrowserToolAction::Snapshot {
                tab_id,
                max_elements,
                include_text,
                max_text_chars,
            },
            BrowserToolResponse::Snapshot(result),
        ) => render_snapshot_output(
            tool,
            tab_id.as_deref(),
            *max_elements,
            *include_text,
            *max_text_chars,
            result,
        )
        .map(ToolHandlerOutput::text),
        (
            BrowserToolKind::Screenshot,
            BrowserToolAction::Screenshot { tab_id, clip, .. },
            BrowserToolResponse::Screenshot(result),
        ) => render_screenshot_output(tool, tab_id.as_deref(), *clip, result),
        (
            BrowserToolKind::Close,
            BrowserToolAction::Close { tab_id },
            BrowserToolResponse::Close(result),
        ) => render_close_output(tool, tab_id, result).map(ToolHandlerOutput::text),
        (_, _, _) => Err(browser_invalid_response(
            tool,
            "browser port returned a result for a different operation",
        )),
    }
}

fn format_json_with_budget(output: &Value, budget: usize) -> String {
    let serialized = serialize_json(output);
    if serialized.len() <= budget {
        return serialized;
    }
    let ok = output.get("ok").and_then(Value::as_bool).unwrap_or(false);
    serialize_json(&json!({
        "ok": ok,
        "truncated": true,
        "note": "Browser tool output was truncated to fit the model content budget.",
    }))
}

pub fn format_browser_tabs_model_content(output: &Value) -> String {
    let mut value = output.clone();
    finalize_tabs_budget(&mut value);
    format_json_with_budget(&value, MAX_TABS_OUTPUT_BYTES)
}

pub fn format_browser_snapshot_model_content(output: &Value) -> String {
    let mut value = output.clone();
    finalize_snapshot_budget(&mut value);
    format_json_with_budget(&value, MAX_SNAPSHOT_OUTPUT_BYTES)
}

pub fn format_browser_model_content(output: &Value) -> String {
    format_json_with_budget(output, MAX_BROWSER_SMALL_OUTPUT_BYTES)
}

fn format_browser_close_model_content(output: &Value) -> String {
    format_json_with_budget(output, MAX_BROWSER_CLOSE_OUTPUT_BYTES)
}

// -----------------------------------------------
// Specs
// -----------------------------------------------

fn tab_id_schema() -> Value {
    json!({
        "type": "string",
        "minLength": 1,
        "maxLength": MAX_TAB_ID_CHARS,
        "description": "Agent-owned browser tab id (<=256 chars, no control characters)"
    })
}

fn strict_object_schema(properties: Value, required: &[&str]) -> Value {
    let mut object = Map::new();
    object.insert("type".to_string(), json!("object"));
    object.insert("properties".to_string(), properties);
    if !required.is_empty() {
        object.insert("required".to_string(), json!(required));
    }
    object.insert("additionalProperties".to_string(), json!(false));
    Value::Object(object)
}

fn url_property() -> Value {
    json!({
        "type": "string",
        "minLength": 1,
        "maxLength": MAX_BROWSER_URL_CHARS,
        "description": "Absolute http:// or https:// URL without credentials (about:blank allowed); file://, local preview and other schemes are blocked; normalized URL must stay within 2048 characters and 8 KiB"
    })
}

fn build_browser_tool_spec(
    kind: BrowserToolKind,
    metadata: ToolMetadata,
    capability: &str,
    permission: crate::types::ToolPermissionSpec,
    schema: Value,
    default_timeout_ms: u64,
    formatter: fn(&Value) -> String,
) -> ToolSpec {
    let mut spec = with_timeout(
        ToolSpec::new(
            metadata,
            capability,
            permission,
            Arc::new(BrowserToolHandler { kind }),
            schema,
        ),
        default_timeout_ms,
        Some(default_timeout_ms),
    );
    spec.validate_input = Some(Arc::new(move |input, _ctx| kind.validate_input(input)));
    spec.format_model_content = Some(Arc::new(formatter));
    spec
}

pub fn create_browser_tabs_tool_spec() -> ToolSpec {
    let metadata = ToolMetadata::new(
        BROWSER_TABS_TOOL_NAME,
        true,
        false,
        true,
        SideEffectScope::None,
        RiskLevel::Low,
        false,
    )
    .description("List browser tabs owned by the current session, or report the state of one agent-owned tab. Only tabs created by this session are visible; user tabs and other sessions' tabs are never listed or controllable. Read-only and safe in plan mode.")
    .timeout_ms(10_000)
    .max_output_bytes(MAX_TABS_OUTPUT_BYTES)
    .allowed_in_plan_mode(true)
    .requires_user_interaction(false)
    .search_hint("list or inspect agent browser tabs");
    let permission = PermBuilder::new(
        "browser.tabs",
        "browser_tabs lists read-only metadata for browser tabs owned by this session",
    )
    .risk(RiskLevel::Low)
    .scope(SideEffectScope::None)
    .needs_approval(false)
    .build();
    let schema = strict_object_schema(
        json!({
            "action": {
                "type": "string",
                "enum": ["list", "state"],
                "description": "list (default) returns session agent tabs; state returns the current page state of one tab"
            },
            "tabId": tab_id_schema()
        }),
        &[],
    );
    build_browser_tool_spec(
        BrowserToolKind::Tabs,
        metadata,
        "List read-only metadata for agent-owned browser tabs",
        permission,
        schema,
        10_000,
        format_browser_tabs_model_content,
    )
}

pub fn create_browser_open_tool_spec() -> ToolSpec {
    let metadata = ToolMetadata::new(
        BROWSER_OPEN_TOOL_NAME,
        false,
        true,
        false,
        SideEffectScope::Network,
        RiskLevel::Medium,
        true,
    )
    .description("Open a new browser tab owned by the current session and navigate it to an http:// or https:// URL (about:blank allowed). Requires approval. URLs with credentials, file://, local preview URLs and other schemes are blocked; new windows/popups are never opened.")
    .timeout_ms(20_000)
    .max_output_bytes(MAX_BROWSER_SMALL_OUTPUT_BYTES)
    .allowed_in_plan_mode(false)
    .search_hint("open a new agent browser tab at a URL");
    let permission = PermBuilder::new(
        "browser.open",
        "browser_open opens a new browser tab and navigates to a URL over the network",
    )
    .risk(RiskLevel::Medium)
    .scope(SideEffectScope::Network)
    .needs_approval(true)
    .patterns(&[ToolPermissionPatternSource::Network])
    .build();
    let schema = strict_object_schema(
        json!({
            "url": url_property(),
            "activate": {
                "type": "boolean",
                "description": "Reveal the new tab in the side pane when the workspace/session scope matches the active UI (default false)"
            }
        }),
        &["url"],
    );
    build_browser_tool_spec(
        BrowserToolKind::Open,
        metadata,
        "Open a new agent-owned browser tab at a validated URL",
        permission,
        schema,
        20_000,
        format_browser_model_content,
    )
}

fn navigation_metadata(
    name: &str,
    description: &str,
    timeout_ms: u64,
    max_output_bytes: usize,
) -> ToolMetadata {
    ToolMetadata::new(
        name,
        false,
        true,
        false,
        SideEffectScope::Network,
        RiskLevel::Medium,
        true,
    )
    .description(description)
    .timeout_ms(timeout_ms)
    .max_output_bytes(max_output_bytes)
    .allowed_in_plan_mode(false)
}

pub fn create_browser_navigate_tool_spec() -> ToolSpec {
    let metadata = navigation_metadata(
        BROWSER_NAVIGATE_TOOL_NAME,
        "Navigate an agent-owned browser tab to an http:// or https:// URL (about:blank allowed). When tabId is omitted the active agent tab of this session is used. Requires approval; blocked URLs are refused and popups are never followed.",
        20_000,
        MAX_BROWSER_SMALL_OUTPUT_BYTES,
    )
    .search_hint("navigate an agent browser tab to a URL");
    let permission = PermBuilder::new(
        "browser.navigate",
        "browser_navigate navigates an agent-owned browser tab to a URL over the network",
    )
    .risk(RiskLevel::Medium)
    .scope(SideEffectScope::Network)
    .needs_approval(true)
    .patterns(&[ToolPermissionPatternSource::Network])
    .build();
    let schema = strict_object_schema(
        json!({
            "url": url_property(),
            "tabId": tab_id_schema(),
            "activate": {
                "type": "boolean",
                "description": "Reveal the tab in the side pane when scope matches the active UI (default false)"
            }
        }),
        &["url"],
    );
    build_browser_tool_spec(
        BrowserToolKind::Navigate,
        metadata,
        "Navigate an agent-owned browser tab to a validated URL",
        permission,
        schema,
        20_000,
        format_browser_model_content,
    )
}

fn history_spec(
    name: &str,
    permission_name: &str,
    capability: &str,
    description: &str,
) -> ToolSpec {
    let metadata = navigation_metadata(name, description, 20_000, MAX_BROWSER_SMALL_OUTPUT_BYTES);
    let reason = format!("{name} changes the page shown in an agent-owned browser tab");
    let permission = PermBuilder::new(permission_name, &reason)
        .risk(RiskLevel::Medium)
        .scope(SideEffectScope::Network)
        .needs_approval(true)
        .patterns(&[ToolPermissionPatternSource::Network])
        .build();
    let schema = strict_object_schema(json!({ "tabId": tab_id_schema() }), &[]);
    build_browser_tool_spec(
        match name {
            BROWSER_BACK_TOOL_NAME => BrowserToolKind::Back,
            BROWSER_FORWARD_TOOL_NAME => BrowserToolKind::Forward,
            _ => BrowserToolKind::Reload,
        },
        metadata,
        capability,
        permission,
        schema,
        20_000,
        format_browser_model_content,
    )
}

pub fn create_browser_back_tool_spec() -> ToolSpec {
    history_spec(
        BROWSER_BACK_TOOL_NAME,
        "browser.back",
        "Go back in the history of an agent-owned browser tab",
        "Go back in the history of an agent-owned browser tab (active agent tab when tabId is omitted). Requires approval.",
    )
}

pub fn create_browser_forward_tool_spec() -> ToolSpec {
    history_spec(
        BROWSER_FORWARD_TOOL_NAME,
        "browser.forward",
        "Go forward in the history of an agent-owned browser tab",
        "Go forward in the history of an agent-owned browser tab (active agent tab when tabId is omitted). Requires approval.",
    )
}

pub fn create_browser_reload_tool_spec() -> ToolSpec {
    history_spec(
        BROWSER_RELOAD_TOOL_NAME,
        "browser.reload",
        "Reload an agent-owned browser tab",
        "Reload an agent-owned browser tab (active agent tab when tabId is omitted). Requires approval; the current URL remains subject to URL policy.",
    )
}

pub fn create_browser_snapshot_tool_spec() -> ToolSpec {
    let metadata = ToolMetadata::new(
        BROWSER_SNAPSHOT_TOOL_NAME,
        true,
        false,
        true,
        SideEffectScope::None,
        RiskLevel::Low,
        false,
    )
    .description("Return a bounded accessibility-style snapshot of an agent-owned tab: visible text, interactive elements with refs, and a snapshotId. Read-only and safe in plan mode. Never executes arbitrary page scripts and never exposes password field values; iframes are summarized or omitted.")
    .timeout_ms(10_000)
    .max_output_bytes(MAX_SNAPSHOT_OUTPUT_BYTES)
    .allowed_in_plan_mode(true)
    .requires_user_interaction(false)
    .search_hint("snapshot an agent browser tab page content and elements");
    let permission = PermBuilder::new(
        "browser.snapshot",
        "browser_snapshot reads a bounded structured view of the page in an agent-owned browser tab",
    )
    .risk(RiskLevel::Low)
    .scope(SideEffectScope::None)
    .needs_approval(false)
    .build();
    let schema = strict_object_schema(
        json!({
            "tabId": tab_id_schema(),
            "maxElements": {
                "type": "integer",
                "minimum": 1,
                "maximum": MAX_SNAPSHOT_MAX_ELEMENTS,
                "description": "Maximum number of interactive elements to return (default 200)"
            },
            "includeText": {
                "type": "boolean",
                "description": "Include visible page text (default true)"
            },
            "maxTextChars": {
                "type": "integer",
                "minimum": 1,
                "maximum": MAX_SNAPSHOT_MAX_TEXT_CHARS,
                "description": "Maximum page text characters to return (default and maximum 16384)"
            }
        }),
        &[],
    );
    build_browser_tool_spec(
        BrowserToolKind::Snapshot,
        metadata,
        "Return a bounded, read-only snapshot of an agent-owned browser tab",
        permission,
        schema,
        10_000,
        format_browser_snapshot_model_content,
    )
}

pub fn create_browser_screenshot_tool_spec() -> ToolSpec {
    let metadata = ToolMetadata::new(
        BROWSER_SCREENSHOT_TOOL_NAME,
        true,
        false,
        false,
        SideEffectScope::UserInteraction,
        RiskLevel::Medium,
        true,
    )
    .description("Capture a PNG screenshot of an agent-owned browser tab: the visible viewport by default, the full scrollable page with fullPage=true (downscaled proportionally if it exceeds the PNG size/budget), or a clip rectangle inside the viewport. Privacy-sensitive and requires approval (always asks, including in Yolo mode). The validated PNG is attached to the tool result as a bounded image content block (<= 1.5 MiB base64) alongside bounded metadata JSON text; if the browser runtime returns no image bytes, only metadata is returned.")
    .timeout_ms(20_000)
    .max_output_bytes(MAX_BROWSER_SMALL_OUTPUT_BYTES)
    .allowed_in_plan_mode(false)
    .requires_user_interaction(true)
    .search_hint("screenshot an agent browser tab viewport");
    let permission = PermBuilder::new(
        "browser.screenshot",
        "browser_screenshot captures the visible content of an agent-owned browser tab",
    )
    .risk(RiskLevel::Medium)
    .scope(SideEffectScope::UserInteraction)
    .needs_approval(true)
    .always_ask(true)
    .build();
    let schema = strict_object_schema(
        json!({
            "tabId": tab_id_schema(),
            "clip": {
                "type": "object",
                "properties": {
                    "x": {"type": "number", "minimum": 0, "maximum": MAX_CLIP_DIMENSION},
                    "y": {"type": "number", "minimum": 0, "maximum": MAX_CLIP_DIMENSION},
                    "width": {"type": "number", "exclusiveMinimum": 0, "maximum": MAX_CLIP_DIMENSION},
                    "height": {"type": "number", "exclusiveMinimum": 0, "maximum": MAX_CLIP_DIMENSION}
                },
                "required": ["x", "y", "width", "height"],
                "additionalProperties": false,
                "description": "Viewport-relative clip rectangle in CSS pixels"
            },
            "fullPage": {
                "type": "boolean",
                "description": "Capture the full scrollable page instead of the visible viewport; cannot be combined with clip"
            }
        }),
        &[],
    );
    build_browser_tool_spec(
        BrowserToolKind::Screenshot,
        metadata,
        "Capture a bounded screenshot of an agent-owned browser tab",
        permission,
        schema,
        20_000,
        format_browser_model_content,
    )
}

pub fn create_browser_close_tool_spec() -> ToolSpec {
    let metadata = ToolMetadata::new(
        BROWSER_CLOSE_TOOL_NAME,
        false,
        true,
        false,
        SideEffectScope::Session,
        RiskLevel::Medium,
        true,
    )
    .description("Close an agent-owned browser tab by tabId (tabId is required). Only tabs owned by the current session can be closed; user tabs are never closable. Requires approval. Closing an already-closed or unknown agent tab reports tab_not_found.")
    .timeout_ms(10_000)
    .max_output_bytes(MAX_BROWSER_CLOSE_OUTPUT_BYTES)
    .allowed_in_plan_mode(false)
    .search_hint("close an agent browser tab");
    let permission = PermBuilder::new(
        "browser.close",
        "browser_close closes an agent-owned browser tab and destroys its browser guest",
    )
    .risk(RiskLevel::Medium)
    .scope(SideEffectScope::Session)
    .needs_approval(true)
    .build();
    let schema = strict_object_schema(json!({ "tabId": tab_id_schema() }), &["tabId"]);
    build_browser_tool_spec(
        BrowserToolKind::Close,
        metadata,
        "Close an agent-owned browser tab",
        permission,
        schema,
        10_000,
        format_browser_close_model_content,
    )
}
