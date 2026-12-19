//! G8 B3 embedded-browser permission prompt bookkeeping and helpers.
//!
//! The pure permission decision matrix lives in [`witcode_browser::permissions`]
//! (`PermissionStore`, `evaluate_request`, `answer_permission`); this module only holds the
//! bridge-side pending prompt table, the engine event mapping (`COREWEBVIEW2_PERMISSION_KIND` to
//! contract `permission`) and the site-permission capability whitelist for the settings UI.

use serde_json::{json, Value};
use witcode_browser::permissions::{PermissionDecision, PermissionRequest, PermissionScope};
use witcode_browser::tabs::TabId;
use witcode_browser::url_policy::destination_origin;

use super::action::PermissionPromptAction;
use super::SharedSession;

/// Maximum number of concurrently held engine permission deferrals (across all prompts).
pub(super) const MAX_PENDING_PERMISSION_REQUESTS: usize = 32;

/// Permission keys the settings page can persist (`ui/src/browser-use/browserPermissionCapabilities.ts`).
pub(super) const SITE_PERMISSION_CAPABILITIES: [&str; 13] = [
    "media",
    "clipboard-read",
    "geolocation",
    "notifications",
    "midi",
    "midiSysex",
    "idle-detection",
    "speaker-selection",
    "window-management",
    "storage-access",
    "top-level-storage-access",
    "keyboardLock",
    "fileSystem",
];

/// One engine deferral waiting on a permission prompt.
#[derive(Clone, Debug)]
pub(super) struct PendingPermissionEntry {
    /// Engine guest key (equals `tab_id.as_str()`).
    pub key: String,
    pub engine_request_id: u64,
    pub tab_id: TabId,
    pub request: PermissionRequest,
}

/// A pending permission prompt emitted to the renderer (`onEmbeddedBrowserPermissionPrompt`).
///
/// Concurrent requests from the same tab, origin and contract permission share one prompt (one
/// `requestId`) while keeping one engine deferral entry per request so every deferral is answered.
#[derive(Clone, Debug)]
pub(super) struct PendingPermissionPrompt {
    pub request_id: String,
    pub tab_id: TabId,
    pub origin: String,
    pub permission: &'static str,
    pub media_types: Vec<&'static str>,
    pub web_contents_id: Option<i64>,
    pub deadline_ms: u64,
    pub entries: Vec<PendingPermissionEntry>,
}

/// Deferred engine decision (always executed outside the manager lock).
pub(super) struct PermissionResolveJob {
    pub session: SharedSession,
    pub key: String,
    pub engine_request_id: u64,
    pub allow: bool,
}

/// Whether `permission` is a site-permission capability exposed by the settings page.
pub(super) fn is_site_permission_capability(permission: &str) -> bool {
    SITE_PERMISSION_CAPABILITIES.contains(&permission)
}

/// Canonical `scheme://host[:port]` origin for a `PermissionRequested` URI. Only credential-free
/// `http:`/`https:` URLs produce an origin; `file:`, `witcode-html:`, `about:` and malformed values
/// return `None` (the caller denies fail-closed).
pub(super) fn canonical_origin_from_uri(uri: &str) -> Option<String> {
    let trimmed = uri.trim();
    if trimmed.is_empty() || trimmed.chars().any(char::is_control) {
        return None;
    }
    destination_origin(trimmed)
}

/// Permission scope partition for an owner scope's `remoteSessionId`.
pub(super) fn permission_scope_for_owner(remote_session_id: Option<&str>) -> PermissionScope {
    match remote_session_id.map(str::trim) {
        None => PermissionScope::Profile,
        Some("") => PermissionScope::VisitOnly,
        Some(sid) => PermissionScope::Session(sid.to_owned()),
    }
}

/// Maps a renderer resolution action to the pure-logic [`PermissionDecision`].
pub(super) fn decision_for_prompt_action(action: &PermissionPromptAction) -> PermissionDecision {
    match action {
        PermissionPromptAction::AllowAlways => PermissionDecision::AllowAlways,
        PermissionPromptAction::AllowSession => PermissionDecision::AllowSession,
        PermissionPromptAction::BlockAlways => PermissionDecision::BlockAlways,
        PermissionPromptAction::Dismiss => PermissionDecision::Dismiss,
        PermissionPromptAction::Cancel => PermissionDecision::Cancel,
        // Screen-share / device prompts are never produced by this engine; resolving one against
        // a permission prompt fails closed (cancel without recording anything).
        PermissionPromptAction::ShareScreen { .. }
        | PermissionPromptAction::SelectDevice { .. } => PermissionDecision::Cancel,
    }
}

/// Contract wire name of a resolution action (logs only).
pub(super) fn prompt_action_name(action: &PermissionPromptAction) -> &'static str {
    match action {
        PermissionPromptAction::AllowAlways => "allow-always",
        PermissionPromptAction::AllowSession => "allow-session",
        PermissionPromptAction::BlockAlways => "block-always",
        PermissionPromptAction::Dismiss => "dismiss",
        PermissionPromptAction::Cancel => "cancel",
        PermissionPromptAction::ShareScreen { .. } => "share-screen",
        PermissionPromptAction::SelectDevice { .. } => "select-device",
    }
}

/// `onEmbeddedBrowserPermissionPrompt` payload (`kind: "permission"` contract variant).
/// `mediaTypes` is omitted unless the request carries a media type hint; `guestWebContentsId`
/// is omitted when unknown (contract allows both as optional fields).
pub(super) fn permission_prompt_payload(
    request_id: &str,
    origin: &str,
    permission: &'static str,
    media_types: &[&'static str],
    web_contents_id: Option<i64>,
) -> Value {
    let mut payload = serde_json::Map::new();
    payload.insert("requestId".to_owned(), json!(request_id));
    payload.insert("kind".to_owned(), json!("permission"));
    payload.insert("origin".to_owned(), json!(origin));
    payload.insert("permission".to_owned(), json!(permission));
    if !media_types.is_empty() {
        payload.insert("mediaTypes".to_owned(), json!(media_types));
    }
    if let Some(web_contents_id) = web_contents_id {
        payload.insert("guestWebContentsId".to_owned(), json!(web_contents_id));
    }
    Value::Object(payload)
}
