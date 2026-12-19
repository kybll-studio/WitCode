//! Logical browser tab types, owner scope and contract-facing shell payloads.

use std::fmt;
use std::str::FromStr;

use serde::{Deserialize, Deserializer, Serialize, Serializer};

use crate::residency::ResidencyState;

/// Draft human tabs carry the literal `unscoped` owner session until promoted
/// (`platform.ts` `BROWSER_VIEW_DRAFT_SESSION_ID`).
pub const DRAFT_SESSION_ID: &str = "unscoped";
/// Human tabs default to `unclaimed-iab` (`useAppPanels.ts:178-180`).
pub const BROWSER_ID_UNCLAIMED: &str = "unclaimed-iab";
/// Legacy agent tabs use `legacy-iab`.
pub const BROWSER_ID_LEGACY: &str = "legacy-iab";
/// Agent tabs use `iab:<uuid>`.
pub const BROWSER_ID_AGENT_PREFIX: &str = "iab:";

pub const BROWSER_VIEWPORT_MIN_WIDTH: u32 = 320;
pub const BROWSER_VIEWPORT_MAX_WIDTH: u32 = 3840;
pub const BROWSER_VIEWPORT_MIN_HEIGHT: u32 = 320;
pub const BROWSER_VIEWPORT_MAX_HEIGHT: u32 = 2160;

pub const MAX_TITLE_CHARS: usize = 512;
pub const MAX_FAVICON_URL_CHARS: usize = 4096;

#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum TabIdError {
    #[error("tab id must not be empty or contain control characters")]
    Invalid,
}

/// Opaque logical tab identifier (also the renderer `<webview>` attach key).
#[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct TabId(String);

impl TabId {
    pub fn new(raw: impl Into<String>) -> Option<Self> {
        let raw = raw.into();
        if raw.is_empty() || raw.len() > 256 || raw.chars().any(char::is_control) {
            return None;
        }
        Some(Self(raw))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for TabId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl FromStr for TabId {
    type Err = TabIdError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::new(s).ok_or(TabIdError::Invalid)
    }
}

impl Serialize for TabId {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&self.0)
    }
}

impl<'de> Deserialize<'de> for TabId {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let raw = String::deserialize(deserializer)?;
        Self::new(raw).ok_or_else(|| serde::de::Error::custom("invalid tab id"))
    }
}

/// Who created the tab.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum TabOrigin {
    Agent,
    User,
}

impl TabOrigin {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Agent => "agent",
            Self::User => "user",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum OwnerScopeError {
    #[error("window label must not be empty or contain control characters")]
    InvalidWindowLabel,
    #[error("workspace key must not be empty or contain control characters")]
    InvalidWorkspaceKey,
    #[error("session id must not be empty or contain control characters")]
    InvalidSessionId,
    #[error("remote session id must not contain control characters")]
    InvalidRemoteSessionId,
}

/// Trusted ownership scope of a logical browser tab. `window_label` is bound by main from the
/// trusted IPC sender, never from renderer payloads.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct OwnerScope {
    pub window_label: String,
    pub workspace_key: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub remote_session_id: Option<String>,
    pub session_id: String,
}

impl OwnerScope {
    pub fn new(
        window_label: impl Into<String>,
        workspace_key: impl Into<String>,
        remote_session_id: Option<String>,
        session_id: impl Into<String>,
    ) -> Result<Self, OwnerScopeError> {
        let scope = Self {
            window_label: window_label.into(),
            workspace_key: workspace_key.into(),
            remote_session_id: normalize_remote_session_id(remote_session_id),
            session_id: session_id.into(),
        };
        scope.validate()?;
        Ok(scope)
    }

    pub fn validate(&self) -> Result<(), OwnerScopeError> {
        if self.window_label.is_empty() || has_control(&self.window_label) {
            return Err(OwnerScopeError::InvalidWindowLabel);
        }
        if self.workspace_key.is_empty() || has_control(&self.workspace_key) {
            return Err(OwnerScopeError::InvalidWorkspaceKey);
        }
        if self.session_id.is_empty() || has_control(&self.session_id) {
            return Err(OwnerScopeError::InvalidSessionId);
        }
        if let Some(remote) = &self.remote_session_id {
            if remote.is_empty() || has_control(remote) {
                return Err(OwnerScopeError::InvalidRemoteSessionId);
            }
        }
        Ok(())
    }

    pub fn is_draft(&self) -> bool {
        self.session_id == DRAFT_SESSION_ID
    }

    pub fn workspace_matches(&self, workspace_key: &str, remote_session_id: Option<&str>) -> bool {
        self.workspace_key == workspace_key
            && self.remote_session_id.as_deref() == normalize_remote_session_ref(remote_session_id)
    }

    pub fn session_matches(&self, session_id: &str) -> bool {
        self.session_id == session_id
    }
}

/// Normalizes an optional remote session id: empty strings become `None`.
pub fn normalize_remote_session_id(raw: Option<String>) -> Option<String> {
    raw.filter(|s| !s.is_empty())
}

fn normalize_remote_session_ref(raw: Option<&str>) -> Option<&str> {
    raw.filter(|s| !s.is_empty())
}

fn has_control(s: &str) -> bool {
    s.chars().any(|c| c.is_control() || is_bidi_control(c))
}

/// Whether a browser id matches the documented families: `unclaimed-iab`, `legacy-iab` or
/// `iab:<suffix>`.
pub fn is_valid_browser_id(id: &str) -> bool {
    if id == BROWSER_ID_UNCLAIMED || id == BROWSER_ID_LEGACY {
        return true;
    }
    match id.strip_prefix(BROWSER_ID_AGENT_PREFIX) {
        Some(suffix) => {
            !suffix.is_empty()
                && suffix.len() <= 128
                && suffix
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
        }
        None => false,
    }
}

/// Default browser id for a tab created without an explicit id.
pub fn default_browser_id(origin: TabOrigin, agent_sequence: u64) -> String {
    match origin {
        TabOrigin::User => BROWSER_ID_UNCLAIMED.to_owned(),
        TabOrigin::Agent => format!("{BROWSER_ID_AGENT_PREFIX}{agent_sequence}"),
    }
}

#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum ViewportError {
    #[error("viewport dimensions are out of bounds")]
    OutOfBounds,
}

/// Free-size viewport reported by the renderer (`BrowserViewportSize`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ViewportSize {
    pub width: u32,
    pub height: u32,
}

impl ViewportSize {
    pub fn new(width: u32, height: u32) -> Result<Self, ViewportError> {
        let size = Self { width, height };
        size.validate()?;
        Ok(size)
    }

    pub fn validate(&self) -> Result<(), ViewportError> {
        if (BROWSER_VIEWPORT_MIN_WIDTH..=BROWSER_VIEWPORT_MAX_WIDTH).contains(&self.width)
            && (BROWSER_VIEWPORT_MIN_HEIGHT..=BROWSER_VIEWPORT_MAX_HEIGHT).contains(&self.height)
        {
            Ok(())
        } else {
            Err(ViewportError::OutOfBounds)
        }
    }
}

/// A bound guest webview/CDP endpoint for a tab.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GuestBinding {
    pub web_contents_id: i64,
    pub guest_generation: u64,
    pub active: bool,
}

/// In-memory logical browser tab owned by [`crate::host::BrowserHost`].
#[derive(Clone, Debug)]
pub struct BrowserTab {
    pub id: TabId,
    pub owner: OwnerScope,
    pub browser_id: String,
    pub browser_generation: u64,
    pub origin: TabOrigin,
    pub restore_url: Option<String>,
    pub title: Option<String>,
    pub favicon_url: Option<String>,
    pub opened_at: u64,
    pub last_selected_at: Option<u64>,
    pub residency: ResidencyState,
    pub guest: Option<GuestBinding>,
    pub viewport: Option<ViewportSize>,
    pub selected: bool,
    pub visible: bool,
    pub current_task: bool,
    pub loading: bool,
    pub destroyed: bool,
    /// In-memory only: whether the first successful guest attach of an agent-owned tab already
    /// produced an `onBrowserViewReady` notification candidate. Never persisted (`to_shell`
    /// excludes it) and reset when a shell is restored from storage.
    pub ready_notified: bool,
}

impl BrowserTab {
    pub fn generation(&self) -> u64 {
        self.residency.generation()
    }

    /// Contract payload for `browserViewRestoreTabs` (`BrowserViewRestoredTabShell`).
    pub fn to_shell(&self) -> RestoredTabShell {
        RestoredTabShell {
            tab_id: self.id.clone(),
            workspace_key: self.owner.workspace_key.clone(),
            remote_session_id: self.owner.remote_session_id.clone(),
            session_id: self.owner.session_id.clone(),
            browser_id: self.browser_id.clone(),
            browser_generation: self.browser_generation,
            origin: self.origin,
            restore_url: self.restore_url.clone(),
            title: self.title.clone(),
            favicon_url: self.favicon_url.clone(),
            opened_at: self.opened_at,
            last_selected_at: self.last_selected_at,
        }
    }
}

/// `BrowserViewRestoredTabShell` payload returned by `browserViewRestoreTabs`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RestoredTabShell {
    pub tab_id: TabId,
    pub workspace_key: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub remote_session_id: Option<String>,
    pub session_id: String,
    pub browser_id: String,
    pub browser_generation: u64,
    pub origin: TabOrigin,
    pub restore_url: Option<String>,
    pub title: Option<String>,
    pub favicon_url: Option<String>,
    pub opened_at: u64,
    pub last_selected_at: Option<u64>,
}

/// Strips control/bidi characters and bounds a tab title.
pub fn sanitize_title(raw: &str) -> String {
    let cleaned: String = raw
        .chars()
        .filter(|&c| !c.is_control() && !is_bidi_control(c))
        .take(MAX_TITLE_CHARS)
        .collect();
    cleaned.trim().to_owned()
}

/// Validates and bounds a favicon URL. Only web URLs and `data:image/...` URLs are kept.
pub fn sanitize_favicon_url(raw: &str) -> Option<String> {
    let cleaned: String = raw
        .trim()
        .chars()
        .filter(|&c| !c.is_control() && !is_bidi_control(c))
        .take(MAX_FAVICON_URL_CHARS)
        .collect();
    if cleaned.is_empty() || cleaned.len() > MAX_FAVICON_URL_CHARS {
        return None;
    }
    let lower = cleaned.to_ascii_lowercase();
    if lower.starts_with("https://")
        || lower.starts_with("http://")
        || lower.starts_with("data:image/")
    {
        Some(cleaned)
    } else {
        None
    }
}

pub fn is_bidi_control(c: char) -> bool {
    matches!(
        c,
        '\u{061C}'
            | '\u{200E}'
            | '\u{200F}'
            | '\u{202A}'..='\u{202E}'
            | '\u{2066}'..='\u{2069}'
            | '\u{FEFF}'
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tab_id_validation_and_serde() {
        let id = TabId::new("tab-1").unwrap();
        assert_eq!(id.as_str(), "tab-1");
        assert_eq!(serde_json::to_string(&id).unwrap(), "\"tab-1\"");
        let decoded: TabId = serde_json::from_str("\"tab-1\"").unwrap();
        assert_eq!(decoded, id);
        assert!(serde_json::from_str::<TabId>("\"\"").is_err());
        assert!(TabId::new("a\nb").is_none());
        assert!("tab-2".parse::<TabId>().is_ok());
    }

    #[test]
    fn owner_scope_validation() {
        let scope = OwnerScope::new("main", "ws-1", Some(String::new()), "s1").unwrap();
        assert_eq!(scope.remote_session_id, None);
        assert!(scope.workspace_matches("ws-1", None));
        assert!(scope.workspace_matches("ws-1", Some("")));
        assert!(!scope.workspace_matches("ws-2", None));
        assert!(scope.session_matches("s1"));
        assert!(!scope.session_matches("s2"));
        assert!(!scope.is_draft());
        assert!(OwnerScope::new("main", "ws-1", None, DRAFT_SESSION_ID)
            .unwrap()
            .is_draft());
        assert_eq!(
            OwnerScope::new("", "ws", None, "s").unwrap_err(),
            OwnerScopeError::InvalidWindowLabel
        );
        assert_eq!(
            OwnerScope::new("main", "", None, "s").unwrap_err(),
            OwnerScopeError::InvalidWorkspaceKey
        );
        assert_eq!(
            OwnerScope::new("main", "ws", None, "").unwrap_err(),
            OwnerScopeError::InvalidSessionId
        );
        assert_eq!(
            OwnerScope::new("main", "ws", Some("r\n".to_owned()), "s").unwrap_err(),
            OwnerScopeError::InvalidRemoteSessionId
        );
    }

    #[test]
    fn owner_scope_serde_matches_camel_case() {
        let scope = OwnerScope::new("main", "ws-1", Some("remote-1".into()), "s1").unwrap();
        let value = serde_json::to_value(&scope).unwrap();
        assert_eq!(value["windowLabel"], "main");
        assert_eq!(value["workspaceKey"], "ws-1");
        assert_eq!(value["remoteSessionId"], "remote-1");
        assert_eq!(value["sessionId"], "s1");
        let roundtrip: OwnerScope = serde_json::from_value(value).unwrap();
        assert_eq!(roundtrip, scope);
    }

    #[test]
    fn browser_ids() {
        assert!(is_valid_browser_id(BROWSER_ID_UNCLAIMED));
        assert!(is_valid_browser_id(BROWSER_ID_LEGACY));
        assert!(is_valid_browser_id("iab:1234-abc"));
        assert!(!is_valid_browser_id("iab:"));
        assert!(!is_valid_browser_id("iab:has space"));
        assert!(!is_valid_browser_id("other"));
        assert_eq!(default_browser_id(TabOrigin::User, 7), BROWSER_ID_UNCLAIMED);
        assert_eq!(default_browser_id(TabOrigin::Agent, 7), "iab:7");
        assert_eq!(
            serde_json::to_string(&TabOrigin::Agent).unwrap(),
            "\"agent\""
        );
        assert_eq!(serde_json::to_string(&TabOrigin::User).unwrap(), "\"user\"");
    }

    #[test]
    fn viewport_bounds() {
        assert!(ViewportSize::new(320, 320).is_ok());
        assert!(ViewportSize::new(3840, 2160).is_ok());
        assert_eq!(
            ViewportSize::new(319, 320).unwrap_err(),
            ViewportError::OutOfBounds
        );
        assert_eq!(
            ViewportSize::new(3841, 2160).unwrap_err(),
            ViewportError::OutOfBounds
        );
        assert!(ViewportSize::new(0, 0).is_err());
        assert!(ViewportSize::new(1280, 2161).is_err());
    }

    #[test]
    fn title_and_favicon_sanitize() {
        assert_eq!(sanitize_title("  Hello\u{202E} World\n"), "Hello World");
        assert_eq!(sanitize_title(&"a".repeat(1000)).len(), MAX_TITLE_CHARS);
        assert_eq!(
            sanitize_favicon_url("https://example.com/favicon.ico"),
            Some("https://example.com/favicon.ico".into())
        );
        assert_eq!(
            sanitize_favicon_url("data:image/png;base64,AAAA"),
            Some("data:image/png;base64,AAAA".into())
        );
        assert_eq!(sanitize_favicon_url("javascript:alert(1)"), None);
        assert_eq!(sanitize_favicon_url("file:///C:/secret.ico"), None);
        assert_eq!(sanitize_favicon_url("   "), None);
    }

    #[test]
    fn restored_shell_serde_shape() {
        let shell = RestoredTabShell {
            tab_id: TabId::new("tab-1").unwrap(),
            workspace_key: "ws".into(),
            remote_session_id: None,
            session_id: "s1".into(),
            browser_id: BROWSER_ID_UNCLAIMED.into(),
            browser_generation: 0,
            origin: TabOrigin::User,
            restore_url: Some("https://example.com/".into()),
            title: Some("Example".into()),
            favicon_url: None,
            opened_at: 10,
            last_selected_at: Some(20),
        };
        let v = serde_json::to_value(&shell).unwrap();
        assert_eq!(v["tabId"], "tab-1");
        assert_eq!(v["workspaceKey"], "ws");
        assert!(v.get("remoteSessionId").is_none());
        assert_eq!(v["sessionId"], "s1");
        assert_eq!(v["browserId"], BROWSER_ID_UNCLAIMED);
        assert_eq!(v["browserGeneration"], 0);
        assert_eq!(v["origin"], "user");
        assert_eq!(v["restoreUrl"], "https://example.com/");
        assert_eq!(v["title"], "Example");
        assert!(v["faviconUrl"].is_null());
        assert_eq!(v["openedAt"], 10);
        assert_eq!(v["lastSelectedAt"], 20);
    }
}
