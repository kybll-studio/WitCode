//! Deep-link parsing (`witcode://`), callback routing and app-level renderer events.
//!
//! The parsing rules mirror upstream `desktopDeepLinkUrl.ts`: OAuth/payment callbacks, workspace
//! open (`witcode://workspace/open?path=...`), share import (`witcode://share/import?code=...`) and
//! argv extraction for protocol/file-association launches. Deep links are queued until a renderer
//! subscription is registered so cold-start callbacks are not lost.
//!
//! Several argv-extraction and menu trigger helpers are kept as the integration surface for the
//! host's single-instance / protocol launch / native menu wiring (outside this module).

#![allow(dead_code)]

use std::path::Path;
use std::time::{Duration, Instant};

use serde_json::{json, Value};
use tauri::{AppHandle, Manager};

use crate::platform::files;
use crate::platform::{dialogs, emit_platform_event, PlatformManager};

pub const DEEP_LINK_SCHEME: &str = "witcode";
pub const OAUTH_STATE_TTL: Duration = Duration::from_secs(5 * 60);
pub const MAX_PENDING_SHARE_IMPORTS: usize = 8;
pub const MAX_OAUTH_STATES: usize = 64;
const MAX_ATTACHMENT_EXTENSIONS: [&str; 28] = [
    "pdf", "png", "jpg", "jpeg", "gif", "webp", "svg", "mp4", "m4v", "mov", "webm", "txt", "md",
    "json", "csv", "log", "docx", "xlsx", "xls", "xlsm", "pptx", "html", "xml", "yaml", "yml",
    "toml", "ini", "conf",
];

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DeepLinkIntent {
    OAuthCallback { url: String, state: String },
    PaymentCallback { url: String },
    WorkspaceOpen { url: String, path: String },
    ShareImport { url: String, share_code: String },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OAuthStateRegistration {
    pub state: String,
    pub provider: Option<String>,
}

#[derive(Debug, Clone)]
pub struct OAuthRouteTarget {
    pub provider: Option<String>,
    pub registered_at: Instant,
}

#[derive(Debug, Default)]
pub struct PendingDeepLinks {
    pub oauth_callback_url: Option<String>,
    pub payment_callback_url: Option<String>,
    pub workspace_path: Option<String>,
    pub share_import_codes: Vec<String>,
    pub attachment_paths: Vec<String>,
}

impl PendingDeepLinks {
    pub fn enqueue_share_code(&mut self, code: &str) {
        if self.share_import_codes.iter().any(|item| item == code) {
            return;
        }
        self.share_import_codes.push(code.to_owned());
        if self.share_import_codes.len() > MAX_PENDING_SHARE_IMPORTS {
            self.share_import_codes.remove(0);
        }
    }

    pub fn enqueue_attachment_paths(&mut self, paths: &[String]) {
        for path in paths {
            if !self.attachment_paths.iter().any(|item| item == path) {
                self.attachment_paths.push(path.clone());
            }
        }
    }

    pub fn take_oauth(&mut self) -> Option<String> {
        self.oauth_callback_url.take()
    }

    pub fn take_payment(&mut self) -> Option<String> {
        self.payment_callback_url.take()
    }

    pub fn take_workspace(&mut self) -> Option<String> {
        self.workspace_path.take()
    }

    pub fn take_share_codes(&mut self) -> Vec<String> {
        std::mem::take(&mut self.share_import_codes)
    }

    pub fn take_attachment_paths(&mut self) -> Vec<String> {
        std::mem::take(&mut self.attachment_paths)
    }
}

fn normalized_path(url: &tauri::Url) -> String {
    let trimmed = url.path().trim_end_matches('/');
    if trimmed.is_empty() {
        "/".to_owned()
    } else {
        format!("/{}", trimmed.trim_start_matches('/'))
    }
}

fn host_and_path(url: &tauri::Url) -> Option<(String, String)> {
    if let Some(host) = url.host_str().filter(|host| !host.is_empty()) {
        return Some((host.to_ascii_lowercase(), normalized_path(url)));
    }
    let normalized = normalized_path(url);
    let mut parts = normalized.split('/');
    parts.next()?;
    let host = parts.next()?.to_ascii_lowercase();
    let rest: Vec<&str> = parts.collect();
    Some((host, format!("/{}", rest.join("/"))))
}

pub fn is_oauth_callback_url(url: &tauri::Url) -> bool {
    if url.scheme() != DEEP_LINK_SCHEME {
        return false;
    }
    matches!(host_and_path(url), Some((host, path)) if host == "oauth" && path == "/callback")
}

pub fn is_payment_callback_url(url: &tauri::Url) -> bool {
    if url.scheme() != DEEP_LINK_SCHEME {
        return false;
    }
    matches!(host_and_path(url), Some((host, path)) if host == "payment" && path == "/callback")
}

pub fn is_workspace_open_url(url: &tauri::Url) -> bool {
    if url.scheme() != DEEP_LINK_SCHEME {
        return false;
    }
    matches!(host_and_path(url), Some((host, path)) if host == "workspace" && path == "/open")
}

pub fn extract_workspace_open_path(url: &tauri::Url) -> Option<String> {
    if !is_workspace_open_url(url) {
        return None;
    }
    url.query_pairs()
        .find(|(key, _)| key == "path")
        .map(|(_, value)| value.into_owned())
        .filter(|path| !path.is_empty())
}

pub fn is_share_import_url(url: &tauri::Url) -> bool {
    url.scheme() == DEEP_LINK_SCHEME
        && url.host_str() == Some("share")
        && normalized_path(url) == "/import"
}

pub fn extract_share_import_code(url: &tauri::Url) -> Option<String> {
    if !is_share_import_url(url) {
        return None;
    }
    let code = url
        .query_pairs()
        .find(|(key, _)| key == "code")
        .map(|(_, value)| value.trim().to_owned())?;
    let valid = !code.is_empty()
        && code.len() <= 512
        && code
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '.' | '_' | '~' | '-'));
    valid.then_some(code)
}

pub fn has_oauth_authorization_code(url: &tauri::Url) -> bool {
    url.query_pairs()
        .any(|(key, _)| key == "code" || key == "authCode")
}

pub fn classify_deep_link(raw: &str) -> Result<Option<DeepLinkIntent>, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.chars().any(char::is_control) {
        return Err("invalid deep link URL".to_owned());
    }
    let url =
        tauri::Url::parse(trimmed).map_err(|error| format!("invalid deep link URL: {error}"))?;
    if url.scheme() != DEEP_LINK_SCHEME {
        return Ok(None);
    }
    if is_workspace_open_url(&url) {
        return Ok(
            extract_workspace_open_path(&url).map(|path| DeepLinkIntent::WorkspaceOpen {
                url: trimmed.to_owned(),
                path,
            }),
        );
    }
    if is_payment_callback_url(&url) {
        return Ok(Some(DeepLinkIntent::PaymentCallback {
            url: trimmed.to_owned(),
        }));
    }
    if is_share_import_url(&url) {
        return Ok(
            extract_share_import_code(&url).map(|share_code| DeepLinkIntent::ShareImport {
                url: trimmed.to_owned(),
                share_code,
            }),
        );
    }
    if !is_oauth_callback_url(&url) {
        return Ok(None);
    }
    let Some(state) = url
        .query_pairs()
        .find(|(key, _)| key == "state")
        .map(|(_, value)| value.into_owned())
        .filter(|state| !state.is_empty())
    else {
        return Ok(None);
    };
    Ok(Some(DeepLinkIntent::OAuthCallback {
        url: trimmed.to_owned(),
        state,
    }))
}

pub fn parse_oauth_state_registration(value: &Value) -> Result<OAuthStateRegistration, String> {
    let Value::Object(map) = value else {
        return Err(
            "invalid arguments for registerOAuthState: payload must be an object".to_owned(),
        );
    };
    let Some(state) = map
        .get("state")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|state| !state.is_empty())
    else {
        return Err(
            "invalid arguments for registerOAuthState: state must be a non-empty string".to_owned(),
        );
    };
    let provider = match map.get("provider") {
        None | Some(Value::Null) => None,
        Some(Value::String(provider)) => Some(provider.clone()),
        Some(_) => {
            return Err(
                "invalid arguments for registerOAuthState: provider must be a string".to_owned(),
            );
        }
    };
    Ok(OAuthStateRegistration {
        state: state.to_owned(),
        provider,
    })
}

// ---------------------------------------------------------------------------
// argv helpers (single-instance / protocol / file association launches)
// ---------------------------------------------------------------------------

fn is_word_char(ch: char) -> bool {
    ch.is_ascii_alphanumeric() || ch == '_'
}

fn percent_decode_once(value: &str) -> Option<String> {
    let bytes = value.as_bytes();
    let mut output = Vec::with_capacity(bytes.len());
    let mut index = 0;
    let mut changed = false;
    while index < bytes.len() {
        if bytes[index] == b'%' && index + 2 < bytes.len() {
            let hex = &value[index + 1..index + 3];
            if let Ok(byte) = u8::from_str_radix(hex, 16) {
                output.push(byte);
                index += 3;
                changed = true;
                continue;
            }
        }
        output.push(bytes[index]);
        index += 1;
    }
    if !changed {
        return None;
    }
    String::from_utf8(output).ok()
}

fn expand_decoded_candidates(value: &str) -> Vec<String> {
    let mut candidates = vec![value.to_owned()];
    let mut current = value.to_owned();
    for _ in 0..3 {
        let Some(decoded) = percent_decode_once(&current) else {
            break;
        };
        if decoded == current || candidates.contains(&decoded) {
            break;
        }
        current = decoded.clone();
        candidates.push(decoded);
    }
    candidates
}

fn build_arg_candidates(args: &[String]) -> Vec<String> {
    let mut candidates: Vec<String> = Vec::new();
    let mut push_unique = |value: String| {
        if !candidates.contains(&value) {
            candidates.push(value);
        }
    };
    for arg in args {
        push_unique(arg.clone());
    }
    for start in 0..args.len() {
        let mut joined = String::new();
        for (offset, arg) in args[start..].iter().take(5).enumerate() {
            joined.push_str(arg);
            if offset > 0 {
                push_unique(joined.clone());
            }
        }
    }
    candidates
}

fn extract_from_candidate(value: &str) -> Option<String> {
    let trimmed = value.trim().trim_matches(|ch| ch == '"' || ch == '\'');
    let lower = trimmed.to_ascii_lowercase();
    let mut search_from = 0;
    while let Some(relative) = lower[search_from..].find("witcode:") {
        let start = search_from + relative;
        let preceding_ok = trimmed[..start]
            .chars()
            .next_back()
            .is_none_or(|ch| !is_word_char(ch));
        if !preceding_ok {
            search_from = start + "witcode:".len();
            continue;
        }
        let tail = &trimmed[start..];
        let end = tail
            .find(|ch: char| ch.is_whitespace() || matches!(ch, '"' | '\'' | '<' | '>'))
            .unwrap_or(tail.len());
        let mut candidate = tail[..end].to_owned();
        // `&amp;` HTML entity produced by shell/mail clients, then backslash escapes from argv.
        candidate = candidate.replace("&amp;", "&").replace("&AMP;", "&");
        let mut unescaped = String::with_capacity(candidate.len());
        let mut chars = candidate.chars().peekable();
        while let Some(ch) = chars.next() {
            if ch == '\\' {
                if let Some(&next) = chars.peek() {
                    if matches!(next, '&' | '=' | '?' | ':' | '/') {
                        unescaped.push(next);
                        chars.next();
                        continue;
                    }
                }
            }
            unescaped.push(ch);
        }
        return Some(unescaped);
    }
    None
}

fn is_complete_deep_link_url(value: &str) -> bool {
    let Ok(url) = tauri::Url::parse(value) else {
        return false;
    };
    if is_oauth_callback_url(&url) {
        return url.query_pairs().any(|(key, _)| key == "state");
    }
    if is_payment_callback_url(&url) {
        let has = |name: &str| url.query_pairs().any(|(key, _)| key == name);
        return has("provider") && has("channel") && has("status");
    }
    if is_workspace_open_url(&url) {
        return url.query_pairs().any(|(key, _)| key == "path");
    }
    if is_share_import_url(&url) {
        return extract_share_import_code(&url).is_some();
    }
    true
}

pub fn extract_deep_link_url_from_args(args: &[String]) -> Option<String> {
    let mut fallback = None;
    for arg in build_arg_candidates(args) {
        for candidate in expand_decoded_candidates(&arg) {
            if let Some(found) = extract_from_candidate(&candidate) {
                if is_complete_deep_link_url(&found) {
                    return Some(found);
                }
                if fallback.is_none() {
                    fallback = Some(found);
                }
            }
        }
    }
    fallback
}

fn trim_arg_value(value: &str) -> String {
    let trimmed = value.trim();
    let bytes = trimmed.as_bytes();
    if bytes.len() >= 2 {
        let first = bytes[0];
        let last = bytes[bytes.len() - 1];
        if (first == b'"' || first == b'\'') && first == last {
            return trimmed[1..trimmed.len() - 1].to_owned();
        }
    }
    // Windows Explorer quoting quirk for drive-root paths: `C:\"` -> `C:\`.
    if trimmed.len() >= 4 {
        let b = trimmed.as_bytes();
        if b[0].is_ascii_alphabetic()
            && b[1] == b':'
            && matches!(b[b.len() - 1], b'"' | b'\'')
            && (b[b.len() - 2] == b'\\' || trimmed[2..].contains('\\'))
        {
            return format!("{}\\", &trimmed[..trimmed.len() - 1]);
        }
    }
    trimmed.to_owned()
}

pub fn extract_open_workspace_path_from_args(args: &[String]) -> Option<String> {
    for (index, arg) in args.iter().enumerate() {
        if arg.is_empty() {
            continue;
        }
        if arg == "--open-workspace" {
            if let Some(value) = args.get(index + 1) {
                let path = trim_arg_value(value);
                if !path.is_empty() {
                    return Some(path);
                }
            }
            continue;
        }
        if let Some(rest) = arg.strip_prefix("--open-workspace=") {
            let path = trim_arg_value(rest);
            if !path.is_empty() {
                return Some(path);
            }
        }
    }
    None
}

pub fn is_attachment_association_path(path: &str) -> bool {
    let Some(leaf) = path.rsplit(['/', '\\']).next() else {
        return false;
    };
    let Some((_, extension)) = leaf.rsplit_once('.') else {
        return false;
    };
    MAX_ATTACHMENT_EXTENSIONS.contains(&extension.to_ascii_lowercase().as_str())
}

fn is_absolute_any_platform(path: &str) -> bool {
    if path.starts_with('/') {
        return true;
    }
    let bytes = path.as_bytes();
    if bytes.len() >= 3
        && bytes[0].is_ascii_alphabetic()
        && bytes[1] == b':'
        && (bytes[2] == b'\\' || bytes[2] == b'/')
    {
        return true;
    }
    path.starts_with("\\\\")
}

pub fn extract_open_attachment_paths_from_args(args: &[String]) -> Vec<String> {
    let mut paths = Vec::new();
    for arg in args.iter().skip(1) {
        if arg.is_empty() || arg.starts_with('-') {
            continue;
        }
        let lower = arg.to_ascii_lowercase();
        if lower.contains("witcode:") {
            continue;
        }
        let path = trim_arg_value(arg);
        if is_absolute_any_platform(&path)
            && is_attachment_association_path(&path)
            && !paths.contains(&path)
        {
            paths.push(path);
        }
    }
    paths
}

pub fn is_network_workspace_path(path: &str) -> bool {
    let normalized = path.replace('/', "\\");
    normalized.starts_with("\\\\") || normalized.to_ascii_lowercase().starts_with("\\\\?\\unc\\")
}

pub fn is_valid_local_workspace_directory(path: &str) -> bool {
    if path.trim().is_empty()
        || path.contains('\0')
        || is_network_workspace_path(path)
        || !Path::new(path).is_absolute()
    {
        return false;
    }
    std::fs::metadata(path)
        .map(|metadata| metadata.is_dir())
        .unwrap_or(false)
}

// ---------------------------------------------------------------------------
// Runtime routing
// ---------------------------------------------------------------------------

pub fn prune_oauth_states(
    states: &mut std::collections::HashMap<String, OAuthRouteTarget>,
    now: Instant,
) {
    states
        .retain(|_, target| now.saturating_duration_since(target.registered_at) < OAUTH_STATE_TTL);
}

pub fn register_oauth_state(manager: &PlatformManager, registration: OAuthStateRegistration) {
    let now = Instant::now();
    let mut inner = manager.lock();
    prune_oauth_states(&mut inner.oauth_states, now);
    if !inner.oauth_states.contains_key(&registration.state)
        && inner.oauth_states.len() >= MAX_OAUTH_STATES
    {
        if let Some(oldest) = inner
            .oauth_states
            .iter()
            .min_by_key(|(_, target)| target.registered_at)
            .map(|(state, _)| state.clone())
        {
            inner.oauth_states.remove(&oldest);
        }
    }
    inner.oauth_states.insert(
        registration.state,
        OAuthRouteTarget {
            provider: registration.provider,
            registered_at: now,
        },
    );
}

/// Emits `event` and, when no subscriber exists yet, queues `pending` atomically while holding
/// the platform event ordering lock. A concurrent subscription registration either runs
/// before (and receives the event live) or after (and replays the queued value); it can never
/// observe the emit without the queued value.
fn emit_or_queue_locked<F>(
    app: &AppHandle,
    manager: &PlatformManager,
    event: &str,
    payload: Value,
    enqueue: F,
) -> usize
where
    F: FnOnce(&mut PendingDeepLinks),
{
    emit_or_queue_with(
        manager,
        || crate::platform::emit_platform_event_locked(app, manager, event, payload),
        enqueue,
    )
}

/// Ordering-lock helper split out so its emit/enqueue atomicity is unit-testable without an
/// `AppHandle`.
fn emit_or_queue_with<F, E>(manager: &PlatformManager, emit: E, enqueue: F) -> usize
where
    F: FnOnce(&mut PendingDeepLinks),
    E: FnOnce() -> usize,
{
    let _order = crate::platform::lock_platform_event_order();
    let count = emit();
    if count == 0 {
        enqueue(&mut manager.lock().pending_deep_links);
    }
    count
}

fn emit_or_queue<F>(
    app: &AppHandle,
    manager: &PlatformManager,
    event: &str,
    payload: Value,
    enqueue: F,
) -> usize
where
    F: FnOnce(&mut PendingDeepLinks),
{
    emit_or_queue_locked(app, manager, event, payload, enqueue)
}

/// Routes one `witcode://` deep link into the renderer event stream.
///
/// OAuth/payment/share callbacks and workspace-open requests are queued when no renderer
/// subscription is active yet (cold start) and replayed on first subscribe.
#[allow(dead_code)]
pub async fn handle_deep_link_url(app: &AppHandle, raw: &str) -> Result<Value, String> {
    let Some(intent) = classify_deep_link(raw)? else {
        return Ok(json!({ "handled": false }));
    };
    let manager = app.state::<PlatformManager>();
    match intent {
        DeepLinkIntent::OAuthCallback { url, state } => {
            let complete = tauri::Url::parse(&url)
                .map(|parsed| has_oauth_authorization_code(&parsed))
                .unwrap_or(false);
            {
                let mut inner = manager.lock();
                prune_oauth_states(&mut inner.oauth_states, Instant::now());
                if complete {
                    inner.oauth_states.remove(&state);
                }
            }
            let url_for_queue = url.clone();
            emit_or_queue(
                app,
                &manager,
                "onOAuthCallback",
                Value::String(url),
                |pending| {
                    pending.oauth_callback_url = Some(url_for_queue);
                },
            );
            Ok(json!({ "handled": true }))
        }
        DeepLinkIntent::PaymentCallback { url } => {
            let url_for_queue = url.clone();
            emit_or_queue(
                app,
                &manager,
                "onPaymentCallback",
                Value::String(url),
                |pending| {
                    pending.payment_callback_url = Some(url_for_queue);
                },
            );
            Ok(json!({ "handled": true }))
        }
        DeepLinkIntent::ShareImport { share_code, .. } => {
            let payload = json!({ "shareCode": share_code });
            let code_for_queue = share_code.clone();
            emit_or_queue(app, &manager, "onShareImport", payload, |pending| {
                pending.enqueue_share_code(&code_for_queue);
            });
            Ok(json!({ "handled": true }))
        }
        DeepLinkIntent::WorkspaceOpen { path, .. } => {
            if is_network_workspace_path(&path) {
                return Ok(json!({ "handled": false, "reason": "network_workspace_path" }));
            }
            let locale = manager.current_locale();
            if !dialogs::confirm_external_workspace_open(app, &locale, &path).await? {
                return Ok(json!({ "handled": false, "reason": "cancelled" }));
            }
            if !is_valid_local_workspace_directory(&path) {
                return Ok(json!({ "handled": false, "reason": "invalid_workspace_directory" }));
            }
            let path_for_queue = path.clone();
            emit_or_queue(
                app,
                &manager,
                "onOpenWorkspacePath",
                Value::String(path),
                |pending| {
                    pending.workspace_path = Some(path_for_queue);
                },
            );
            Ok(json!({ "handled": true }))
        }
    }
}

pub fn notify_renderer_ready(app: &AppHandle) -> Result<Value, String> {
    let manager = app.state::<PlatformManager>();
    manager.lock().renderer_ready = true;
    Ok(Value::Null)
}

/// Emits `onNewTask` (menu/command trigger entry).
#[allow(dead_code)]
pub fn trigger_new_task(app: &AppHandle) -> usize {
    let manager = app.state::<PlatformManager>();
    emit_platform_event(app, &manager, "onNewTask", Value::Null)
}

/// Emits `onOpenWorkspace` (menu/command trigger entry).
#[allow(dead_code)]
pub fn trigger_open_workspace(app: &AppHandle) -> usize {
    let manager = app.state::<PlatformManager>();
    emit_platform_event(app, &manager, "onOpenWorkspace", Value::Null)
}

/// Emits `onNewTab` (menu/command trigger entry).
#[allow(dead_code)]
pub fn trigger_new_tab(app: &AppHandle) -> usize {
    let manager = app.state::<PlatformManager>();
    emit_platform_event(app, &manager, "onNewTab", Value::Null)
}

/// Emits `onCloseActiveContextRequest`.
#[allow(dead_code)]
pub fn trigger_close_active_context_request(app: &AppHandle) -> usize {
    let manager = app.state::<PlatformManager>();
    emit_platform_event(app, &manager, "onCloseActiveContextRequest", Value::Null)
}

/// Emits `onOpenTicketsPanel`.
#[allow(dead_code)]
pub fn trigger_open_tickets_panel(app: &AppHandle) -> usize {
    let manager = app.state::<PlatformManager>();
    emit_platform_event(app, &manager, "onOpenTicketsPanel", Value::Null)
}

/// Emits `onSettingsChanged`.
pub fn emit_settings_changed(app: &AppHandle) -> usize {
    let manager = app.state::<PlatformManager>();
    emit_platform_event(app, &manager, "onSettingsChanged", Value::Null)
}

/// Emits `onFocusTab` with the workspace path to focus.
#[allow(dead_code)]
pub fn trigger_focus_tab(app: &AppHandle, path: &str) -> Result<usize, String> {
    let trimmed = path.trim();
    if trimmed.is_empty() {
        return Err("focus tab path must not be empty".to_owned());
    }
    let manager = app.state::<PlatformManager>();
    Ok(emit_platform_event(
        app,
        &manager,
        "onFocusTab",
        Value::String(trimmed.to_owned()),
    ))
}

/// Emits `onOpenBrowserUrl` with a validated request object.
#[allow(dead_code)]
pub fn trigger_open_browser_url(app: &AppHandle, request: Value) -> Result<usize, String> {
    let Value::Object(map) = &request else {
        return Err("open browser URL request must be an object".to_owned());
    };
    match map.get("url").and_then(Value::as_str) {
        Some(url) if !url.trim().is_empty() => {}
        _ => return Err("open browser URL request is missing url".to_owned()),
    }
    let manager = app.state::<PlatformManager>();
    Ok(emit_platform_event(
        app,
        &manager,
        "onOpenBrowserUrl",
        request,
    ))
}

/// Validates local files from an OS "open with WitCode" request, authorizes preview paths and
/// delivers them via `onOpenAttachmentPaths` (queued until a subscriber exists).
#[allow(dead_code)]
pub fn trigger_open_attachment_paths(
    app: &AppHandle,
    raw_paths: &[String],
) -> Result<usize, String> {
    let manager = app.state::<PlatformManager>();
    let mut files_out: Vec<String> = Vec::new();
    for raw in raw_paths {
        let trimmed = raw.trim();
        if trimmed.is_empty()
            || trimmed.contains('\0')
            || is_network_workspace_path(trimmed)
            || !Path::new(trimmed).is_absolute()
        {
            continue;
        }
        match std::fs::metadata(trimmed) {
            Ok(metadata) if metadata.is_file() => {}
            _ => continue,
        }
        let canonical = match files::authorize_preview_path(&manager, trimmed) {
            Ok(canonical) => canonical,
            Err(_) => continue,
        };
        if !files_out.contains(&canonical) {
            files_out.push(canonical);
        }
    }
    if files_out.is_empty() {
        return Ok(0);
    }
    let paths_for_queue = files_out.clone();
    let count = emit_or_queue_locked(
        app,
        &manager,
        "onOpenAttachmentPaths",
        json!(files_out),
        |pending| pending.enqueue_attachment_paths(&paths_for_queue),
    );
    Ok(count)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn deep_link_classification_matches_upstream_routes() {
        assert_eq!(
            classify_deep_link("witcode://oauth/callback?state=s1&code=c1").unwrap(),
            Some(DeepLinkIntent::OAuthCallback {
                url: "witcode://oauth/callback?state=s1&code=c1".to_owned(),
                state: "s1".to_owned(),
            })
        );
        assert_eq!(
            classify_deep_link("witcode:///oauth/callback/?state=s2").unwrap(),
            Some(DeepLinkIntent::OAuthCallback {
                url: "witcode:///oauth/callback/?state=s2".to_owned(),
                state: "s2".to_owned(),
            })
        );
        // Missing state is ignored, not routed.
        assert_eq!(
            classify_deep_link("witcode://oauth/callback?code=c1").unwrap(),
            None
        );
        assert_eq!(
            classify_deep_link("witcode://payment/callback?provider=p&channel=c&status=ok")
                .unwrap(),
            Some(DeepLinkIntent::PaymentCallback {
                url: "witcode://payment/callback?provider=p&channel=c&status=ok".to_owned(),
            })
        );
        assert_eq!(
            classify_deep_link("witcode://workspace/open?path=C%3A%5Cwork%5Cdemo").unwrap(),
            Some(DeepLinkIntent::WorkspaceOpen {
                url: "witcode://workspace/open?path=C%3A%5Cwork%5Cdemo".to_owned(),
                path: "C:\\work\\demo".to_owned(),
            })
        );
        assert_eq!(
            classify_deep_link("witcode://workspace/open").unwrap(),
            None
        );
        assert_eq!(
            classify_deep_link("witcode://share/import?code=Abc_123-x.y~z").unwrap(),
            Some(DeepLinkIntent::ShareImport {
                url: "witcode://share/import?code=Abc_123-x.y~z".to_owned(),
                share_code: "Abc_123-x.y~z".to_owned(),
            })
        );
        assert_eq!(
            classify_deep_link("witcode://share/import?code=bad%20code").unwrap(),
            None
        );
        assert_eq!(classify_deep_link("witcode://unknown/path").unwrap(), None);
        assert_eq!(classify_deep_link("https://example.com").unwrap(), None);
        assert!(classify_deep_link("not a url").is_err());
        assert!(classify_deep_link("witcode://oauth/callback?state=x\n").is_ok());
    }

    #[test]
    fn oauth_state_registration_validates_and_prunes() {
        let registration = parse_oauth_state_registration(&json!({
            "state": "  abc  ", "provider": "zai"
        }))
        .unwrap();
        assert_eq!(
            registration,
            OAuthStateRegistration {
                state: "abc".to_owned(),
                provider: Some("zai".to_owned()),
            }
        );
        assert_eq!(
            parse_oauth_state_registration(&json!({"state": "s"}))
                .unwrap()
                .provider,
            None
        );
        assert!(parse_oauth_state_registration(&json!({"state": "  "})).is_err());
        assert!(parse_oauth_state_registration(&json!({"state": "s", "provider": 1})).is_err());
        assert!(parse_oauth_state_registration(&json!("bad")).is_err());

        let manager = PlatformManager::new();
        for index in 0..(MAX_OAUTH_STATES + 5) {
            register_oauth_state(
                &manager,
                OAuthStateRegistration {
                    state: format!("state-{index}"),
                    provider: None,
                },
            );
        }
        assert!(manager.lock().oauth_states.len() <= MAX_OAUTH_STATES);
        assert!(!manager.lock().oauth_states.contains_key("state-0"));

        let mut states = std::collections::HashMap::new();
        states.insert(
            "old".to_owned(),
            OAuthRouteTarget {
                provider: None,
                registered_at: Instant::now() - OAUTH_STATE_TTL - Duration::from_secs(1),
            },
        );
        prune_oauth_states(&mut states, Instant::now());
        assert!(states.is_empty());
    }

    #[test]
    fn deep_link_argv_extraction_handles_quotes_escaping_and_encoding() {
        let args = vec![
            "C:\\Program Files\\WitCode\\WitCode.exe".to_owned(),
            "--".to_owned(),
            "\"witcode://oauth/callback?state=abc&code=xyz\"".to_owned(),
        ];
        assert_eq!(
            extract_deep_link_url_from_args(&args).as_deref(),
            Some("witcode://oauth/callback?state=abc&code=xyz")
        );

        // Escaped query separators and HTML-encoded ampersand are normalized.
        let args = vec!["\"witcode://oauth/callback?state=abc\\&code=xyz\"".to_owned()];
        assert_eq!(
            extract_deep_link_url_from_args(&args).as_deref(),
            Some("witcode://oauth/callback?state=abc&code=xyz")
        );

        // Split query fragments across adjacent argv entries.
        let args = vec![
            "witcode://payment/callback?provider=p".to_owned(),
            "&channel=c".to_owned(),
            "&status=done".to_owned(),
        ];
        assert_eq!(
            extract_deep_link_url_from_args(&args).as_deref(),
            Some("witcode://payment/callback?provider=p&channel=c&status=done")
        );

        // Percent-encoded deep link gets decoded until complete.
        let encoded = "witcode%3A%2F%2Fshare%2Fimport%3Fcode%3Dabc123";
        assert_eq!(
            extract_deep_link_url_from_args(&[encoded.to_owned()]).as_deref(),
            Some("witcode://share/import?code=abc123")
        );

        assert_eq!(
            extract_deep_link_url_from_args(&["--flag".to_owned()]),
            None
        );
    }

    #[test]
    fn argv_workspace_and_attachment_extraction_follow_rules() {
        let args = vec![
            "WitCode.exe".to_owned(),
            "--open-workspace=C:\\work\\demo".to_owned(),
        ];
        assert_eq!(
            extract_open_workspace_path_from_args(&args).as_deref(),
            Some("C:\\work\\demo")
        );
        let args = vec![
            "WitCode.exe".to_owned(),
            "--open-workspace".to_owned(),
            "\"/tmp/demo\"".to_owned(),
        ];
        assert_eq!(
            extract_open_workspace_path_from_args(&args).as_deref(),
            Some("/tmp/demo")
        );
        assert_eq!(
            extract_open_workspace_path_from_args(&["WitCode.exe".to_owned()]),
            None
        );

        let args = vec![
            "WitCode.exe".to_owned(),
            "--flag".to_owned(),
            "C:\\tmp\\report.pdf".to_owned(),
            "/home/me/notes.md".to_owned(),
            "C:\\src\\main.rs".to_owned(),
            "relative\\file.pdf".to_owned(),
            "witcode://share/import?code=abc".to_owned(),
            "C:\\tmp\\report.pdf".to_owned(),
        ];
        assert_eq!(
            extract_open_attachment_paths_from_args(&args),
            vec![
                "C:\\tmp\\report.pdf".to_owned(),
                "/home/me/notes.md".to_owned()
            ]
        );
        assert!(is_attachment_association_path("C:\\a\\FILE.PDF"));
        assert!(!is_attachment_association_path("C:\\a\\main.rs"));
        assert!(!is_attachment_association_path("noext"));
    }

    #[test]
    fn network_and_invalid_workspace_paths_are_rejected() {
        assert!(is_network_workspace_path("\\\\server\\share"));
        assert!(is_network_workspace_path("//server/share"));
        assert!(is_network_workspace_path("\\\\?\\UNC\\server\\share"));
        assert!(!is_network_workspace_path("/home/user/project"));
        assert!(!is_network_workspace_path("C:\\work\\demo"));
        assert!(!is_valid_local_workspace_directory(""));
        assert!(!is_valid_local_workspace_directory("relative/path"));
        assert!(!is_valid_local_workspace_directory("\\\\server\\share"));

        let dir =
            std::env::temp_dir().join(format!("witcode-deeplink-dir-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        assert!(is_valid_local_workspace_directory(&dir.to_string_lossy()));
        let file = dir.join("a.txt");
        std::fs::write(&file, "x").unwrap();
        assert!(!is_valid_local_workspace_directory(&file.to_string_lossy()));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn pending_deep_links_dedupe_and_cap_queues() {
        let mut pending = PendingDeepLinks {
            oauth_callback_url: Some("witcode://oauth/callback?state=1".to_owned()),
            ..Default::default()
        };
        assert_eq!(
            pending.take_oauth().as_deref(),
            Some("witcode://oauth/callback?state=1")
        );
        assert_eq!(pending.take_oauth(), None);
        for index in 0..(MAX_PENDING_SHARE_IMPORTS + 3) {
            pending.enqueue_share_code(&format!("code-{index}"));
        }
        assert_eq!(pending.share_import_codes.len(), MAX_PENDING_SHARE_IMPORTS);
        assert!(!pending.share_import_codes.contains(&"code-0".to_owned()));
        assert!(pending
            .share_import_codes
            .contains(&format!("code-{}", MAX_PENDING_SHARE_IMPORTS + 2)));
        pending.enqueue_attachment_paths(&["C:\\a.pdf".to_owned(), "C:\\b.pdf".to_owned()]);
        pending.enqueue_attachment_paths(&["C:\\b.pdf".to_owned(), "C:\\c.pdf".to_owned()]);
        assert_eq!(
            pending.take_attachment_paths(),
            vec![
                "C:\\a.pdf".to_owned(),
                "C:\\b.pdf".to_owned(),
                "C:\\c.pdf".to_owned()
            ]
        );
    }

    #[test]
    fn emit_or_queue_holds_ordering_lock_until_enqueue() {
        use crate::platform::{register_platform_subscription, PlatformManager};
        use std::sync::mpsc;
        use std::sync::Arc;
        use std::time::Duration;

        let manager = Arc::new(PlatformManager::new());
        let (entered_tx, entered_rx) = mpsc::channel::<()>();
        let (release_tx, release_rx) = mpsc::channel::<()>();
        let producer_manager = Arc::clone(&manager);
        let producer = std::thread::spawn(move || {
            emit_or_queue_with(
                producer_manager.as_ref(),
                move || {
                    let _ = entered_tx.send(());
                    let _ = release_rx.recv();
                    0
                },
                |pending| {
                    pending.oauth_callback_url =
                        Some("witcode://oauth/callback?state=s1&code=c1".to_owned());
                },
            )
        });
        entered_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("producer paused inside emit while holding ORDER");

        // Registration takes the same ORDER lock, so it runs strictly after the enqueue and
        // replays the queued OAuth callback instead of missing it.
        let (replayed_tx, replayed_rx) = mpsc::channel::<Option<Value>>();
        let subscriber_manager = Arc::clone(&manager);
        let subscriber = std::thread::spawn(move || {
            let mut replayed = None;
            let _id = register_platform_subscription(
                subscriber_manager.as_ref(),
                "onOAuthCallback",
                |_subscription_id, payload| {
                    replayed = Some(payload);
                },
            )
            .expect("subscription registers");
            let _ = replayed_tx.send(replayed);
        });
        std::thread::sleep(Duration::from_millis(50));
        let _ = release_tx.send(());
        assert_eq!(producer.join().unwrap(), 0);
        let replayed = replayed_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("subscriber completed");
        subscriber.join().unwrap();
        assert_eq!(
            replayed,
            Some(Value::String(
                "witcode://oauth/callback?state=s1&code=c1".to_owned()
            ))
        );
    }
}
