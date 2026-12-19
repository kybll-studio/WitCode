//! Extension host backend abstraction, typed status/logs and input validation helpers.
//!
//! The native Rust host does not embed Node.js. All real execution (loading extension
//! processes, rendering views, running extension commands) lives behind the injectable
//! [`ExtensionHostBackend`] trait. The default backend is explicitly unavailable: it never
//! pretends the host is running.

use std::fmt;
use std::sync::Arc;

use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value as Json};
use witcode_rpc::Error;

use crate::wire::ext_error;

/// Error raised by an extension host backend. `code` carries the upstream `ExtensionError`
/// code when available so callers can map structured failures.
#[derive(Debug, Clone)]
pub struct ExtensionHostError {
    pub code: Option<String>,
    pub message: String,
}

impl ExtensionHostError {
    pub fn new(message: impl Into<String>) -> Self {
        Self {
            code: None,
            message: message.into(),
        }
    }

    pub fn with_code(code: impl Into<String>, message: impl Into<String>) -> Self {
        Self {
            code: Some(code.into()),
            message: message.into(),
        }
    }
}

impl fmt::Display for ExtensionHostError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.message)
    }
}

impl std::error::Error for ExtensionHostError {}

/// Disposal guard for backend event subscriptions. The callback runs exactly once on drop.
pub struct HostSubscription {
    dispose: Option<Box<dyn FnOnce() + Send + Sync + 'static>>,
}

impl HostSubscription {
    pub fn new(dispose: impl FnOnce() + Send + Sync + 'static) -> Self {
        Self {
            dispose: Some(Box::new(dispose)),
        }
    }

    pub fn noop() -> Self {
        Self { dispose: None }
    }

    pub fn dispose(mut self) {
        if let Some(callback) = self.dispose.take() {
            callback();
        }
    }
}

impl Drop for HostSubscription {
    fn drop(&mut self) {
        if let Some(callback) = self.dispose.take() {
            callback();
        }
    }
}

/// Extension host process state.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ExtensionHostState {
    Starting,
    Running,
    Restarting,
    Stopped,
}

impl ExtensionHostState {
    pub fn as_str(&self) -> &'static str {
        match self {
            ExtensionHostState::Starting => "starting",
            ExtensionHostState::Running => "running",
            ExtensionHostState::Restarting => "restarting",
            ExtensionHostState::Stopped => "stopped",
        }
    }
}

/// Wire shape of `ExtensionHostStatus`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ExtensionHostStatus {
    pub state: ExtensionHostState,
    pub gen: u32,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

impl ExtensionHostStatus {
    pub fn running(gen: u32) -> Self {
        Self {
            state: ExtensionHostState::Running,
            gen,
            reason: None,
        }
    }

    pub fn stopped(gen: u32, reason: impl Into<String>) -> Self {
        Self {
            state: ExtensionHostState::Stopped,
            gen,
            reason: Some(reason.into()),
        }
    }

    pub fn to_json(&self) -> Json {
        let mut map = Map::new();
        map.insert(
            "state".to_owned(),
            Json::String(self.state.as_str().to_owned()),
        );
        map.insert("gen".to_owned(), json!(self.gen));
        if let Some(reason) = &self.reason {
            map.insert("reason".to_owned(), Json::String(reason.clone()));
        }
        Json::Object(map)
    }
}

/// Injectable extension host backend. The default [`UnavailableExtensionHostBackend`] reports a
/// stopped host and rejects execution attempts; a real host supervisor can be plugged in by the
/// application layer.
pub trait ExtensionHostBackend: Send + Sync + 'static {
    fn status(&self) -> ExtensionHostStatus {
        ExtensionHostStatus::stopped(
            0,
            "extension host is unavailable: no extension host backend is configured",
        )
    }

    /// Latest contribution snapshot when the host is connected.
    fn contribution_snapshot(&self) -> Option<Json> {
        None
    }

    fn execute_command(&self, _invocation: &Json) -> Result<Json, ExtensionHostError> {
        Err(ExtensionHostError::with_code(
            "host-unavailable",
            "extension host is not connected",
        ))
    }

    /// Returns `{contents: [...]}` (MCP resources/read result for the view resource).
    fn open_view(&self, _input: &Json) -> Result<Json, ExtensionHostError> {
        Err(ExtensionHostError::with_code(
            "host-unavailable",
            "extension host is not running",
        ))
    }

    fn view_request(&self, _input: &Json) -> Result<Json, ExtensionHostError> {
        Err(ExtensionHostError::with_code(
            "host-unavailable",
            "extension host is not running",
        ))
    }

    fn close_view(&self, _instance_id: &str) -> Result<(), ExtensionHostError> {
        Err(ExtensionHostError::with_code(
            "host-unavailable",
            "extension host is not running",
        ))
    }

    /// Returns `{entries: [...], lastSeq: n}`.
    fn get_logs(&self, _since_seq: Option<u64>) -> Result<Json, ExtensionHostError> {
        Ok(json!({ "entries": [], "lastSeq": 0 }))
    }

    fn reload(&self) -> Result<(), ExtensionHostError> {
        Ok(())
    }

    fn set_declarations(&self, _declarations: &Json) -> Result<(), ExtensionHostError> {
        Ok(())
    }

    fn subscribe_status(
        &self,
        _listener: Arc<dyn Fn(ExtensionHostStatus) + Send + Sync>,
    ) -> HostSubscription {
        HostSubscription::noop()
    }

    fn subscribe_contributions(
        &self,
        _listener: Arc<dyn Fn(Json) + Send + Sync>,
    ) -> HostSubscription {
        HostSubscription::noop()
    }

    /// Batches of log entries (`[{seq, ts, level, gen, pluginId?, message}, ...]`).
    fn subscribe_logs(&self, _listener: Arc<dyn Fn(Vec<Json>) + Send + Sync>) -> HostSubscription {
        HostSubscription::noop()
    }

    /// View notifications: `{instanceId, method, params?}`.
    fn subscribe_view_notifications(
        &self,
        _listener: Arc<dyn Fn(Json) + Send + Sync>,
    ) -> HostSubscription {
        HostSubscription::noop()
    }
}

/// Default backend used when no extension host supervisor is configured.
pub struct UnavailableExtensionHostBackend {
    reason: String,
}

impl UnavailableExtensionHostBackend {
    pub fn new() -> Self {
        Self {
            reason: "extension host is unavailable: no extension host backend is configured"
                .to_owned(),
        }
    }

    pub fn with_reason(reason: impl Into<String>) -> Self {
        Self {
            reason: reason.into(),
        }
    }
}

impl Default for UnavailableExtensionHostBackend {
    fn default() -> Self {
        Self::new()
    }
}

impl ExtensionHostBackend for UnavailableExtensionHostBackend {
    fn status(&self) -> ExtensionHostStatus {
        ExtensionHostStatus::stopped(0, self.reason.clone())
    }

    fn execute_command(&self, _invocation: &Json) -> Result<Json, ExtensionHostError> {
        Err(ExtensionHostError::with_code(
            "host-unavailable",
            "extension host is not connected",
        ))
    }

    fn open_view(&self, _input: &Json) -> Result<Json, ExtensionHostError> {
        Err(ExtensionHostError::with_code(
            "host-unavailable",
            "extension host is not running",
        ))
    }

    fn view_request(&self, _input: &Json) -> Result<Json, ExtensionHostError> {
        Err(ExtensionHostError::with_code(
            "host-unavailable",
            "extension host is not running",
        ))
    }

    fn close_view(&self, _instance_id: &str) -> Result<(), ExtensionHostError> {
        Err(ExtensionHostError::with_code(
            "host-unavailable",
            "extension host is not running",
        ))
    }

    fn get_logs(&self, _since_seq: Option<u64>) -> Result<Json, ExtensionHostError> {
        Ok(json!({ "entries": [], "lastSeq": 0 }))
    }
}

/// Sandbox registration backend used by `prepareView`. When absent, opening a view fails with
/// `internal: extension view sandbox is unavailable` (never a fake success).
pub trait ExtensionSandboxRegistrar: Send + Sync + 'static {
    /// Returns a `PluginSandboxHandle` JSON object.
    fn register_sandbox(&self, input: &Json) -> Result<Json, ExtensionHostError>;
}

/// Request passed to a mention tool backend (`composer.mention` `tool` targets).
#[derive(Debug, Clone)]
pub struct MentionToolRequest {
    pub plugin_id: String,
    pub tool_id: String,
    pub query: String,
    pub session_id: String,
    pub workspace_path: String,
    pub workspace_identity: Option<String>,
}

/// Result returned by a mention tool backend.
#[derive(Debug, Clone)]
pub struct MentionToolResponse {
    pub supported: bool,
    pub items: Json,
}

/// Optional backend for tool-backed mention entries.
pub trait MentionToolBackend: Send + Sync + 'static {
    fn call_mention_tool(
        &self,
        request: &MentionToolRequest,
    ) -> Result<MentionToolResponse, ExtensionHostError>;
}

// ── validation helpers ───────────────────────────────────────────────────────

fn reject_unknown_fields(
    map: &Map<String, Json>,
    allowed: &[&str],
    what: &str,
) -> Result<(), String> {
    if let Some(field) = map
        .keys()
        .find(|candidate| !allowed.contains(&candidate.as_str()))
    {
        return Err(format!("{what}: unknown field: {field}"));
    }
    Ok(())
}

/// Validates a `WorkspaceRef` (`{workspacePath, workspaceIdentity?, remoteSessionId?}`).
pub fn validate_workspace_ref(value: &Json, what: &str) -> Result<Json, String> {
    let Some(map) = value.as_object() else {
        return Err(format!("{what} must be an object"));
    };
    reject_unknown_fields(
        map,
        &["workspacePath", "workspaceIdentity", "remoteSessionId"],
        what,
    )?;
    let workspace_path = match map.get("workspacePath") {
        Some(Json::String(text)) if !text.is_empty() => text.clone(),
        _ => return Err(format!("{what}.workspacePath must be a non-empty string")),
    };
    let mut out = Map::new();
    out.insert("workspacePath".to_owned(), Json::String(workspace_path));
    for key in ["workspaceIdentity", "remoteSessionId"] {
        match map.get(key) {
            None | Some(Json::Null) => {}
            Some(Json::String(text)) => {
                out.insert(key.to_owned(), Json::String(text.clone()));
            }
            Some(_) => return Err(format!("{what}.{key} must be a string")),
        }
    }
    Ok(Json::Object(out))
}

/// Validates a three-state `ResolvedScope`.
pub fn validate_resolved_scope(value: &Json, what: &str) -> Result<Json, String> {
    let Some(map) = value.as_object() else {
        return Err(format!("{what} must be an object"));
    };
    let kind = match map.get("kind") {
        Some(Json::String(kind)) => kind.as_str(),
        _ => return Err(format!("{what}.kind must be a string")),
    };
    match kind {
        "app" => {
            reject_unknown_fields(map, &["kind"], what)?;
            Ok(json!({ "kind": "app" }))
        }
        "workspace" => {
            reject_unknown_fields(map, &["kind", "workspace"], what)?;
            let workspace = map
                .get("workspace")
                .ok_or_else(|| format!("{what}.workspace is required"))?;
            let workspace = validate_workspace_ref(workspace, &format!("{what}.workspace"))?;
            Ok(json!({ "kind": "workspace", "workspace": workspace }))
        }
        "session" => {
            reject_unknown_fields(map, &["kind", "workspace", "sessionId"], what)?;
            let workspace = map
                .get("workspace")
                .ok_or_else(|| format!("{what}.workspace is required"))?;
            let workspace = validate_workspace_ref(workspace, &format!("{what}.workspace"))?;
            let session_id = match map.get("sessionId") {
                Some(Json::String(text)) if !text.is_empty() => text.clone(),
                _ => return Err(format!("{what}.sessionId must be a non-empty string")),
            };
            Ok(json!({
                "kind": "session",
                "workspace": workspace,
                "sessionId": session_id,
            }))
        }
        other => Err(format!(
            "{what}.kind must be app, workspace or session (got '{other}')"
        )),
    }
}

/// Validates `reportWorkbench` input.
pub fn validate_workbench_report(value: &Json) -> Result<Json, String> {
    let Some(map) = value.as_object() else {
        return Err("reportWorkbench: expected an object".to_owned());
    };
    reject_unknown_fields(map, &["sessions"], "reportWorkbench")?;
    let sessions = match map.get("sessions") {
        Some(Json::Array(items)) => items,
        _ => return Err("reportWorkbench.sessions must be an array".to_owned()),
    };
    if sessions.len() > 16 {
        return Err("reportWorkbench.sessions must contain at most 16 entries".to_owned());
    }
    let mut out = Vec::new();
    for (index, session) in sessions.iter().enumerate() {
        let what = format!("reportWorkbench.sessions[{index}]");
        let Some(session_obj) = session.as_object() else {
            return Err(format!("{what} must be an object"));
        };
        reject_unknown_fields(
            session_obj,
            &["sessionId", "workspace", "isDraft", "focused", "draftModel"],
            &what,
        )?;
        let session_id = match session_obj.get("sessionId") {
            Some(Json::String(text)) if !text.is_empty() && text.chars().count() <= 200 => {
                text.clone()
            }
            _ => return Err(format!("{what}.sessionId must be a 1-200 character string")),
        };
        let workspace = session_obj
            .get("workspace")
            .ok_or_else(|| format!("{what}.workspace is required"))?;
        let workspace = validate_workspace_ref(workspace, &format!("{what}.workspace"))?;
        let is_draft = session_obj
            .get("isDraft")
            .and_then(Json::as_bool)
            .ok_or_else(|| format!("{what}.isDraft must be a boolean"))?;
        let focused = session_obj
            .get("focused")
            .and_then(Json::as_bool)
            .ok_or_else(|| format!("{what}.focused must be a boolean"))?;
        let mut entry = Map::new();
        entry.insert("sessionId".to_owned(), Json::String(session_id));
        entry.insert("workspace".to_owned(), workspace);
        entry.insert("isDraft".to_owned(), Json::Bool(is_draft));
        entry.insert("focused".to_owned(), Json::Bool(focused));
        match session_obj.get("draftModel") {
            None | Some(Json::Null) => {}
            Some(Json::String(model)) if !model.is_empty() => {
                entry.insert("draftModel".to_owned(), Json::String(model.clone()));
            }
            Some(_) => return Err(format!("{what}.draftModel must be a non-empty string")),
        }
        out.push(Json::Object(entry));
    }
    Ok(json!({ "sessions": out }))
}

/// Validates `reportEnv` input.
pub fn validate_env(value: &Json) -> Result<Json, String> {
    let Some(map) = value.as_object() else {
        return Err("reportEnv: expected an object".to_owned());
    };
    reject_unknown_fields(map, &["locale"], "reportEnv")?;
    let locale = match map.get("locale") {
        Some(Json::String(text)) if text.chars().count() >= 2 && text.chars().count() <= 35 => {
            text.clone()
        }
        _ => return Err("reportEnv.locale must be a 2-35 character string".to_owned()),
    };
    Ok(json!({ "locale": locale }))
}

/// Validates a mention items result against the plugin mention-items schema.
pub fn validate_mention_items(value: &Json) -> Result<Json, String> {
    let Some(items) = value.as_array() else {
        return Err("mention items result must be an array".to_owned());
    };
    if items.len() > 50 {
        return Err("mention items result must contain at most 50 items".to_owned());
    }
    let mut out = Vec::new();
    for (index, item) in items.iter().enumerate() {
        let what = format!("mention items[{index}]");
        let Some(map) = item.as_object() else {
            return Err(format!("{what} must be an object"));
        };
        reject_unknown_fields(
            map,
            &["id", "label", "description", "icon", "insertText"],
            &what,
        )?;
        let id = map
            .get("id")
            .and_then(Json::as_str)
            .filter(|text| !text.is_empty() && text.chars().count() <= 200)
            .ok_or_else(|| format!("{what}.id must be a 1-200 character string"))?;
        let label = map
            .get("label")
            .and_then(Json::as_str)
            .filter(|text| !text.is_empty() && text.chars().count() <= 120)
            .ok_or_else(|| format!("{what}.label must be a 1-120 character string"))?;
        let insert_text = map
            .get("insertText")
            .and_then(Json::as_str)
            .filter(|text| text.chars().count() <= 4000)
            .ok_or_else(|| {
                format!("{what}.insertText must be a string of at most 4000 characters")
            })?;
        let mut entry = Map::new();
        entry.insert("id".to_owned(), Json::String(id.to_owned()));
        entry.insert("label".to_owned(), Json::String(label.to_owned()));
        if let Some(description) = map.get("description") {
            match description {
                Json::String(text) if text.chars().count() <= 500 => {
                    entry.insert("description".to_owned(), Json::String(text.clone()));
                }
                _ => return Err(format!("{what}.description must be at most 500 characters")),
            }
        }
        if let Some(icon) = map.get("icon") {
            match icon {
                Json::String(text) if text.chars().count() <= 100 => {
                    entry.insert("icon".to_owned(), Json::String(text.clone()));
                }
                _ => return Err(format!("{what}.icon must be at most 100 characters")),
            }
        }
        entry.insert(
            "insertText".to_owned(),
            Json::String(insert_text.to_owned()),
        );
        out.push(Json::Object(entry));
    }
    Ok(Json::Array(out))
}

/// Converts an `ExtensionHostError` into a wire RPC error.
pub fn host_error_to_rpc(error: ExtensionHostError, fallback_code: &str) -> Error {
    let code = error.code.unwrap_or_else(|| fallback_code.to_owned());
    ext_error(&code, error.message)
}

/// Validates a positive console-like MIME type for extension view HTML content.
///
/// Returns `(html, meta)` where meta carries the normalized CSP/permission hints from `_meta`.
pub fn pick_html_resource(
    contents: &Json,
    page_uri: &str,
) -> Result<(String, Json), (String, String)> {
    let Some(items) = contents.as_array() else {
        return Err((
            "internal".to_owned(),
            "MCP resources/read result is missing contents".to_owned(),
        ));
    };
    if items.is_empty() {
        return Err((
            "internal".to_owned(),
            format!("MCP resource has no contents: {page_uri}"),
        ));
    }
    let mut selected = items
        .iter()
        .find(|item| item.get("uri").and_then(Json::as_str) == Some(page_uri))
        .or_else(|| items.first())
        .cloned()
        .unwrap_or(Json::Null);
    if !selected.is_object() {
        return Err((
            "internal".to_owned(),
            format!("MCP resource has no contents: {page_uri}"),
        ));
    }
    if selected.get("uri").is_none() {
        if let Some(object) = selected.as_object_mut() {
            object.insert("uri".to_owned(), Json::String(page_uri.to_owned()));
        }
    }
    let raw_mime = selected
        .get("mimeType")
        .and_then(Json::as_str)
        .unwrap_or("")
        .to_owned();
    let normalized_mime = raw_mime
        .split(';')
        .next()
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    let is_html = normalized_mime == "text/html"
        && (raw_mime.trim().eq_ignore_ascii_case("text/html")
            || raw_mime
                .to_ascii_lowercase()
                .starts_with("text/html;profile=mcp-app"));
    if !is_html {
        return Err((
            "unsupported_mime_type".to_owned(),
            format!("MCP resource mimeType is not HTML: {raw_mime}"),
        ));
    }
    if selected.get("blob").is_some() {
        return Err((
            "unsupported_mime_type".to_owned(),
            "MCP resource must return HTML as text, blob is not accepted".to_owned(),
        ));
    }
    let Some(text) = selected.get("text").and_then(Json::as_str) else {
        return Err((
            "internal".to_owned(),
            format!("MCP resource has no text content: {page_uri}"),
        ));
    };
    if text.len() > 16 * 1024 * 1024 {
        return Err((
            "resource_too_large".to_owned(),
            "MCP resource HTML exceeds the 16 MiB limit".to_owned(),
        ));
    }
    let meta = selected
        .get("_meta")
        .and_then(Json::as_object)
        .cloned()
        .unwrap_or_default();
    let mut normalized_meta = Map::new();
    if let Some(csp) = meta.get("csp") {
        normalized_meta.insert("csp".to_owned(), csp.clone());
    }
    if let Some(relaxations) = meta.get("cspRelaxations") {
        normalized_meta.insert("cspRelaxations".to_owned(), relaxations.clone());
    }
    if let Some(permissions) = meta.get("permissions") {
        normalized_meta.insert("permissions".to_owned(), permissions.clone());
    }
    for key in ["prefersBorder", "showInline", "backgroundRetention"] {
        if let Some(Json::Bool(flag)) = meta.get(key) {
            normalized_meta.insert(key.to_owned(), Json::Bool(*flag));
        }
    }
    for key in ["heightHint", "minFrameHeight"] {
        if let Some(Json::Number(number)) = meta.get(key) {
            normalized_meta.insert(key.to_owned(), Json::Number(number.clone()));
        }
    }
    Ok((text.to_owned(), Json::Object(normalized_meta)))
}

/// Allowed `viewRequest` methods.
pub const EXTENSION_VIEW_REQUEST_METHODS: [&str; 7] = [
    "tools/list",
    "tools/call",
    "resources/list",
    "resources/templates/list",
    "resources/read",
    "resources/subscribe",
    "resources/unsubscribe",
];
