//! Web remote control platform bridge backed by `witcode_web_remote::WebRemoteController` and the
//! R1 loopback HTTP/WebSocket server.
//!
//! The R0 controller is the single source of truth for status (`idle` serializes to exactly
//! `{"status":"idle"}`), auth-required transitions and stop/revocation semantics. The R1
//! [`LoopbackServer`] is owned exclusively by [`WebRemoteRuntime`]'s lifecycle lock and binds only
//! loopback (`127.0.0.1` / `[::1]`).
//!
//! Lifecycle rules:
//!
//! - `WebRemoteRuntime` is shared as an `Arc` so no `PlatformManager` lock is ever held while
//!   binding, stopping, joining or emitting. `start`/`stop` are blocking and run on
//!   `spawn_blocking` from the async Tauri command wrappers.
//! - Every successful `start` bumps the generation and registers a `ServerHandle` tagged with it.
//!   Handler events from older servers are dropped by generation; `stop`/auth-loss increment the
//!   generation before revoking credentials so late terminal events cannot resurrect a stale
//!   status.
//! - `onWebRemoteControlStatusChanged` is published through a single `status_publish` gate that
//!   reads the live controller status and emits only when the serialized payload differs from the
//!   last emitted one. Concurrent operations therefore never emit out-of-order or duplicate
//!   snapshots (fixes review R7).
//! - `notifyWebRemoteControlAuthStateChanged` re-reads the desktop OAuth state from the host. A
//!   read failure is treated as signed-out and fail-closed: the runtime enters `auth-required`,
//!   revokes session tokens/pairing codes and tears down the loopback server (fixes review R8).
//!
//! P1 capability boundary: terminal `data` payloads are never answered with fabricated success.
//! Request-shaped payloads (`*-request`, `workspace-bridge-open`) receive `app-error` with
//! `reason: "unsupported-action"`; raw `rpc-frame`/`rpc-frame-ack` payloads are routed through
//! the P2b per-terminal RPC bridge and receive `rpc-frame-ack` / `bridge-degraded` replies only
//! when the bridge requires one; everything else is ignored.

mod app_payload;
mod mcp_readonly;
mod rpc_bridge;

pub use app_payload::{
    PendingConfig, WebRemotePlatformExecutor, DEFAULT_MAX_APP_RESPONSE_BYTES,
    DEFAULT_MAX_PENDING_RENDERER_REQUESTS, WEB_REMOTE_CONTROL_RENDERER_ACTION_TIMEOUT_MS,
    WEB_REMOTE_CONTROL_WORKSPACE_RECONNECT_TIMEOUT_MS,
};
pub use rpc_bridge::RpcChannelFactory;

use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::time::Duration;

use serde_json::{json, Value};
use tauri::{AppHandle, Manager, Window, WindowEvent};
use witcode_web_remote::{
    rpc_frame::RpcFrameLimits, server::unix_now, LoopbackHost, LoopbackHostHandler, LoopbackServer,
    LoopbackServerConfig, RemoteLimits, RemoteSettings, RemoteState, ServerError, ServerEvent,
    ServerHandle, StartContext, TransportSettings, WebRemoteController,
};

use crate::platform::PlatformManager;

pub const WEB_REMOTE_CONTROL_STATUS_EVENT: &str = "onWebRemoteControlStatusChanged";
pub const WEB_REMOTE_CONTROL_RECONNECT_WORKSPACE_EVENT: &str =
    "onWebRemoteControlReconnectWorkspace";
pub const WEB_REMOTE_CONTROL_RENDERER_ACTION_EVENT: &str = "onWebRemoteControlRendererAction";
pub const DEFAULT_WEB_REMOTE_LOOPBACK_PORT: u16 = 45_123;

/// Upper bound accepted for `StartContext.workspace_path` (characters).
pub const MAX_WORKSPACE_PATH_CHARS: usize = 4096;
/// Upper bound for echoed `requestId` values in P1 `app-error` payloads.
const MAX_REQUEST_ID_CHARS: usize = 128;
/// Maximum characters kept from external error text before it is returned to callers.
const MAX_ERROR_TEXT_CHARS: usize = 240;

const THEME_SEEDS: [&str; 5] = ["light", "dark", "zai-light", "zai-dark", "system"];

/// P1 explicit failure text for request-shaped payloads (never a simulated success).
pub const UNSUPPORTED_PAYLOAD_ERROR: &str =
    "web remote control payload is not implemented in this build";
/// P1 explicit failure text for raw RPC transport payloads.
pub const UNSUPPORTED_RPC_BRIDGE_ERROR: &str = "raw RPC bridge is not implemented in this build";

/// Event emitter signature shared with the R0/R1 runtime: receives `(event_name, payload)` and
/// returns the number of subscribers the platform emitted to.
pub type WebRemoteEventEmitter = Arc<dyn Fn(&str, Value) -> usize + Send + Sync>;

/// Validated `WebRemoteControlAuthStateChange` payload (`{state:"signed-in"|"signed-out"}`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WebRemoteAuthStateChange {
    pub state: WebRemoteAuthState,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WebRemoteAuthState {
    SignedIn,
    SignedOut,
}

/// Server configuration overrides for tests (shorter timeouts).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct WebRemoteServerOverrides {
    pub shutdown_timeout: Option<Duration>,
    pub handshake_timeout: Option<Duration>,
    pub first_frame_timeout: Option<Duration>,
}

/// Parses the renderer notification strictly. The notification only triggers a credential
/// re-read; it is never treated as proof of the auth state.
pub fn parse_auth_state_change(value: &Value) -> Result<WebRemoteAuthStateChange, String> {
    let Some(object) = value.as_object() else {
        return Err(
            "invalid arguments for notifyWebRemoteControlAuthStateChanged: change must be an object"
                .to_owned(),
        );
    };
    if let Some(unknown) = object.keys().find(|key| !matches!(key.as_str(), "state")) {
        return Err(format!(
            "invalid arguments for notifyWebRemoteControlAuthStateChanged: unknown field '{unknown}'"
        ));
    }
    let state = match object.get("state").and_then(Value::as_str) {
        Some("signed-in") => WebRemoteAuthState::SignedIn,
        Some("signed-out") => WebRemoteAuthState::SignedOut,
        Some(other) => {
            return Err(format!(
                "invalid arguments for notifyWebRemoteControlAuthStateChanged: unsupported state '{other}'"
            ))
        }
        None => {
            return Err(
                "invalid arguments for notifyWebRemoteControlAuthStateChanged: state must be a string"
                    .to_owned(),
            )
        }
    };
    Ok(WebRemoteAuthStateChange { state })
}

fn optional_text_field(
    object: &serde_json::Map<String, Value>,
    field: &str,
    method: &str,
) -> Result<Option<String>, String> {
    match object.get(field) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(value)) => Ok(Some(value.clone())),
        Some(_) => Err(format!(
            "invalid arguments for {method}: {field} must be a string"
        )),
    }
}

/// Parses a `WebRemoteControlContext` payload into the R0 [`StartContext`].
pub fn parse_start_context(value: &Value) -> Result<StartContext, String> {
    let method = "startWebRemoteControl";
    let Some(object) = value.as_object() else {
        return Err(format!(
            "invalid arguments for {method}: context must be an object"
        ));
    };
    const ALLOWED: [&str; 5] = [
        "workspacePath",
        "workspaceIdentity",
        "remoteSessionId",
        "initialTaskId",
        "theme",
    ];
    if let Some(unknown) = object.keys().find(|key| !ALLOWED.contains(&key.as_str())) {
        return Err(format!(
            "invalid arguments for {method}: unknown field '{unknown}'"
        ));
    }
    let workspace_path = match object.get("workspacePath") {
        Some(Value::String(path)) => path.clone(),
        Some(_) => {
            return Err(format!(
                "invalid arguments for {method}: workspacePath must be a string"
            ))
        }
        None => {
            return Err(format!(
                "invalid arguments for {method}: missing workspacePath"
            ))
        }
    };
    if workspace_path.trim().is_empty() {
        return Err(format!(
            "invalid arguments for {method}: workspacePath must not be empty"
        ));
    }
    if let Some(theme) = object.get("theme") {
        match theme {
            Value::Null => {}
            Value::String(theme) if THEME_SEEDS.contains(&theme.as_str()) => {}
            Value::String(theme) => {
                return Err(format!(
                    "invalid arguments for {method}: unsupported theme '{theme}'"
                ))
            }
            _ => {
                return Err(format!(
                    "invalid arguments for {method}: theme must be a string"
                ))
            }
        }
    }
    Ok(StartContext {
        workspace_path,
        workspace_identity: optional_text_field(object, "workspaceIdentity", method)?,
        remote_session_id: optional_text_field(object, "remoteSessionId", method)?,
        initial_task_id: optional_text_field(object, "initialTaskId", method)?,
    })
}

/// Validates `WebRemoteControlWorkspaceTarget[]` from `syncWebRemoteControlWorkspaces`.
pub fn parse_workspace_targets(value: &Value) -> Result<Vec<Value>, String> {
    let method = "syncWebRemoteControlWorkspaces";
    let Some(items) = value.as_array() else {
        return Err(format!(
            "invalid arguments for {method}: workspaces must be an array"
        ));
    };
    let mut targets = Vec::with_capacity(items.len());
    for (index, item) in items.iter().enumerate() {
        let Some(object) = item.as_object() else {
            return Err(format!(
                "invalid arguments for {method}: workspaces[{index}] must be an object"
            ));
        };
        const ALLOWED: [&str; 8] = [
            "workspacePath",
            "workspaceIdentity",
            "remoteSessionId",
            "label",
            "workspacePurpose",
            "kind",
            "connectionState",
            "lastConnectionError",
        ];
        if let Some(unknown) = object.keys().find(|key| !ALLOWED.contains(&key.as_str())) {
            return Err(format!(
                "invalid arguments for {method}: workspaces[{index}] has unknown field '{unknown}'"
            ));
        }
        match object.get("workspacePath").and_then(Value::as_str) {
            Some(path) if !path.trim().is_empty() => {}
            _ => {
                return Err(format!(
                    "invalid arguments for {method}: workspaces[{index}].workspacePath must be a non-empty string"
                ))
            }
        }
        match object.get("label").and_then(Value::as_str) {
            Some(_) => {}
            None => {
                return Err(format!(
                    "invalid arguments for {method}: workspaces[{index}].label must be a string"
                ))
            }
        }
        match object.get("kind").and_then(Value::as_str) {
            Some("local" | "remote") => {}
            _ => {
                return Err(format!(
                "invalid arguments for {method}: workspaces[{index}].kind must be local or remote"
            ))
            }
        }
        for field in [
            "workspaceIdentity",
            "remoteSessionId",
            "lastConnectionError",
        ] {
            match object.get(field) {
                None | Some(Value::Null | Value::String(_)) => {}
                Some(_) => {
                    return Err(format!(
                    "invalid arguments for {method}: workspaces[{index}].{field} must be a string"
                ))
                }
            }
        }
        match object.get("workspacePurpose") {
            None | Some(Value::Null) => {}
            Some(Value::String(purpose)) if matches!(purpose.as_str(), "project" | "conversation") => {
            }
            Some(_) => {
                return Err(format!(
                    "invalid arguments for {method}: workspaces[{index}].workspacePurpose must be project or conversation"
                ))
            }
        }
        match object.get("connectionState") {
            None | Some(Value::Null) => {}
            Some(Value::String(state))
                if matches!(
                    state.as_str(),
                    "connected" | "disconnected" | "reconnecting"
                ) => {}
            Some(_) => {
                return Err(format!(
                    "invalid arguments for {method}: workspaces[{index}].connectionState is invalid"
                ))
            }
        }
        targets.push(item.clone());
    }
    Ok(targets)
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

fn sanitize_error_text(raw: &str) -> String {
    let cleaned = strip_control_and_ansi(raw);
    let redacted = redact_sensitive_text(&cleaned);
    let without_paths = redact_absolute_paths(&redacted);
    let trimmed = without_paths.trim();
    if trimmed.chars().count() > MAX_ERROR_TEXT_CHARS {
        let mut truncated: String = trimmed.chars().take(MAX_ERROR_TEXT_CHARS).collect();
        truncated.push_str("...");
        truncated
    } else {
        trimmed.to_owned()
    }
}

fn strip_control_and_ansi(raw: &str) -> String {
    let mut output = String::with_capacity(raw.len());
    let mut chars = raw.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch == '\u{1b}' {
            if chars.peek() == Some(&'[') {
                chars.next();
                for next in chars.by_ref() {
                    if next.is_ascii_alphabetic() {
                        break;
                    }
                }
            }
            continue;
        }
        if ch.is_control() {
            output.push(' ');
        } else {
            output.push(ch);
        }
    }
    output
}

/// Whitespace-delimited token byte ranges in `text`.
fn error_tokens(text: &str) -> Vec<(usize, usize)> {
    let mut tokens = Vec::new();
    let mut chars = text.char_indices().peekable();
    while let Some(&(index, ch)) = chars.peek() {
        if ch.is_whitespace() {
            chars.next();
            continue;
        }
        let start = index;
        let mut end = index + ch.len_utf8();
        chars.next();
        while let Some(&(next_index, next_ch)) = chars.peek() {
            if next_ch.is_whitespace() {
                break;
            }
            chars.next();
            end = next_index + next_ch.len_utf8();
        }
        tokens.push((start, end));
    }
    tokens
}

fn clean_key_fragment(raw: &str) -> String {
    raw.trim_matches(|ch: char| !(ch.is_ascii_alphanumeric() || ch == '-' || ch == '_'))
        .to_ascii_lowercase()
}

fn is_sensitive_key_name(key: &str) -> bool {
    let key = clean_key_fragment(key);
    if key.is_empty() {
        return false;
    }
    let compact: String = key.chars().filter(|ch| *ch != '_' && *ch != '-').collect();
    if compact.contains("token")
        || compact.contains("secret")
        || compact.contains("password")
        || compact.contains("passwd")
        || compact.contains("passphrase")
        || compact.contains("credential")
        || compact.contains("cookie")
        || compact.contains("ticket")
        || compact.contains("authorization")
        || compact.contains("signature")
        || compact.contains("session")
        || compact.contains("jwt")
    {
        return true;
    }
    if matches!(
        compact.as_str(),
        "auth"
            | "key"
            | "apikey"
            | "pwd"
            | "pass"
            | "basic"
            | "bearer"
            | "basicauth"
            | "accesskey"
            | "accesskeyid"
            | "privatekey"
            | "pair"
            | "pairing"
            | "pairingcode"
            | "paircode"
            | "authcode"
            | "oauthcode"
            | "devicecode"
            | "verificationcode"
            | "codeverifier"
    ) {
        return true;
    }
    if key.ends_with("_key")
        || key.ends_with("-key")
        || key == "pass"
        || key.ends_with("_pass")
        || key.ends_with("-pass")
        || key.starts_with("pair")
    {
        return true;
    }
    key.contains("code")
        && (key.contains("pair")
            || key.contains("auth")
            || key.contains("oauth")
            || key.contains("device")
            || key.contains("verify")
            || key.contains("verification"))
}

fn is_url_like_token(token: &str) -> bool {
    if token.contains("://") {
        return true;
    }
    match token.split_once('@') {
        Some((before, after)) => !after.is_empty() && before.contains(':'),
        None => false,
    }
}

fn is_key_char(ch: char) -> bool {
    ch.is_ascii_alphanumeric() || ch == '_' || ch == '-'
}

fn is_key_start_boundary(text: &str, index: usize) -> bool {
    match text[..index].chars().next_back() {
        None => true,
        Some(previous) => !is_key_char(previous),
    }
}

fn is_stopword(word: &str) -> bool {
    matches!(
        word,
        "failed"
            | "failure"
            | "fails"
            | "error"
            | "errors"
            | "refresh"
            | "refreshed"
            | "expired"
            | "invalid"
            | "missing"
            | "required"
            | "rejected"
            | "unavailable"
            | "timeout"
            | "timed"
            | "denied"
            | "refused"
            | "not"
            | "no"
            | "yes"
            | "is"
            | "was"
            | "are"
            | "were"
            | "be"
            | "been"
            | "for"
            | "from"
            | "with"
            | "while"
            | "when"
            | "where"
            | "after"
            | "before"
            | "during"
            | "into"
            | "onto"
            | "the"
            | "a"
            | "an"
            | "to"
            | "of"
            | "in"
            | "on"
            | "at"
            | "by"
            | "as"
            | "or"
            | "and"
            | "but"
            | "if"
            | "then"
            | "else"
            | "could"
            | "would"
            | "should"
            | "can"
            | "cannot"
            | "must"
            | "may"
            | "might"
            | "will"
            | "has"
            | "have"
            | "had"
            | "does"
            | "did"
            | "code"
            | "status"
            | "reason"
            | "message"
            | "context"
            | "transition"
            | "state"
            | "event"
            | "payload"
            | "request"
            | "response"
    )
}

fn scan_quoted_end(text: &str, start: usize) -> Option<usize> {
    let bytes = text.as_bytes();
    let quote = bytes[start];
    let mut escaped = false;
    for (offset, ch) in text[start + 1..].char_indices() {
        let index = start + 1 + offset;
        if escaped {
            escaped = false;
            continue;
        }
        if ch == '\\' {
            escaped = true;
            continue;
        }
        if bytes[index] == quote {
            return Some(index + 1);
        }
    }
    None
}

fn is_value_delimiter(byte: u8) -> bool {
    matches!(
        byte,
        b' ' | b'\t'
            | b'\r'
            | b'\n'
            | b'"'
            | b'\''
            | b'&'
            | b','
            | b';'
            | b')'
            | b'}'
            | b'>'
            | b'<'
    )
}

fn scan_value_token_end(bytes: &[u8], start: usize) -> usize {
    let mut index = start;
    while index < bytes.len() && !is_value_delimiter(bytes[index]) {
        index += 1;
    }
    index
}

fn scan_token_end(bytes: &[u8], start: usize) -> usize {
    let mut index = start;
    while index < bytes.len() && !bytes[index].is_ascii_whitespace() {
        index += 1;
    }
    index
}

fn looks_like_standalone_secret(token: &str) -> bool {
    let trimmed = token.trim_matches(|ch: char| {
        !(ch.is_ascii_alphanumeric() || ch == '-' || ch == '_' || ch == '.')
    });
    let trimmed = trimmed.trim_end_matches('.');
    if trimmed.is_empty() {
        return false;
    }
    let is_base64url_part = |part: &str| {
        !part.is_empty()
            && part
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-' || byte == b'_')
    };
    // Three-part JWT-like tokens (header.payload.signature): redact the whole token so the
    // header/payload segments never leak even when only the signature looked random.
    let segments: Vec<&str> = trimmed.split('.').collect();
    if segments.len() == 3 && segments.iter().all(|part| is_base64url_part(part)) {
        let signature = segments[2];
        if signature.len() >= 8
            && (segments[0].starts_with("eyJ") || segments.iter().all(|part| part.len() >= 8))
        {
            return true;
        }
    }
    let has_lower = trimmed.bytes().any(|byte| byte.is_ascii_lowercase());
    let has_upper = trimmed.bytes().any(|byte| byte.is_ascii_uppercase());
    let has_digit = trimmed.bytes().any(|byte| byte.is_ascii_digit());
    let is_base64url_len = |len: usize| {
        trimmed.len() == len
            && trimmed
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-' || byte == b'_')
    };
    if (is_base64url_len(22) || is_base64url_len(43)) && has_digit && (has_lower || has_upper) {
        return true;
    }
    // Longer opaque base64url tokens: require mixed case plus a digit so ordinary hashes
    // (single-case hex) and prose words are not misclassified.
    if (32..=128).contains(&trimmed.len())
        && trimmed
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-' || byte == b'_')
        && has_lower
        && has_upper
        && has_digit
    {
        return true;
    }
    if let Some((expiry, signature)) = trimmed.split_once('.') {
        if !expiry.is_empty()
            && expiry.len() <= 12
            && expiry.bytes().all(|byte| byte.is_ascii_digit())
            && signature.len() >= 8
            && signature
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-' || byte == b'_')
        {
            return true;
        }
    }
    false
}

/// Whether a whitespace-delimited token starts an absolute/tilde path. Phrase values stop before
/// such tokens so the path scanner can still replace them with `[path]` instead of swallowing the
/// diagnostic path into the secret value.
fn looks_like_path_token(token: &str) -> bool {
    if token.starts_with("~/") || token.starts_with("~\\") {
        return true;
    }
    let bytes = token.as_bytes();
    if bytes.len() >= 2
        && bytes[0] == b'/'
        && token[1..]
            .chars()
            .next()
            .is_some_and(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '.' | '_' | '-' | '~'))
    {
        return true;
    }
    if bytes.len() >= 2 && bytes[0] == b'\\' && bytes[1] == b'\\' {
        return true;
    }
    bytes.len() >= 3
        && bytes[0].is_ascii_alphabetic()
        && bytes[1] == b':'
        && matches!(bytes[2], b'\\' | b'/')
}

/// Continues consuming an unquoted phrase value after its first token: never stops at ordinary
/// English stopwords or a token-count cap, only at explicit delimiters, a following assignment
/// (`key=value` / `key:`), a URL or a following absolute path.
fn continue_phrase_value(text: &str, end: usize) -> usize {
    let bytes = text.as_bytes();
    let mut end = end;
    loop {
        let mut next = end;
        let mut saw_space = false;
        while next < bytes.len() && (bytes[next] == b' ' || bytes[next] == b'\t') {
            next += 1;
            saw_space = true;
        }
        if !saw_space || next >= bytes.len() {
            break;
        }
        if matches!(
            bytes[next],
            b'"' | b'\'' | b',' | b';' | b')' | b'}' | b'>' | b'<' | b'&' | b']'
        ) {
            break;
        }
        let token_end = scan_value_token_end(bytes, next);
        if token_end <= next {
            break;
        }
        let token = &text[next..token_end];
        if token.contains('=')
            || token.contains(':')
            || is_url_like_token(token)
            || looks_like_path_token(token)
        {
            break;
        }
        end = token_end;
    }
    end
}

fn scan_assignment_value(text: &str, start: usize, _key: &str) -> (usize, usize) {
    let bytes = text.as_bytes();
    let value_start = start;
    if value_start >= bytes.len() {
        return (value_start, value_start);
    }
    if bytes[value_start] == b'"' || bytes[value_start] == b'\'' {
        let end = scan_quoted_end(text, value_start).unwrap_or(bytes.len());
        return (value_start, end);
    }
    const ALREADY_REDACTED: &str = "[redacted]";
    let first_end = if text[value_start..].starts_with(ALREADY_REDACTED) {
        // Upstream ControllerError::Display can already emit `[redacted]` followed by
        // trailing fragments of the original secret; keep consuming those fragments.
        value_start + ALREADY_REDACTED.len()
    } else {
        scan_value_token_end(bytes, value_start)
    };
    if first_end == value_start {
        return (value_start, value_start);
    }
    (value_start, continue_phrase_value(text, first_end))
}

/// Matches `<pairing|auth|oauth|device|verification|verify> code[:=]? <value>` and returns the
/// value span (excluding the phrase prefix), or None when the word after the key is not `code`.
fn scan_code_phrase_value(text: &str, key_end: usize) -> Option<(usize, usize)> {
    let bytes = text.as_bytes();
    let mut cursor = key_end;
    let mut saw_space = false;
    while cursor < bytes.len() && (bytes[cursor] == b' ' || bytes[cursor] == b'\t') {
        cursor += 1;
        saw_space = true;
    }
    if !saw_space || cursor >= bytes.len() {
        return None;
    }
    let token_end = scan_value_token_end(bytes, cursor);
    let token = &text[cursor..token_end];
    let had_separator = if token.eq_ignore_ascii_case("code") {
        false
    } else if token.len() > 4
        && (token.as_bytes()[4] == b':' || token.as_bytes()[4] == b'=')
        && token[..4].eq_ignore_ascii_case("code")
    {
        true
    } else {
        return None;
    };
    let mut value_start = cursor + 4;
    if had_separator && value_start < token_end {
        // `code:123456` / `code=123456` share one token; the value starts after the separator.
        value_start += 1;
    }
    let mut skipped_spaces = false;
    while value_start < bytes.len() && (bytes[value_start] == b' ' || bytes[value_start] == b'\t') {
        value_start += 1;
        skipped_spaces = true;
    }
    if value_start >= bytes.len() || (!had_separator && !skipped_spaces) {
        return None;
    }
    let value_end = if bytes[value_start] == b'"' || bytes[value_start] == b'\'' {
        scan_quoted_end(text, value_start).unwrap_or(bytes.len())
    } else {
        scan_value_token_end(bytes, value_start)
    };
    (value_end > value_start).then_some((value_start, value_end))
}

/// Redacts credential material from failure text. Handles raw provider messages and the
/// partially redacted output produced by upstream `ControllerError::Display`:
///
/// - URLs / userinfo (`scheme://user:pass@host`, `user:pass@host`) are replaced as a whole;
/// - `key: value`, `key=value`, `key : value`, `key = value` and JSON `"key":"value"` for
///   sensitive key names, including relative query parameters (`?token=abc`, `?key=abc`);
/// - sensitive values embedded inside other assignments (`endpoint=foo?token=abc`);
/// - bare sensitive keys followed by whitespace-separated or quoted values
///   (`password hunter two`, `password "hunter two"`);
/// - attached schemes (`Authorization:Bearer xyz`, `Authorization=Bearer xyz`, `Bearer=xyz`)
///   and standalone `Bearer xyz` / `Basic xyz`;
/// - `user:pass` credential pairs and standalone base64url / signed tokens.
///
/// Only the matched value span is replaced with `[redacted]`; surrounding diagnostics are kept
/// so messages such as `failed with exit code: 1` or `pairing failed: timeout` stay readable.
fn redact_sensitive_text(text: &str) -> String {
    let mut pre = String::with_capacity(text.len());
    let mut cursor = 0usize;
    for (start, end) in error_tokens(text) {
        let token = &text[start..end];
        pre.push_str(&text[cursor..start]);
        if is_url_like_token(token) {
            pre.push_str("[redacted-url]");
        } else {
            pre.push_str(token);
        }
        cursor = end;
    }
    pre.push_str(&text[cursor..]);

    let text = pre.as_str();
    let bytes = text.as_bytes();
    let mut out = String::with_capacity(text.len());
    let mut last_copied = 0usize;
    let mut index = 0usize;
    while index < bytes.len() {
        let ch = text[index..].chars().next().expect("char boundary");
        if is_key_start_boundary(text, index) && is_key_char(ch) {
            let token_end = scan_token_end(bytes, index);
            let token = &text[index..token_end];
            if !token.contains('=') && !token.contains(':') && looks_like_standalone_secret(token) {
                out.push_str(&text[last_copied..index]);
                out.push_str("[redacted]");
                last_copied = token_end;
                index = token_end;
                continue;
            }
            let key_start = index;
            let mut key_end = index;
            while key_end < bytes.len() && is_key_char(bytes[key_end] as char) {
                key_end += 1;
            }
            let key = clean_key_fragment(&text[key_start..key_end]);
            if matches!(
                key.as_str(),
                "pairing" | "pair" | "auth" | "oauth" | "device" | "verification" | "verify"
            ) {
                if let Some((value_start, value_end)) = scan_code_phrase_value(text, key_end) {
                    out.push_str(&text[last_copied..value_start]);
                    out.push_str("[redacted]");
                    last_copied = value_end;
                    index = value_end;
                    continue;
                }
            }
            let mut after_key = key_end;
            if after_key < bytes.len() && (bytes[after_key] == b'"' || bytes[after_key] == b'\'') {
                after_key += 1;
            }
            let mut separator_index = after_key;
            while separator_index < bytes.len()
                && (bytes[separator_index] == b' ' || bytes[separator_index] == b'\t')
            {
                separator_index += 1;
            }
            let has_separator = separator_index < bytes.len()
                && (bytes[separator_index] == b'=' || bytes[separator_index] == b':');
            let sensitive = is_sensitive_key_name(&key);
            let credential_pair = has_separator
                && bytes[separator_index] == b':'
                && separator_index == key_end
                && matches!(key.as_str(), "user" | "login" | "username" | "userid");
            if sensitive && has_separator {
                let mut value_start = separator_index + 1;
                while value_start < bytes.len()
                    && (bytes[value_start] == b' ' || bytes[value_start] == b'\t')
                {
                    value_start += 1;
                }
                let (_, value_end) = scan_assignment_value(text, value_start, &key);
                out.push_str(&text[last_copied..value_start]);
                out.push_str("[redacted]");
                last_copied = value_end;
                index = value_end;
                continue;
            }
            if credential_pair {
                let value_start = separator_index + 1;
                let value_end = scan_value_token_end(bytes, value_start);
                if value_end > value_start {
                    out.push_str(&text[last_copied..value_start]);
                    out.push_str("[redacted]");
                    last_copied = value_end;
                    index = value_end;
                    continue;
                }
            }
            if sensitive && !has_separator {
                let mut next = after_key;
                while next < bytes.len() && (bytes[next] == b' ' || bytes[next] == b'\t') {
                    next += 1;
                }
                if next < bytes.len() {
                    if bytes[next] == b'"' || bytes[next] == b'\'' {
                        let value_end = scan_quoted_end(text, next).unwrap_or(bytes.len());
                        out.push_str(&text[last_copied..next]);
                        out.push_str("[redacted]");
                        last_copied = value_end;
                        index = value_end;
                        continue;
                    }
                    let next_end = scan_token_end(bytes, next);
                    let next_token = &text[next..next_end];
                    let next_clean = clean_key_fragment(next_token);
                    if !next_token.contains('=')
                        && !next_token.contains(':')
                        && !next_token.starts_with('[')
                        && !is_stopword(&next_clean)
                        && !is_url_like_token(next_token)
                    {
                        // A standalone token (signed secret/JWT/opaque token) is complete on its
                        // own; trailing diagnostic words stay readable instead of being swallowed.
                        let end = if looks_like_standalone_secret(next_token) {
                            next_end
                        } else {
                            continue_phrase_value(text, next_end)
                        };
                        out.push_str(&text[last_copied..next]);
                        out.push_str("[redacted]");
                        last_copied = end;
                        index = end;
                        continue;
                    }
                }
            }
            if !has_separator && matches!(key.as_str(), "bearer" | "basic") {
                let mut next = after_key;
                while next < bytes.len() && (bytes[next] == b' ' || bytes[next] == b'\t') {
                    next += 1;
                }
                if next < bytes.len() {
                    let next_end = scan_token_end(bytes, next);
                    let next_token = &text[next..next_end];
                    let next_clean = clean_key_fragment(next_token);
                    if !next_token.contains('=')
                        && !next_token.contains(':')
                        && !next_token.starts_with('[')
                        && !is_stopword(&next_clean)
                        && !is_url_like_token(next_token)
                    {
                        out.push_str(&text[last_copied..next]);
                        out.push_str("[redacted]");
                        last_copied = next_end;
                        index = next_end;
                        continue;
                    }
                }
            }
            index = key_end;
            continue;
        }
        index += ch.len_utf8();
    }
    out.push_str(&text[last_copied..]);
    out
}

fn is_path_boundary(previous: Option<char>) -> bool {
    match previous {
        None => true,
        Some(ch) => {
            ch.is_whitespace() || matches!(ch, '(' | '[' | '{' | '"' | '\'' | '=' | ':' | ',' | ';')
        }
    }
}

fn is_path_stopword(word: &str) -> bool {
    is_stopword(word)
        || matches!(
            word,
            "permission"
                | "denied"
                | "found"
                | "such"
                | "access"
                | "unable"
                | "open"
                | "opening"
                | "read"
                | "reading"
                | "write"
                | "writing"
                | "directory"
                | "file"
                | "path"
                | "because"
                | "please"
                | "exist"
                | "exists"
                | "returned"
                | "return"
                | "due"
                | "errno"
                | "os"
                | "only"
                | "contains"
                | "already"
                | "again"
                | "available"
                | "see"
                | "try"
                | "retry"
        )
}

/// End of a path that starts immediately after an opening quote, excluding the closing quote.
fn quoted_path_end(text: &str, start: usize) -> Option<usize> {
    let bytes = text.as_bytes();
    if start == 0 {
        return None;
    }
    let quote = bytes[start - 1];
    if quote != b'"' && quote != b'\'' {
        return None;
    }
    Some(match scan_quoted_end(text, start - 1) {
        Some(end) => end.saturating_sub(1).max(start),
        None => text.len(),
    })
}

/// Whether a character ends an unquoted path. `)` is allowed only when immediately followed by
/// a path separator so `(x86)\App` stays intact while a sentence-closing `)` terminates.
fn is_path_terminator(
    text: &str,
    index: usize,
    ch: char,
    allow_parens: bool,
    stop_amp: bool,
) -> bool {
    match ch {
        '"' | '\'' | ',' | ';' | '<' | '>' | '|' | '*' | '?' | ']' | '}' | ':' | '=' => true,
        '&' => stop_amp,
        '(' => !allow_parens,
        ')' => {
            if !allow_parens {
                true
            } else {
                !text[index + ch.len_utf8()..]
                    .chars()
                    .next()
                    .is_some_and(|next| next == '/' || next == '\\')
            }
        }
        _ => false,
    }
}

fn scan_path_token_end(text: &str, start: usize, allow_parens: bool, stop_amp: bool) -> usize {
    let mut index = start;
    while index < text.len() {
        let ch = text[index..].chars().next().expect("char boundary");
        if ch.is_whitespace() {
            break;
        }
        let terminates = match ch {
            '"' | '\'' | ',' | ';' | '<' | '>' | '|' | '*' | '?' | ']' | '}' | ':' | '=' => true,
            '&' => stop_amp,
            '(' | ')' => !allow_parens,
            _ => false,
        };
        if terminates {
            break;
        }
        index += ch.len_utf8();
    }
    index
}

/// Scans an unquoted absolute path, continuing across spaces when the next token still looks
/// like part of the path (contains a separator or is not a diagnostic stopword). Stops at
/// path terminators and at sentence-ending punctuation before a space.
fn scan_unquoted_path_end(text: &str, start: usize, allow_parens: bool, stop_amp: bool) -> usize {
    let mut index = start;
    let mut end = start;
    while index < text.len() {
        let ch = text[index..].chars().next().expect("char boundary");
        let next_index = index + ch.len_utf8();
        if ch.is_whitespace() {
            let previous = text[..index].chars().next_back();
            if previous.is_some_and(|prev| matches!(prev, '.' | '!' | '?')) {
                break;
            }
            let mut next = next_index;
            while next < text.len() {
                let candidate = text[next..].chars().next().expect("char boundary");
                if candidate.is_whitespace() {
                    next += candidate.len_utf8();
                } else {
                    break;
                }
            }
            if next >= text.len() {
                break;
            }
            let next_ch = text[next..].chars().next().expect("char boundary");
            if is_path_terminator(text, next, next_ch, allow_parens, stop_amp) {
                break;
            }
            let token_end = scan_path_token_end(text, next, allow_parens, stop_amp);
            if token_end <= next {
                break;
            }
            let token = &text[next..token_end];
            let cleaned = clean_key_fragment(token);
            let continues =
                token.contains(['/', '\\']) || (!cleaned.is_empty() && !is_path_stopword(&cleaned));
            if !continues {
                break;
            }
            end = token_end;
            index = token_end;
            continue;
        }
        if is_path_terminator(text, index, ch, allow_parens, stop_amp) {
            break;
        }
        end = next_index;
        index = next_index;
    }
    end
}

fn redact_absolute_paths(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut index = 0usize;
    while index < text.len() {
        let ch = text[index..].chars().next().expect("char boundary");
        let previous = text[..index].chars().next_back();
        if is_path_boundary(previous) {
            // Windows drive path (C:\... / C:/...)
            let mut chars = text[index..].chars();
            let first = chars.next();
            let second = chars.next();
            let third = chars.next();
            if first.is_some_and(|ch| ch.is_ascii_alphabetic())
                && second == Some(':')
                && matches!(third, Some('\\' | '/'))
            {
                let end = quoted_path_end(text, index)
                    .unwrap_or_else(|| scan_unquoted_path_end(text, index + 3, true, false));
                out.push_str("[path]");
                index = end.max(index + 3);
                continue;
            }
            // UNC path (\\server\share)
            if first == Some('\\') && second == Some('\\') {
                let end = quoted_path_end(text, index)
                    .unwrap_or_else(|| scan_unquoted_path_end(text, index + 2, true, false));
                out.push_str("[path]");
                index = end.max(index + 2);
                continue;
            }
            // POSIX absolute path (/home/..., /Users/..., /tmp/...)
            if ch == '/'
                && text[index + 1..].chars().next().is_some_and(|next| {
                    next.is_ascii_alphanumeric() || matches!(next, '.' | '_' | '~' | '-')
                })
            {
                let end = quoted_path_end(text, index)
                    .unwrap_or_else(|| scan_unquoted_path_end(text, index, false, true));
                let segment = &text[index..end];
                let looks_absolute = segment[1..].contains('/')
                    || [
                        "/home", "/Users", "/tmp", "/etc", "/var", "/usr", "/opt", "/root",
                        "/proc", "/dev",
                    ]
                    .iter()
                    .any(|prefix| segment.starts_with(prefix));
                if looks_absolute {
                    out.push_str("[path]");
                    index = end;
                    continue;
                }
            }
            // Tilde home path (~/.witcode/...)
            if ch == '~'
                && text[index + 1..]
                    .chars()
                    .next()
                    .is_some_and(|next| next == '/' || next == '\\')
            {
                let end = quoted_path_end(text, index)
                    .unwrap_or_else(|| scan_unquoted_path_end(text, index, false, true));
                out.push_str("[path]");
                index = end;
                continue;
            }
        }
        out.push(ch);
        index += ch.len_utf8();
    }
    out
}

/// Sanitizes the optional error fields of a controller status snapshot before it can be emitted,
/// replayed or returned to renderer callers.
fn sanitize_status_payload(value: Value) -> Value {
    let Value::Object(mut object) = value else {
        return value;
    };
    if let Some(Value::String(error)) = object.get_mut("error") {
        if !error.is_empty() {
            *error = sanitize_error_text(error);
        }
    }
    if let Some(Value::Object(failure)) = object.get_mut("failure") {
        if let Some(Value::String(message)) = failure.get_mut("message") {
            if !message.is_empty() {
                *message = sanitize_error_text(message);
            }
        }
    }
    Value::Object(object)
}

fn auth_check_error(detail: &str) -> String {
    format!(
        "web remote auth check failed: {}",
        sanitize_error_text(detail)
    )
}

fn format_loopback_start_error(host: LoopbackHost, port: u16, error: &ServerError) -> String {
    let address = format!("{}:{port}", host.url_host());
    match error {
        ServerError::Bind(io_error) => format!(
            "web remote control loopback server failed to bind {address}: {}",
            sanitize_error_text(&io_error.to_string())
        ),
        other => format!(
            "web remote control loopback server failed to start on {address}: {}",
            sanitize_error_text(&other.to_string())
        ),
    }
}

#[derive(Clone)]
enum EventEmitterBinding {
    /// Invoked directly without holding the platform event ordering lock (tests / injected
    /// emitters installed through [`WebRemoteRuntime::set_event_emitter`]).
    Direct(WebRemoteEventEmitter),
    /// Invoked while the platform event ordering lock is held; delivery must not re-acquire it.
    /// Production status publishing uses this mode so the state snapshot, committed publish
    /// snapshot and live emission are atomic with subscription registration + replay.
    Ordered(WebRemoteEventEmitter),
}

/// Process-level bridge backing `onWebRemoteControlStatusChanged`.
///
/// Tauri 2.13 has no weak `AppHandle`, so this registry intentionally holds the only strong
/// `AppHandle` clone. Consequently `PRODUCTION_APP -> AppHandle -> AppManager -> PlatformManager
/// -> WebRemoteRuntime` keeps the runtime alive and [`WebRemoteRuntime::drop`] is not relied on
/// in production; the bridge and emitter are released explicitly when the main window is
/// destroyed ([`WebRemoteRuntime::shutdown_async`]) and on process exit
/// ([`WebRemoteRuntime::shutdown_blocking`] / [`shutdown_on_exit`]). `Drop` remains a
/// defensive fallback only for runtimes that own no bridge (tests / embedded construction).
struct ProductionBridge {
    token: u64,
    app: AppHandle,
    runtime: std::sync::Weak<WebRemoteRuntime>,
}

static PRODUCTION_APP: Mutex<Option<ProductionBridge>> = Mutex::new(None);
static NEXT_PRODUCTION_BRIDGE_TOKEN: AtomicU64 = AtomicU64::new(1);

struct StatusPublishGate {
    last_emitted: Value,
}

struct WebRemoteShared {
    controller: Arc<Mutex<WebRemoteController>>,
    workspaces: Mutex<Vec<Value>>,
    emitter: Mutex<Option<EventEmitterBinding>>,
    generation: AtomicU64,
    server_handle: Mutex<Option<(u64, ServerHandle)>>,
    status_publish: Mutex<StatusPublishGate>,
    /// Serializes Direct-mode status publishes without holding `status_publish` across the
    /// emitter call (avoids the `status_publish -> ORDER` vs `ORDER -> status_publish` cycle).
    direct_publish_serial: Mutex<()>,
    /// Serializes renderer-action registration + emit against generation teardown so a handler
    /// that passed its entry generation check cannot emit after stop/auth-loss.
    event_dispatch_gate: Mutex<()>,
    /// Number of platform workers admitted to run their blocking executor; kept outside the
    /// dispatch gate so a slow executor never blocks registration/terminal dispatch, while
    /// teardown still waits (bounded) for admitted side effects to finish.
    executor_inflight: Mutex<usize>,
    executor_drained: Condvar,
    pending_config: app_payload::PendingConfig,
    pending_bridge: Mutex<app_payload::PendingBridge>,
    platform_inflight: AtomicUsize,
    platform_executor: Option<app_payload::WebRemotePlatformExecutor>,
    rpc_limits: RpcFrameLimits,
    rpc_assembly_timeout_ms: Option<u64>,
    rpc_channel_factory: Option<rpc_bridge::RpcChannelFactory>,
    rpc_bridges: Mutex<rpc_bridge::RpcBridgeRegistry>,
    attachment_quota: Mutex<app_payload::RemoteAttachmentQuota>,
    #[cfg(test)]
    request_pause_hook: Mutex<Option<Arc<dyn Fn() + Send + Sync>>>,
}

impl WebRemoteShared {
    fn state(&self) -> RemoteState {
        lock(&self.controller).state()
    }

    fn live_status_json(&self) -> Value {
        let controller = lock(&self.controller);
        let value = serde_json::to_value(controller.status())
            .expect("WebRemoteControlStatus must serialize");
        sanitize_status_payload(value)
    }

    /// Last published (or emitter-synced) status snapshot. Subscription replay and public status
    /// reads use this snapshot so they can never observe a state that has not been emitted yet
    /// nor a stale state after a newer publish completed.
    fn published_status_json(&self) -> Value {
        lock(&self.status_publish).last_emitted.clone()
    }

    fn emitter_binding(&self) -> Option<EventEmitterBinding> {
        lock(&self.emitter).clone()
    }

    fn workspace_targets_snapshot(&self) -> Vec<Value> {
        lock(&self.workspaces).clone()
    }

    /// Emits one non-status event through the installed emitter. Ordered emitters are invoked
    /// while holding the platform event ordering lock so delivery is serialized with
    /// subscription registration/replay.
    fn emit_event(&self, event: &str, payload: Value) -> usize {
        match self.emitter_binding() {
            Some(EventEmitterBinding::Direct(emit)) => emit(event, payload),
            Some(EventEmitterBinding::Ordered(emit)) => {
                let _order = crate::platform::lock_platform_event_order();
                emit(event, payload)
            }
            None => 0,
        }
    }

    /// Publishes the live controller status when it differs from the last emitted payload.
    ///
    /// The gate lock serializes concurrent publishers and guarantees events are emitted in the
    /// same order their snapshots were read. When `expected_generation` is supplied the publish
    /// is dropped if the runtime generation has moved on (stale server/operation).
    ///
    /// With an ordered emitter (production and the ordered-emitter tests) the caller holds the
    /// platform event ordering lock across the live state read, the committed snapshot update and
    /// the live emission, so `register_platform_subscription` (which also holds that lock while
    /// it inserts the subscription, reads the replay snapshot and emits replay) either runs
    /// entirely before a publish (and receives it live) or entirely after (and replays it),
    /// never both and never in reverse order.
    fn publish_status_if_changed(&self, expected_generation: Option<u64>) -> Option<Value> {
        match self.emitter_binding() {
            Some(EventEmitterBinding::Ordered(emit)) => {
                let _order = crate::platform::lock_platform_event_order();
                self.publish_status_with(expected_generation, Some(emit))
            }
            Some(EventEmitterBinding::Direct(emit)) => {
                self.publish_status_direct(expected_generation, emit)
            }
            None => self.publish_status_with(expected_generation, None),
        }
    }

    /// Direct emitters (tests / injected collectors) may call back into the platform event bus,
    /// which acquires the platform event ordering lock. Holding `status_publish` across that
    /// call while subscription registration holds `ORDER` and calls `status_json()` (which
    /// acquires `status_publish`) would invert the lock order and deadlock (P1 review F2).
    /// Serialize direct publishes with `direct_publish_serial` and release `status_publish`
    /// before invoking the emitter; production uses the ordered path where `ORDER` is taken
    /// first, keeping snapshot update + emission atomic.
    fn publish_status_direct(
        &self,
        expected_generation: Option<u64>,
        emit: WebRemoteEventEmitter,
    ) -> Option<Value> {
        let _serial = lock(&self.direct_publish_serial);
        let next = {
            let mut gate = lock(&self.status_publish);
            if let Some(generation) = expected_generation {
                if self.generation.load(Ordering::SeqCst) != generation {
                    return None;
                }
            }
            let next = self.live_status_json();
            if gate.last_emitted == next {
                return None;
            }
            gate.last_emitted = next.clone();
            next
        };
        let _ = emit(WEB_REMOTE_CONTROL_STATUS_EVENT, next.clone());
        Some(next)
    }

    /// Atomically invalidates the current generation and clears all generation-bound pending
    /// work (renderer round-trips + RPC bridges). Any `register_and_emit` holding the dispatch
    /// gate finishes before the generation bump, so teardown is linearizable with in-flight
    /// renderer-action dispatch.
    fn begin_teardown_generation(&self) -> u64 {
        let generation = {
            let _gate = lock(&self.event_dispatch_gate);
            let generation = self.generation.fetch_add(1, Ordering::SeqCst) + 1;
            app_payload::clear_pending_for_teardown(self);
            generation
        };
        // Wait for platform executors admitted before the bump outside the gate so
        // registration/terminal dispatch is never blocked behind a slow Docker/WSL/MCP call.
        app_payload::wait_for_inflight_executors(self, app_payload::TEARDOWN_EXECUTOR_WAIT);
        generation
    }

    /// Sends a payload for `generation` and reports transport failures so the RPC bridge can
    /// degrade explicitly instead of silently dropping frames.
    pub(super) fn send_data_checked(
        &self,
        generation: u64,
        connection_id: witcode_web_remote::ConnectionId,
        payload: Value,
    ) -> Result<(), ServerError> {
        if self.generation.load(Ordering::SeqCst) != generation {
            return Err(ServerError::Stopped);
        }
        let handle = {
            let guard = lock(&self.server_handle);
            match guard.as_ref() {
                Some((handle_generation, handle)) if *handle_generation == generation => {
                    handle.clone()
                }
                _ => return Err(ServerError::Stopped),
            }
        };
        if self.generation.load(Ordering::SeqCst) != generation {
            return Err(ServerError::Stopped);
        }
        handle.send_data(connection_id, payload)
    }

    fn publish_status_with(
        &self,
        expected_generation: Option<u64>,
        emitter: Option<WebRemoteEventEmitter>,
    ) -> Option<Value> {
        let mut gate = lock(&self.status_publish);
        if let Some(generation) = expected_generation {
            if self.generation.load(Ordering::SeqCst) != generation {
                return None;
            }
        }
        let next = self.live_status_json();
        if gate.last_emitted == next {
            return None;
        }
        gate.last_emitted = next.clone();
        if let Some(emit) = emitter {
            let _ = emit(WEB_REMOTE_CONTROL_STATUS_EVENT, next.clone());
        }
        drop(gate);
        Some(next)
    }
}

struct WebRemoteHandler {
    shared: Arc<WebRemoteShared>,
    generation: u64,
}

impl LoopbackHostHandler for WebRemoteHandler {
    fn on_event(&self, event: ServerEvent) -> Option<Value> {
        // Only record the event category on failure; never log payloads, tokens or codes.
        let category = match &event {
            ServerEvent::TerminalConnected { .. } => "terminal-connected",
            ServerEvent::TerminalData { .. } => "terminal-data",
            ServerEvent::TerminalDisconnected { .. } => "terminal-disconnected",
        };
        let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            app_payload::handle_event(&self.shared, self.generation, event)
        }));
        match outcome {
            Ok(reply) => reply,
            Err(_) => {
                eprintln!(
                    "witcode: web remote control handler panicked while processing {category}; dropping event"
                );
                None
            }
        }
    }
}

#[derive(Default)]
struct WebRemoteLifecycle {
    server: Option<LoopbackServer>,
    stopping: bool,
}

/// Managed Web remote control runtime (single main-window controller + loopback server).
pub struct WebRemoteRuntime {
    shared: Arc<WebRemoteShared>,
    lifecycle: Mutex<WebRemoteLifecycle>,
    lifecycle_cv: Condvar,
    loopback_host: LoopbackHost,
    desired_port: u16,
    limits: RemoteLimits,
    server_overrides: WebRemoteServerOverrides,
    #[cfg(test)]
    auth_teardown_pause_hook: Mutex<Option<Arc<dyn Fn() + Send + Sync>>>,
    #[cfg(test)]
    start_active_pause_hook: Mutex<Option<Arc<dyn Fn() + Send + Sync>>>,
}

impl WebRemoteRuntime {
    /// Builds a runtime bound to `host:port`. `port = 0` selects an ephemeral loopback port at
    /// start time (the controller is re-keyed to the bound port before the session starts).
    pub fn with_loopback(
        host: LoopbackHost,
        port: u16,
        limits: RemoteLimits,
    ) -> Result<Self, String> {
        // `RemoteSettings::validate` rejects port 0; the controller uses a valid placeholder port
        // that is replaced by `apply_settings` once the ephemeral listener is bound.
        let controller_port = if port == 0 { 1 } else { port };
        let settings = RemoteSettings {
            transport: TransportSettings::Loopback {
                host,
                port: controller_port,
            },
            limits: limits.clone(),
        };
        let controller = WebRemoteController::new(settings)
            .map_err(|error| format!("invalid web remote control settings: {error}"))?;
        let rpc_limits = RpcFrameLimits::for_remote_limits(&limits)
            .map_err(|error| format!("invalid web remote control rpc limits: {error}"))?;
        Ok(Self {
            shared: Arc::new(WebRemoteShared {
                controller: Arc::new(Mutex::new(controller)),
                workspaces: Mutex::new(Vec::new()),
                emitter: Mutex::new(None),
                generation: AtomicU64::new(0),
                server_handle: Mutex::new(None),
                status_publish: Mutex::new(StatusPublishGate {
                    last_emitted: json!({ "status": "idle" }),
                }),
                direct_publish_serial: Mutex::new(()),
                event_dispatch_gate: Mutex::new(()),
                executor_inflight: Mutex::new(0),
                executor_drained: Condvar::new(),
                pending_config: app_payload::PendingConfig::default(),
                pending_bridge: Mutex::new(app_payload::PendingBridge::default()),
                platform_inflight: AtomicUsize::new(0),
                platform_executor: None,
                rpc_limits,
                rpc_assembly_timeout_ms: None,
                rpc_channel_factory: None,
                rpc_bridges: Mutex::new(rpc_bridge::RpcBridgeRegistry::default()),
                attachment_quota: Mutex::new(app_payload::RemoteAttachmentQuota::default()),
                #[cfg(test)]
                request_pause_hook: Mutex::new(None),
            }),
            lifecycle: Mutex::new(WebRemoteLifecycle::default()),
            lifecycle_cv: Condvar::new(),
            loopback_host: host,
            desired_port: port,
            limits,
            server_overrides: WebRemoteServerOverrides::default(),
            #[cfg(test)]
            auth_teardown_pause_hook: Mutex::new(None),
            #[cfg(test)]
            start_active_pause_hook: Mutex::new(None),
        })
    }

    /// Overrides server timeouts (tests).
    pub fn with_server_overrides(mut self, overrides: WebRemoteServerOverrides) -> Self {
        self.server_overrides = overrides;
        self
    }

    /// Overrides renderer round-trip timeouts/limits (tests).
    pub fn with_pending_config(mut self, config: PendingConfig) -> Self {
        Arc::get_mut(&mut self.shared)
            .expect("WebRemoteRuntime builders must run before sharing")
            .pending_config = config;
        self
    }

    /// Overrides host platform capability execution for `platform-request` (tests). Never set in
    /// production; validation and whitelist enforcement still run before the executor is called.
    pub fn with_platform_executor(mut self, executor: WebRemotePlatformExecutor) -> Self {
        Arc::get_mut(&mut self.shared)
            .expect("WebRemoteRuntime builders must run before sharing")
            .platform_executor = Some(executor);
        self
    }

    /// Overrides the per-terminal RPC `ChannelServer` factory (tests). Production uses
    /// `HostState::services()` + `witcode_host::register_all` through the process bridge.
    pub fn with_rpc_channel_factory(mut self, factory: RpcChannelFactory) -> Self {
        Arc::get_mut(&mut self.shared)
            .expect("WebRemoteRuntime builders must run before sharing")
            .rpc_channel_factory = Some(factory);
        self
    }

    /// Overrides the RPC assembly timeout in milliseconds (tests).
    pub fn with_rpc_assembly_timeout_ms(mut self, timeout_ms: u64) -> Self {
        Arc::get_mut(&mut self.shared)
            .expect("WebRemoteRuntime builders must run before sharing")
            .rpc_assembly_timeout_ms = Some(timeout_ms);
        self
    }

    /// Installs the platform event emitter used for `onWebRemoteControlStatusChanged`.
    pub fn set_event_emitter(&self, emitter: WebRemoteEventEmitter) {
        let mut gate = lock(&self.shared.status_publish);
        let current = self.shared.live_status_json();
        gate.last_emitted = current;
        *lock(&self.shared.emitter) = Some(EventEmitterBinding::Direct(emitter));
    }

    /// Installs an emitter that is invoked while holding the platform event ordering lock.
    /// Delivery through this emitter must not re-acquire that lock.
    fn set_ordered_event_emitter(&self, emitter: WebRemoteEventEmitter) {
        let mut gate = lock(&self.shared.status_publish);
        let current = self.shared.live_status_json();
        gate.last_emitted = current;
        *lock(&self.shared.emitter) = Some(EventEmitterBinding::Ordered(emitter));
    }

    /// Drops the installed emitter. Called after terminal shutdown so closures (including
    /// production bridges that used to capture an `AppHandle`) cannot keep application state
    /// alive; idempotent.
    fn clear_event_emitter(&self) {
        let _gate = lock(&self.shared.status_publish);
        *lock(&self.shared.emitter) = None;
    }

    fn bump_generation(&self) -> u64 {
        self.shared.generation.fetch_add(1, Ordering::SeqCst) + 1
    }

    /// Bumps the generation for a new server and clears pending renderer work/RPC bridges from
    /// the previous generation under the dispatch gate **before** the loopback server starts
    /// and the controller can accept connections. The success path must not clear afterwards:
    /// a new terminal may already have registered its active connection, pending request or
    /// RPC bridge by then.
    fn begin_start_generation(&self) -> u64 {
        let _gate = lock(&self.shared.event_dispatch_gate);
        let generation = self.bump_generation();
        app_payload::clear_pending_for_teardown(&self.shared);
        generation
    }

    fn build_server_config(&self, port: u16) -> LoopbackServerConfig {
        let mut config =
            LoopbackServerConfig::new(self.loopback_host, port).with_limits(self.limits.clone());
        if let Some(timeout) = self.server_overrides.shutdown_timeout {
            config = config.with_shutdown_timeout(timeout);
        }
        if let Some(timeout) = self.server_overrides.handshake_timeout {
            config = config.with_handshake_timeout(timeout);
        }
        if let Some(timeout) = self.server_overrides.first_frame_timeout {
            config = config.with_first_frame_timeout(timeout);
        }
        config
    }

    /// Current contract status payload. In the idle state this is exactly `{"status":"idle"}`.
    ///
    /// Returns the last published (or emitter-synced) status snapshot. Subscription replay uses
    /// this same method, so replay can never race ahead of an in-flight publish.
    pub fn status_json(&self) -> Value {
        self.shared.published_status_json()
    }

    /// Current controller state (tests / diagnostics).
    pub fn state(&self) -> RemoteState {
        self.shared.state()
    }

    /// Whether the loopback server currently owns a live thread (tests / diagnostics).
    pub fn is_running(&self) -> bool {
        lock(&self.lifecycle)
            .server
            .as_ref()
            .is_some_and(LoopbackServer::is_running)
    }

    /// Bound loopback port while a server is active.
    pub fn bound_port(&self) -> Option<u16> {
        lock(&self.shared.server_handle)
            .as_ref()
            .map(|(_, handle)| handle.bound_port())
    }

    /// `startWebRemoteControl` runtime entry (blocking; call from `spawn_blocking`).
    ///
    /// Binds the loopback listener, starts the real HTTP/WS server, drives the controller to
    /// `running` and returns the contract `WebRemoteStartResult`. Failures are explicit and roll
    /// back any partially created server; the controller never reports `running` without a live
    /// listener.
    pub fn start(&self, context: StartContext) -> Result<Value, String> {
        if context.workspace_path.trim().is_empty() {
            return Err("workspacePath must not be empty".to_owned());
        }
        if context.workspace_path.chars().count() > MAX_WORKSPACE_PATH_CHARS {
            return Err(format!(
                "workspacePath must not exceed {MAX_WORKSPACE_PATH_CHARS} characters"
            ));
        }
        let mut lifecycle = lock(&self.lifecycle);
        if lifecycle.stopping {
            return Err("web remote control is stopping; retry shortly".to_owned());
        }
        if lifecycle.server.is_some() {
            let alive = lifecycle
                .server
                .as_ref()
                .is_some_and(LoopbackServer::is_running);
            if alive {
                let state = self.shared.state();
                if state.has_live_session() {
                    return Err("web remote control session is already running".to_owned());
                }
                let mut server = lifecycle.server.take().expect("server checked above");
                self.shared.begin_teardown_generation();
                *lock(&self.shared.server_handle) = None;
                drop(lifecycle);
                server.stop();
                eprintln!(
                    "witcode: web remote control loopback server was alive without a live session; stopped it"
                );
                return Err(
                    "web remote control state is inconsistent; stop the session first".to_owned(),
                );
            }
            let mut server = lifecycle.server.take().expect("server checked above");
            self.shared.begin_teardown_generation();
            *lock(&self.shared.server_handle) = None;
            drop(lifecycle);
            let had_live_session = self.shared.state().has_live_session();
            if had_live_session {
                let mut controller = lock(&self.shared.controller);
                let _ = controller
                    .on_transport_failed("web remote control loopback server stopped unexpectedly");
            }
            server.stop();
            self.shared.publish_status_if_changed(None);
            return Err("web remote control loopback server stopped unexpectedly".to_owned());
        }

        let controller_port = {
            let controller = lock(&self.shared.controller);
            match controller.state() {
                RemoteState::AuthRequired => return Err("remote auth is required".to_owned()),
                state if state.has_live_session() => {
                    return Err("web remote control session is already running".to_owned())
                }
                _ => {}
            }
            match &controller.settings().transport {
                TransportSettings::Loopback { port, .. } => *port,
                TransportSettings::RelayV2 { .. } => {
                    return Err("relay-v2 transport is not wired in the desktop host".to_owned())
                }
            }
        };

        let bind_port = self.desired_port;
        let config = self.build_server_config(bind_port);
        let generation = self.begin_start_generation();
        let handler = Arc::new(WebRemoteHandler {
            shared: Arc::clone(&self.shared),
            generation,
        });
        let mut server =
            match LoopbackServer::start(config, Arc::clone(&self.shared.controller), handler) {
                Ok(server) => server,
                Err(error) => {
                    let message =
                        format_loopback_start_error(self.loopback_host, bind_port, &error);
                    self.shared.begin_teardown_generation();
                    drop(lifecycle);
                    return Err(message);
                }
            };

        if self.desired_port == 0 {
            let bound_port = server.bound_port();
            let mut settings = RemoteSettings::loopback(self.loopback_host, bound_port);
            settings.limits = self.limits.clone();
            let outcome = {
                let mut controller = lock(&self.shared.controller);
                controller.apply_settings(settings)
            };
            if let Err(error) = outcome {
                self.shared.begin_teardown_generation();
                drop(lifecycle);
                server.stop();
                return Err(format!(
                    "web remote control failed to apply loopback settings: {}",
                    sanitize_error_text(&error.to_string())
                ));
            }
        } else if server.bound_port() != controller_port {
            let bound_port = server.bound_port();
            self.shared.begin_teardown_generation();
            drop(lifecycle);
            server.stop();
            return Err(format!(
                "web remote control loopback server bound port {bound_port} does not match configured port {controller_port}"
            ));
        }

        let handle = server.handle();
        *lock(&self.shared.server_handle) = Some((generation, handle));
        let start_result = {
            let mut controller = lock(&self.shared.controller);
            controller.start(context, unix_now())
        };
        match start_result {
            Ok(result) => {
                let value = match serde_json::to_value(&result) {
                    Ok(value) => value,
                    Err(error) => {
                        self.shared.begin_teardown_generation();
                        *lock(&self.shared.server_handle) = None;
                        drop(lifecycle);
                        server.stop();
                        {
                            let mut controller = lock(&self.shared.controller);
                            let _ = controller.stop();
                        }
                        self.shared.publish_status_if_changed(None);
                        return Err(format!(
                            "web remote control failed to serialize start result: {error}"
                        ));
                    }
                };
                #[cfg(test)]
                self.run_start_active_pause_hook();
                lifecycle.server = Some(server);
                drop(lifecycle);
                self.shared.publish_status_if_changed(Some(generation));
                Ok(value)
            }
            Err(error) => {
                self.shared.begin_teardown_generation();
                *lock(&self.shared.server_handle) = None;
                drop(lifecycle);
                server.stop();
                self.shared.publish_status_if_changed(None);
                Err(format!(
                    "web remote control failed to start session: {}",
                    sanitize_error_text(&error.to_string())
                ))
            }
        }
    }

    /// `stopWebRemoteControl` runtime entry (blocking; idempotent).
    ///
    /// Revokes credentials and bumps the generation before joining the server thread so the
    /// active terminal receives close code `4010` and late handler events are dropped. An
    /// `auth-required` controller stays `auth-required`.
    pub fn stop(&self) -> Result<Value, String> {
        let mut lifecycle = lock(&self.lifecycle);
        while lifecycle.stopping {
            lifecycle = self
                .lifecycle_cv
                .wait(lifecycle)
                .unwrap_or_else(|poisoned| poisoned.into_inner());
        }
        if lifecycle.server.is_none() {
            let state = self.shared.state();
            if matches!(state, RemoteState::Idle | RemoteState::AuthRequired) {
                drop(lifecycle);
                return Ok(self.status_json());
            }
        }
        lifecycle.stopping = true;
        let server = lifecycle.server.take();
        self.shared.begin_teardown_generation();
        *lock(&self.shared.server_handle) = None;
        drop(lifecycle);
        let controller_result = {
            let mut controller = lock(&self.shared.controller);
            controller
                .stop()
                .map_err(|error| sanitize_error_text(&error.to_string()))
        };
        if let Some(mut server) = server {
            server.stop();
        }
        {
            let mut lifecycle = lock(&self.lifecycle);
            lifecycle.stopping = false;
            self.lifecycle_cv.notify_all();
        }
        self.shared.publish_status_if_changed(None);
        controller_result?;
        Ok(self.status_json())
    }

    /// Drives `on_auth_state_changed` from an independently read credential state.
    ///
    /// Signed-in waits for any in-flight teardown (including the `stopping` flag used while an
    /// auth-loss stop joins the server) and publishes while holding the lifecycle lock, so a
    /// concurrent signed-out teardown can never publish a stale `auth-required` after a newer
    /// `idle`, nor can a signed-in restore slip into a teardown. Signed-out tears down the
    /// loopback server and lands in `auth-required`; `stop` keeps that lock until signed-in
    /// restores `idle`.
    pub fn apply_auth_state(&self, signed_in: bool) -> Result<Value, String> {
        let mut lifecycle = lock(&self.lifecycle);
        while lifecycle.stopping {
            lifecycle = self
                .lifecycle_cv
                .wait(lifecycle)
                .unwrap_or_else(|poisoned| poisoned.into_inner());
        }
        if signed_in {
            let outcome = {
                let mut controller = lock(&self.shared.controller);
                controller
                    .on_auth_state_changed(true)
                    .map_err(|error| sanitize_error_text(&error.to_string()))
            };
            // Publish while still holding `lifecycle` so the restore cannot race a teardown.
            self.shared.publish_status_if_changed(None);
            drop(lifecycle);
            outcome?;
            return Ok(self.status_json());
        }
        let server = lifecycle.server.take();
        let has_server = server.is_some();
        if has_server {
            lifecycle.stopping = true;
        }
        self.shared.begin_teardown_generation();
        *lock(&self.shared.server_handle) = None;
        let outcome = {
            let mut controller = lock(&self.shared.controller);
            controller
                .on_auth_state_changed(false)
                .map_err(|error| sanitize_error_text(&error.to_string()))
        };
        if has_server {
            drop(lifecycle);
            #[cfg(test)]
            self.run_auth_teardown_pause_hook();
            if let Some(mut server) = server {
                server.stop();
            }
            // Publish the terminal `auth-required` snapshot before clearing `stopping` so a
            // waiting signed-in restore always emits `idle` after it.
            self.shared.publish_status_if_changed(None);
            let mut lifecycle = lock(&self.lifecycle);
            lifecycle.stopping = false;
            self.lifecycle_cv.notify_all();
        } else {
            // No server to stop: keep `lifecycle` held across the controller transition and
            // publish so signed-in cannot interleave and observe a stale order.
            self.shared.publish_status_if_changed(None);
            drop(lifecycle);
        }
        outcome?;
        Ok(self.status_json())
    }

    /// Clones the runtime and stops it on a dedicated thread (window destroyed path). Once
    /// stopped, the installed emitter is dropped and the process production bridge is released
    /// so the static `AppHandle` no longer keeps this runtime alive after the window closes.
    pub fn shutdown_async(self: &Arc<Self>) {
        let runtime = Arc::clone(self);
        if let Err(error) = std::thread::Builder::new()
            .name("witcode-web-remote-shutdown".to_owned())
            .spawn(move || {
                let _ = runtime.stop();
                runtime.clear_event_emitter();
                release_production_bridge_for(&runtime);
            })
        {
            eprintln!("witcode: failed to spawn web remote control shutdown thread: {error}");
            let _ = self.stop();
            self.clear_event_emitter();
            release_production_bridge_for(self);
        }
    }

    /// Stops the runtime on the calling thread, waiting for an in-flight async shutdown, then
    /// drops the installed emitter and releases the production bridge so neither retains
    /// application state after exit.
    pub fn shutdown_blocking(&self) {
        let _ = self.stop();
        self.clear_event_emitter();
        release_production_bridge_for(self);
    }

    #[cfg(test)]
    fn set_auth_teardown_pause_hook(&self, hook: Option<Arc<dyn Fn() + Send + Sync>>) {
        *lock(&self.auth_teardown_pause_hook) = hook;
    }

    #[cfg(test)]
    fn set_start_active_pause_hook(&self, hook: Option<Arc<dyn Fn() + Send + Sync>>) {
        *lock(&self.start_active_pause_hook) = hook;
    }

    #[cfg(test)]
    fn set_request_pause_hook(&self, hook: Option<Arc<dyn Fn() + Send + Sync>>) {
        *lock(&self.shared.request_pause_hook) = hook;
    }

    #[cfg(test)]
    fn run_auth_teardown_pause_hook(&self) {
        let hook = lock(&self.auth_teardown_pause_hook).clone();
        if let Some(hook) = hook {
            hook();
        }
    }

    #[cfg(test)]
    fn run_start_active_pause_hook(&self) {
        let hook = lock(&self.start_active_pause_hook).clone();
        if let Some(hook) = hook {
            hook();
        }
    }

    /// Stores the validated workspace target list and, when the content changed and an
    /// authenticated terminal is connected for the current generation, pushes
    /// `workspace-list-updated` outside all locks. Identical lists are not re-pushed and syncing
    /// with no connected terminal is a silent success.
    pub fn sync_workspaces(&self, value: &Value) -> Result<(), String> {
        let targets = parse_workspace_targets(value)?;
        let changed = {
            let mut workspaces = lock(&self.shared.workspaces);
            if *workspaces == targets {
                false
            } else {
                *workspaces = targets.clone();
                true
            }
        };
        if changed {
            app_payload::push_workspace_list_updated(&self.shared, &targets);
        }
        Ok(())
    }

    /// Stored workspace target snapshots (last synced list).
    pub fn workspace_targets(&self) -> Vec<Value> {
        lock(&self.shared.workspaces).clone()
    }

    /// Completes one pending renderer round-trip (called by `witcode_platform_respond`).
    ///
    /// Only the two Web remote control renderer events are accepted; unknown, duplicate, expired
    /// or mismatched responses are ignored without emitting frames.
    pub fn complete_renderer_response(
        &self,
        event: &str,
        request_id: &str,
        response: Value,
    ) -> Result<(), String> {
        app_payload::complete_renderer_response(&self.shared, event, request_id, &response)
    }
}

impl Default for WebRemoteRuntime {
    fn default() -> Self {
        Self::with_loopback(
            LoopbackHost::V4,
            DEFAULT_WEB_REMOTE_LOOPBACK_PORT,
            RemoteLimits::default(),
        )
        .expect("static loopback Web remote settings must be valid")
    }
}

impl Drop for WebRemoteRuntime {
    fn drop(&mut self) {
        // Defensive cleanup: stop the server thread (LoopbackServer::drop would also stop),
        // break the `shared.server_handle -> ServerHandle -> handler -> shared` reference cycle
        // and drop any installed emitter closure. In production the static `PRODUCTION_APP`
        // bridge holds the strong `AppHandle` and therefore keeps this runtime alive, so this
        // Drop is reached only by runtimes not owned through that bridge (tests/embedded); the
        // explicit window-destroyed/exit hooks above release the production bridge.
        let server = {
            let mut lifecycle = lock(&self.lifecycle);
            let server = lifecycle.server.take();
            self.shared.begin_teardown_generation();
            *lock(&self.shared.server_handle) = None;
            server
        };
        if let Some(mut server) = server {
            server.stop();
        }
        *lock(&self.shared.emitter) = None;
        release_production_bridge_for(self);
    }
}

fn runtime_from_app(app: &AppHandle) -> Option<Arc<WebRemoteRuntime>> {
    let manager = app.try_state::<PlatformManager>()?;
    let inner = manager.lock();
    Some(Arc::clone(&inner.web_remote))
}

/// Window teardown hook. Must be called from `on_window_event`.
pub fn handle_window_event<R: tauri::Runtime>(window: &Window<R>, event: &WindowEvent) {
    if window.label() != "main" || !matches!(event, WindowEvent::Destroyed) {
        return;
    }
    let Some(manager) = window.app_handle().try_state::<PlatformManager>() else {
        return;
    };
    let runtime = {
        let inner = manager.lock();
        Arc::clone(&inner.web_remote)
    };
    runtime.shutdown_async();
}

/// Process exit hook. Must be called from `RunEvent::Exit`; waits for any in-flight shutdown and
/// releases the loopback port before the process exits. Safe no-op when state is unavailable.
pub fn shutdown_on_exit(app: &AppHandle) {
    if let Some(manager) = app.try_state::<PlatformManager>() {
        let runtime = {
            let inner = manager.lock();
            Arc::clone(&inner.web_remote)
        };
        // Releases only the bridge owned by this runtime (multi-instance safe).
        runtime.shutdown_blocking();
    } else {
        // Setup may have failed before the manager was managed. No production bridge can exist
        // without the manager state, so there is nothing this hook can address.
        eprintln!(
            "witcode: web remote control exit hook could not resolve the platform manager; skipping production bridge release"
        );
    }
}

/// Installs the production ordered emitter for `onWebRemoteControlStatusChanged` on the managed
/// runtime. Called from the Tauri setup hook immediately after `PlatformManager::initialize`.
///
/// The installed closure captures no `AppHandle`: it looks up the process bridge in
/// [`PRODUCTION_APP`] and only delivers when the bridge token matches this runtime's emitter
/// installation. The bridge itself keeps one strong `AppHandle` because Tauri 2.13 has no weak
/// handle; it is released explicitly by [`WebRemoteRuntime::shutdown_async`] (window destroyed),
/// [`WebRemoteRuntime::shutdown_blocking`] / [`shutdown_on_exit`] (process exit), and is
/// re-installed by [`ensure_production_emitter`] if the runtime is driven again afterwards.
pub fn install_production_emitter(app: &AppHandle) {
    // Resolve the managed runtime before touching the global bridge: a missing state must not
    // leak a strong AppHandle or overwrite an existing instance's bridge.
    let Some(manager) = app.try_state::<PlatformManager>() else {
        eprintln!("witcode: web remote control production emitter not installed: platform manager unavailable");
        return;
    };
    let runtime = {
        let inner = manager.lock();
        Arc::clone(&inner.web_remote)
    };
    let token = NEXT_PRODUCTION_BRIDGE_TOKEN.fetch_add(1, Ordering::SeqCst);
    *lock(&PRODUCTION_APP) = Some(ProductionBridge {
        token,
        app: app.clone(),
        runtime: Arc::downgrade(&runtime),
    });
    runtime.set_ordered_event_emitter(production_status_emitter(token));
}

/// Re-installs the production bridge/emitter when a prior explicit teardown (window destroyed)
/// released it and the runtime is driven again; a no-op while this runtime already owns the
/// process bridge.
fn ensure_production_emitter(app: &AppHandle, runtime: &Arc<WebRemoteRuntime>) {
    let current = {
        let guard = lock(&PRODUCTION_APP);
        guard.as_ref().is_some_and(|bridge| {
            std::ptr::eq(bridge.runtime.as_ptr(), Arc::as_ptr(runtime))
                && bridge.runtime.upgrade().is_some()
        })
    };
    if !current {
        install_production_emitter(app);
    }
}

fn production_status_emitter(token: u64) -> WebRemoteEventEmitter {
    Arc::new(move |event, payload| {
        let guard = lock(&PRODUCTION_APP);
        let Some(bridge) = guard.as_ref() else {
            return 0;
        };
        if bridge.token != token {
            return 0;
        }
        let app = bridge.app.clone();
        drop(guard);
        let Some(manager) = app.try_state::<PlatformManager>() else {
            return 0;
        };
        // The ordered emitter contract guarantees the caller holds the platform event ordering
        // lock, so deliver without re-acquiring it (prevents self-deadlock).
        crate::platform::emit_platform_event_locked(&app, &manager, event, payload)
    })
}

fn release_production_bridge_for(runtime: &WebRemoteRuntime) {
    let mut guard = lock(&PRODUCTION_APP);
    let matches = guard.as_ref().is_some_and(|bridge| {
        std::ptr::eq(bridge.runtime.as_ptr(), runtime as *const WebRemoteRuntime)
            || bridge.runtime.upgrade().is_none()
    });
    if matches {
        *guard = None;
    }
}

/// Returns the process production bridge handle while its owning runtime is still alive.
/// Used by the per-terminal raw RPC bridge factory to resolve host services without any
/// lock being held by the caller.
pub(super) fn production_app() -> Option<AppHandle> {
    let bridge = lock(&PRODUCTION_APP);
    let bridge = bridge.as_ref()?;
    bridge.runtime.upgrade()?;
    Some(bridge.app.clone())
}

/// Deterministic pause point for teardown-vs-dispatch race tests (cfg(test) only).
///
/// The hook is shared with sibling test modules, so it intentionally accepts the
/// module-private shared state instead of widening `WebRemoteShared` itself.
#[cfg(test)]
#[allow(private_interfaces)]
pub(super) fn run_request_pause_hook(shared: &WebRemoteShared) {
    let hook = lock(&shared.request_pause_hook).clone();
    if let Some(hook) = hook {
        hook();
    }
}

pub fn get_web_remote_control_status(app: &AppHandle) -> Result<Value, String> {
    let runtime = runtime_from_app(app)
        .ok_or_else(|| "web remote control runtime is unavailable".to_owned())?;
    Ok(runtime.status_json())
}

/// Delivers one renderer response from `witcode_platform_respond`. The runtime is cloned under a
/// short manager lock; completion validates the event/pending/generation and sends outside locks.
pub fn complete_renderer_response(
    app: &AppHandle,
    event: &str,
    request_id: &str,
    response: Value,
) -> Result<(), String> {
    let runtime = runtime_from_app(app)
        .ok_or_else(|| "web remote control runtime is unavailable".to_owned())?;
    runtime.complete_renderer_response(event, request_id, response)
}

/// Re-reads the desktop OAuth credential state from the host OAuth service. Failures are explicit
/// (never treated as signed-in) and sanitized/truncated before being returned to renderer
/// callers (provider errors may carry URLs or credential fragments).
pub async fn read_auth_state(app: &AppHandle) -> Result<bool, String> {
    let host_state = app
        .try_state::<crate::host::HostState>()
        .ok_or_else(|| "web remote auth check failed: host state is unavailable".to_owned())?;
    let services = host_state
        .services()
        .map_err(|error| auth_check_error(&error))?;
    let availability = services
        .oauth_service
        .get_account_availability()
        .await
        .map_err(|error| auth_check_error(&error.message))?;
    Ok(availability.user_id.is_some())
}

/// Applies the outcome of an independent OAuth re-read. A failed read is fail-closed: the
/// runtime is driven to `auth-required` (revoking tokens and tearing down the server) and the
/// original error is returned to the caller.
fn apply_auth_check_outcome(
    runtime: &WebRemoteRuntime,
    outcome: Result<bool, String>,
) -> Result<(), String> {
    match outcome {
        Ok(signed_in) => {
            runtime.apply_auth_state(signed_in)?;
            Ok(())
        }
        Err(error) => {
            let _ = runtime.apply_auth_state(false);
            Err(error)
        }
    }
}

/// Runs a blocking runtime operation on Tauri's blocking pool so async command workers are never
/// blocked by controller transitions, server join (`shutdown_timeout`) or lifecycle waits.
async fn run_blocking_remote_task<T, F>(label: &str, task: F) -> Result<T, String>
where
    T: Send + 'static,
    F: FnOnce() -> T + Send + 'static,
{
    tauri::async_runtime::spawn_blocking(task)
        .await
        .map_err(|error| format!("{label}: {}", sanitize_error_text(&error.to_string())))
}

async fn apply_auth_check_outcome_blocking(
    runtime: Arc<WebRemoteRuntime>,
    outcome: Result<bool, String>,
) -> Result<(), String> {
    match run_blocking_remote_task("web remote control auth state task failed", move || {
        apply_auth_check_outcome(&runtime, outcome)
    })
    .await
    {
        Ok(result) => result,
        Err(error) => Err(error),
    }
}

pub async fn start_web_remote_control(
    app: &AppHandle,
    context: StartContext,
) -> Result<Value, String> {
    // Independently re-read OAuth; never trust renderer-claimed auth state for start.
    let signed_in = read_auth_state(app).await?;
    let runtime = runtime_from_app(app)
        .ok_or_else(|| "web remote control runtime is unavailable".to_owned())?;
    ensure_production_emitter(app, &runtime);
    let start_runtime = Arc::clone(&runtime);
    run_blocking_remote_task("web remote control start task failed", move || {
        if !signed_in {
            start_runtime.apply_auth_state(false)?;
            return Err("remote auth is required".to_owned());
        }
        if start_runtime.state() == RemoteState::AuthRequired {
            start_runtime.apply_auth_state(true)?;
        }
        start_runtime.start(context)
    })
    .await?
}

pub async fn stop_web_remote_control(app: &AppHandle) -> Result<Value, String> {
    let runtime = runtime_from_app(app)
        .ok_or_else(|| "web remote control runtime is unavailable".to_owned())?;
    let outcome = run_blocking_remote_task("web remote control stop task failed", move || {
        runtime.stop()
    })
    .await?;
    outcome?;
    Ok(Value::Null)
}

pub async fn notify_web_remote_control_auth_state_changed(
    app: &AppHandle,
    change: WebRemoteAuthStateChange,
) -> Result<Value, String> {
    // The renderer notification only prompts a credential re-read; its claimed state is
    // deliberately not trusted.
    let _ = change.state;
    let runtime = runtime_from_app(app)
        .ok_or_else(|| "web remote control runtime is unavailable".to_owned())?;
    ensure_production_emitter(app, &runtime);
    let outcome = read_auth_state(app).await;
    apply_auth_check_outcome_blocking(runtime, outcome).await?;
    Ok(Value::Null)
}

pub fn sync_web_remote_control_workspaces(
    app: &AppHandle,
    workspaces: &Value,
) -> Result<Value, String> {
    let runtime = runtime_from_app(app)
        .ok_or_else(|| "web remote control runtime is unavailable".to_owned())?;
    runtime.sync_workspaces(workspaces)?;
    Ok(Value::Null)
}

/// Honest snapshot payload for tests/initial replay when no controller runtime is reachable.
pub fn idle_status() -> Value {
    json!({ "status": "idle" })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Barrier;
    use witcode_web_remote::LoopbackHost;

    /// Event sink shared by the controller test helpers.
    type CollectedEvents = Arc<Mutex<Vec<(String, Value)>>>;

    fn collecting_emitter() -> (CollectedEvents, WebRemoteEventEmitter) {
        let events = Arc::new(Mutex::new(Vec::new()));
        let sink = Arc::clone(&events);
        let emitter: WebRemoteEventEmitter = Arc::new(move |event, payload| {
            sink.lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .push((event.to_owned(), payload));
            1
        });
        (events, emitter)
    }

    fn status_events(events: &CollectedEvents) -> Vec<Value> {
        events
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .iter()
            .filter(|(event, _)| event == WEB_REMOTE_CONTROL_STATUS_EVENT)
            .map(|(_, payload)| payload.clone())
            .collect()
    }

    fn test_runtime() -> (Arc<WebRemoteRuntime>, CollectedEvents) {
        let runtime = Arc::new(
            WebRemoteRuntime::with_loopback(LoopbackHost::V4, 0, RemoteLimits::default()).unwrap(),
        );
        let (events, emitter) = collecting_emitter();
        runtime.set_event_emitter(emitter);
        (runtime, events)
    }

    fn test_runtime_ordered() -> (Arc<WebRemoteRuntime>, CollectedEvents) {
        let runtime = Arc::new(
            WebRemoteRuntime::with_loopback(LoopbackHost::V4, 0, RemoteLimits::default()).unwrap(),
        );
        let (events, emitter) = collecting_emitter();
        runtime.set_ordered_event_emitter(emitter);
        (runtime, events)
    }

    #[test]
    fn runtime_is_send_and_sync() {
        fn assert_send_sync<T: Send + Sync>() {}
        assert_send_sync::<WebRemoteRuntime>();
        assert_send_sync::<Arc<WebRemoteRuntime>>();
        assert_send_sync::<ServerHandle>();
    }

    #[test]
    fn idle_status_is_exact_contract_shape() {
        let runtime = WebRemoteRuntime::default();
        let status = runtime.status_json();
        assert_eq!(status, json!({ "status": "idle" }));
        assert_eq!(
            serde_json::to_string(&status).unwrap(),
            r#"{"status":"idle"}"#
        );
        assert_eq!(runtime.state(), RemoteState::Idle);
        assert_eq!(idle_status(), json!({ "status": "idle" }));
    }

    #[test]
    fn start_context_validation_is_strict() {
        let context = parse_start_context(&json!({
            "workspacePath": "/tmp/ws",
            "workspaceIdentity": "id-1",
            "remoteSessionId": "s-1",
            "initialTaskId": "t-1",
            "theme": "zai-dark"
        }))
        .unwrap();
        assert_eq!(context.workspace_path, "/tmp/ws");
        assert_eq!(context.workspace_identity.as_deref(), Some("id-1"));
        assert_eq!(context.remote_session_id.as_deref(), Some("s-1"));
        assert_eq!(context.initial_task_id.as_deref(), Some("t-1"));

        assert!(parse_start_context(&json!("bad")).is_err());
        assert!(parse_start_context(&json!({})).is_err());
        assert!(parse_start_context(&json!({ "workspacePath": "  " })).is_err());
        assert!(parse_start_context(&json!({ "workspacePath": "/w", "theme": "neon" })).is_err());
        assert!(parse_start_context(&json!({ "workspacePath": "/w", "extra": 1 })).is_err());
        assert!(
            parse_start_context(&json!({ "workspacePath": "/w", "workspaceIdentity": 1 })).is_err()
        );
    }

    #[test]
    fn start_rejects_invalid_context_before_binding() {
        let runtime = WebRemoteRuntime::default();
        let error = runtime
            .start(StartContext::new("   "))
            .expect_err("empty workspace path must be rejected");
        assert_eq!(error, "workspacePath must not be empty");
        let long_path = "x".repeat(MAX_WORKSPACE_PATH_CHARS + 1);
        let error = runtime
            .start(StartContext::new(long_path))
            .expect_err("overlong workspace path must be rejected");
        assert!(error.contains("workspacePath must not exceed"));
        assert_eq!(runtime.state(), RemoteState::Idle);
        assert_eq!(runtime.status_json(), json!({ "status": "idle" }));
        assert!(!runtime.is_running());
    }

    #[test]
    fn auth_state_notifications_transition_controller_honestly() {
        let runtime = WebRemoteRuntime::default();
        // Signed-out drives the controller to auth-required and start is rejected.
        let status = runtime.apply_auth_state(false).unwrap();
        assert_eq!(status["status"], json!("auth-required"));
        assert_eq!(runtime.state(), RemoteState::AuthRequired);
        let context = parse_start_context(&json!({ "workspacePath": "/tmp/ws" })).unwrap();
        assert_eq!(
            runtime.start(context).unwrap_err(),
            "remote auth is required"
        );

        // Signed-in restores idle.
        let status = runtime.apply_auth_state(true).unwrap();
        assert_eq!(status, json!({ "status": "idle" }));
        assert_eq!(runtime.state(), RemoteState::Idle);

        // Stop from idle is idempotent and remains idle.
        assert_eq!(runtime.stop().unwrap(), json!({ "status": "idle" }));
        assert_eq!(runtime.state(), RemoteState::Idle);
    }

    #[test]
    fn auth_state_change_payload_validation() {
        let signed_in = parse_auth_state_change(&json!({ "state": "signed-in" })).unwrap();
        assert_eq!(signed_in.state, WebRemoteAuthState::SignedIn);
        let signed_out = parse_auth_state_change(&json!({ "state": "signed-out" })).unwrap();
        assert_eq!(signed_out.state, WebRemoteAuthState::SignedOut);
        for bad in [
            json!(null),
            json!("signed-in"),
            json!({}),
            json!({ "state": "weird" }),
            json!({ "state": "signed-in", "extra": true }),
            json!({ "state": 1 }),
        ] {
            assert!(
                parse_auth_state_change(&bad).is_err(),
                "expected rejection for {bad}"
            );
        }
    }

    #[test]
    fn workspace_targets_validate_and_store() {
        let runtime = WebRemoteRuntime::default();
        let targets = json!([
            {
                "workspacePath": "/tmp/ws",
                "workspaceIdentity": "id-1",
                "remoteSessionId": "s-1",
                "label": "ws",
                "workspacePurpose": "project",
                "kind": "local",
                "connectionState": "connected"
            },
            {
                "workspacePath": "/remote/ws",
                "label": "remote",
                "kind": "remote",
                "connectionState": "disconnected",
                "lastConnectionError": "closed"
            }
        ]);
        runtime.sync_workspaces(&targets).unwrap();
        assert_eq!(
            runtime.workspace_targets(),
            targets.as_array().unwrap().clone()
        );

        for bad in [
            json!({}),
            json!([null]),
            json!([{ "workspacePath": "/w", "label": "l", "kind": "weird" }]),
            json!([{ "workspacePath": "", "label": "l", "kind": "local" }]),
            json!([{ "workspacePath": "/w", "kind": "local" }]),
            json!([{ "workspacePath": "/w", "label": "l", "kind": "local", "unknown": 1 }]),
            json!([{
                "workspacePath": "/w", "label": "l", "kind": "local",
                "connectionState": "broken"
            }]),
        ] {
            assert!(
                runtime.sync_workspaces(&bad).is_err(),
                "expected rejection for {bad}"
            );
        }
        // A rejected sync leaves the previous snapshot intact.
        assert_eq!(runtime.workspace_targets().len(), 2);
    }

    #[test]
    fn terminal_data_requests_dispatch_and_preserve_security_boundaries() {
        let shared = Arc::clone(
            &WebRemoteRuntime::with_loopback(LoopbackHost::V4, 0, RemoteLimits::default())
                .unwrap()
                .shared,
        );
        let conn = witcode_web_remote::ConnectionId(1);
        let dispatch = |payload: &Value| {
            let generation = shared.generation.load(Ordering::SeqCst);
            app_payload::handle_terminal_data(&shared, generation, conn, payload)
        };

        // Unknown request-shaped payloads and the out-of-scope bridge payload still receive the
        // explicit unsupported app-error without echoing request fields.
        for (request_type, request_id) in
            [("workspace-bridge-open", "r8"), ("future-request", "r9")]
        {
            let reply = dispatch(&json!({
                "witcode_type": request_type,
                "requestId": request_id,
                "extra": "must-not-be-echoed"
            }))
            .unwrap_or_else(|| panic!("{request_type} must receive an explicit app-error"));
            assert_eq!(
                reply,
                json!({
                    "witcode_type": "app-error",
                    "requestId": request_id,
                    "reason": "unsupported-action",
                    "error": UNSUPPORTED_PAYLOAD_ERROR,
                }),
                "{request_type}"
            );
            assert!(reply.get("success").is_none());
            assert!(!reply.to_string().contains("must-not-be-echoed"));
        }

        // Raw RPC payloads carrying a valid transport identity have no production bridge in
        // unit tests and degrade explicitly (never a fabricated success); the failed identity
        // is retired and later frames/acks for it are ignored.
        let rpc = dispatch(&json!({
            "witcode_type": "rpc-frame",
            "bridgeSessionId": "bridge-1",
            "seq": 1,
        }))
        .expect("rpc-frame without a host bridge receives bridge-degraded");
        assert_eq!(
            rpc,
            json!({
                "witcode_type": "bridge-degraded",
                "bridgeSessionId": "bridge-1",
                "reason": "rpc-transport-fault",
            })
        );
        assert!(dispatch(&json!({
            "witcode_type": "rpc-frame",
            "bridgeSessionId": "bridge-1",
            "seq": 2,
        }))
        .is_none());
        assert!(dispatch(&json!({
            "witcode_type": "rpc-frame-ack",
            "bridgeSessionId": "bridge-1",
            "ackMessageSeq": 1,
        }))
        .is_none());
        assert!(dispatch(&json!({
            "witcode_type": "rpc-frame",
            "seq": 1,
        }))
        .is_none());

        // Known P2a request types are dispatched with strict field validation: malformed payloads
        // fail explicitly per contract (never a fabricated success, never echoed fields).
        for (request_type, request_id, expected_type) in [
            ("bootstrap-request", "r1", "app-error"),
            ("workspace-list-request", "r2", "app-error"),
            ("workspace-reconnect-request", "r3", "app-error"),
            (
                "workspace-create-request",
                "r4",
                "workspace-create-response",
            ),
            ("task-pin-request", "r5", "app-error"),
            ("task-archive-request", "r6", "app-error"),
            ("platform-request", "r7", "app-error"),
        ] {
            let reply = dispatch(&json!({
                "witcode_type": request_type,
                "requestId": request_id,
                "extra": "must-not-be-echoed"
            }))
            .unwrap_or_else(|| panic!("{request_type} must receive an explicit reply"));
            assert_eq!(
                reply["witcode_type"],
                json!(expected_type),
                "{request_type}"
            );
            assert_eq!(reply["requestId"], json!(request_id), "{request_type}");
            assert_ne!(reply["success"], json!(true), "{request_type}");
            if expected_type == "app-error" {
                assert_eq!(
                    reply["reason"],
                    json!("unsupported-action"),
                    "{request_type}"
                );
                assert_ne!(reply["error"], json!(UNSUPPORTED_PAYLOAD_ERROR));
            }
            assert!(
                !reply.to_string().contains("must-not-be-echoed"),
                "{request_type}: {reply}"
            );
        }

        // Idle-state and validation behavior for the app payloads.
        let bootstrap = dispatch(&json!({
            "witcode_type": "bootstrap-request",
            "requestId": "b1"
        }))
        .unwrap();
        assert_eq!(bootstrap["witcode_type"], json!("app-error"));
        assert_eq!(bootstrap["requestId"], json!("b1"));
        assert_eq!(bootstrap["reason"], json!("unexpected-error"));
        assert!(bootstrap.get("success").is_none());

        let list = dispatch(&json!({
            "witcode_type": "workspace-list-request",
            "requestId": "l1"
        }))
        .unwrap();
        assert_eq!(
            list,
            json!({
                "witcode_type": "workspace-list-response",
                "requestId": "l1",
                "success": true,
                "result": { "workspaces": [] },
            })
        );

        let reconnect = dispatch(&json!({
            "witcode_type": "workspace-reconnect-request",
            "requestId": "rc1",
            "workspaceKey": "missing"
        }))
        .unwrap();
        assert_eq!(
            reconnect["witcode_type"],
            json!("workspace-reconnect-response")
        );
        assert_eq!(reconnect["success"], json!(false));
        assert_eq!(reconnect["workspaceKey"], json!("missing"));
        assert_eq!(reconnect["error"], json!("workspace is not available"));

        for (name, marker) in [
            ("a/b", "separators"),
            ("..", "invalid"),
            ("   ", "required"),
        ] {
            let reply = dispatch(&json!({
                "witcode_type": "workspace-create-request",
                "requestId": "wc",
                "name": name
            }))
            .unwrap();
            assert_eq!(reply["witcode_type"], json!("workspace-create-response"));
            assert_eq!(reply["success"], json!(false));
            assert!(reply["error"]
                .as_str()
                .is_some_and(|text| text.contains(marker)));
        }

        // A valid request with no renderer subscription fails immediately instead of hanging.
        shared.workspaces.lock().unwrap().push(json!({
            "workspacePath": "/w",
            "label": "W",
            "kind": "local"
        }));
        let reconnect = dispatch(&json!({
            "witcode_type": "workspace-reconnect-request",
            "requestId": "rc2",
            "workspaceKey": "/w"
        }))
        .unwrap();
        assert_eq!(reconnect["success"], json!(false));
        assert_eq!(reconnect["error"], json!("desktop renderer is unavailable"));
        let create = dispatch(&json!({
            "witcode_type": "workspace-create-request",
            "requestId": "wc2",
            "name": "demo"
        }))
        .unwrap();
        assert_eq!(create["success"], json!(false));
        assert_eq!(create["error"], json!("desktop renderer is unavailable"));

        let platform = dispatch(&json!({
            "witcode_type": "platform-request",
            "requestId": "p1",
            "method": "openExternal",
            "args": { "url": "https://evil.example" }
        }))
        .unwrap();
        assert_eq!(
            platform,
            json!({
                "witcode_type": "platform-response",
                "requestId": "p1",
                "method": "openExternal",
                "success": false,
                "error": "unsupported platform method",
            })
        );

        // Requests without a usable requestId and non-request payloads are ignored.
        for ignored in [
            json!({ "witcode_type": "bootstrap-request" }),
            json!({ "witcode_type": "bootstrap-request", "requestId": "" }),
            json!({ "witcode_type": "bootstrap-request", "requestId": "   " }),
            json!({ "witcode_type": "bootstrap-request", "requestId": 5 }),
            json!({ "witcode_type": "bootstrap-request", "requestId": "r".repeat(129) }),
            json!({ "witcode_type": "mobile-task-view-request", "epoch": "e1" }),
            json!({ "witcode_type": "bootstrap-response", "requestId": "r1", "success": true }),
            json!({ "witcode_type": "workspace-list-updated", "result": {} }),
            json!({ "witcode_type": "mobile-view-state-update", "viewState": {} }),
            json!({ "witcode_type": "app-error", "reason": "unsupported-action", "error": "x" }),
            json!({ "witcode_type": 7 }),
            json!({}),
            json!("bootstrap-request"),
            json!(null),
            json!([]),
        ] {
            assert_eq!(dispatch(&ignored), None, "payload {ignored}");
        }
    }

    #[test]
    fn auth_check_failure_fails_closed_to_auth_required() {
        // R8 regression: an unreadable credential source must revoke and tear down, never keep an
        // authorized session alive.
        let (runtime, events) = test_runtime();
        let started = runtime.start(StartContext::new("C:/work/project")).unwrap();
        assert_eq!(started["status"], json!("running"));
        assert!(runtime.is_running());
        assert_eq!(status_events(&events).len(), 1);

        let error = apply_auth_check_outcome(
            &runtime,
            Err("web remote auth check failed: oauth unavailable".to_owned()),
        )
        .expect_err("read failure is reported to the caller");
        assert_eq!(error, "web remote auth check failed: oauth unavailable");
        assert_eq!(runtime.state(), RemoteState::AuthRequired);
        assert_eq!(runtime.status_json(), json!({ "status": "auth-required" }));
        assert!(!runtime.is_running());
        assert_eq!(runtime.bound_port(), None);
        let recorded = status_events(&events);
        assert_eq!(recorded.len(), 2);
        assert_eq!(recorded[1], json!({ "status": "auth-required" }));

        // Start stays refused until a successful signed-in re-read.
        assert_eq!(
            runtime
                .start(StartContext::new("C:/work/project"))
                .unwrap_err(),
            "remote auth is required"
        );
        // Stop preserves the signed-out lock.
        assert_eq!(
            runtime.stop().unwrap(),
            json!({ "status": "auth-required" })
        );
        assert_eq!(runtime.state(), RemoteState::AuthRequired);

        // A successful signed-in read restores idle and allows a fresh start.
        apply_auth_check_outcome(&runtime, Ok(true)).unwrap();
        assert_eq!(runtime.status_json(), json!({ "status": "idle" }));
        let restarted = runtime.start(StartContext::new("C:/work/project")).unwrap();
        assert_eq!(restarted["status"], json!("running"));
        runtime.stop().unwrap();
    }

    #[test]
    fn auth_check_signed_out_is_applied_honestly() {
        let (runtime, events) = test_runtime();
        runtime.start(StartContext::new("C:/work/project")).unwrap();
        apply_auth_check_outcome(&runtime, Ok(false)).unwrap();
        assert_eq!(runtime.state(), RemoteState::AuthRequired);
        assert!(!runtime.is_running());
        let recorded = status_events(&events);
        assert_eq!(
            recorded.last().unwrap(),
            &json!({ "status": "auth-required" })
        );
    }

    #[test]
    fn concurrent_status_publishes_are_serialized_and_deduplicated() {
        // R7 regression: two concurrent auth-loss operations must emit exactly one transition
        // snapshot (the old before/operation/after sequence could emit duplicates or stale data).
        let (runtime, events) = test_runtime();
        runtime.start(StartContext::new("C:/work/project")).unwrap();
        assert_eq!(status_events(&events), vec![runtime.status_json()]);

        let barrier = Arc::new(Barrier::new(2));
        let handles: Vec<_> = (0..2)
            .map(|_| {
                let runtime = Arc::clone(&runtime);
                let barrier = Arc::clone(&barrier);
                std::thread::spawn(move || {
                    barrier.wait();
                    runtime.apply_auth_state(false).unwrap();
                })
            })
            .collect();
        for handle in handles {
            handle.join().unwrap();
        }

        let recorded = status_events(&events);
        assert_eq!(recorded.len(), 2, "events: {recorded:?}");
        assert_eq!(recorded[0]["status"], json!("running"));
        assert_eq!(recorded[1], json!({ "status": "auth-required" }));
        assert_eq!(recorded.last().unwrap(), &runtime.status_json());
        // Never two identical consecutive payloads.
        for pair in recorded.windows(2) {
            assert_ne!(pair[0], pair[1]);
        }

        // Stopping while auth-required emits nothing and keeps auth-required.
        assert_eq!(
            runtime.stop().unwrap(),
            json!({ "status": "auth-required" })
        );
        assert_eq!(status_events(&events), recorded);
    }

    #[test]
    fn concurrent_stop_and_auth_loss_never_emit_stale_status() {
        let (runtime, events) = test_runtime();
        runtime.start(StartContext::new("C:/work/project")).unwrap();
        let barrier = Arc::new(Barrier::new(2));
        let stop_runtime = Arc::clone(&runtime);
        let stop_barrier = Arc::clone(&barrier);
        let stopper = std::thread::spawn(move || {
            stop_barrier.wait();
            stop_runtime.stop().unwrap();
        });
        let auth_runtime = Arc::clone(&runtime);
        let auth_barrier = Arc::clone(&barrier);
        let auth = std::thread::spawn(move || {
            auth_barrier.wait();
            auth_runtime.apply_auth_state(false).unwrap();
        });
        stopper.join().unwrap();
        auth.join().unwrap();

        // Auth loss always wins the final state; the last event matches the live status.
        assert_eq!(runtime.state(), RemoteState::AuthRequired);
        assert_eq!(runtime.status_json(), json!({ "status": "auth-required" }));
        let recorded = status_events(&events);
        assert_eq!(
            recorded.last().unwrap(),
            &json!({ "status": "auth-required" })
        );
        for pair in recorded.windows(2) {
            assert_ne!(pair[0], pair[1]);
        }
        // Once `auth-required` was emitted, no stale `idle`/`running` snapshot follows it.
        if let Some(index) = recorded
            .iter()
            .position(|payload| payload["status"] == json!("auth-required"))
        {
            assert!(recorded[index..]
                .iter()
                .all(|payload| payload["status"] == json!("auth-required")));
        }
    }

    #[test]
    fn failure_text_redaction_covers_common_credential_formats() {
        let cases: &[(&str, &[&str])] = &[
            (
                "connect failed Authorization:Bearer secret-token",
                &["secret-token"],
            ),
            (
                "connect failed Authorization=Bearer secret-token",
                &["secret-token"],
            ),
            ("connect failed token = secret-value", &["secret-value"]),
            ("failed password: \"hunter two\"", &["hunter", "two"]),
            ("failed token: \"abc def\"", &["abc", "def"]),
            ("failed password: hunter two", &["hunter", "two"]),
            ("failed Bearer=xyz", &["xyz"]),
            ("failed Basic=xxx", &["xxx"]),
            ("failed credential: letmein", &["letmein"]),
            (
                "request failed for https://user:pass@auth.example/token?token=abc",
                &["pass", "abc"],
            ),
            ("dial ssh://user:pass@host failed", &["pass"]),
            ("proxy-authorization: Basic dXNlcjpwYXNz", &["dXNlcjpwYXNz"]),
            ("x-api-key: k-SecretValue", &["k-SecretValue"]),
            // Already partially redacted upstream output (ControllerError::Display) must not
            // leak the trailing fragments of multi-word or scheme-prefixed secrets.
            ("failed password: [redacted] two\"", &["two"]),
            ("connect failed Authorization:[redacted] xyz", &["xyz"]),
            ("failed token = [redacted] ghost", &["ghost"]),
        ];
        for (raw, secrets) in cases {
            let sanitized = sanitize_error_text(raw);
            assert!(
                sanitized.contains("[redacted"),
                "{raw:?} must be redacted, got {sanitized:?}"
            );
            for secret in *secrets {
                assert!(
                    !sanitized.contains(secret),
                    "{raw:?} leaked {secret:?} in {sanitized:?}"
                );
            }
        }

        // Exact upstream Display outputs for the review samples.
        for (message, secrets) in [
            (
                "connect failed Authorization:Bearer secret-token",
                vec!["secret-token"],
            ),
            ("failed password: \"hunter two\"", vec!["hunter", "two"]),
            (
                "connect failed Authorization=Bearer secret-token",
                vec!["secret-token"],
            ),
            ("connect failed token = secret-value", vec!["secret-value"]),
        ] {
            let display = witcode_web_remote::ControllerError::Transport(
                witcode_web_remote::TransportError::ProtocolViolation(message.to_owned()),
            )
            .to_string();
            let sanitized = sanitize_error_text(&display);
            for secret in secrets {
                assert!(
                    !sanitized.contains(secret),
                    "display {display:?} -> {sanitized:?} leaked {secret:?}"
                );
            }
        }

        // Non-sensitive diagnostics are preserved.
        for benign in [
            "failed to bind 127.0.0.1:45123: address already in use",
            "invalid start context: workspacePath must not be empty",
            "invalid state transition: event Start is not allowed in state Idle",
            "remote auth is required",
        ] {
            assert_eq!(sanitize_error_text(benign), benign);
        }
    }

    #[test]
    fn auth_check_errors_are_sanitized_and_bounded() {
        let raw = "request failed for https://user:pass@auth.example/token?token=abc";
        let message = auth_check_error(raw);
        assert!(message.starts_with("web remote auth check failed: "));
        assert!(!message.contains("pass"), "leaked userinfo: {message}");
        assert!(!message.contains("abc"), "leaked token: {message}");
        assert!(message.chars().count() <= 280);

        let message = auth_check_error("oauth callback failed Authorization:Bearer secret-token");
        assert!(!message.contains("secret-token"), "{message}");
        let message = auth_check_error("provider rejected password: \"hunter two\"");
        assert!(!message.contains("hunter"), "{message}");
        assert!(!message.contains("two"), "{message}");

        let long = format!("upstream failed token = {}", "s".repeat(400));
        let message = auth_check_error(&long);
        assert!(!message.contains("ssss"), "{message}");
        assert!(message.contains("[redacted]"), "{message}");
        assert!(message.chars().count() <= 243 + 30, "{message}");
    }

    #[test]
    fn status_error_fields_are_sanitized_before_publish_and_replay() {
        let (runtime, events) = test_runtime();
        runtime.start(StartContext::new("C:/work/project")).unwrap();
        {
            let mut controller = lock(&runtime.shared.controller);
            controller
                .on_transport_failed(
                    "relay failed token = secret-value Authorization:Bearer secret-token",
                )
                .unwrap();
        }
        runtime.shared.publish_status_if_changed(None);
        let emitted = status_events(&events)
            .last()
            .cloned()
            .expect("error status event");
        assert_eq!(emitted["status"], json!("error"));
        let serialized = emitted.to_string();
        assert!(!serialized.contains("secret-value"), "{serialized}");
        assert!(!serialized.contains("secret-token"), "{serialized}");
        assert_eq!(runtime.status_json(), emitted);
        assert!(runtime.stop().is_ok());
    }

    #[test]
    fn ordered_emitter_install_breaks_legacy_emitter_reference_cycle() {
        let runtime = Arc::new(
            WebRemoteRuntime::with_loopback(LoopbackHost::V4, 0, RemoteLimits::default()).unwrap(),
        );
        // Simulates the legacy production closure capturing an `AppHandle` (which owns
        // `PlatformManager`, which owns the runtime): the closure keeps the runtime alive.
        let legacy_runtime = Arc::clone(&runtime);
        runtime.set_event_emitter(Arc::new(move |_, _| {
            let _keep_cycle = &legacy_runtime;
            1
        }));
        let weak = Arc::downgrade(&runtime);
        // Installing the ordered production emitter replaces and drops that closure.
        runtime.set_ordered_event_emitter(Arc::new(|_, _| 0));
        drop(runtime);
        assert!(
            weak.upgrade().is_none(),
            "replacing the legacy emitter must break the reference cycle so the runtime drops"
        );
    }

    #[test]
    fn shutdown_blocking_emits_final_status_drops_emitter_and_is_idempotent() {
        let runtime = Arc::new(
            WebRemoteRuntime::with_loopback(LoopbackHost::V4, 0, RemoteLimits::default()).unwrap(),
        );
        let sink: Arc<Mutex<Vec<(String, Value)>>> = Arc::new(Mutex::new(Vec::new()));
        let sink_handle = Arc::clone(&sink);
        let sentinel = Arc::new(());
        let weak_sentinel = Arc::downgrade(&sentinel);
        runtime.set_event_emitter(Arc::new(move |event, payload| {
            let _keep_sentinel = &sentinel;
            sink_handle
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .push((event.to_owned(), payload));
            1
        }));
        runtime.start(StartContext::new("C:/work/project")).unwrap();
        runtime.shutdown_blocking();
        assert_eq!(runtime.status_json(), json!({ "status": "idle" }));
        assert!(!runtime.is_running());
        assert!(weak_sentinel.upgrade().is_none(), "emitter must be dropped");
        let recorded = status_events(&sink);
        assert_eq!(
            recorded,
            vec![
                runtime_payload_running(&recorded),
                json!({ "status": "idle" })
            ]
        );
        // Repeated shutdown is idempotent and emits nothing further.
        runtime.shutdown_blocking();
        assert_eq!(runtime.status_json(), json!({ "status": "idle" }));
        assert_eq!(status_events(&sink), recorded);
    }

    fn runtime_payload_running(recorded: &[Value]) -> Value {
        let first = recorded.first().expect("initial running event");
        assert_eq!(first["status"], json!("running"));
        first.clone()
    }

    #[test]
    fn drop_releases_runtime_and_emitter() {
        let runtime = Arc::new(
            WebRemoteRuntime::with_loopback(LoopbackHost::V4, 0, RemoteLimits::default()).unwrap(),
        );
        let sentinel = Arc::new(());
        let weak_sentinel = Arc::downgrade(&sentinel);
        runtime.set_event_emitter(Arc::new(move |_, _| {
            let _keep_sentinel = &sentinel;
            1
        }));
        runtime.start(StartContext::new("C:/work/drop")).unwrap();
        let weak_runtime = Arc::downgrade(&runtime);
        drop(runtime);
        assert!(
            weak_runtime.upgrade().is_none(),
            "runtime must be droppable without a self-referential emitter"
        );
        assert!(
            weak_sentinel.upgrade().is_none(),
            "drop must release the emitter closure"
        );
    }

    #[test]
    fn production_emitter_without_bridge_is_noop_and_release_is_idempotent() {
        *lock(&PRODUCTION_APP) = None;
        let runtime = Arc::new(
            WebRemoteRuntime::with_loopback(LoopbackHost::V4, 0, RemoteLimits::default()).unwrap(),
        );
        release_production_bridge_for(&runtime);
        release_production_bridge_for(&runtime);
        assert!(lock(&PRODUCTION_APP).is_none());
        assert!(production_app().is_none());
        let token = NEXT_PRODUCTION_BRIDGE_TOKEN.fetch_add(1, Ordering::SeqCst);
        let emitter = production_status_emitter(token);
        assert_eq!(
            emitter(WEB_REMOTE_CONTROL_STATUS_EVENT, json!({ "status": "idle" })),
            0
        );
        let stale = production_status_emitter(token - 1);
        assert_eq!(
            stale(WEB_REMOTE_CONTROL_STATUS_EVENT, json!({ "status": "idle" })),
            0
        );
    }

    #[test]
    fn status_replay_reads_published_snapshot_inside_ordering_lock() {
        let (runtime, events) = test_runtime_ordered();
        assert_eq!(runtime.status_json(), json!({ "status": "idle" }));

        let order = crate::platform::lock_platform_event_order();
        let loss_runtime = Arc::clone(&runtime);
        let loss = std::thread::spawn(move || loss_runtime.apply_auth_state(false));
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
        while runtime.state() != RemoteState::AuthRequired {
            assert!(
                std::time::Instant::now() < deadline,
                "auth loss never reached controller"
            );
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
        // A subscriber registering while holding the ordering lock reads `status_json()`. It
        // must see the last published snapshot (idle), never the live unemitted state.
        let replay = runtime.status_json();
        assert_eq!(replay, json!({ "status": "idle" }));
        assert!(status_events(&events).is_empty());
        drop(order);

        assert_eq!(
            loss.join().unwrap().unwrap(),
            json!({"status":"auth-required"})
        );
        let live = status_events(&events);
        assert_eq!(live, vec![json!({ "status": "auth-required" })]);
        let combined = vec![replay, live[0].clone()];
        assert_eq!(
            combined,
            vec![
                json!({ "status": "idle" }),
                json!({ "status": "auth-required" })
            ]
        );
        for pair in combined.windows(2) {
            assert_ne!(pair[0], pair[1]);
        }
    }

    #[test]
    fn platform_status_subscription_replay_is_exact_suffix_without_duplicates() {
        use crate::platform::PlatformManager;

        let manager = Arc::new(PlatformManager::new());
        let runtime = Arc::new(
            WebRemoteRuntime::with_loopback(LoopbackHost::V4, 0, RemoteLimits::default()).unwrap(),
        );
        manager.lock().web_remote = Arc::clone(&runtime);

        let published: Arc<Mutex<Vec<Value>>> = Arc::new(Mutex::new(Vec::new()));
        let collected: Arc<Mutex<Vec<(String, Value)>>> = Arc::new(Mutex::new(Vec::new()));
        let agent_manager = Arc::clone(&manager);
        let published_emit = Arc::clone(&published);
        let collected_emit = Arc::clone(&collected);
        runtime.set_ordered_event_emitter(Arc::new(move |event, payload| {
            published_emit
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .push(payload.clone());
            crate::platform::dispatch_platform_event_locked(
                agent_manager.as_ref(),
                event,
                payload,
                |subscription_id, payload| {
                    collected_emit
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner())
                        .push((subscription_id.to_owned(), payload));
                },
            )
        }));

        let barrier = Arc::new(Barrier::new(2));
        let producer_runtime = Arc::clone(&runtime);
        let producer_barrier = Arc::clone(&barrier);
        let producer = std::thread::spawn(move || {
            producer_barrier.wait();
            for cycle in 0..12 {
                let started = producer_runtime
                    .start(StartContext::new(format!("C:/work/project-{cycle}")))
                    .unwrap_or_else(|error| panic!("cycle {cycle} start: {error}"));
                assert_eq!(started["status"], json!("running"));
                assert_eq!(producer_runtime.stop().unwrap(), json!({"status":"idle"}));
                std::thread::yield_now();
            }
        });

        let subscriber_manager = Arc::clone(&manager);
        let subscriber_collected = Arc::clone(&collected);
        let subscriber_barrier = Arc::clone(&barrier);
        let subscriber = std::thread::spawn(move || {
            subscriber_barrier.wait();
            let mut ids = Vec::new();
            for _ in 0..10 {
                let sink = Arc::clone(&subscriber_collected);
                let id = crate::platform::register_platform_subscription(
                    subscriber_manager.as_ref(),
                    WEB_REMOTE_CONTROL_STATUS_EVENT,
                    |subscription_id, payload| {
                        sink.lock()
                            .unwrap_or_else(|poisoned| poisoned.into_inner())
                            .push((subscription_id.to_owned(), payload));
                    },
                )
                .expect("status subscription");
                ids.push(id);
                std::thread::sleep(std::time::Duration::from_millis(1));
            }
            ids
        });

        producer.join().expect("producer thread");
        let ids = subscriber.join().expect("subscriber thread");
        assert!(!ids.is_empty());
        let published = published
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone();
        assert_eq!(
            published.len(),
            24,
            "12 start/stop cycles publish 24 statuses"
        );
        let collected = collected
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone();

        for id in ids {
            let delivered: Vec<Value> = collected
                .iter()
                .filter(|(subscription_id, _)| subscription_id == &id)
                .map(|(_, payload)| payload.clone())
                .collect();
            assert!(
                !delivered.is_empty(),
                "subscription {id} missing initial replay"
            );
            for pair in delivered.windows(2) {
                assert_ne!(
                    pair[0], pair[1],
                    "subscription {id} received duplicate consecutive status: {delivered:?}"
                );
            }
            let tail = &delivered[1..];
            let suffix_start = published
                .len()
                .checked_sub(tail.len())
                .expect("delivered live events cannot exceed published events");
            assert_eq!(
                &published[suffix_start..],
                tail,
                "subscription {id} live events must be the exact published suffix (no gaps/duplicates/reorder): delivered={delivered:?} published={published:?}"
            );
            let expected_replay = if suffix_start == 0 {
                json!({ "status": "idle" })
            } else {
                published[suffix_start - 1].clone()
            };
            assert_eq!(
                delivered[0], expected_replay,
                "subscription {id} replay snapshot must equal the last published status"
            );
        }
    }

    #[test]
    fn concurrent_auth_restore_waits_for_auth_loss_teardown() {
        let (runtime, events) = test_runtime();
        runtime.start(StartContext::new("C:/work/project")).unwrap();
        let teardown_entered = Arc::new((Mutex::new(false), Condvar::new()));
        let teardown_release = Arc::new((Mutex::new(false), Condvar::new()));
        let entered_hook = Arc::clone(&teardown_entered);
        let release_hook = Arc::clone(&teardown_release);
        runtime.set_auth_teardown_pause_hook(Some(Arc::new(move || {
            {
                let (lock, cv) = &*entered_hook;
                let mut entered = lock.lock().unwrap_or_else(|p| p.into_inner());
                *entered = true;
                cv.notify_all();
            }
            {
                let (lock, cv) = &*release_hook;
                let mut released = lock.lock().unwrap_or_else(|p| p.into_inner());
                while !*released {
                    released = cv.wait(released).unwrap_or_else(|p| p.into_inner());
                }
            }
        })));

        let loss_runtime = Arc::clone(&runtime);
        let loss = std::thread::spawn(move || loss_runtime.apply_auth_state(false));

        // Wait until the signed-out teardown is paused inside the stopping window.
        {
            let (lock, cv) = &*teardown_entered;
            let mut entered = lock.lock().unwrap_or_else(|p| p.into_inner());
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
            while !*entered {
                let remaining = deadline.saturating_duration_since(std::time::Instant::now());
                assert!(!remaining.is_zero(), "auth loss teardown never paused");
                let (guard, _) = cv
                    .wait_timeout(entered, remaining)
                    .unwrap_or_else(|p| p.into_inner());
                entered = guard;
            }
        }
        assert_eq!(runtime.state(), RemoteState::AuthRequired);

        let restore_runtime = Arc::clone(&runtime);
        let restore_result = Arc::new((Mutex::new(None), Condvar::new()));
        let restore_slot = Arc::clone(&restore_result);
        let restore = std::thread::spawn(move || {
            let result = restore_runtime.apply_auth_state(true);
            let (lock, cv) = &*restore_slot;
            *lock.lock().unwrap_or_else(|p| p.into_inner()) = Some(result);
            cv.notify_all();
        });
        {
            let (lock, _) = &*restore_result;
            let guard = lock.lock().unwrap_or_else(|p| p.into_inner());
            let (guard, timeout) = restore_result
                .1
                .wait_timeout_while(guard, std::time::Duration::from_millis(80), |slot| {
                    slot.is_none()
                })
                .unwrap_or_else(|p| p.into_inner());
            assert!(
                timeout.timed_out() && guard.is_none(),
                "signed-in restore must wait while auth-loss teardown is stopping"
            );
        }
        // The restore must not have published idle or changed the controller mid-teardown.
        assert_eq!(runtime.state(), RemoteState::AuthRequired);
        let mid_statuses: Vec<Value> = status_events(&events)
            .into_iter()
            .filter(|payload| payload["status"] == json!("idle"))
            .collect();
        assert!(
            mid_statuses.is_empty(),
            "idle must not be emitted during teardown: {mid_statuses:?}"
        );

        {
            let (lock, cv) = &*teardown_release;
            *lock.lock().unwrap_or_else(|p| p.into_inner()) = true;
            cv.notify_all();
        }
        assert_eq!(
            loss.join().unwrap().unwrap(),
            json!({ "status": "auth-required" })
        );
        let restore_outcome = {
            let (lock, cv) = &*restore_result;
            let mut guard = lock.lock().unwrap_or_else(|p| p.into_inner());
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
            while guard.is_none() {
                let remaining = deadline.saturating_duration_since(std::time::Instant::now());
                assert!(!remaining.is_zero(), "signed-in restore never completed");
                let (next, _) = cv
                    .wait_timeout(guard, remaining)
                    .unwrap_or_else(|p| p.into_inner());
                guard = next;
            }
            guard.take().unwrap()
        };
        assert_eq!(restore_outcome.unwrap(), json!({ "status": "idle" }));
        restore.join().unwrap();
        assert_eq!(runtime.state(), RemoteState::Idle);
        assert_eq!(runtime.status_json(), json!({ "status": "idle" }));

        let statuses: Vec<String> = status_events(&events)
            .iter()
            .map(|payload| {
                payload["status"]
                    .as_str()
                    .expect("status string")
                    .to_owned()
            })
            .collect();
        assert_eq!(statuses, vec!["running", "auth-required", "idle"]);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn blocking_remote_tasks_run_off_the_async_worker_thread() {
        let caller = std::thread::current().id();
        let worker = run_blocking_remote_task("test remote task failed", move || {
            std::thread::current().id()
        })
        .await
        .expect("blocking task completes");
        assert_ne!(
            caller, worker,
            "blocking remote work must run on a blocking pool thread, not the async worker"
        );

        let error = run_blocking_remote_task::<(), _>("test remote task failed", || {
            panic!(
                "intentional blocking task panic token=WITCODE_SECRET_VALUE at /home/alice/private/project"
            );
        })
        .await
        .expect_err("panicking blocking task must surface a join error");
        assert!(
            error.starts_with("test remote task failed:"),
            "unexpected error: {error}"
        );
        assert!(
            !error.contains("WITCODE_SECRET_VALUE"),
            "leaked token: {error}"
        );
        assert!(!error.contains("alice"), "leaked path: {error}");
        assert!(
            error.chars().count() <= "test remote task failed: ".len() + MAX_ERROR_TEXT_CHARS + 3,
            "join error must stay bounded: {error}"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn auth_outcome_blocking_wrapper_applies_fail_closed_state() {
        let (runtime, events) = test_runtime();
        runtime.start(StartContext::new("C:/work/project")).unwrap();

        apply_auth_check_outcome_blocking(
            Arc::clone(&runtime),
            Err("web remote auth check failed: oauth unavailable".to_owned()),
        )
        .await
        .expect_err("read failure is reported to the caller");
        assert_eq!(runtime.state(), RemoteState::AuthRequired);
        assert_eq!(runtime.status_json(), json!({ "status": "auth-required" }));
        assert!(!runtime.is_running());
        assert_eq!(
            status_events(&events).last().unwrap(),
            &json!({ "status": "auth-required" })
        );

        apply_auth_check_outcome_blocking(Arc::clone(&runtime), Ok(true))
            .await
            .expect("signed-in outcome applies");
        assert_eq!(runtime.status_json(), json!({ "status": "idle" }));
        assert_eq!(runtime.state(), RemoteState::Idle);
    }

    #[test]
    fn direct_emitter_publish_releases_status_lock_before_emit() {
        use std::sync::mpsc;

        let runtime = Arc::new(
            WebRemoteRuntime::with_loopback(LoopbackHost::V4, 0, RemoteLimits::default()).unwrap(),
        );
        let (entered_tx, entered_rx) = mpsc::channel::<()>();
        let emitted = Arc::new(Mutex::new(Vec::new()));
        let emitted_sink = Arc::clone(&emitted);
        let entered = Mutex::new(Some(entered_tx));
        runtime.set_event_emitter(Arc::new(move |event, payload| {
            if let Some(tx) = lock(&entered).take() {
                let _ = tx.send(());
            }
            let _order = crate::platform::lock_platform_event_order();
            emitted_sink
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .push((event.to_owned(), payload));
            1
        }));

        let order = crate::platform::lock_platform_event_order();
        let start_runtime = Arc::clone(&runtime);
        let starter =
            std::thread::spawn(move || start_runtime.start(StartContext::new("C:/work/project")));
        entered_rx
            .recv_timeout(std::time::Duration::from_secs(5))
            .expect("direct emitter entered");

        // The emitter is blocked on ORDER while the main thread holds it. status_json() locks
        // status_publish and must still complete (the pre-fix lock order deadlocked here).
        let (done_tx, done_rx) = mpsc::channel();
        let status_runtime = Arc::clone(&runtime);
        let status_thread = std::thread::spawn(move || {
            let _ = done_tx.send(status_runtime.status_json());
        });
        let status = done_rx
            .recv_timeout(std::time::Duration::from_secs(5))
            .expect("status_json must not block on the emitter");
        assert_eq!(status["status"], json!("running"));
        status_thread.join().unwrap();

        drop(order);
        starter.join().unwrap().unwrap();
        {
            let recorded = lock(&emitted);
            assert_eq!(recorded.len(), 1);
            assert_eq!(recorded[0].0, WEB_REMOTE_CONTROL_STATUS_EVENT);
            assert_eq!(recorded[0].1["status"], json!("running"));
        }
        runtime.stop().unwrap();
    }

    #[test]
    fn redaction_covers_bypass_shapes_and_preserves_benign_diagnostics() {
        let bypass: &[(&str, &[&str])] = &[
            ("password hunter two", &["hunter", "two"]),
            ("token abc", &["abc"]),
            ("api_key abc", &["abc"]),
            ("password \"hunter two\"", &["hunter", "two"]),
            ("\"url\":\"/cb?token=abc\"", &["abc"]),
            ("callback=\"?token=abc\"", &["abc"]),
            ("endpoint=foo?token=abc", &["abc"]),
            ("pass=secret", &["secret"]),
            ("db_pass=secret", &["secret"]),
            ("session=abc", &["abc"]),
            ("sessionid=abc", &["abc"]),
            ("jwt=abc", &["abc"]),
            ("access_key_id=abc", &["abc"]),
            ("AccessKeyId=abc", &["abc"]),
            (
                "BasicAuth=dXNlcm5hbWU6cGFzc3dvcmQ=",
                &["dXNlcm5hbWU6cGFzc3dvcmQ="],
            ),
            ("basic_auth=xyz", &["xyz"]),
            ("//host/path?key=abc", &["abc"]),
            ("cb?key=abc", &["abc"]),
            ("login user:pass failed", &["user:pass", "pass"]),
            ("failed password: [redacted] two\"", &["two"]),
            ("connect failed Authorization:[redacted] xyz", &["xyz"]),
            ("failed token = [redacted] ghost", &["ghost"]),
        ];
        for (raw, secrets) in bypass {
            let sanitized = sanitize_error_text(raw);
            assert!(
                sanitized.contains("[redacted"),
                "{raw:?} must be redacted, got {sanitized:?}"
            );
            for secret in *secrets {
                assert!(
                    !sanitized.contains(secret),
                    "{raw:?} leaked {secret:?} in {sanitized:?}"
                );
            }
        }

        let oauth_token = format!("{}C", "Ab1".repeat(14));
        assert_eq!(oauth_token.len(), 43);
        let raw = format!("provider rejected {oauth_token} for retry");
        let sanitized = sanitize_error_text(&raw);
        assert!(!sanitized.contains(&oauth_token), "{sanitized}");
        assert!(sanitized.contains("[redacted]"), "{sanitized}");
        assert!(
            sanitized.contains("provider rejected") && sanitized.contains("for retry"),
            "{sanitized}"
        );

        let signed = "1734567890.abcDEF123456";
        let sanitized = sanitize_error_text(&format!("signature {signed} invalid"));
        assert!(!sanitized.contains(signed), "{sanitized}");
        assert!(sanitized.contains("[redacted]"), "{sanitized}");
        assert!(
            sanitized.contains("signature") && sanitized.contains("invalid"),
            "{sanitized}"
        );

        for benign in [
            "failed with exit code: 1",
            "error code: EACCES: permission denied",
            "pairing failed: timeout",
            "auth failed: timeout",
            "repair: failed reason",
        ] {
            assert_eq!(
                sanitize_error_text(benign),
                benign,
                "benign diagnostic must be preserved"
            );
        }

        let pathy = sanitize_error_text(
            "failed opening C:\\Users\\alice\\secret\\file.txt: permission denied (/home/alice/private)",
        );
        assert!(!pathy.contains("alice"), "{pathy}");
        assert!(pathy.contains("[path]"), "{pathy}");
        assert!(pathy.contains("permission denied"), "{pathy}");
    }

    #[test]
    fn teardown_prevents_stale_renderer_action_registration_and_emit() {
        use std::sync::mpsc;

        let runtime = Arc::new(
            WebRemoteRuntime::with_loopback(LoopbackHost::V4, 0, RemoteLimits::default()).unwrap(),
        );
        let (events, emitter) = collecting_emitter();
        runtime.set_event_emitter(emitter);
        let shared = Arc::clone(&runtime.shared);
        let generation = shared.generation.load(Ordering::SeqCst);

        let (entered_tx, entered_rx) = mpsc::channel::<()>();
        let (release_tx, release_rx) = mpsc::channel::<()>();
        let entered_tx = Mutex::new(Some(entered_tx));
        let release_rx = Mutex::new(release_rx);
        runtime.set_request_pause_hook(Some(Arc::new(move || {
            if let Some(tx) = lock(&entered_tx).take() {
                let _ = tx.send(());
            }
            let _ = lock(&release_rx).recv();
        })));

        let shared_for_handler = Arc::clone(&shared);
        let handler = std::thread::spawn(move || {
            app_payload::handle_terminal_data(
                &shared_for_handler,
                generation,
                witcode_web_remote::ConnectionId(1),
                &json!({
                    "witcode_type": "workspace-create-request",
                    "requestId": "c1",
                    "name": "demo"
                }),
            )
        });
        entered_rx
            .recv_timeout(std::time::Duration::from_secs(5))
            .expect("handler paused before registration");

        // Teardown bumps the generation while the handler is paused before the dispatch gate.
        runtime.apply_auth_state(false).unwrap();
        let _ = release_tx.send(());
        let reply = handler
            .join()
            .unwrap()
            .expect("stale handler must fail explicitly");
        assert_eq!(reply["witcode_type"], json!("workspace-create-response"));
        assert_eq!(reply["success"], json!(false));
        assert_eq!(
            reply["error"],
            json!(app_payload::ERROR_TEARDOWN_IN_PROGRESS)
        );
        {
            let recorded = lock(&events);
            assert!(
                recorded
                    .iter()
                    .all(|(event, _)| event != WEB_REMOTE_CONTROL_RENDERER_ACTION_EVENT),
                "stale renderer action must not be emitted: {recorded:?}"
            );
        }
        assert!(lock(&shared.pending_bridge).is_empty());
        assert_eq!(runtime.state(), RemoteState::AuthRequired);
    }

    #[test]
    fn teardown_prevents_stale_platform_worker_execution_and_releases_quota() {
        use std::sync::atomic::AtomicBool;
        use std::sync::mpsc;

        let executed = Arc::new(AtomicBool::new(false));
        let executed_in_executor = Arc::clone(&executed);
        let runtime = Arc::new(
            WebRemoteRuntime::with_loopback(LoopbackHost::V4, 0, RemoteLimits::default())
                .unwrap()
                .with_platform_executor(Arc::new(move |_method, _args| {
                    executed_in_executor.store(true, Ordering::SeqCst);
                    Ok(json!({ "ok": true }))
                })),
        );
        let shared = Arc::clone(&runtime.shared);
        let generation = shared.generation.load(Ordering::SeqCst);

        let (entered_tx, entered_rx) = mpsc::channel::<()>();
        let (release_tx, release_rx) = mpsc::channel::<()>();
        let entered_tx = Mutex::new(Some(entered_tx));
        let release_rx = Mutex::new(release_rx);
        runtime.set_request_pause_hook(Some(Arc::new(move || {
            if let Some(tx) = lock(&entered_tx).take() {
                let _ = tx.send(());
            }
            let _ = lock(&release_rx).recv();
        })));

        let reply = app_payload::handle_terminal_data(
            &shared,
            generation,
            witcode_web_remote::ConnectionId(1),
            &json!({
                "witcode_type": "platform-request",
                "requestId": "p1",
                "method": "createTempTextAttachment",
                "args": { "text": "hello remote" }
            }),
        );
        assert!(reply.is_none(), "platform requests complete asynchronously");
        entered_rx
            .recv_timeout(std::time::Duration::from_secs(5))
            .expect("platform worker paused before admission");
        assert_eq!(
            lock(&shared.attachment_quota).active(),
            (1, "hello remote".len()),
            "reservation must be held while the worker is paused"
        );

        runtime.apply_auth_state(false).unwrap();
        let _ = release_tx.send(());

        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while shared.platform_inflight.load(Ordering::SeqCst) != 0
            || lock(&shared.attachment_quota).active() != (0, 0)
        {
            assert!(
                std::time::Instant::now() < deadline,
                "worker did not unwind after teardown"
            );
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
        assert!(
            !executed.load(Ordering::SeqCst),
            "stale platform executor must not run after teardown"
        );
    }

    #[test]
    fn teardown_waits_for_in_flight_platform_executor_without_holding_dispatch_gate() {
        use std::sync::mpsc;

        let (entered_tx, entered_rx) = mpsc::channel::<()>();
        let (release_tx, release_rx) = mpsc::channel::<()>();
        let release_rx = Mutex::new(release_rx);
        let finished = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let finished_in_executor = Arc::clone(&finished);
        let runtime = Arc::new(
            WebRemoteRuntime::with_loopback(LoopbackHost::V4, 0, RemoteLimits::default())
                .unwrap()
                .with_platform_executor(Arc::new(move |method, _args| {
                    assert_eq!(method, "isDockerAvailable");
                    let _ = entered_tx.send(());
                    let _ = lock(&release_rx).recv();
                    finished_in_executor.store(true, Ordering::SeqCst);
                    Ok(json!(true))
                })),
        );
        let (_events, emitter) = collecting_emitter();
        runtime.set_event_emitter(emitter);
        runtime
            .sync_workspaces(&json!([{ "workspacePath": "/w", "label": "W", "kind": "local" }]))
            .unwrap();
        let shared = Arc::clone(&runtime.shared);
        let generation = shared.generation.load(Ordering::SeqCst);

        let reply = app_payload::handle_terminal_data(
            &shared,
            generation,
            witcode_web_remote::ConnectionId(1),
            &json!({
                "witcode_type": "platform-request",
                "requestId": "p1",
                "method": "isDockerAvailable",
                "args": {}
            }),
        );
        assert!(reply.is_none(), "platform requests complete asynchronously");
        entered_rx
            .recv_timeout(std::time::Duration::from_secs(5))
            .expect("platform executor entered");
        assert_eq!(*lock(&shared.executor_inflight), 1);

        // While the executor blocks, renderer registration must stay responsive: the dispatch
        // gate is not held across the blocking executor call.
        let (registered_tx, registered_rx) = mpsc::channel::<Option<Value>>();
        let shared_for_register = Arc::clone(&shared);
        let registrar = std::thread::spawn(move || {
            let outcome = app_payload::handle_terminal_data(
                &shared_for_register,
                generation,
                witcode_web_remote::ConnectionId(1),
                &json!({
                    "witcode_type": "workspace-reconnect-request",
                    "requestId": "pending-while-executing",
                    "workspaceKey": "/w"
                }),
            );
            let _ = registered_tx.send(outcome);
        });
        let registered = registered_rx
            .recv_timeout(std::time::Duration::from_secs(2))
            .expect("registration must not block behind an in-flight platform executor");
        assert!(
            registered.is_none(),
            "registration should succeed: {registered:?}"
        );
        registrar.join().unwrap();
        assert!(lock(&shared.pending_bridge).contains("pending-while-executing"));

        // Teardown bumps the generation/clears pending immediately but must wait outside the
        // dispatch gate for the already-admitted executor to finish.
        let (teardown_tx, teardown_rx) = mpsc::channel::<Result<Value, String>>();
        let teardown_runtime = Arc::clone(&runtime);
        let teardown = std::thread::spawn(move || {
            let outcome = teardown_runtime.apply_auth_state(false);
            let _ = teardown_tx.send(outcome);
        });
        assert!(
            matches!(
                teardown_rx.recv_timeout(std::time::Duration::from_millis(150)),
                Err(mpsc::RecvTimeoutError::Timeout)
            ),
            "teardown must wait for the in-flight executor"
        );
        assert!(
            shared.event_dispatch_gate.try_lock().is_ok(),
            "the dispatch gate must not be held while teardown waits for executors"
        );
        let stale_reply = app_payload::handle_terminal_data(
            &shared,
            generation,
            witcode_web_remote::ConnectionId(1),
            &json!({
                "witcode_type": "workspace-create-request",
                "requestId": "stale-after-teardown",
                "name": "demo"
            }),
        )
        .expect("stale renderer action must fail explicitly");
        assert_eq!(
            stale_reply["error"],
            json!(app_payload::ERROR_TEARDOWN_IN_PROGRESS)
        );
        assert!(!lock(&shared.pending_bridge).contains("pending-while-executing"));

        release_tx.send(()).unwrap();
        let outcome = teardown_rx
            .recv_timeout(std::time::Duration::from_secs(5))
            .expect("teardown completes once the executor finishes");
        assert_eq!(outcome.unwrap(), json!({ "status": "auth-required" }));
        teardown.join().unwrap();
        assert!(finished.load(Ordering::SeqCst));
        assert_eq!(*lock(&shared.executor_inflight), 0);
        assert_eq!(runtime.state(), RemoteState::AuthRequired);
    }

    #[test]
    fn start_success_does_not_clear_state_registered_by_a_new_terminal() {
        let runtime = Arc::new(
            WebRemoteRuntime::with_loopback(LoopbackHost::V4, 0, RemoteLimits::default()).unwrap(),
        );
        let (_events, emitter) = collecting_emitter();
        runtime.set_event_emitter(emitter);
        runtime
            .sync_workspaces(&json!([{ "workspacePath": "/w", "label": "W", "kind": "local" }]))
            .unwrap();

        let shared_for_hook = Arc::clone(&runtime.shared);
        runtime.set_start_active_pause_hook(Some(Arc::new(move || {
            let shared = Arc::clone(&shared_for_hook);
            let generation = shared.generation.load(Ordering::SeqCst);
            let connection_id = witcode_web_remote::ConnectionId(7);
            app_payload::handle_event(
                &shared,
                generation,
                ServerEvent::TerminalConnected {
                    connection_id,
                    terminal_sid: "terminal-7".to_owned(),
                    window_control_session_id: "window-7".to_owned(),
                },
            );
            let pending = app_payload::handle_terminal_data(
                &shared,
                generation,
                connection_id,
                &json!({
                    "witcode_type": "workspace-reconnect-request",
                    "requestId": "new-terminal-pending",
                    "workspaceKey": "/w"
                }),
            );
            assert!(
                pending.is_none(),
                "new-generation pending registration must succeed: {pending:?}"
            );
        })));

        let started = runtime.start(StartContext::new("C:/work/project")).unwrap();
        assert_eq!(started["status"], json!("running"));
        let generation = runtime.shared.generation.load(Ordering::SeqCst);
        {
            let bridge = lock(&runtime.shared.pending_bridge);
            assert_eq!(
                bridge.active_terminal_info(),
                Some((generation, witcode_web_remote::ConnectionId(7))),
                "start success must not clear the active terminal registered after the bump"
            );
            assert!(
                bridge.contains("new-terminal-pending"),
                "start success must not clear pending requests registered for the new terminal"
            );
        }
        assert!(runtime.is_running());
        runtime.stop().unwrap();
    }

    #[test]
    fn redaction_covers_spaced_paths_without_leaking_components() {
        let cases: &[(&str, &[&str])] = &[
            (
                "failed opening C:\\Program Files (x86)\\App\\secret.txt: permission denied",
                &["Program", "Files", "(x86)", "App", "secret.txt"],
            ),
            (
                "failed opening C:\\Users\\John Doe: permission denied",
                &["Users", "John", "Doe"],
            ),
            (
                "cannot access \\\\server\\share\\My Folder\\secret.txt",
                &["server", "share", "My", "Folder", "secret.txt"],
            ),
            (
                "cannot access /Users/Jane Doe/secret",
                &["Users", "Jane", "Doe", "secret"],
            ),
            (
                "cannot read ~/My Documents/secret",
                &["My", "Documents", "secret"],
            ),
            (
                "failed opening \"C:\\Users\\John Doe\\secret.txt\": permission denied",
                &["John", "Doe", "secret.txt"],
            ),
        ];
        for (raw, fragments) in cases {
            let sanitized = sanitize_error_text(raw);
            assert!(sanitized.contains("[path]"), "{raw:?} -> {sanitized:?}");
            for fragment in *fragments {
                assert!(
                    !sanitized.contains(fragment),
                    "{raw:?} leaked {fragment:?} in {sanitized:?}"
                );
            }
            assert!(
                sanitized.contains("permission denied")
                    || sanitized.contains("cannot access")
                    || sanitized.contains("cannot read"),
                "diagnostic context must be preserved: {sanitized:?}"
            );
        }
        // No-space paths keep working and surrounding diagnostics stay readable.
        assert_eq!(
            sanitize_error_text("failed opening C:\\Users\\alice\\secret.txt: permission denied"),
            "failed opening [path]: permission denied"
        );
        assert_eq!(
            sanitize_error_text("failed with exit code: 1"),
            "failed with exit code: 1"
        );
    }

    #[test]
    fn redaction_covers_full_jwts_opaque_tokens_multiword_values_and_code_phrases() {
        let jwt_rs256 = "eyJhbGciOiJSUzI1NiIsInR5cCI6IkpXVCJ9.eyJ1c2VyIjoiYWxpY2UiLCJleHAiOjE5OTk5OTk5OTl9.c2lnbmF0dXJlLXNlY3JldC1wdWJsaWMta2V5";
        let sanitized = sanitize_error_text(&format!("provider rejected {jwt_rs256} for retry"));
        assert!(sanitized.contains("[redacted]"), "{sanitized}");
        assert!(!sanitized.contains("eyJhbGci"), "{sanitized}");
        assert!(!sanitized.contains("eyJ1c2Vy"), "{sanitized}");
        assert!(!sanitized.contains("c2lnbmF0dXJl"), "{sanitized}");
        assert!(
            sanitized.contains("provider rejected") && sanitized.contains("for retry"),
            "{sanitized}"
        );

        let hs_signature = format!("{}C", "Ab1".repeat(14));
        assert_eq!(hs_signature.len(), 43);
        let jwt_hs256 = format!("eyJhbGciOiJIUzI1NiJ9.eyJzdWIiOiJhbGljZSJ9.{hs_signature}");
        let sanitized = sanitize_error_text(&format!("oauth failed: {jwt_hs256}"));
        assert!(!sanitized.contains("eyJhbGci"), "{sanitized}");
        assert!(!sanitized.contains("eyJzdWIi"), "{sanitized}");
        assert!(!sanitized.contains(&hs_signature), "{sanitized}");
        assert!(sanitized.contains("[redacted]"), "{sanitized}");

        let token32 = "Ab1cDe2fGh3iJk4lMn5oPq6rSt7uVw8x";
        assert_eq!(token32.len(), 32);
        let token64 = "Ab1cDe2f".repeat(8);
        assert_eq!(token64.len(), 64);
        for token in [token32, token64.as_str()] {
            let raw = format!("provider rejected {token} for retry");
            let sanitized = sanitize_error_text(&raw);
            assert!(!sanitized.contains(token), "{sanitized}");
            assert!(sanitized.contains("[redacted]"), "{sanitized}");
            assert!(sanitized.contains("provider rejected"), "{sanitized}");
        }
        // Single-case hashes/hex digests are benign diagnostics and stay intact.
        for benign in [
            "support id d41d8cd98f00b204e9800998ecf8427e",
            "checksum 0123456789abcdef0123456789abcdef01234567",
        ] {
            assert_eq!(sanitize_error_text(benign), benign);
        }

        for (raw, expected) in [
            ("password=this is my secret", "password=[redacted]"),
            ("password this is my secret", "password [redacted]"),
            (
                "token=alpha beta gamma delta epsilon zeta eta theta",
                "token=[redacted]",
            ),
            (
                "api_key alpha beta gamma delta epsilon zeta",
                "api_key [redacted]",
            ),
        ] {
            assert_eq!(sanitize_error_text(raw), expected, "{raw}");
        }

        for (raw, expected) in [
            ("pairing code 123456", "pairing code [redacted]"),
            ("pairing code: 123456", "pairing code: [redacted]"),
            ("pairing code:123456", "pairing code:[redacted]"),
            ("pair code 123456", "pair code [redacted]"),
            ("auth code 123456", "auth code [redacted]"),
            ("oauth code: 123456", "oauth code: [redacted]"),
            ("device code 123456", "device code [redacted]"),
            ("verification code 123456", "verification code [redacted]"),
            ("verify code 123456", "verify code [redacted]"),
        ] {
            let sanitized = sanitize_error_text(raw);
            assert_eq!(sanitized, expected, "{raw}");
            assert!(!sanitized.contains("123456"), "{raw} -> {sanitized}");
        }

        for benign in [
            "failed with exit code: 1",
            "error code: EACCES: permission denied",
            "pairing failed: timeout",
            "auth failed: timeout",
            "repair: failed reason",
            "verification failed: timeout",
        ] {
            let sanitized = sanitize_error_text(benign);
            assert_eq!(sanitized, benign, "benign diagnostic changed: {benign}");
        }
    }

    #[test]
    fn shutdown_async_stops_and_clears_emitter_then_shutdown_blocking_is_idempotent() {
        let runtime = Arc::new(
            WebRemoteRuntime::with_loopback(LoopbackHost::V4, 0, RemoteLimits::default()).unwrap(),
        );
        let sentinel = Arc::new(());
        let weak_sentinel = Arc::downgrade(&sentinel);
        let events = Arc::new(Mutex::new(Vec::new()));
        let sink = Arc::clone(&events);
        runtime.set_event_emitter(Arc::new(move |event, payload| {
            let _keep = &sentinel;
            sink.lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .push((event.to_owned(), payload));
            1
        }));
        runtime
            .start(StartContext::new("C:/work/shutdown"))
            .unwrap();

        runtime.shutdown_async();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while weak_sentinel.upgrade().is_some() || runtime.is_running() {
            assert!(
                std::time::Instant::now() < deadline,
                "shutdown_async must stop the runtime and release the emitter closure"
            );
            std::thread::sleep(std::time::Duration::from_millis(2));
        }
        assert_eq!(runtime.status_json(), json!({ "status": "idle" }));
        assert!(!runtime.is_running());
        assert!(lock(&PRODUCTION_APP).is_none());
        assert!(production_app().is_none());

        runtime.shutdown_blocking();
        assert_eq!(runtime.status_json(), json!({ "status": "idle" }));
        assert!(lock(&PRODUCTION_APP).is_none());
        assert!(
            events
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .iter()
                .any(|(event, payload)| event == WEB_REMOTE_CONTROL_STATUS_EVENT
                    && payload["status"] == json!("idle")),
            "shutdown_async stop must publish idle before clearing the emitter"
        );
    }
}
