//! Logical browser host: tabs, owner-scope enforcement, guest attach/detach, navigation
//! policy, residency transitions/effects, draft promotion and cross-restart shell restoration.
//!
//! This crate is pure Rust: the host never creates a COM/WebView2 object. Whenever the residency
//! state machine requests a guest destroy or timer operation it records a [`HostAction`] for the
//! platform bridge to execute; renderer-facing notifications are recorded as [`HostEvent`]s.

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::sync::Arc;

use serde::{Deserialize, Deserializer, Serialize, Serializer};
use thiserror::Error;

use crate::downloads::DownloadManager;
use crate::permissions::{PermissionError, PermissionStore};
use crate::persistence::{PersistedTab, SharedTabStore, TabStore, TabStoreError};
use crate::preview_grant::PreviewGrantSigner;
use crate::residency::{
    notice_channel, report_awake, step, NotifiedResidency, ResidencyChannel, ResidencyEffects,
    ResidencyEvent, ResidencyState,
};
use crate::tabs::{
    is_valid_browser_id, normalize_remote_session_id, sanitize_favicon_url, sanitize_title,
    BrowserTab, GuestBinding, OwnerScope, OwnerScopeError, RestoredTabShell, TabId, TabOrigin,
    ViewportError, ViewportSize, BROWSER_ID_AGENT_PREFIX, BROWSER_ID_UNCLAIMED, DRAFT_SESSION_ID,
};
use crate::url_policy::{NavigationVerdict, Refusal, UrlPolicy};

/// Contract rejection reasons for `browserViewAttachGuest` (`platform.ts:257-267`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum GuestAttachRejectReason {
    NotFound,
    Destroyed,
    NotWebview,
    Closed,
    WindowMismatch,
    WorkspaceMismatch,
    SessionMismatch,
    RemoteSessionMismatch,
    ResidencySuspended,
    ResidencyGenerationMismatch,
}

impl GuestAttachRejectReason {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::NotFound => "not-found",
            Self::Destroyed => "destroyed",
            Self::NotWebview => "not-webview",
            Self::Closed => "closed",
            Self::WindowMismatch => "window-mismatch",
            Self::WorkspaceMismatch => "workspace-mismatch",
            Self::SessionMismatch => "session-mismatch",
            Self::RemoteSessionMismatch => "remote-session-mismatch",
            Self::ResidencySuspended => "residency-suspended",
            Self::ResidencyGenerationMismatch => "residency-generation-mismatch",
        }
    }
}

/// Response payload of `browserViewAttachGuest` (`BrowserGuestAttachResult`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum GuestAttachResult {
    Ok {
        guest_generation: u64,
    },
    Rejected {
        reason: GuestAttachRejectReason,
        recovery_requested: bool,
    },
}

impl GuestAttachResult {
    pub fn ok(guest_generation: u64) -> Self {
        Self::Ok { guest_generation }
    }

    pub fn rejected(reason: GuestAttachRejectReason, recovery_requested: bool) -> Self {
        Self::Rejected {
            reason,
            recovery_requested,
        }
    }

    pub fn is_ok(&self) -> bool {
        matches!(self, Self::Ok { .. })
    }
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct GuestAttachOkWire {
    ok: bool,
    guest_generation: u64,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct GuestAttachRejectedWire {
    ok: bool,
    reason: GuestAttachRejectReason,
    recovery_requested: bool,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct GuestAttachWire {
    ok: bool,
    #[serde(default)]
    guest_generation: Option<u64>,
    #[serde(default)]
    reason: Option<GuestAttachRejectReason>,
    #[serde(default)]
    recovery_requested: Option<bool>,
}

impl Serialize for GuestAttachResult {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self {
            Self::Ok { guest_generation } => GuestAttachOkWire {
                ok: true,
                guest_generation: *guest_generation,
            }
            .serialize(serializer),
            Self::Rejected {
                reason,
                recovery_requested,
            } => GuestAttachRejectedWire {
                ok: false,
                reason: *reason,
                recovery_requested: *recovery_requested,
            }
            .serialize(serializer),
        }
    }
}

impl<'de> Deserialize<'de> for GuestAttachResult {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let wire = GuestAttachWire::deserialize(deserializer)?;
        if wire.ok {
            let guest_generation = wire
                .guest_generation
                .ok_or_else(|| serde::de::Error::missing_field("guestGeneration"))?;
            Ok(Self::Ok { guest_generation })
        } else {
            let reason = wire
                .reason
                .ok_or_else(|| serde::de::Error::missing_field("reason"))?;
            let recovery_requested = wire
                .recovery_requested
                .ok_or_else(|| serde::de::Error::missing_field("recoveryRequested"))?;
            Ok(Self::Rejected {
                reason,
                recovery_requested,
            })
        }
    }
}

/// Parameters of `browserViewAttachGuest`. `window_label` comes from the trusted IPC sender, never
/// from the renderer payload.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AttachGuestParams {
    pub key: String,
    pub web_contents_id: i64,
    pub active: bool,
    pub window_label: String,
    pub workspace_key: Option<String>,
    pub remote_session_id: Option<String>,
    pub session_id: Option<String>,
    pub residency_generation: Option<u64>,
}

/// Trusted renderer residency report (`browserViewReportResidency`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ResidencyReport {
    /// Trusted owner scope (window label bound by main, scope fields from the renderer report).
    pub owner: OwnerScope,
    pub tab_id: TabId,
    pub selected: bool,
    pub visible: bool,
    pub current_task: bool,
    pub loading: bool,
    pub restore_url: Option<String>,
    pub title: Option<String>,
    pub favicon_url: Option<String>,
}

/// Request for `browserViewRestoreTabs` (`BrowserViewRestoreTabsRequest` plus trusted window).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RestoreTabsRequest {
    pub window_label: String,
    pub workspace_key: String,
    pub remote_session_id: Option<String>,
    pub session_id: Option<String>,
}

/// `BrowserViewResidencyTransitionPayload` for `onBrowserViewSuspend` / `onBrowserViewRestore`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ResidencyTransitionPayload {
    pub tab_id: TabId,
    pub workspace_key: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub remote_session_id: Option<String>,
    pub session_id: String,
    pub browser_id: String,
    pub browser_generation: u64,
    pub generation: u64,
    pub residency: NotifiedResidency,
}

/// Why main closed a tab when notifying the renderer.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum CloseTabReason {
    RecoveryOrphan,
}

/// `BrowserViewCloseTabNotification` (`platform.ts:191-197`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CloseTabNotification {
    pub tab_id: TabId,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workspace_key: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub remote_session_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<CloseTabReason>,
}

/// `onBrowserViewReady` payload (`platform.ts:1199-1208`): once the first controlled view (guest)
/// of an agent-created tab is attached. `remoteSessionId` is omitted when absent.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BrowserViewReadyPayload {
    pub workspace_key: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub remote_session_id: Option<String>,
    pub session_id: String,
    pub tab_id: TabId,
    pub browser_id: String,
    pub browser_generation: u64,
    /// Whether the renderer should reveal the side pane for this ready tab. Defaults to true for
    /// legacy callers; agent `open` passes the model-visible `activate` flag through.
    #[serde(
        default = "default_browser_view_ready_activate",
        skip_serializing_if = "is_true"
    )]
    pub activate: bool,
    /// Initial page state from the host: agent tabs have a placeholder renderer that never emits
    /// native navigation events, so the renderer seeds its address bar from this payload.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub loading: Option<bool>,
}

fn safe_ready_url(raw: Option<&str>) -> Option<String> {
    let trimmed = raw?.trim();
    if trimmed.is_empty() || trimmed.chars().any(char::is_control) {
        return None;
    }
    if trimmed.eq_ignore_ascii_case("about:blank") {
        return Some("about:blank".to_owned());
    }
    let lower = trimmed.to_ascii_lowercase();
    if lower.starts_with("http://") || lower.starts_with("https://") {
        Some(trimmed.to_owned())
    } else {
        None
    }
}

fn clean_ready_title(raw: Option<&str>) -> Option<String> {
    raw.map(|value| {
        value
            .chars()
            .filter(|ch| !ch.is_control())
            .take(256)
            .collect::<String>()
    })
    .filter(|value| !value.is_empty())
}

fn default_browser_view_ready_activate() -> bool {
    true
}

fn is_true(value: &bool) -> bool {
    *value
}

impl BrowserViewReadyPayload {
    /// Maps a tab to its `onBrowserViewReady` payload (owner scope, tab id, browser identity).
    pub fn from_tab(tab: &BrowserTab) -> Self {
        Self {
            workspace_key: tab.owner.workspace_key.clone(),
            remote_session_id: tab.owner.remote_session_id.clone(),
            session_id: tab.owner.session_id.clone(),
            tab_id: tab.id.clone(),
            browser_id: tab.browser_id.clone(),
            browser_generation: tab.browser_generation,
            activate: true,
            url: safe_ready_url(tab.restore_url.as_deref()),
            title: clean_ready_title(tab.title.as_deref()),
            loading: Some(tab.loading),
        }
    }

    /// Overrides the renderer activation policy (used by the agent port for `activate=false`).
    pub fn with_activate(mut self, activate: bool) -> Self {
        self.activate = activate;
        self
    }
}

/// Pure predicate for the `onBrowserViewReady` trigger: only the first successful guest attach of
/// an agent-created tab notifies. Human tabs (including auto-adopted ones) and later re-attaches
/// never do.
pub fn should_notify_browser_view_ready(tab: &BrowserTab) -> bool {
    tab.origin == TabOrigin::Agent && !tab.ready_notified
}

/// Pure candidate builder for `onBrowserViewReady`: returns the payload when `tab` is due a
/// first-attach ready notification without mutating it. Callers mark
/// [`BrowserTab::ready_notified`] once the candidate is recorded or emitted.
pub fn browser_view_ready_candidate(tab: &BrowserTab) -> Option<BrowserViewReadyPayload> {
    should_notify_browser_view_ready(tab).then(|| BrowserViewReadyPayload::from_tab(tab))
}

/// Whether the tab currently has a back/forward history entry, derived from the logical
/// navigation history tracked by [`BrowserHost`] for agent/renderer navigations.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BrowserViewHistory {
    #[serde(default)]
    pub can_go_back: bool,
    #[serde(default)]
    pub can_go_forward: bool,
}

/// Logical history transitions driven by explicit navigation/history commands.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BrowserHistoryStep {
    Back,
    Forward,
    Reload,
}

/// `onBrowserViewState` payload (M-7 live state sync): authoritative page state pushed after
/// `onBrowserViewReady`, after navigation/history/reload completion and after page metadata
/// refresh. Carries the frozen owner scope + tab identity so the renderer can route strictly by
/// workspace/session/tab without cross-writing another tab.
///
/// `activate` mirrors the originating command's activation policy (agent `open`/`navigate`
/// `activate` flag); it is `false` for metadata/history refreshes, and `false` never steals focus.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BrowserViewStatePayload {
    pub workspace_key: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub remote_session_id: Option<String>,
    pub session_id: String,
    pub tab_id: TabId,
    pub browser_id: String,
    pub browser_generation: u64,
    pub activate: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    pub loading: bool,
    pub can_go_back: bool,
    pub can_go_forward: bool,
}

const MAX_VIEW_STATE_URL_CHARS: usize = 2048;

/// Sanitizes a URL for the renderer-facing live view state event. Only `about:blank` and
/// `http(s)://` URLs are exposed; userinfo (`user[:password]@`) is stripped so credentials never
/// leak into the UI event payload. Control characters or any other scheme yield `None`.
pub fn sanitize_view_state_url(raw: Option<&str>) -> Option<String> {
    let trimmed = raw?.trim();
    if trimmed.is_empty() || trimmed.chars().any(char::is_control) {
        return None;
    }
    if trimmed.eq_ignore_ascii_case("about:blank") {
        return Some("about:blank".to_owned());
    }
    let lower = trimmed.to_ascii_lowercase();
    let scheme = if lower.starts_with("https://") {
        "https://"
    } else if lower.starts_with("http://") {
        "http://"
    } else {
        return None;
    };
    let rest = &trimmed[scheme.len()..];
    let authority_end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    let authority = &rest[..authority_end];
    let tail = &rest[authority_end..];
    let host_authority = match authority.rfind('@') {
        Some(index) => &authority[index + 1..],
        None => authority,
    };
    if host_authority.is_empty() {
        return None;
    }
    Some(
        format!("{scheme}{host_authority}{tail}")
            .chars()
            .take(MAX_VIEW_STATE_URL_CHARS)
            .collect(),
    )
}

/// Sanitizes a page title for `onBrowserViewState`: strips control characters and bounds length.
pub fn sanitize_view_state_title(raw: Option<&str>) -> Option<String> {
    clean_ready_title(raw)
}

impl BrowserViewStatePayload {
    /// Builds the authoritative view state for `tab` with the tracked history flags.
    pub fn from_tab(tab: &BrowserTab, activate: bool, history: BrowserViewHistory) -> Self {
        Self {
            workspace_key: tab.owner.workspace_key.clone(),
            remote_session_id: tab.owner.remote_session_id.clone(),
            session_id: tab.owner.session_id.clone(),
            tab_id: tab.id.clone(),
            browser_id: tab.browser_id.clone(),
            browser_generation: tab.browser_generation,
            activate,
            url: sanitize_view_state_url(tab.restore_url.as_deref()),
            title: clean_ready_title(tab.title.as_deref()),
            loading: tab.loading,
            can_go_back: history.can_go_back,
            can_go_forward: history.can_go_forward,
        }
    }

    /// Overrides the activation policy (e.g. `activate=false` from agent commands).
    pub fn with_activate(mut self, activate: bool) -> Self {
        self.activate = activate;
        self
    }
}

/// Internal logical history cursor for one tab (entries count + current index).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct ViewHistoryCursor {
    entries: u32,
    index: u32,
}

impl ViewHistoryCursor {
    fn history(self) -> BrowserViewHistory {
        BrowserViewHistory {
            can_go_back: self.entries > 0 && self.index > 0,
            can_go_forward: self.entries > 0 && self.index.saturating_add(1) < self.entries,
        }
    }
}

/// Renderer-facing notification queued by the host.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum HostEvent {
    BrowserViewSuspend(ResidencyTransitionPayload),
    BrowserViewRestore(ResidencyTransitionPayload),
    BrowserViewCloseTab(CloseTabNotification),
}

/// Platform-side action requested by residency effects (destroy/hide a sub-webview, timers).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum HostAction {
    DestroyGuest {
        tab_id: TabId,
        web_contents_id: Option<i64>,
    },
    AwaitSuspendReady {
        tab_id: TabId,
        generation: u64,
    },
    AwaitAttach {
        tab_id: TabId,
        generation: u64,
    },
    CancelRestoreTimer {
        tab_id: TabId,
    },
}

/// Request used to create a logical browser tab.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NewTab {
    pub id: Option<TabId>,
    pub owner: OwnerScope,
    pub origin: TabOrigin,
    pub browser_id: Option<String>,
    pub browser_generation: u64,
    pub restore_url: Option<String>,
    pub title: Option<String>,
    pub favicon_url: Option<String>,
    pub opened_at: u64,
    pub last_selected_at: Option<u64>,
    pub selected: bool,
    pub visible: bool,
    pub current_task: bool,
}

impl NewTab {
    fn base(owner: OwnerScope, origin: TabOrigin) -> Self {
        Self {
            id: None,
            owner,
            origin,
            browser_id: None,
            browser_generation: 1,
            restore_url: None,
            title: None,
            favicon_url: None,
            opened_at: 0,
            last_selected_at: None,
            selected: true,
            visible: true,
            current_task: true,
        }
    }

    /// Human-created tab (`unclaimed-iab` browser id by default).
    pub fn user(owner: OwnerScope) -> Self {
        Self::base(owner, TabOrigin::User)
    }

    /// Agent-created tab (`iab:<sequence>` browser id by default).
    pub fn agent(owner: OwnerScope) -> Self {
        Self::base(owner, TabOrigin::Agent)
    }

    pub fn with_id(mut self, id: TabId) -> Self {
        self.id = Some(id);
        self
    }

    pub fn with_browser_id(mut self, browser_id: impl Into<String>) -> Self {
        self.browser_id = Some(browser_id.into());
        self
    }

    pub fn with_browser_generation(mut self, generation: u64) -> Self {
        self.browser_generation = generation;
        self
    }

    pub fn with_restore_url(mut self, url: impl Into<String>) -> Self {
        self.restore_url = Some(url.into());
        self
    }

    pub fn with_title(mut self, title: impl Into<String>) -> Self {
        self.title = Some(title.into());
        self
    }

    pub fn with_favicon_url(mut self, url: impl Into<String>) -> Self {
        self.favicon_url = Some(url.into());
        self
    }

    pub fn with_opened_at(mut self, at: u64) -> Self {
        self.opened_at = at;
        self
    }

    pub fn with_last_selected_at(mut self, at: u64) -> Self {
        self.last_selected_at = Some(at);
        self
    }

    pub fn with_selected(mut self, selected: bool) -> Self {
        self.selected = selected;
        self
    }

    pub fn with_visible(mut self, visible: bool) -> Self {
        self.visible = visible;
        self
    }

    pub fn with_current_task(mut self, current_task: bool) -> Self {
        self.current_task = current_task;
        self
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Error)]
pub enum HostError {
    #[error("invalid owner scope: {0}")]
    InvalidScope(#[from] OwnerScopeError),
    #[error("invalid request: {0}")]
    InvalidRequest(String),
    #[error("invalid browser id: {0}")]
    InvalidBrowserId(String),
    #[error("tab already exists: {0}")]
    TabAlreadyExists(String),
    #[error("tab not found: {0}")]
    TabNotFound(String),
    #[error("tab is closed: {0}")]
    TabClosed(String),
    #[error("tab is destroyed: {0}")]
    TabDestroyed(String),
    #[error("owner window mismatch for tab {tab_id}: expected {expected}, got {actual}")]
    WindowMismatch {
        tab_id: String,
        expected: String,
        actual: String,
    },
    #[error("owner workspace mismatch for tab {tab_id}: expected {expected}, got {actual:?}")]
    WorkspaceMismatch {
        tab_id: String,
        expected: String,
        actual: Option<String>,
    },
    #[error(
        "owner remote session mismatch for tab {tab_id}: expected {expected:?}, got {actual:?}"
    )]
    RemoteSessionMismatch {
        tab_id: String,
        expected: Option<String>,
        actual: Option<String>,
    },
    #[error("owner session mismatch for tab {tab_id}: expected {expected}, got {actual:?}")]
    SessionMismatch {
        tab_id: String,
        expected: String,
        actual: Option<String>,
    },
    #[error("tab {0} is suspended or suspend-pending; restore it before attaching")]
    ResidencySuspended(String),
    #[error("residency generation mismatch for tab {tab_id}: expected {expected}, got {actual:?}")]
    ResidencyGenerationMismatch {
        tab_id: String,
        expected: u64,
        actual: Option<u64>,
    },
    #[error("navigation refused for tab {tab_id}: {refusal:?}")]
    NavigationRefused { tab_id: String, refusal: Refusal },
    #[error("invalid viewport: {0}")]
    Viewport(#[from] ViewportError),
    #[error("permission store error: {0}")]
    Permission(#[from] PermissionError),
    #[error("tab store error: {0}")]
    Store(#[from] TabStoreError),
}

/// Pure-Rust logical browser host.
pub struct BrowserHost {
    tabs: BTreeMap<TabId, BrowserTab>,
    closed_tabs: BTreeSet<TabId>,
    next_tab_seq: u64,
    next_agent_browser_seq: u64,
    next_guest_generation: u64,
    events: VecDeque<HostEvent>,
    actions: VecDeque<HostAction>,
    /// `onBrowserViewReady` candidates produced by first agent-tab guest attaches. Kept in a
    /// dedicated queue so the platform bridge can emit them without adding a `HostEvent` variant.
    ready_notifications: VecDeque<BrowserViewReadyPayload>,
    /// Logical navigation history cursor per tab for `canGoBack`/`canGoForward` in live state
    /// events. In-memory only; cleared when a tab closes or is destroyed.
    view_history: BTreeMap<TabId, ViewHistoryCursor>,
    url_policy: UrlPolicy,
    permissions: PermissionStore,
    downloads: DownloadManager,
    tab_store: Option<SharedTabStore>,
}

impl std::fmt::Debug for BrowserHost {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("BrowserHost")
            .field("tabs", &self.tabs.keys().collect::<Vec<_>>())
            .field("closed_tabs", &self.closed_tabs.len())
            .field("has_tab_store", &self.tab_store.is_some())
            .field("ready_notifications", &self.ready_notifications.len())
            .finish_non_exhaustive()
    }
}

impl Default for BrowserHost {
    fn default() -> Self {
        Self::new()
    }
}

impl BrowserHost {
    pub fn new() -> Self {
        Self {
            tabs: BTreeMap::new(),
            closed_tabs: BTreeSet::new(),
            next_tab_seq: 0,
            next_agent_browser_seq: 0,
            next_guest_generation: 0,
            events: VecDeque::new(),
            actions: VecDeque::new(),
            ready_notifications: VecDeque::new(),
            view_history: BTreeMap::new(),
            url_policy: UrlPolicy::new(),
            permissions: PermissionStore::in_memory(),
            downloads: DownloadManager::new(),
            tab_store: None,
        }
    }

    pub fn with_url_policy(mut self, url_policy: UrlPolicy) -> Self {
        self.url_policy = url_policy;
        self
    }

    pub fn with_preview_signer(mut self, signer: PreviewGrantSigner) -> Self {
        self.url_policy.set_preview_signer(Some(signer));
        self
    }

    /// Replaces the site permission store (for example a JSON-backed `PermissionStore::open`
    /// store for the production host). Pure builder, additive to `BrowserHost::new()`.
    pub fn with_permissions(mut self, permissions: PermissionStore) -> Self {
        self.permissions = permissions;
        self
    }

    pub fn with_tab_store(mut self, store: SharedTabStore) -> Self {
        self.tab_store = Some(store);
        self
    }

    pub fn set_tab_store(&mut self, store: Option<SharedTabStore>) {
        self.tab_store = store;
    }

    pub fn tab_store(&self) -> Option<&SharedTabStore> {
        self.tab_store.as_ref()
    }

    pub fn url_policy(&self) -> &UrlPolicy {
        &self.url_policy
    }

    pub fn url_policy_mut(&mut self) -> &mut UrlPolicy {
        &mut self.url_policy
    }

    pub fn permissions(&self) -> &PermissionStore {
        &self.permissions
    }

    pub fn permissions_mut(&mut self) -> &mut PermissionStore {
        &mut self.permissions
    }

    pub fn downloads(&self) -> &DownloadManager {
        &self.downloads
    }

    pub fn downloads_mut(&mut self) -> &mut DownloadManager {
        &mut self.downloads
    }

    pub fn tab(&self, id: &TabId) -> Option<&BrowserTab> {
        self.tabs.get(id)
    }

    pub fn tabs(&self) -> impl Iterator<Item = &BrowserTab> {
        self.tabs.values()
    }

    pub fn tab_count(&self) -> usize {
        self.tabs.len()
    }

    pub fn is_closed(&self, id: &TabId) -> bool {
        self.closed_tabs.contains(id)
    }

    /// Clone of current tabs (deterministic order by tab id).
    pub fn tabs_snapshot(&self) -> Vec<BrowserTab> {
        self.tabs.values().cloned().collect()
    }

    /// Returns the tab whose guest reported `active = true` (agent "current visible page").
    pub fn active_guest_tab(&self) -> Option<&BrowserTab> {
        self.tabs
            .values()
            .find(|tab| tab.guest.as_ref().is_some_and(|guest| guest.active))
    }

    pub fn event_count(&self) -> usize {
        self.events.len()
    }

    pub fn action_count(&self) -> usize {
        self.actions.len()
    }

    pub fn peek_events(&self) -> &VecDeque<HostEvent> {
        &self.events
    }

    pub fn peek_actions(&self) -> &VecDeque<HostAction> {
        &self.actions
    }

    pub fn drain_events(&mut self) -> Vec<HostEvent> {
        self.events.drain(..).collect()
    }

    pub fn drain_actions(&mut self) -> Vec<HostAction> {
        self.actions.drain(..).collect()
    }

    pub fn ready_notification_count(&self) -> usize {
        self.ready_notifications.len()
    }

    pub fn peek_ready_notifications(&self) -> &VecDeque<BrowserViewReadyPayload> {
        &self.ready_notifications
    }

    /// Drains pending `onBrowserViewReady` candidates in attach order. Candidates whose tab no
    /// longer exists or was closed/destroyed are dropped defensively; the close and destroy paths
    /// already evict their candidates through [`Self::discard_ready_notifications_for`].
    pub fn drain_ready_notifications(&mut self) -> Vec<BrowserViewReadyPayload> {
        let tabs = &self.tabs;
        let closed_tabs = &self.closed_tabs;
        self.ready_notifications
            .drain(..)
            .filter(|payload| {
                !closed_tabs.contains(&payload.tab_id)
                    && tabs.get(&payload.tab_id).is_some_and(|tab| !tab.destroyed)
            })
            .collect()
    }

    /// Drops queued `onBrowserViewReady` candidates for `tab_id` and returns how many were
    /// removed. Used when a tab is closed, destroyed or its attach is rolled back before the
    /// candidate is emitted.
    pub fn discard_ready_notifications_for(&mut self, tab_id: &TabId) -> usize {
        let before = self.ready_notifications.len();
        self.ready_notifications
            .retain(|payload| payload.tab_id != *tab_id);
        before - self.ready_notifications.len()
    }

    /// Current logical back/forward availability for `tab_id` (false/false when untracked).
    pub fn view_history(&self, tab_id: &TabId) -> BrowserViewHistory {
        self.view_history
            .get(tab_id)
            .copied()
            .map(ViewHistoryCursor::history)
            .unwrap_or_default()
    }

    /// Builds the authoritative `onBrowserViewState` payload for a live, non-destroyed tab.
    pub fn view_state_payload(
        &self,
        tab_id: &TabId,
        activate: bool,
    ) -> Option<BrowserViewStatePayload> {
        let tab = self.tabs.get(tab_id)?;
        if tab.destroyed {
            return None;
        }
        Some(BrowserViewStatePayload::from_tab(
            tab,
            activate,
            self.view_history(tab_id),
        ))
    }

    /// Records an explicit history command (`back`/`forward`/`reload`) that the engine accepted,
    /// advancing the logical cursor so subsequent view-state payloads reflect the new position.
    pub fn record_history_step(
        &mut self,
        tab_id: &TabId,
        step: BrowserHistoryStep,
    ) -> Result<BrowserViewHistory, HostError> {
        let tab = self.find_tab(tab_id)?;
        if tab.destroyed {
            return Err(HostError::TabDestroyed(tab_id.to_string()));
        }
        let state = self.view_history.entry(tab_id.clone()).or_default();
        match step {
            BrowserHistoryStep::Back => {
                if state.entries == 0 {
                    *state = ViewHistoryCursor {
                        entries: 2,
                        index: 0,
                    };
                } else if state.index > 0 {
                    state.index -= 1;
                } else {
                    *state = ViewHistoryCursor {
                        entries: state.entries.max(2),
                        index: 0,
                    };
                }
            }
            BrowserHistoryStep::Forward => {
                if state.entries == 0 {
                    *state = ViewHistoryCursor {
                        entries: 2,
                        index: 1,
                    };
                } else if state.index.saturating_add(1) < state.entries {
                    state.index = state.index.saturating_add(1);
                } else {
                    state.entries = state.index.saturating_add(2);
                    state.index = state.index.saturating_add(1);
                }
            }
            BrowserHistoryStep::Reload => {}
        }
        Ok(state.history())
    }

    /// Restores the back/forward flags (used when a navigation command fails after `load_url`
    /// already advanced the logical history).
    pub fn set_view_history(
        &mut self,
        tab_id: &TabId,
        history: BrowserViewHistory,
    ) -> Result<(), HostError> {
        let tab = self.find_tab(tab_id)?;
        if tab.destroyed {
            return Err(HostError::TabDestroyed(tab_id.to_string()));
        }
        let entries = 1u32
            .saturating_add(u32::from(history.can_go_back))
            .saturating_add(u32::from(history.can_go_forward));
        let index = u32::from(history.can_go_back);
        self.view_history
            .insert(tab_id.clone(), ViewHistoryCursor { entries, index });
        Ok(())
    }

    fn record_load_navigation(&mut self, tab_id: &TabId, same_url: bool) {
        let state = self.view_history.entry(tab_id.clone()).or_default();
        if state.entries == 0 {
            *state = ViewHistoryCursor {
                entries: 1,
                index: 0,
            };
        } else if !same_url {
            // A new navigation discards the forward stack and pushes a new entry.
            state.entries = state.index.saturating_add(2);
            state.index = state.index.saturating_add(1);
        }
    }

    fn missing_tab_error(&self, id: &TabId) -> HostError {
        if self.closed_tabs.contains(id) {
            HostError::TabClosed(id.to_string())
        } else {
            HostError::TabNotFound(id.to_string())
        }
    }

    fn find_tab(&self, id: &TabId) -> Result<&BrowserTab, HostError> {
        self.tabs.get(id).ok_or_else(|| self.missing_tab_error(id))
    }

    fn persist_tab(&self, tab: &BrowserTab) -> Result<(), HostError> {
        if let Some(store) = &self.tab_store {
            let persisted = PersistedTab::new(tab.owner.window_label.clone(), tab.to_shell());
            store.save(&persisted)?;
        }
        Ok(())
    }

    fn persist_tab_by_id(&self, id: &TabId) -> Result<(), HostError> {
        if let Some(tab) = self.tabs.get(id) {
            self.persist_tab(tab)?;
        }
        Ok(())
    }

    /// Creates a logical tab using the persisted URL policy check at `now_unix_secs = 0`. Prefer
    /// [`Self::create_tab_at`] when preview grant expiration must be checked against wall time.
    pub fn create_tab(&mut self, new: NewTab) -> Result<BrowserTab, HostError> {
        self.create_tab_at(new, 0)
    }

    /// Creates a logical tab, validates owner scope/browser id, sanitizes restore metadata and
    /// persists the shell when a store is configured.
    pub fn create_tab_at(
        &mut self,
        new: NewTab,
        now_unix_secs: u64,
    ) -> Result<BrowserTab, HostError> {
        new.owner.validate()?;
        let id = match &new.id {
            Some(id) => {
                if self.tabs.contains_key(id) {
                    return Err(HostError::TabAlreadyExists(id.to_string()));
                }
                if self.closed_tabs.contains(id) {
                    return Err(HostError::TabClosed(id.to_string()));
                }
                id.clone()
            }
            None => loop {
                self.next_tab_seq = self.next_tab_seq.saturating_add(1);
                let candidate = TabId::new(format!("tab-{}", self.next_tab_seq))
                    .expect("generated tab id is valid");
                if !self.tabs.contains_key(&candidate) && !self.closed_tabs.contains(&candidate) {
                    break candidate;
                }
            },
        };
        let browser_id = match new.browser_id {
            Some(browser_id) => {
                if !is_valid_browser_id(&browser_id) {
                    return Err(HostError::InvalidBrowserId(browser_id));
                }
                browser_id
            }
            None => match new.origin {
                TabOrigin::User => BROWSER_ID_UNCLAIMED.to_owned(),
                TabOrigin::Agent => {
                    self.next_agent_browser_seq = self.next_agent_browser_seq.saturating_add(1);
                    format!("{BROWSER_ID_AGENT_PREFIX}{}", self.next_agent_browser_seq)
                }
            },
        };
        let restore_url = new.restore_url.as_deref().and_then(|raw| {
            let trimmed = raw.trim();
            if trimmed.is_empty() {
                None
            } else {
                self.url_policy.sanitize_restore_url(trimmed, now_unix_secs)
            }
        });
        let title = new
            .title
            .as_deref()
            .map(sanitize_title)
            .filter(|title| !title.is_empty());
        let favicon_url = new.favicon_url.as_deref().and_then(sanitize_favicon_url);
        let awake = new.selected && new.visible && new.current_task;
        let residency = ResidencyState::live(awake, 0, new.opened_at);
        let tab = BrowserTab {
            id,
            owner: new.owner,
            browser_id,
            browser_generation: new.browser_generation,
            origin: new.origin,
            restore_url,
            title,
            favicon_url,
            opened_at: new.opened_at,
            last_selected_at: new.last_selected_at,
            residency,
            guest: None,
            viewport: None,
            selected: new.selected,
            visible: new.visible,
            current_task: new.current_task,
            loading: false,
            destroyed: false,
            ready_notified: false,
        };
        self.persist_tab(&tab)?;
        if tab.restore_url.is_some() {
            self.view_history.insert(
                tab.id.clone(),
                ViewHistoryCursor {
                    entries: 1,
                    index: 0,
                },
            );
        }
        self.tabs.insert(tab.id.clone(), tab.clone());
        Ok(tab)
    }

    /// Marks a tab destroyed (its guest/engine can no longer be bound). Idempotent.
    pub fn mark_tab_destroyed(&mut self, tab_id: &TabId) -> Result<(), HostError> {
        let tab = self.find_tab(tab_id)?;
        if tab.destroyed {
            return Ok(());
        }
        let mut tab = self.tabs.remove(tab_id).expect("found");
        tab.destroyed = true;
        tab.guest = None;
        tab.loading = false;
        self.tabs.insert(tab_id.clone(), tab);
        self.discard_ready_notifications_for(tab_id);
        self.view_history.remove(tab_id);
        Ok(())
    }

    /// Pure validation half of [`Self::attach_guest`]: checks the owner scope, current
    /// residency state and generation without mutating any tab state. The platform bridge runs
    /// this before the native guest is created so a rejected attach never touches the host, then
    /// commits with [`Self::attach_guest`] once creation succeeded.
    pub fn validate_attach_guest(
        &self,
        params: &AttachGuestParams,
    ) -> Result<(), GuestAttachResult> {
        let Some(key) = TabId::new(params.key.clone()) else {
            return Err(GuestAttachResult::rejected(
                GuestAttachRejectReason::NotFound,
                false,
            ));
        };
        let Some(tab) = self.tabs.get(&key) else {
            let reason = if self.closed_tabs.contains(&key) {
                GuestAttachRejectReason::Closed
            } else {
                GuestAttachRejectReason::NotFound
            };
            return Err(GuestAttachResult::rejected(reason, false));
        };
        if tab.destroyed {
            return Err(GuestAttachResult::rejected(
                GuestAttachRejectReason::Destroyed,
                false,
            ));
        }
        if tab.owner.window_label != params.window_label {
            return Err(GuestAttachResult::rejected(
                GuestAttachRejectReason::WindowMismatch,
                false,
            ));
        }
        if params.workspace_key.as_deref() != Some(tab.owner.workspace_key.as_str()) {
            return Err(GuestAttachResult::rejected(
                GuestAttachRejectReason::WorkspaceMismatch,
                false,
            ));
        }
        let param_remote = normalize_remote_session_id(params.remote_session_id.clone());
        if param_remote != tab.owner.remote_session_id {
            return Err(GuestAttachResult::rejected(
                GuestAttachRejectReason::RemoteSessionMismatch,
                false,
            ));
        }
        let param_session = params
            .session_id
            .as_deref()
            .map(str::trim)
            .filter(|session| !session.is_empty());
        match param_session {
            Some(session_id) => {
                if session_id != tab.owner.session_id {
                    return Err(GuestAttachResult::rejected(
                        GuestAttachRejectReason::SessionMismatch,
                        false,
                    ));
                }
            }
            None => {
                if tab.owner.session_id != DRAFT_SESSION_ID {
                    return Err(GuestAttachResult::rejected(
                        GuestAttachRejectReason::SessionMismatch,
                        false,
                    ));
                }
            }
        }
        if !tab.residency.allows_guest_attach() {
            return Err(GuestAttachResult::rejected(
                GuestAttachRejectReason::ResidencySuspended,
                true,
            ));
        }
        let current_generation = tab.residency.generation();
        match params.residency_generation {
            Some(requested) if requested != current_generation => {
                return Err(GuestAttachResult::rejected(
                    GuestAttachRejectReason::ResidencyGenerationMismatch,
                    true,
                ));
            }
            None if tab.residency.is_restoring() => {
                return Err(GuestAttachResult::rejected(
                    GuestAttachRejectReason::ResidencyGenerationMismatch,
                    true,
                ));
            }
            _ => {}
        }
        Ok(())
    }

    /// Handles `browserViewAttachGuest`: validates the owner scope, current residency state and
    /// generation, then binds the guest webContents id to the tab.
    pub fn attach_guest(&mut self, params: AttachGuestParams, now_ms: u64) -> GuestAttachResult {
        if let Err(rejected) = self.validate_attach_guest(&params) {
            return rejected;
        }
        let key = TabId::new(params.key.clone()).expect("validated");
        let tab = self.tabs.get(&key).expect("validated");
        let was_restoring = tab.residency.is_restoring();
        let mut tab = self.tabs.remove(&key).expect("checked");
        for (other_id, other) in self.tabs.iter_mut() {
            if other_id != &key
                && other
                    .guest
                    .as_ref()
                    .is_some_and(|guest| guest.web_contents_id == params.web_contents_id)
            {
                other.guest = None;
            }
        }
        if params.active {
            for other in self.tabs.values_mut() {
                if let Some(guest) = &mut other.guest {
                    guest.active = false;
                }
            }
        }
        self.next_guest_generation = self.next_guest_generation.saturating_add(1);
        let guest_generation = self.next_guest_generation;
        tab.guest = Some(GuestBinding {
            web_contents_id: params.web_contents_id,
            guest_generation,
            active: params.active,
        });
        // Agent "controlled view established": only the first successful guest attach of an
        // agent-owned tab produces an `onBrowserViewReady` candidate.
        let ready_candidate = browser_view_ready_candidate(&tab);
        if ready_candidate.is_some() {
            tab.ready_notified = true;
        }
        let previous = tab.residency;
        let mut effects = ResidencyEffects::default();
        if was_restoring {
            let awake = report_awake(tab.selected, tab.visible, tab.current_task, tab.loading);
            effects = step(
                &mut tab.residency,
                ResidencyEvent::GuestAttached { awake, now_ms },
            );
        }
        let next = tab.residency;
        self.tabs.insert(key.clone(), tab);
        if !effects.is_noop() {
            self.apply_effects(&key, previous, next, effects);
        }
        if let Some(payload) = ready_candidate {
            self.ready_notifications.push_back(payload);
        }
        GuestAttachResult::Ok { guest_generation }
    }

    /// Handles `browserViewDetachGuest`: disconnects the matching guest binding. Returns `false`
    /// when no matching binding exists (stale webContents id) so the renderer keeps its node.
    pub fn detach_guest(
        &mut self,
        tab_id: &TabId,
        web_contents_id: i64,
        owner: &OwnerScope,
    ) -> Result<bool, HostError> {
        owner.validate()?;
        let tab = self.find_tab(tab_id)?;
        check_owner_scope(tab, owner)?;
        if tab.destroyed {
            return Err(HostError::TabDestroyed(tab_id.to_string()));
        }
        let mut tab = self.tabs.remove(tab_id).expect("found");
        let detached = match &tab.guest {
            Some(binding) if binding.web_contents_id == web_contents_id => {
                tab.guest = None;
                true
            }
            _ => false,
        };
        self.tabs.insert(tab_id.clone(), tab);
        Ok(detached)
    }

    /// Closes a tab, deletes its persisted shell and queues the close notification plus guest
    /// destroy action. Cross-owner close is rejected before any mutation.
    pub fn close_tab(
        &mut self,
        tab_id: &TabId,
        owner: &OwnerScope,
    ) -> Result<BrowserTab, HostError> {
        owner.validate()?;
        let tab = self.find_tab(tab_id)?;
        check_owner_scope(tab, owner)?;
        if let Some(store) = self.tab_store.clone() {
            store.delete(tab_id)?;
        }
        let tab = self.tabs.remove(tab_id).expect("found");
        self.closed_tabs.insert(tab_id.clone());
        // A closed tab must never emit `onBrowserViewReady` from a candidate queued by an attach
        // that happened before the close.
        self.discard_ready_notifications_for(tab_id);
        self.view_history.remove(tab_id);
        let web_contents_id = tab.guest.as_ref().map(|guest| guest.web_contents_id);
        self.actions.push_back(HostAction::DestroyGuest {
            tab_id: tab_id.clone(),
            web_contents_id,
        });
        self.events
            .push_back(HostEvent::BrowserViewCloseTab(CloseTabNotification {
                tab_id: tab_id.clone(),
                workspace_key: Some(tab.owner.workspace_key.clone()),
                remote_session_id: tab.owner.remote_session_id.clone(),
                session_id: Some(tab.owner.session_id.clone()),
                reason: None,
            }));
        Ok(tab)
    }

    /// Validates a navigation target through the URL policy, then records it as the restore URL.
    pub fn load_url(
        &mut self,
        tab_id: &TabId,
        owner: &OwnerScope,
        url: &str,
        now_unix_secs: u64,
    ) -> Result<NavigationVerdict, HostError> {
        owner.validate()?;
        let tab = self.find_tab(tab_id)?;
        check_owner_scope(tab, owner)?;
        if tab.destroyed {
            return Err(HostError::TabDestroyed(tab_id.to_string()));
        }
        if !tab.residency.allows_guest_attach() {
            return Err(HostError::ResidencySuspended(tab_id.to_string()));
        }
        let verdict = self
            .url_policy
            .check_navigation(url, now_unix_secs)
            .map_err(|refusal| HostError::NavigationRefused {
                tab_id: tab_id.to_string(),
                refusal,
            })?;
        let trimmed = url.trim().to_owned();
        let mut tab = self.tabs.remove(tab_id).expect("found");
        let same_url = tab.restore_url.as_deref().map(str::trim) == Some(trimmed.as_str());
        tab.restore_url = Some(trimmed);
        tab.loading = true;
        self.tabs.insert(tab_id.clone(), tab);
        self.record_load_navigation(tab_id, same_url);
        self.persist_tab_by_id(tab_id)?;
        Ok(verdict)
    }

    /// Updates the renderer-reported viewport (`None` restores the natural viewport).
    pub fn update_viewport(
        &mut self,
        tab_id: &TabId,
        owner: &OwnerScope,
        viewport: Option<ViewportSize>,
    ) -> Result<(), HostError> {
        owner.validate()?;
        let tab = self.find_tab(tab_id)?;
        check_owner_scope(tab, owner)?;
        if tab.destroyed {
            return Err(HostError::TabDestroyed(tab_id.to_string()));
        }
        if let Some(size) = &viewport {
            size.validate()?;
        }
        let mut tab = self.tabs.remove(tab_id).expect("found");
        tab.viewport = viewport;
        self.tabs.insert(tab_id.clone(), tab);
        Ok(())
    }

    /// Handles `browserViewReportResidency`: updates restore metadata and display facts, then
    /// drives the residency state machine. Invalid restore URLs are dropped (never persisted).
    pub fn report_residency(
        &mut self,
        report: ResidencyReport,
        now_ms: u64,
        now_unix_secs: u64,
    ) -> Result<ResidencyEffects, HostError> {
        report.owner.validate()?;
        let tab_id = report.tab_id.clone();
        let tab = self.find_tab(&tab_id)?;
        check_owner_scope(tab, &report.owner)?;
        if tab.destroyed {
            return Err(HostError::TabDestroyed(tab_id.to_string()));
        }
        let restore_update: Option<Option<String>> = report.restore_url.as_deref().map(|raw| {
            let trimmed = raw.trim();
            if trimmed.is_empty() {
                None
            } else {
                self.url_policy.sanitize_restore_url(trimmed, now_unix_secs)
            }
        });
        let title_update: Option<Option<String>> = report.title.as_deref().map(|raw| {
            let title = sanitize_title(raw);
            if title.is_empty() {
                None
            } else {
                Some(title)
            }
        });
        let favicon_update: Option<Option<String>> =
            report.favicon_url.as_deref().map(sanitize_favicon_url);

        let mut tab = self.tabs.remove(&tab_id).expect("found");
        let mut metadata_changed = false;
        if let Some(update) = restore_update {
            if tab.restore_url != update {
                tab.restore_url = update;
                metadata_changed = true;
            }
        }
        if let Some(update) = title_update {
            if tab.title != update {
                tab.title = update;
                metadata_changed = true;
            }
        }
        if let Some(update) = favicon_update {
            if tab.favicon_url != update {
                tab.favicon_url = update;
                metadata_changed = true;
            }
        }
        tab.selected = report.selected;
        tab.visible = report.visible;
        tab.current_task = report.current_task;
        tab.loading = report.loading;
        let previous = tab.residency;
        let effects = step(
            &mut tab.residency,
            ResidencyEvent::Report {
                selected: report.selected,
                visible: report.visible,
                current_task: report.current_task,
                loading: report.loading,
                now_ms,
            },
        );
        let next = tab.residency;
        self.tabs.insert(tab_id.clone(), tab);
        if !effects.is_noop() {
            self.apply_effects(&tab_id, previous, next, effects);
        }
        if metadata_changed || previous != next {
            self.persist_tab_by_id(&tab_id)?;
        }
        Ok(effects)
    }

    /// Main-initiated budget suspend request (`BeginSuspend`; requires a newer generation).
    pub fn begin_suspend(
        &mut self,
        tab_id: &TabId,
        generation: u64,
        now_ms: u64,
    ) -> Result<ResidencyEffects, HostError> {
        self.drive_residency(
            tab_id,
            ResidencyEvent::BeginSuspend { generation, now_ms },
            false,
        )
    }

    /// Handles `browserViewSuspendReady`; races after close are a no-op.
    pub fn suspend_ready(
        &mut self,
        tab_id: &TabId,
        generation: u64,
        now_ms: u64,
    ) -> Result<ResidencyEffects, HostError> {
        self.drive_residency(
            tab_id,
            ResidencyEvent::SuspendReady { generation, now_ms },
            true,
        )
    }

    /// Handles suspend timeout; races after close are a no-op.
    pub fn suspend_timed_out(
        &mut self,
        tab_id: &TabId,
        generation: u64,
        now_ms: u64,
    ) -> Result<ResidencyEffects, HostError> {
        self.drive_residency(
            tab_id,
            ResidencyEvent::SuspendTimedOut { generation, now_ms },
            true,
        )
    }

    /// Handles `browserViewEnsureResident`: starts a restore with a strictly newer generation.
    pub fn ensure_resident(
        &mut self,
        tab_id: &TabId,
        owner: &OwnerScope,
        generation: u64,
        now_ms: u64,
    ) -> Result<ResidencyEffects, HostError> {
        owner.validate()?;
        let tab = self.find_tab(tab_id)?;
        check_owner_scope(tab, owner)?;
        if tab.destroyed {
            return Err(HostError::TabDestroyed(tab_id.to_string()));
        }
        self.drive_residency(
            tab_id,
            ResidencyEvent::BeginRestore { generation, now_ms },
            false,
        )
    }

    /// Handles a restore that failed before a guest attached; races after close are a no-op.
    pub fn restore_failed(
        &mut self,
        tab_id: &TabId,
        now_ms: u64,
    ) -> Result<ResidencyEffects, HostError> {
        self.drive_residency(tab_id, ResidencyEvent::RestoreFailed { now_ms }, true)
    }

    /// Handles restore timeout; races after close are a no-op.
    pub fn restore_timed_out(
        &mut self,
        tab_id: &TabId,
        generation: u64,
        now_ms: u64,
    ) -> Result<ResidencyEffects, HostError> {
        self.drive_residency(
            tab_id,
            ResidencyEvent::RestoreTimedOut { generation, now_ms },
            true,
        )
    }

    /// Handles `browserViewPromoteDraftTabs`: upgrades draft human tabs from `unscoped` to the
    /// target session. Cross-window/workspace/remote/session ownership is rejected explicitly.
    pub fn promote_draft_tabs(
        &mut self,
        tab_ids: &[TabId],
        window_label: &str,
        workspace_key: &str,
        remote_session_id: Option<&str>,
        session_id: &str,
    ) -> Result<Vec<TabId>, HostError> {
        let target = OwnerScope::new(
            window_label,
            workspace_key,
            remote_session_id.map(str::to_owned),
            session_id,
        )?;
        if target.is_draft() {
            return Err(HostError::InvalidRequest(
                "cannot promote draft tabs to the unscoped session".to_owned(),
            ));
        }
        let mut seen = BTreeSet::new();
        let mut to_promote = Vec::new();
        for tab_id in tab_ids {
            if !seen.insert(tab_id.clone()) {
                continue;
            }
            let Some(tab) = self.tabs.get(tab_id) else {
                continue;
            };
            if tab.destroyed {
                continue;
            }
            if tab.owner.window_label != target.window_label {
                return Err(HostError::WindowMismatch {
                    tab_id: tab_id.to_string(),
                    expected: tab.owner.window_label.clone(),
                    actual: target.window_label.clone(),
                });
            }
            if tab.owner.workspace_key != target.workspace_key {
                return Err(HostError::WorkspaceMismatch {
                    tab_id: tab_id.to_string(),
                    expected: tab.owner.workspace_key.clone(),
                    actual: Some(target.workspace_key.clone()),
                });
            }
            if tab.owner.remote_session_id != target.remote_session_id {
                return Err(HostError::RemoteSessionMismatch {
                    tab_id: tab_id.to_string(),
                    expected: tab.owner.remote_session_id.clone(),
                    actual: target.remote_session_id.clone(),
                });
            }
            if tab.owner.session_id == target.session_id {
                continue;
            }
            if !tab.owner.is_draft() {
                return Err(HostError::SessionMismatch {
                    tab_id: tab_id.to_string(),
                    expected: tab.owner.session_id.clone(),
                    actual: Some(target.session_id.clone()),
                });
            }
            to_promote.push(tab_id.clone());
        }
        let mut promoted = Vec::with_capacity(to_promote.len());
        for tab_id in to_promote {
            let mut tab = self.tabs.remove(&tab_id).expect("validated");
            let previous_session = tab.owner.session_id.clone();
            tab.owner.session_id = target.session_id.clone();
            if let Err(err) = self.persist_tab(&tab) {
                tab.owner.session_id = previous_session;
                self.tabs.insert(tab_id, tab);
                return Err(err);
            }
            self.tabs.insert(tab_id.clone(), tab);
            promoted.push(tab_id);
        }
        Ok(promoted)
    }

    /// Handles `browserViewRestoreTabs`: loads persisted logical shells for the trusted window and
    /// requested scope, restores them as suspended shell-only tabs (no guest/webview pre-created)
    /// and filters orphans (tombstoned/conflicting/invalid rows are deleted and reported through
    /// `onBrowserViewCloseTab { reason: "recovery-orphan" }`).
    pub fn restore_tabs(
        &mut self,
        request: RestoreTabsRequest,
        now_unix_secs: u64,
    ) -> Result<Vec<RestoredTabShell>, HostError> {
        if request.window_label.is_empty()
            || request
                .window_label
                .chars()
                .any(|c| c.is_control() || crate::tabs::is_bidi_control(c))
        {
            return Err(HostError::InvalidScope(OwnerScopeError::InvalidWindowLabel));
        }
        if request.workspace_key.is_empty()
            || request
                .workspace_key
                .chars()
                .any(|c| c.is_control() || crate::tabs::is_bidi_control(c))
        {
            return Err(HostError::InvalidScope(
                OwnerScopeError::InvalidWorkspaceKey,
            ));
        }
        let Some(store) = self.tab_store.clone() else {
            return Ok(Vec::new());
        };
        let request_remote = normalize_remote_session_id(request.remote_session_id.clone());
        let request_session = request
            .session_id
            .map(|session| session.trim().to_owned())
            .filter(|session| !session.is_empty());
        let mut rows = store.list()?;
        rows.sort_by(|a, b| {
            a.shell
                .opened_at
                .cmp(&b.shell.opened_at)
                .then_with(|| a.shell.tab_id.cmp(&b.shell.tab_id))
        });
        let mut restored = Vec::new();
        for row in rows {
            if row.window_label != request.window_label {
                continue;
            }
            if row.shell.workspace_key != request.workspace_key {
                continue;
            }
            if normalize_remote_session_id(row.shell.remote_session_id.clone()) != request_remote {
                continue;
            }
            if let Some(session_id) = &request_session {
                if &row.shell.session_id != session_id {
                    continue;
                }
            }
            let owner = match OwnerScope::new(
                row.window_label.clone(),
                row.shell.workspace_key.clone(),
                row.shell.remote_session_id.clone(),
                row.shell.session_id.clone(),
            ) {
                Ok(owner) => owner,
                Err(_) => {
                    self.orphan_persisted_row(&store, &row)?;
                    continue;
                }
            };
            if !is_valid_browser_id(&row.shell.browser_id) {
                self.orphan_persisted_row(&store, &row)?;
                continue;
            }
            if self.closed_tabs.contains(&row.shell.tab_id) {
                self.orphan_persisted_row(&store, &row)?;
                continue;
            }
            if let Some(existing) = self.tabs.get(&row.shell.tab_id) {
                if existing.owner != owner {
                    self.orphan_persisted_row(&store, &row)?;
                }
                // Same owner: already live in this host; do not duplicate or return again.
                continue;
            }
            let restore_url = row.shell.restore_url.as_deref().and_then(|raw| {
                let trimmed = raw.trim();
                if trimmed.is_empty() {
                    None
                } else {
                    self.url_policy.sanitize_restore_url(trimmed, now_unix_secs)
                }
            });
            let title = row
                .shell
                .title
                .as_deref()
                .map(sanitize_title)
                .filter(|title| !title.is_empty());
            let favicon_url = row
                .shell
                .favicon_url
                .as_deref()
                .and_then(sanitize_favicon_url);
            let shell = RestoredTabShell {
                tab_id: row.shell.tab_id.clone(),
                workspace_key: owner.workspace_key.clone(),
                remote_session_id: owner.remote_session_id.clone(),
                session_id: owner.session_id.clone(),
                browser_id: row.shell.browser_id.clone(),
                browser_generation: row.shell.browser_generation,
                origin: row.shell.origin,
                restore_url: restore_url.clone(),
                title: title.clone(),
                favicon_url: favicon_url.clone(),
                opened_at: row.shell.opened_at,
                last_selected_at: row.shell.last_selected_at,
            };
            let sanitized_row = PersistedTab::new(request.window_label.clone(), shell.clone());
            if sanitized_row != row {
                store.save(&sanitized_row)?;
            }
            let tab = BrowserTab {
                id: shell.tab_id.clone(),
                owner,
                browser_id: shell.browser_id.clone(),
                browser_generation: shell.browser_generation,
                origin: shell.origin,
                restore_url,
                title,
                favicon_url,
                opened_at: shell.opened_at,
                last_selected_at: shell.last_selected_at,
                residency: ResidencyState::suspended(0, 0),
                guest: None,
                viewport: None,
                selected: false,
                visible: false,
                current_task: false,
                loading: false,
                destroyed: false,
                ready_notified: false,
            };
            if tab.restore_url.is_some() {
                self.view_history.insert(
                    shell.tab_id.clone(),
                    ViewHistoryCursor {
                        entries: 1,
                        index: 0,
                    },
                );
            }
            self.tabs.insert(shell.tab_id.clone(), tab);
            restored.push(shell);
        }
        Ok(restored)
    }

    fn orphan_persisted_row(
        &mut self,
        store: &Arc<dyn TabStore>,
        row: &PersistedTab,
    ) -> Result<(), HostError> {
        store.delete(&row.shell.tab_id)?;
        self.events
            .push_back(HostEvent::BrowserViewCloseTab(CloseTabNotification {
                tab_id: row.shell.tab_id.clone(),
                workspace_key: Some(row.shell.workspace_key.clone()),
                remote_session_id: row.shell.remote_session_id.clone(),
                session_id: Some(row.shell.session_id.clone()),
                reason: Some(CloseTabReason::RecoveryOrphan),
            }));
        Ok(())
    }

    fn drive_residency(
        &mut self,
        tab_id: &TabId,
        event: ResidencyEvent,
        missing_is_noop: bool,
    ) -> Result<ResidencyEffects, HostError> {
        if !self.tabs.contains_key(tab_id) {
            if missing_is_noop {
                return Ok(ResidencyEffects::default());
            }
            return Err(self.missing_tab_error(tab_id));
        }
        let tab = self.tabs.get(tab_id).expect("checked");
        if tab.destroyed {
            if missing_is_noop {
                return Ok(ResidencyEffects::default());
            }
            return Err(HostError::TabDestroyed(tab_id.to_string()));
        }
        let mut tab = self.tabs.remove(tab_id).expect("checked");
        let previous = tab.residency;
        let effects = step(&mut tab.residency, event);
        let next = tab.residency;
        self.tabs.insert(tab_id.clone(), tab);
        if !effects.is_noop() {
            self.apply_effects(tab_id, previous, next, effects);
        }
        Ok(effects)
    }

    fn apply_effects(
        &mut self,
        tab_id: &TabId,
        previous: ResidencyState,
        next: ResidencyState,
        effects: ResidencyEffects,
    ) {
        if let Some(notice) = effects.notify {
            if let Some(tab) = self.tabs.get(tab_id) {
                let payload = ResidencyTransitionPayload {
                    tab_id: tab.id.clone(),
                    workspace_key: tab.owner.workspace_key.clone(),
                    remote_session_id: tab.owner.remote_session_id.clone(),
                    session_id: tab.owner.session_id.clone(),
                    browser_id: tab.browser_id.clone(),
                    browser_generation: tab.browser_generation,
                    generation: notice.generation,
                    residency: notice.residency,
                };
                let event = match notice_channel(previous, next) {
                    ResidencyChannel::Suspend => HostEvent::BrowserViewSuspend(payload),
                    ResidencyChannel::Restore => HostEvent::BrowserViewRestore(payload),
                };
                self.events.push_back(event);
            }
        }
        if effects.destroy_guest {
            let guest = self.tabs.get_mut(tab_id).and_then(|tab| tab.guest.take());
            self.actions.push_back(HostAction::DestroyGuest {
                tab_id: tab_id.clone(),
                web_contents_id: guest.map(|binding| binding.web_contents_id),
            });
        }
        if let Some(generation) = effects.await_suspend_ready {
            self.actions.push_back(HostAction::AwaitSuspendReady {
                tab_id: tab_id.clone(),
                generation,
            });
        }
        if let Some(generation) = effects.await_attach {
            self.actions.push_back(HostAction::AwaitAttach {
                tab_id: tab_id.clone(),
                generation,
            });
        }
        if effects.cancel_restore_timer {
            self.actions.push_back(HostAction::CancelRestoreTimer {
                tab_id: tab_id.clone(),
            });
        }
    }
}

fn check_owner_scope(tab: &BrowserTab, owner: &OwnerScope) -> Result<(), HostError> {
    let tab_id = tab.id.to_string();
    if tab.owner.window_label != owner.window_label {
        return Err(HostError::WindowMismatch {
            tab_id,
            expected: tab.owner.window_label.clone(),
            actual: owner.window_label.clone(),
        });
    }
    if tab.owner.workspace_key != owner.workspace_key {
        return Err(HostError::WorkspaceMismatch {
            tab_id,
            expected: tab.owner.workspace_key.clone(),
            actual: Some(owner.workspace_key.clone()),
        });
    }
    let actual_remote = normalize_remote_session_id(owner.remote_session_id.clone());
    if tab.owner.remote_session_id != actual_remote {
        return Err(HostError::RemoteSessionMismatch {
            tab_id,
            expected: tab.owner.remote_session_id.clone(),
            actual: actual_remote,
        });
    }
    if tab.owner.session_id != owner.session_id {
        return Err(HostError::SessionMismatch {
            tab_id,
            expected: tab.owner.session_id.clone(),
            actual: Some(owner.session_id.clone()),
        });
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::persistence::{MemoryTabStore, SqliteTabStore, TabStore};
    use std::fs;

    fn owner(ws: &str, session: &str) -> OwnerScope {
        OwnerScope::new("main", ws, None, session).unwrap()
    }

    fn scope(window: &str, ws: &str, remote: Option<&str>, session: &str) -> OwnerScope {
        OwnerScope::new(window, ws, remote.map(str::to_owned), session).unwrap()
    }

    fn attach_params(tab: &BrowserTab, web_contents_id: i64) -> AttachGuestParams {
        AttachGuestParams {
            key: tab.id.to_string(),
            web_contents_id,
            active: false,
            window_label: tab.owner.window_label.clone(),
            workspace_key: Some(tab.owner.workspace_key.clone()),
            remote_session_id: tab.owner.remote_session_id.clone(),
            session_id: Some(tab.owner.session_id.clone()),
            residency_generation: None,
        }
    }

    fn report_for(
        tab: &BrowserTab,
        selected: bool,
        visible: bool,
        current_task: bool,
    ) -> ResidencyReport {
        ResidencyReport {
            owner: tab.owner.clone(),
            tab_id: tab.id.clone(),
            selected,
            visible,
            current_task,
            loading: false,
            restore_url: None,
            title: None,
            favicon_url: None,
        }
    }

    #[test]
    fn create_tab_defaults_sanitization_and_ids() {
        let store = Arc::new(MemoryTabStore::new());
        let mut host = BrowserHost::new().with_tab_store(store.clone());
        let o = owner("ws1", "s1");
        let user = host
            .create_tab(
                NewTab::user(o.clone())
                    .with_title("  Hello\u{202e} ")
                    .with_favicon_url("javascript:alert(1)")
                    .with_restore_url("file:///etc/passwd")
                    .with_opened_at(10),
            )
            .unwrap();
        assert_eq!(user.origin, TabOrigin::User);
        assert_eq!(user.browser_id, BROWSER_ID_UNCLAIMED);
        assert_eq!(user.browser_generation, 1);
        assert_eq!(user.title.as_deref(), Some("Hello"));
        assert_eq!(user.favicon_url, None);
        assert_eq!(user.restore_url, None);
        assert_eq!(user.opened_at, 10);
        assert_eq!(
            user.residency,
            ResidencyState::LiveVisible { generation: 0 }
        );
        assert!(user.guest.is_none());
        assert!(host.tab(&user.id).is_some());

        let agent1 = host
            .create_tab(NewTab::agent(o.clone()).with_restore_url("https://example.com/a"))
            .unwrap();
        assert_eq!(agent1.origin, TabOrigin::Agent);
        assert_eq!(agent1.browser_id, "iab:1");
        assert_eq!(agent1.restore_url.as_deref(), Some("https://example.com/a"));
        let agent2 = host.create_tab(NewTab::agent(o.clone())).unwrap();
        assert_eq!(agent2.browser_id, "iab:2");
        assert_ne!(user.id, agent1.id);
        assert_ne!(agent1.id, agent2.id);

        let custom_id = TabId::new("explicit").unwrap();
        let custom = host
            .create_tab(
                NewTab::user(o.clone())
                    .with_id(custom_id.clone())
                    .with_browser_id("legacy-iab")
                    .with_browser_generation(4)
                    .with_selected(false)
                    .with_favicon_url("https://example.com/favicon.ico"),
            )
            .unwrap();
        assert_eq!(custom.browser_id, "legacy-iab");
        assert_eq!(custom.browser_generation, 4);
        assert_eq!(
            custom.residency,
            ResidencyState::LiveBackground {
                since_ms: 0,
                generation: 0
            }
        );
        assert_eq!(
            custom.favicon_url.as_deref(),
            Some("https://example.com/favicon.ico")
        );
        assert_eq!(
            host.create_tab(NewTab::user(o.clone()).with_id(custom_id))
                .unwrap_err(),
            HostError::TabAlreadyExists("explicit".into())
        );
        assert_eq!(
            host.create_tab(NewTab::user(o.clone()).with_browser_id("bogus"))
                .unwrap_err(),
            HostError::InvalidBrowserId("bogus".into())
        );
        let invalid_owner = OwnerScope {
            window_label: "".into(),
            workspace_key: "ws1".into(),
            remote_session_id: None,
            session_id: "s1".into(),
        };
        assert!(matches!(
            host.create_tab(NewTab::user(invalid_owner)),
            Err(HostError::InvalidScope(OwnerScopeError::InvalidWindowLabel))
        ));
        assert_eq!(host.tab_count(), 4);
        assert_eq!(store.list().unwrap().len(), 4);
        let persisted = store.get(&user.id).unwrap().unwrap();
        assert_eq!(persisted.shell.title.as_deref(), Some("Hello"));
        assert_eq!(persisted.window_label, "main");
        assert_eq!(persisted.shell.restore_url, None);
    }

    #[test]
    fn guest_attach_validates_owner_and_scope() {
        let mut host = BrowserHost::new();
        let o = owner("ws1", "s1");
        let tab = host.create_tab(NewTab::agent(o.clone())).unwrap();
        let base = attach_params(&tab, 42);
        assert_eq!(
            host.attach_guest(base.clone(), 10),
            GuestAttachResult::ok(1)
        );
        assert_eq!(
            host.tab(&tab.id).unwrap().guest,
            Some(GuestBinding {
                web_contents_id: 42,
                guest_generation: 1,
                active: false
            })
        );

        let expect_reject = |host: &mut BrowserHost,
                             params: AttachGuestParams,
                             expected: GuestAttachRejectReason| {
            assert_eq!(
                host.attach_guest(params, 20),
                GuestAttachResult::rejected(expected, false),
                "expected {expected:?}"
            );
        };
        let mut p = base.clone();
        p.window_label = "win2".into();
        expect_reject(&mut host, p, GuestAttachRejectReason::WindowMismatch);
        let mut p = base.clone();
        p.workspace_key = None;
        expect_reject(&mut host, p, GuestAttachRejectReason::WorkspaceMismatch);
        let mut p = base.clone();
        p.workspace_key = Some("ws-other".into());
        expect_reject(&mut host, p, GuestAttachRejectReason::WorkspaceMismatch);
        let mut p = base.clone();
        p.remote_session_id = Some("remote-1".into());
        expect_reject(&mut host, p, GuestAttachRejectReason::RemoteSessionMismatch);
        let mut p = base.clone();
        p.session_id = Some("s2".into());
        expect_reject(&mut host, p, GuestAttachRejectReason::SessionMismatch);
        let mut p = base.clone();
        p.session_id = None;
        expect_reject(&mut host, p, GuestAttachRejectReason::SessionMismatch);
        let mut p = base.clone();
        p.key = "missing-tab".into();
        expect_reject(&mut host, p, GuestAttachRejectReason::NotFound);
        let mut p = base.clone();
        p.key = "bad\nkey".into();
        expect_reject(&mut host, p, GuestAttachRejectReason::NotFound);
        let mut p = base.clone();
        p.residency_generation = Some(5);
        assert_eq!(
            host.attach_guest(p, 20),
            GuestAttachResult::rejected(GuestAttachRejectReason::ResidencyGenerationMismatch, true)
        );
        // Binding is unchanged after all rejections.
        assert_eq!(
            host.tab(&tab.id)
                .unwrap()
                .guest
                .as_ref()
                .unwrap()
                .web_contents_id,
            42
        );

        // Re-attach increments guest generation; active=true clears other tabs' active flag.
        let tab2 = host.create_tab(NewTab::agent(o.clone())).unwrap();
        let mut active2 = attach_params(&tab2, 43);
        active2.active = true;
        assert_eq!(host.attach_guest(active2, 20), GuestAttachResult::ok(2));
        assert_eq!(host.active_guest_tab().unwrap().id, tab2.id);
        let mut active1 = base.clone();
        active1.active = true;
        active1.residency_generation = Some(0);
        assert_eq!(host.attach_guest(active1, 30), GuestAttachResult::ok(3));
        assert_eq!(host.active_guest_tab().unwrap().id, tab.id);
        assert!(!host.tab(&tab2.id).unwrap().guest.as_ref().unwrap().active);

        // Same webContentsId moving to another tab clears the old binding.
        let mut moved = attach_params(&tab2, 42);
        moved.residency_generation = Some(0);
        assert_eq!(host.attach_guest(moved, 40), GuestAttachResult::ok(4));
        assert!(host.tab(&tab.id).unwrap().guest.is_none());
        assert_eq!(
            host.tab(&tab2.id)
                .unwrap()
                .guest
                .as_ref()
                .unwrap()
                .web_contents_id,
            42
        );

        // Draft human tab: missing sessionId is allowed (stays unscoped); workspace still required.
        let draft_owner = owner("ws1", DRAFT_SESSION_ID);
        let draft = host.create_tab(NewTab::user(draft_owner)).unwrap();
        let mut draft_params = AttachGuestParams {
            key: draft.id.to_string(),
            web_contents_id: 77,
            active: false,
            window_label: "main".into(),
            workspace_key: Some("ws1".into()),
            remote_session_id: None,
            session_id: None,
            residency_generation: None,
        };
        assert_eq!(
            host.attach_guest(draft_params.clone(), 50),
            GuestAttachResult::ok(5)
        );
        draft_params.session_id = Some("some-session".into());
        draft_params.web_contents_id = 78;
        assert_eq!(
            host.attach_guest(draft_params, 50),
            GuestAttachResult::rejected(GuestAttachRejectReason::SessionMismatch, false)
        );
    }

    #[test]
    fn guest_attach_result_and_payload_serde_shapes() {
        assert_eq!(
            serde_json::to_value(GuestAttachResult::ok(3)).unwrap(),
            serde_json::json!({"ok": true, "guestGeneration": 3})
        );
        assert_eq!(
            serde_json::to_value(GuestAttachResult::rejected(
                GuestAttachRejectReason::WorkspaceMismatch,
                false
            ))
            .unwrap(),
            serde_json::json!({
                "ok": false,
                "reason": "workspace-mismatch",
                "recoveryRequested": false
            })
        );
        assert_eq!(
            serde_json::from_value::<GuestAttachResult>(
                serde_json::json!({"ok": true, "guestGeneration": 3})
            )
            .unwrap(),
            GuestAttachResult::ok(3)
        );
        assert_eq!(
            serde_json::from_value::<GuestAttachResult>(serde_json::json!({
                "ok": false,
                "reason": "residency-suspended",
                "recoveryRequested": true
            }))
            .unwrap(),
            GuestAttachResult::rejected(GuestAttachRejectReason::ResidencySuspended, true)
        );
        assert!(serde_json::from_value::<GuestAttachResult>(
            serde_json::json!({"ok": false, "reason": "nope", "recoveryRequested": true})
        )
        .is_err());
        assert!(
            serde_json::from_value::<GuestAttachResult>(serde_json::json!({"ok": true})).is_err()
        );

        let reasons = [
            (GuestAttachRejectReason::NotFound, "not-found"),
            (GuestAttachRejectReason::Destroyed, "destroyed"),
            (GuestAttachRejectReason::NotWebview, "not-webview"),
            (GuestAttachRejectReason::Closed, "closed"),
            (GuestAttachRejectReason::WindowMismatch, "window-mismatch"),
            (
                GuestAttachRejectReason::WorkspaceMismatch,
                "workspace-mismatch",
            ),
            (GuestAttachRejectReason::SessionMismatch, "session-mismatch"),
            (
                GuestAttachRejectReason::RemoteSessionMismatch,
                "remote-session-mismatch",
            ),
            (
                GuestAttachRejectReason::ResidencySuspended,
                "residency-suspended",
            ),
            (
                GuestAttachRejectReason::ResidencyGenerationMismatch,
                "residency-generation-mismatch",
            ),
        ];
        for (reason, expected) in reasons {
            assert_eq!(reason.as_str(), expected);
            assert_eq!(
                serde_json::to_value(reason).unwrap(),
                serde_json::Value::String(expected.to_owned())
            );
        }
    }

    #[test]
    fn cross_owner_detach_close_load_viewport_report_are_rejected_with_reasons() {
        let store = Arc::new(MemoryTabStore::new());
        let mut host = BrowserHost::new().with_tab_store(store.clone());
        let o_a = owner("ws-a", "s1");
        let tab = host.create_tab(NewTab::agent(o_a.clone())).unwrap();
        let key = tab.id.clone();
        type WrongOwnerCase = (OwnerScope, fn(OwnerScope) -> HostError);
        let wrongs: Vec<WrongOwnerCase> = vec![
            (scope("win2", "ws-a", None, "s1"), |owner| {
                HostError::WindowMismatch {
                    tab_id: "TAB".into(),
                    expected: "main".into(),
                    actual: owner.window_label,
                }
            }),
            (owner("ws-b", "s1"), |owner| HostError::WorkspaceMismatch {
                tab_id: "TAB".into(),
                expected: "ws-a".into(),
                actual: Some(owner.workspace_key),
            }),
            (scope("main", "ws-a", Some("r1"), "s1"), |owner| {
                HostError::RemoteSessionMismatch {
                    tab_id: "TAB".into(),
                    expected: None,
                    actual: owner.remote_session_id,
                }
            }),
            (owner("ws-a", "s2"), |owner| HostError::SessionMismatch {
                tab_id: "TAB".into(),
                expected: "s1".into(),
                actual: Some(owner.session_id),
            }),
        ];
        for (wrong, expected) in &wrongs {
            let expected_err = expected(wrong.clone());
            let expected_err = match expected_err {
                HostError::WindowMismatch {
                    expected, actual, ..
                } => HostError::WindowMismatch {
                    tab_id: key.to_string(),
                    expected,
                    actual,
                },
                HostError::WorkspaceMismatch {
                    expected, actual, ..
                } => HostError::WorkspaceMismatch {
                    tab_id: key.to_string(),
                    expected,
                    actual,
                },
                HostError::RemoteSessionMismatch {
                    expected, actual, ..
                } => HostError::RemoteSessionMismatch {
                    tab_id: key.to_string(),
                    expected,
                    actual,
                },
                HostError::SessionMismatch {
                    expected, actual, ..
                } => HostError::SessionMismatch {
                    tab_id: key.to_string(),
                    expected,
                    actual,
                },
                other => other,
            };
            assert_eq!(host.detach_guest(&key, 1, wrong).unwrap_err(), expected_err);
            assert_eq!(host.close_tab(&key, wrong).unwrap_err(), expected_err);
            assert_eq!(
                host.load_url(&key, wrong, "https://example.com/", 0)
                    .unwrap_err(),
                expected_err
            );
            assert_eq!(
                host.update_viewport(&key, wrong, Some(ViewportSize::new(800, 600).unwrap()))
                    .unwrap_err(),
                expected_err
            );
            assert_eq!(
                host.ensure_resident(&key, wrong, 1, 10).unwrap_err(),
                expected_err
            );
            let mut report = report_for(&tab, true, true, true);
            report.owner = wrong.clone();
            assert_eq!(
                host.report_residency(report, 10, 0).unwrap_err(),
                expected_err
            );
        }
        // Nothing was mutated by rejected cross-owner operations.
        assert_eq!(host.tab_count(), 1);
        assert_eq!(host.event_count(), 0);
        assert_eq!(host.action_count(), 0);
        assert!(host.tab(&key).unwrap().guest.is_none());

        // Correct owner: attach, wrong webContents detach is false, matching detach is true.
        let GuestAttachResult::Ok {
            guest_generation: 1,
        } = host.attach_guest(attach_params(&tab, 5), 0)
        else {
            panic!("expected attach ok");
        };
        assert!(!host.detach_guest(&key, 6, &o_a).unwrap());
        assert!(host.tab(&key).unwrap().guest.is_some());
        assert!(host.detach_guest(&key, 5, &o_a).unwrap());
        assert!(host.tab(&key).unwrap().guest.is_none());
        assert!(!host.detach_guest(&key, 5, &o_a).unwrap());

        // Update viewport validation and owner-scoped success.
        assert_eq!(
            host.update_viewport(
                &key,
                &o_a,
                Some(ViewportSize {
                    width: 100,
                    height: 600
                })
            )
            .unwrap_err(),
            HostError::Viewport(ViewportError::OutOfBounds)
        );
        host.update_viewport(&key, &o_a, Some(ViewportSize::new(800, 600).unwrap()))
            .unwrap();
        assert_eq!(
            host.tab(&key).unwrap().viewport,
            Some(ViewportSize::new(800, 600).unwrap())
        );
        host.update_viewport(&key, &o_a, None).unwrap();
        assert_eq!(host.tab(&key).unwrap().viewport, None);

        // Correct close: removes tab, deletes persisted row, queues close event + guest destroy.
        host.attach_guest(attach_params(&tab, 8), 0);
        host.drain_actions();
        let closed = host.close_tab(&key, &o_a).unwrap();
        assert_eq!(closed.id, key);
        assert!(host.tab(&key).is_none());
        assert!(host.is_closed(&key));
        assert!(store.get(&key).unwrap().is_none());
        let events = host.drain_events();
        assert_eq!(
            events,
            vec![HostEvent::BrowserViewCloseTab(CloseTabNotification {
                tab_id: key.clone(),
                workspace_key: Some("ws-a".into()),
                remote_session_id: None,
                session_id: Some("s1".into()),
                reason: None,
            })]
        );
        let close_json = serde_json::to_value(match &events[0] {
            HostEvent::BrowserViewCloseTab(payload) => payload,
            _ => unreachable!(),
        })
        .unwrap();
        assert_eq!(close_json["tabId"], key.as_str());
        assert_eq!(close_json["workspaceKey"], "ws-a");
        assert!(close_json.get("remoteSessionId").is_none());
        assert!(close_json.get("reason").is_none());
        assert_eq!(
            host.drain_actions(),
            vec![HostAction::DestroyGuest {
                tab_id: key.clone(),
                web_contents_id: Some(8),
            }]
        );
        // Closed tab cannot be re-created, attached, navigated, or closed again.
        assert_eq!(
            host.create_tab(NewTab::agent(o_a.clone()).with_id(key.clone()))
                .unwrap_err(),
            HostError::TabClosed(key.to_string())
        );
        assert_eq!(
            host.attach_guest(attach_params(&tab, 9), 0),
            GuestAttachResult::rejected(GuestAttachRejectReason::Closed, false)
        );
        assert_eq!(
            host.load_url(&key, &o_a, "https://example.com/", 0)
                .unwrap_err(),
            HostError::TabClosed(key.to_string())
        );
        assert_eq!(
            host.close_tab(&key, &o_a).unwrap_err(),
            HostError::TabClosed(key.to_string())
        );
    }

    #[test]
    fn destroyed_tab_rejects_attach_and_ops() {
        let mut host = BrowserHost::new();
        let o = owner("ws", "s1");
        let tab = host.create_tab(NewTab::user(o.clone())).unwrap();
        let GuestAttachResult::Ok { .. } = host.attach_guest(attach_params(&tab, 3), 0) else {
            panic!();
        };
        host.mark_tab_destroyed(&tab.id).unwrap();
        assert!(host.tab(&tab.id).unwrap().destroyed);
        assert!(host.tab(&tab.id).unwrap().guest.is_none());
        assert_eq!(
            host.attach_guest(attach_params(&tab, 4), 0),
            GuestAttachResult::rejected(GuestAttachRejectReason::Destroyed, false)
        );
        assert_eq!(
            host.detach_guest(&tab.id, 4, &o).unwrap_err(),
            HostError::TabDestroyed(tab.id.to_string())
        );
        assert_eq!(
            host.load_url(&tab.id, &o, "https://example.com", 0)
                .unwrap_err(),
            HostError::TabDestroyed(tab.id.to_string())
        );
        assert_eq!(
            host.update_viewport(&tab.id, &o, None).unwrap_err(),
            HostError::TabDestroyed(tab.id.to_string())
        );
        assert_eq!(
            host.ensure_resident(&tab.id, &o, 1, 0).unwrap_err(),
            HostError::TabDestroyed(tab.id.to_string())
        );
        assert_eq!(
            host.report_residency(report_for(&tab, true, true, true), 0, 0)
                .unwrap_err(),
            HostError::TabDestroyed(tab.id.to_string())
        );
        // Destroyed tabs can still be closed by their owner and then report "closed".
        host.close_tab(&tab.id, &o).unwrap();
        assert_eq!(
            host.attach_guest(attach_params(&tab, 4), 0),
            GuestAttachResult::rejected(GuestAttachRejectReason::Closed, false)
        );
    }

    #[test]
    fn load_url_policy_boundaries_in_host() {
        let mut host = BrowserHost::new();
        let o = owner("ws", "s1");
        let tab = host.create_tab(NewTab::user(o.clone())).unwrap();
        assert_eq!(
            host.load_url(&tab.id, &o, "https://Example.com/page", 0)
                .unwrap(),
            NavigationVerdict::Web {
                origin: "https://example.com".into()
            }
        );
        assert_eq!(
            host.tab(&tab.id).unwrap().restore_url.as_deref(),
            Some("https://Example.com/page")
        );
        assert!(host.tab(&tab.id).unwrap().loading);
        assert_eq!(
            host.load_url(&tab.id, &o, "about:blank", 0).unwrap(),
            NavigationVerdict::AboutBlank
        );
        assert_eq!(
            host.tab(&tab.id).unwrap().restore_url.as_deref(),
            Some("about:blank")
        );
        for (url, refusal) in [
            ("file:///C:/secret.html", Refusal::FileScheme),
            ("https://user:pw@example.com/", Refusal::Credentials),
            ("javascript:alert(1)", Refusal::Web),
            ("witcode-html://1.a.b/x", Refusal::PreviewGrant),
            ("view-source:file:///C:/x", Refusal::FileScheme),
            ("chrome://settings", Refusal::Web),
        ] {
            let err = host.load_url(&tab.id, &o, url, 0).unwrap_err();
            assert_eq!(
                err,
                HostError::NavigationRefused {
                    tab_id: tab.id.to_string(),
                    refusal
                },
                "url: {url}"
            );
        }
        assert_eq!(
            host.tab(&tab.id).unwrap().restore_url.as_deref(),
            Some("about:blank")
        );

        // Suspended tabs reject navigation until restored.
        host.report_residency(report_for(&tab, false, false, true), 10, 0)
            .unwrap();
        host.begin_suspend(&tab.id, 1, 20).unwrap();
        host.suspend_ready(&tab.id, 1, 30).unwrap();
        assert!(host.tab(&tab.id).unwrap().residency.is_suspended());
        assert_eq!(
            host.load_url(&tab.id, &o, "https://example.com/", 0)
                .unwrap_err(),
            HostError::ResidencySuspended(tab.id.to_string())
        );
    }

    #[test]
    fn load_url_accepts_signed_preview_and_rejects_expired() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("site");
        fs::create_dir_all(&root).unwrap();
        fs::write(root.join("index.html"), "ok").unwrap();
        let signer = PreviewGrantSigner::new(b"host-preview-test-key").unwrap();
        let url = signer.sign(&root, "index.html", 1_000).unwrap();
        let mut host = BrowserHost::new().with_preview_signer(signer);
        let o = owner("ws", "s1");
        let tab = host.create_tab(NewTab::user(o.clone())).unwrap();
        assert!(matches!(
            host.load_url(&tab.id, &o, &url, 999).unwrap(),
            NavigationVerdict::Preview {
                expires_at: 1_000,
                ..
            }
        ));
        assert_eq!(
            host.tab(&tab.id).unwrap().restore_url.as_deref(),
            Some(url.as_str())
        );
        assert_eq!(
            host.load_url(&tab.id, &o, &url, 1_000).unwrap_err(),
            HostError::NavigationRefused {
                tab_id: tab.id.to_string(),
                refusal: Refusal::PreviewGrant
            }
        );
    }

    fn expect_transition(event: &HostEvent, restore_channel: bool) -> &ResidencyTransitionPayload {
        match (restore_channel, event) {
            (false, HostEvent::BrowserViewSuspend(payload))
            | (true, HostEvent::BrowserViewRestore(payload)) => payload,
            _ => panic!("unexpected transition event: {event:?}"),
        }
    }

    #[test]
    fn residency_full_suspend_restore_timeout_and_failure_flow() {
        let store = Arc::new(MemoryTabStore::new());
        let mut host = BrowserHost::new().with_tab_store(store.clone());
        let o = owner("ws", "s1");
        let tab = host
            .create_tab(NewTab::agent(o.clone()).with_opened_at(5))
            .unwrap();
        let id = tab.id.clone();
        assert_eq!(
            host.attach_guest(attach_params(&tab, 9), 0),
            GuestAttachResult::ok(1)
        );

        // LiveVisible -> report not awake -> LiveBackground (Suspend channel).
        host.report_residency(report_for(&tab, false, true, true), 100, 0)
            .unwrap();
        assert!(host.tab(&id).unwrap().residency.is_live_background());
        let events = host.drain_events();
        assert_eq!(events.len(), 1);
        let payload = expect_transition(&events[0], false);
        assert_eq!(payload.tab_id, id);
        assert_eq!(payload.workspace_key, "ws");
        assert_eq!(payload.remote_session_id, None);
        assert_eq!(payload.session_id, "s1");
        assert_eq!(payload.browser_id, "iab:1");
        assert_eq!(payload.browser_generation, 1);
        assert_eq!(payload.generation, 0);
        assert_eq!(payload.residency, NotifiedResidency::LiveBackground);
        let payload_json = serde_json::to_value(payload).unwrap();
        assert_eq!(payload_json["residency"], "live-background");
        assert_eq!(payload_json["tabId"], id.as_str());
        assert_eq!(payload_json["workspaceKey"], "ws");
        assert_eq!(payload_json["sessionId"], "s1");
        assert_eq!(payload_json["browserId"], "iab:1");
        assert!(payload_json.get("remoteSessionId").is_none());

        // Partially selected / not current task / loading does not wake the tab.
        host.report_residency(report_for(&tab, true, true, false), 110, 0)
            .unwrap();
        assert!(host.tab(&id).unwrap().residency.is_live_background());
        assert_eq!(host.event_count(), 0);

        host.report_residency(report_for(&tab, true, true, true), 120, 0)
            .unwrap();
        assert!(host.tab(&id).unwrap().residency.is_live_visible());
        let events = host.drain_events();
        assert_eq!(events.len(), 1);
        assert_eq!(
            expect_transition(&events[0], false).residency,
            NotifiedResidency::LiveVisible
        );

        // LiveVisible cannot begin suspend; move to background first.
        assert!(host.begin_suspend(&id, 1, 125).unwrap().is_noop());
        host.report_residency(report_for(&tab, false, false, true), 130, 0)
            .unwrap();
        host.drain_events();

        // Stale/equal generation is a no-op.
        assert!(host.begin_suspend(&id, 0, 140).unwrap().is_noop());
        assert!(host.tab(&id).unwrap().residency.is_live_background());

        let eff = host.begin_suspend(&id, 1, 140).unwrap();
        assert_eq!(eff.await_suspend_ready, Some(1));
        assert!(host.tab(&id).unwrap().residency.is_suspend_pending());
        let events = host.drain_events();
        assert_eq!(events.len(), 1);
        let payload = expect_transition(&events[0], false);
        assert_eq!(payload.residency, NotifiedResidency::Suspended);
        assert_eq!(payload.generation, 1);
        assert_eq!(
            host.drain_actions(),
            vec![HostAction::AwaitSuspendReady {
                tab_id: id.clone(),
                generation: 1
            }]
        );

        // Attach while suspend-pending is rejected with recovery requested.
        let mut p = attach_params(&tab, 10);
        p.residency_generation = Some(1);
        assert_eq!(
            host.attach_guest(p, 150),
            GuestAttachResult::rejected(GuestAttachRejectReason::ResidencySuspended, true)
        );
        // Stale suspend-ready is a no-op.
        assert!(host.suspend_ready(&id, 0, 150).unwrap().is_noop());
        assert!(host.suspend_ready(&id, 5, 150).unwrap().is_noop());

        let eff = host.suspend_ready(&id, 1, 150).unwrap();
        assert!(eff.destroy_guest);
        assert!(host.tab(&id).unwrap().residency.is_suspended());
        assert!(host.tab(&id).unwrap().guest.is_none());
        assert!(host.drain_events().is_empty());
        assert_eq!(
            host.drain_actions(),
            vec![HostAction::DestroyGuest {
                tab_id: id.clone(),
                web_contents_id: Some(9)
            }]
        );

        // Suspended rejects attach; stale ensure_resident is a no-op; gen 2 starts restore.
        let mut p = attach_params(&tab, 11);
        p.residency_generation = Some(1);
        assert_eq!(
            host.attach_guest(p, 160),
            GuestAttachResult::rejected(GuestAttachRejectReason::ResidencySuspended, true)
        );
        assert!(host.ensure_resident(&id, &o, 1, 165).unwrap().is_noop());
        assert!(host.tab(&id).unwrap().residency.is_suspended());
        let eff = host.ensure_resident(&id, &o, 2, 170).unwrap();
        assert_eq!(eff.await_attach, Some(2));
        assert!(host.tab(&id).unwrap().residency.is_restoring());
        let events = host.drain_events();
        assert_eq!(events.len(), 1);
        let payload = expect_transition(&events[0], true);
        assert_eq!(payload.residency, NotifiedResidency::Restoring);
        assert_eq!(payload.generation, 2);
        assert_eq!(
            host.drain_actions(),
            vec![HostAction::AwaitAttach {
                tab_id: id.clone(),
                generation: 2
            }]
        );

        // Report during restoring updates display facts without leaving restoring.
        host.report_residency(report_for(&tab, true, true, true), 175, 0)
            .unwrap();
        assert!(host.tab(&id).unwrap().residency.is_restoring());
        assert_eq!(host.event_count(), 0);
        let mut p = attach_params(&tab, 12);
        assert_eq!(
            host.attach_guest(p.clone(), 180),
            GuestAttachResult::rejected(GuestAttachRejectReason::ResidencyGenerationMismatch, true)
        );
        p.residency_generation = Some(1);
        assert_eq!(
            host.attach_guest(p.clone(), 180),
            GuestAttachResult::rejected(GuestAttachRejectReason::ResidencyGenerationMismatch, true)
        );
        p.residency_generation = Some(2);
        assert_eq!(host.attach_guest(p, 180), GuestAttachResult::ok(2));
        assert!(host.tab(&id).unwrap().residency.is_live_visible());
        assert_eq!(
            host.tab(&id)
                .unwrap()
                .guest
                .as_ref()
                .unwrap()
                .web_contents_id,
            12
        );
        let events = host.drain_events();
        assert_eq!(events.len(), 1);
        let payload = expect_transition(&events[0], true);
        assert_eq!(payload.residency, NotifiedResidency::LiveVisible);
        assert_eq!(payload.generation, 2);
        assert_eq!(
            host.drain_actions(),
            vec![HostAction::CancelRestoreTimer { tab_id: id.clone() }]
        );

        // Suspend via timeout (gen 3) force-destroys the guest.
        host.report_residency(report_for(&tab, false, false, true), 200, 0)
            .unwrap();
        host.drain_events();
        host.begin_suspend(&id, 3, 210).unwrap();
        host.drain_events();
        host.drain_actions();
        assert!(host.suspend_timed_out(&id, 2, 220).unwrap().is_noop());
        let eff = host.suspend_timed_out(&id, 3, 220).unwrap();
        assert!(eff.destroy_guest);
        assert!(host.tab(&id).unwrap().residency.is_suspended());
        assert!(host.drain_events().is_empty());
        assert_eq!(
            host.drain_actions(),
            vec![HostAction::DestroyGuest {
                tab_id: id.clone(),
                web_contents_id: Some(12)
            }]
        );

        // Restore gen 4 then timeout: Restore-channel suspended notify + destroy + cancel timer.
        host.ensure_resident(&id, &o, 4, 230).unwrap();
        host.drain_events();
        host.drain_actions();
        assert!(host.restore_timed_out(&id, 3, 240).unwrap().is_noop());
        let eff = host.restore_timed_out(&id, 4, 240).unwrap();
        assert!(eff.destroy_guest);
        assert!(host.tab(&id).unwrap().residency.is_suspended());
        let events = host.drain_events();
        let payload = expect_transition(&events[0], true);
        assert_eq!(payload.residency, NotifiedResidency::Suspended);
        assert_eq!(payload.generation, 4);
        assert_eq!(
            host.drain_actions(),
            vec![
                HostAction::DestroyGuest {
                    tab_id: id.clone(),
                    web_contents_id: None
                },
                HostAction::CancelRestoreTimer { tab_id: id.clone() },
            ]
        );

        // Restore gen 5 then failure: back to suspended with Restore-channel notify.
        host.ensure_resident(&id, &o, 5, 250).unwrap();
        host.drain_events();
        host.drain_actions();
        let eff = host.restore_failed(&id, 260).unwrap();
        assert!(eff.destroy_guest);
        assert!(host.tab(&id).unwrap().residency.is_suspended());
        let events = host.drain_events();
        let payload = expect_transition(&events[0], true);
        assert_eq!(payload.residency, NotifiedResidency::Suspended);
        assert_eq!(payload.generation, 5);
        assert_eq!(
            host.drain_actions(),
            vec![
                HostAction::DestroyGuest {
                    tab_id: id.clone(),
                    web_contents_id: None
                },
                HostAction::CancelRestoreTimer { tab_id: id.clone() },
            ]
        );

        // Races after close are no-ops for renderer readiness/timeouts.
        host.drain_actions();
        host.close_tab(&id, &o).unwrap();
        host.drain_events();
        host.drain_actions();
        let ghost = TabId::new("ghost").unwrap();
        assert!(host.suspend_ready(&ghost, 1, 300).unwrap().is_noop());
        assert!(host.suspend_timed_out(&ghost, 1, 300).unwrap().is_noop());
        assert!(host.restore_failed(&ghost, 300).unwrap().is_noop());
        assert!(host.restore_timed_out(&ghost, 1, 300).unwrap().is_noop());
        assert!(host.suspend_ready(&id, 6, 300).unwrap().is_noop());
        assert!(host.suspend_timed_out(&id, 6, 300).unwrap().is_noop());
        assert!(host.restore_failed(&id, 300).unwrap().is_noop());
        assert!(host.restore_timed_out(&id, 6, 300).unwrap().is_noop());
        assert!(host.begin_suspend(&ghost, 1, 300).is_err());
        assert!(host.ensure_resident(&id, &o, 7, 300).is_err());
    }

    #[test]
    fn report_residency_sanitizes_metadata_and_persists() {
        let store = Arc::new(MemoryTabStore::new());
        let mut host = BrowserHost::new().with_tab_store(store.clone());
        let o = owner("ws", "s1");
        let tab = host.create_tab(NewTab::user(o)).unwrap();
        let mut r = report_for(&tab, true, true, true);
        r.restore_url = Some("file:///etc/passwd".into());
        r.title = Some(" Title\u{202e}\u{0007} ".into());
        r.favicon_url = Some("javascript:alert(1)".into());
        host.report_residency(r, 10, 0).unwrap();
        let current = host.tab(&tab.id).unwrap();
        assert_eq!(current.restore_url, None);
        assert_eq!(current.title.as_deref(), Some("Title"));
        assert_eq!(current.favicon_url, None);
        let persisted = store.get(&tab.id).unwrap().unwrap();
        assert_eq!(persisted.shell.restore_url, None);
        assert_eq!(persisted.shell.title.as_deref(), Some("Title"));
        assert_eq!(persisted.shell.favicon_url, None);

        let mut r = report_for(&tab, true, true, true);
        r.restore_url = Some("https://example.com/page".into());
        r.favicon_url = Some("https://example.com/favicon.ico".into());
        r.title = Some(String::new());
        host.report_residency(r, 20, 0).unwrap();
        let current = host.tab(&tab.id).unwrap();
        assert_eq!(
            current.restore_url.as_deref(),
            Some("https://example.com/page")
        );
        assert_eq!(current.title, None);
        assert_eq!(
            current.favicon_url.as_deref(),
            Some("https://example.com/favicon.ico")
        );
        let persisted = store.get(&tab.id).unwrap().unwrap();
        assert_eq!(
            persisted.shell.restore_url.as_deref(),
            Some("https://example.com/page")
        );
        assert_eq!(persisted.shell.title, None);
        assert_eq!(
            persisted.shell.favicon_url.as_deref(),
            Some("https://example.com/favicon.ico")
        );

        // Empty strings clear restore metadata rather than storing an unusable slot.
        let mut r = report_for(&tab, true, true, true);
        r.restore_url = Some(String::new());
        r.favicon_url = Some(String::new());
        host.report_residency(r, 30, 0).unwrap();
        assert_eq!(host.tab(&tab.id).unwrap().restore_url, None);
        assert_eq!(host.tab(&tab.id).unwrap().favicon_url, None);
    }

    #[test]
    fn promote_draft_tabs_upgrades_owner_and_persists() {
        let store = Arc::new(MemoryTabStore::new());
        let mut host = BrowserHost::new().with_tab_store(store.clone());
        let draft_owner = owner("ws", DRAFT_SESSION_ID);
        let draft1 = host
            .create_tab(NewTab::user(draft_owner.clone()).with_opened_at(1))
            .unwrap();
        let draft2 = host
            .create_tab(NewTab::user(draft_owner.clone()).with_opened_at(2))
            .unwrap();
        let scoped = host.create_tab(NewTab::user(owner("ws", "s1"))).unwrap();
        let other_ws = host
            .create_tab(NewTab::user(owner("ws-other", DRAFT_SESSION_ID)))
            .unwrap();
        let other_win = host
            .create_tab(NewTab::user(scope("win2", "ws", None, DRAFT_SESSION_ID)))
            .unwrap();
        let remote_tab = host
            .create_tab(NewTab::user(scope(
                "main",
                "ws",
                Some("r1"),
                DRAFT_SESSION_ID,
            )))
            .unwrap();

        let promoted = host
            .promote_draft_tabs(
                &[draft1.id.clone(), draft2.id.clone()],
                "main",
                "ws",
                None,
                "s1",
            )
            .unwrap();
        assert_eq!(promoted, vec![draft1.id.clone(), draft2.id.clone()]);
        assert_eq!(host.tab(&draft1.id).unwrap().owner.session_id, "s1");
        assert_eq!(host.tab(&draft2.id).unwrap().owner.session_id, "s1");
        assert_eq!(
            store.get(&draft1.id).unwrap().unwrap().shell.session_id,
            "s1"
        );
        assert_eq!(
            store.get(&draft2.id).unwrap().unwrap().shell.session_id,
            "s1"
        );

        // Already promoted / scoped to this session is skipped; duplicates are deduped.
        assert!(host
            .promote_draft_tabs(
                &[draft1.id.clone(), draft1.id.clone(), scoped.id.clone()],
                "main",
                "ws",
                None,
                "s1"
            )
            .unwrap()
            .is_empty());
        // Scoped tab cannot be stolen by a different session.
        assert_eq!(
            host.promote_draft_tabs(std::slice::from_ref(&scoped.id), "main", "ws", None, "s2")
                .unwrap_err(),
            HostError::SessionMismatch {
                tab_id: scoped.id.to_string(),
                expected: "s1".into(),
                actual: Some("s2".into()),
            }
        );
        assert!(matches!(
            host.promote_draft_tabs(
                std::slice::from_ref(&other_win.id),
                "main",
                "ws",
                None,
                "s1"
            )
            .unwrap_err(),
            HostError::WindowMismatch { .. }
        ));
        assert!(matches!(
            host.promote_draft_tabs(std::slice::from_ref(&other_ws.id), "main", "ws", None, "s1")
                .unwrap_err(),
            HostError::WorkspaceMismatch { .. }
        ));
        assert_eq!(
            host.promote_draft_tabs(
                std::slice::from_ref(&remote_tab.id),
                "main",
                "ws",
                None,
                "s1"
            )
            .unwrap_err(),
            HostError::RemoteSessionMismatch {
                tab_id: remote_tab.id.to_string(),
                expected: Some("r1".into()),
                actual: None,
            }
        );
        assert_eq!(
            host.promote_draft_tabs(
                std::slice::from_ref(&remote_tab.id),
                "main",
                "ws",
                Some("r1"),
                "s1"
            )
            .unwrap(),
            vec![remote_tab.id.clone()]
        );
        assert!(matches!(
            host.promote_draft_tabs(
                std::slice::from_ref(&other_ws.id),
                "main",
                "ws-other",
                None,
                DRAFT_SESSION_ID
            ),
            Err(HostError::InvalidRequest(_))
        ));

        // Unknown and destroyed ids are skipped.
        let missing = TabId::new("missing").unwrap();
        let destroyed = host.create_tab(NewTab::user(draft_owner)).unwrap();
        host.mark_tab_destroyed(&destroyed.id).unwrap();
        assert!(host
            .promote_draft_tabs(&[missing, destroyed.id.clone()], "main", "ws", None, "s1")
            .unwrap()
            .is_empty());
    }

    fn persisted_shell(
        id: &str,
        window: &str,
        workspace: &str,
        remote: Option<&str>,
        session: &str,
        opened_at: u64,
    ) -> PersistedTab {
        PersistedTab::new(
            window,
            RestoredTabShell {
                tab_id: TabId::new(id).unwrap(),
                workspace_key: workspace.to_owned(),
                remote_session_id: remote.map(str::to_owned),
                session_id: session.to_owned(),
                browser_id: "iab:50".to_owned(),
                browser_generation: 1,
                origin: TabOrigin::Agent,
                restore_url: Some("https://example.com/restore".to_owned()),
                title: Some(format!("Shell {id}")),
                favicon_url: None,
                opened_at,
                last_selected_at: None,
            },
        )
    }

    #[test]
    fn restore_tabs_cross_restart_restores_shells_without_guests() {
        let store = Arc::new(MemoryTabStore::new());
        let o = owner("ws1", "s1");
        let user_id;
        let agent_id;
        {
            let mut host = BrowserHost::new().with_tab_store(store.clone());
            let user = host
                .create_tab(
                    NewTab::user(o.clone())
                        .with_opened_at(10)
                        .with_title("User")
                        .with_restore_url("https://example.com/u")
                        .with_last_selected_at(15),
                )
                .unwrap();
            user_id = user.id.clone();
            let agent = host
                .create_tab(
                    NewTab::agent(o.clone())
                        .with_opened_at(20)
                        .with_title("Agent")
                        .with_restore_url("https://example.com/a"),
                )
                .unwrap();
            agent_id = agent.id.clone();
            let report = ResidencyReport {
                owner: o.clone(),
                tab_id: agent.id.clone(),
                selected: true,
                visible: true,
                current_task: true,
                loading: false,
                restore_url: Some("https://example.com/a2".into()),
                title: Some("Agent 2".into()),
                favicon_url: Some("https://example.com/f.ico".into()),
            };
            host.report_residency(report, 30, 0).unwrap();
            let closed = host
                .create_tab(NewTab::user(o.clone()).with_opened_at(30))
                .unwrap();
            host.close_tab(&closed.id, &o).unwrap();
            // Other scopes remain persisted but must not be returned for ws1/s1.
            host.create_tab(NewTab::agent(owner("ws1", "s2")).with_opened_at(40))
                .unwrap();
            host.create_tab(NewTab::agent(owner("ws2", "s1")).with_opened_at(50))
                .unwrap();
            host.create_tab(NewTab::agent(scope("win2", "ws1", None, "s1")).with_opened_at(60))
                .unwrap();
            host.create_tab(
                NewTab::agent(scope("main", "ws1", Some("r1"), "s1")).with_opened_at(70),
            )
            .unwrap();
            // A tampered/unsanitized row written directly to storage.
            let bad_shell = RestoredTabShell {
                tab_id: TabId::new("persisted-bad").unwrap(),
                workspace_key: "ws1".into(),
                remote_session_id: None,
                session_id: "s1".into(),
                browser_id: "iab:99".into(),
                browser_generation: 3,
                origin: TabOrigin::User,
                restore_url: Some("file:///etc/passwd".into()),
                title: Some(" Bad\u{202e} ".into()),
                favicon_url: Some("javascript:alert(1)".into()),
                opened_at: 5,
                last_selected_at: None,
            };
            store.save(&PersistedTab::new("main", bad_shell)).unwrap();
        }

        let mut host = BrowserHost::new().with_tab_store(store.clone());
        let request = RestoreTabsRequest {
            window_label: "main".into(),
            workspace_key: "ws1".into(),
            remote_session_id: None,
            session_id: Some("s1".into()),
        };
        let shells = host.restore_tabs(request.clone(), 0).unwrap();
        let ids: Vec<TabId> = shells.iter().map(|shell| shell.tab_id.clone()).collect();
        let bad_id = TabId::new("persisted-bad").unwrap();
        assert_eq!(ids, vec![bad_id.clone(), user_id.clone(), agent_id.clone()]);
        assert_eq!(host.tab_count(), 3);
        assert_eq!(host.event_count(), 0);

        // Restored tabs are logical shells only: suspended, no guest, not mounted.
        for shell in &shells {
            let tab = host.tab(&shell.tab_id).unwrap();
            assert!(tab.residency.is_suspended());
            assert_eq!(tab.residency.as_str(), "suspended");
            assert!(tab.guest.is_none());
            assert!(!tab.selected && !tab.visible && !tab.current_task && !tab.loading);
            assert!(!tab.destroyed);
        }
        let bad = host.tab(&bad_id).unwrap();
        assert_eq!(bad.restore_url, None);
        assert_eq!(bad.title.as_deref(), Some("Bad"));
        assert_eq!(bad.favicon_url, None);
        assert_eq!(bad.browser_generation, 3);
        let bad_persisted = store.get(&bad_id).unwrap().unwrap();
        assert_eq!(bad_persisted.shell.restore_url, None);
        assert_eq!(bad_persisted.shell.title.as_deref(), Some("Bad"));
        assert_eq!(bad_persisted.shell.favicon_url, None);

        let agent_shell = shells.iter().find(|s| s.tab_id == agent_id).unwrap();
        assert_eq!(agent_shell.title.as_deref(), Some("Agent 2"));
        assert_eq!(
            agent_shell.restore_url.as_deref(),
            Some("https://example.com/a2")
        );
        assert_eq!(
            agent_shell.favicon_url.as_deref(),
            Some("https://example.com/f.ico")
        );
        assert_eq!(agent_shell.browser_generation, 1);
        assert_eq!(agent_shell.origin, TabOrigin::Agent);
        assert_eq!(agent_shell.session_id, "s1");
        assert_eq!(agent_shell.remote_session_id, None);
        let user_shell = shells.iter().find(|s| s.tab_id == user_id).unwrap();
        assert_eq!(user_shell.title.as_deref(), Some("User"));
        assert_eq!(user_shell.last_selected_at, Some(15));

        // Restoring again is idempotent while the shells are live in the host.
        assert!(host.restore_tabs(request, 0).unwrap().is_empty());

        // A restored suspended tab restores on selection via ensure_resident + attach_guest.
        let restored_agent = host.tab(&agent_id).unwrap().clone();
        host.report_residency(report_for(&restored_agent, true, true, true), 100, 0)
            .unwrap();
        assert!(host.tab(&agent_id).unwrap().residency.is_suspended());
        let eff = host.ensure_resident(&agent_id, &o, 1, 110).unwrap();
        assert_eq!(eff.await_attach, Some(1));
        assert!(host.tab(&agent_id).unwrap().residency.is_restoring());
        let events = host.drain_events();
        assert_eq!(events.len(), 1);
        assert_eq!(
            expect_transition(&events[0], true).residency,
            NotifiedResidency::Restoring
        );
        let mut p = attach_params(&restored_agent, 501);
        p.residency_generation = Some(1);
        assert_eq!(host.attach_guest(p, 120), GuestAttachResult::ok(1));
        assert!(host.tab(&agent_id).unwrap().residency.is_live_visible());
        let events = host.drain_events();
        let payload = expect_transition(&events[0], true);
        assert_eq!(payload.residency, NotifiedResidency::LiveVisible);
        assert_eq!(payload.generation, 1);

        // Session filter: None restores every session in the workspace but still scopes to
        // window/workspace/remote session.
        let mut host_all = BrowserHost::new().with_tab_store(store.clone());
        let all = host_all
            .restore_tabs(
                RestoreTabsRequest {
                    window_label: "main".into(),
                    workspace_key: "ws1".into(),
                    remote_session_id: None,
                    session_id: None,
                },
                0,
            )
            .unwrap();
        assert_eq!(all.len(), 4);
        assert!(all.iter().any(|s| s.session_id == "s2"));

        let mut host_remote = BrowserHost::new().with_tab_store(store.clone());
        let remote = host_remote
            .restore_tabs(
                RestoreTabsRequest {
                    window_label: "main".into(),
                    workspace_key: "ws1".into(),
                    remote_session_id: Some("r1".into()),
                    session_id: Some("s1".into()),
                },
                0,
            )
            .unwrap();
        assert_eq!(remote.len(), 1);
        assert_eq!(remote[0].remote_session_id.as_deref(), Some("r1"));

        let mut host_win = BrowserHost::new().with_tab_store(store.clone());
        let win2 = host_win
            .restore_tabs(
                RestoreTabsRequest {
                    window_label: "win2".into(),
                    workspace_key: "ws1".into(),
                    remote_session_id: None,
                    session_id: Some("s1".into()),
                },
                0,
            )
            .unwrap();
        assert_eq!(win2.len(), 1);

        let mut host_empty = BrowserHost::new();
        assert!(host_empty
            .restore_tabs(
                RestoreTabsRequest {
                    window_label: "main".into(),
                    workspace_key: "ws1".into(),
                    remote_session_id: None,
                    session_id: None,
                },
                0,
            )
            .unwrap()
            .is_empty());
        assert!(matches!(
            host_empty.restore_tabs(
                RestoreTabsRequest {
                    window_label: "".into(),
                    workspace_key: "ws1".into(),
                    remote_session_id: None,
                    session_id: None,
                },
                0
            ),
            Err(HostError::InvalidScope(OwnerScopeError::InvalidWindowLabel))
        ));
        assert!(matches!(
            host_empty.restore_tabs(
                RestoreTabsRequest {
                    window_label: "main".into(),
                    workspace_key: "".into(),
                    remote_session_id: None,
                    session_id: None,
                },
                0
            ),
            Err(HostError::InvalidScope(
                OwnerScopeError::InvalidWorkspaceKey
            ))
        ));
    }

    #[test]
    fn restore_tabs_filters_orphans_and_reports_recovery_orphan() {
        let store = Arc::new(MemoryTabStore::new());
        let o = owner("ws", "s1");
        let mut host = BrowserHost::new().with_tab_store(store.clone());

        // 1. Tombstoned id: stale persisted row survives in storage after the tab was closed.
        let closed_tab = host
            .create_tab(NewTab::user(o.clone()).with_opened_at(1))
            .unwrap();
        host.close_tab(&closed_tab.id, &o).unwrap();
        host.drain_events();
        host.drain_actions();
        store
            .save(&persisted_shell(
                closed_tab.id.as_str(),
                "main",
                "ws",
                None,
                "s1",
                2,
            ))
            .unwrap();

        // 2. Conflicting owner: host has a live tab with the same id under another workspace.
        let shared_id = TabId::new("shared").unwrap();
        host.create_tab(
            NewTab::user(owner("ws-other", "s1"))
                .with_id(shared_id.clone())
                .with_opened_at(0),
        )
        .unwrap();
        store
            .save(&persisted_shell("shared", "main", "ws", None, "s1", 3))
            .unwrap();

        // 3. Already live with the same owner: skipped, not an orphan, row preserved.
        let live = host
            .create_tab(NewTab::user(o.clone()).with_opened_at(4))
            .unwrap();

        // 4. Invalid browser id in a matching row.
        let mut bad_browser = persisted_shell("bad-browser", "main", "ws", None, "s1", 5);
        bad_browser.shell.browser_id = "bogus".into();
        store.save(&bad_browser).unwrap();

        // 5. Invalid owner scope in a matching row (empty session id).
        let mut bad_owner = persisted_shell("bad-owner", "main", "ws", None, "", 6);
        bad_owner.shell.workspace_key = "ws".into();
        store.save(&bad_owner).unwrap();

        // 6. Good rows: one scoped session, one draft shell.
        let good = persisted_shell("good", "main", "ws", None, "s1", 10);
        store.save(&good).unwrap();
        let mut draft = persisted_shell("draft-shell", "main", "ws", None, DRAFT_SESSION_ID, 11);
        draft.shell.origin = TabOrigin::User;
        store.save(&draft).unwrap();

        // 7. Rows outside the request scope are left untouched.
        let other_remote = persisted_shell("other-remote", "main", "ws", Some("r1"), "s1", 0);
        store.save(&other_remote).unwrap();
        let other_ws = persisted_shell("other-ws", "main", "ws-other", None, "s1", 0);
        store.save(&other_ws).unwrap();

        let request = RestoreTabsRequest {
            window_label: "main".into(),
            workspace_key: "ws".into(),
            remote_session_id: None,
            session_id: None,
        };
        let shells = host.restore_tabs(request, 0).unwrap();
        let ids: Vec<TabId> = shells.iter().map(|s| s.tab_id.clone()).collect();
        assert_eq!(
            ids,
            vec![
                TabId::new("good").unwrap(),
                TabId::new("draft-shell").unwrap()
            ]
        );
        assert_eq!(shells[1].session_id, DRAFT_SESSION_ID);
        assert_eq!(shells[1].origin, TabOrigin::User);
        assert_eq!(shells[0].opened_at, 10);

        // Orphans were deleted and reported in order via recovery-orphan close events.
        let events = host.drain_events();
        let notifications: Vec<&CloseTabNotification> = events
            .iter()
            .map(|event| match event {
                HostEvent::BrowserViewCloseTab(notification) => notification,
                other => panic!("unexpected event: {other:?}"),
            })
            .collect();
        assert_eq!(notifications.len(), 4);
        assert_eq!(notifications[0].tab_id, closed_tab.id);
        assert_eq!(notifications[1].tab_id, shared_id);
        assert_eq!(notifications[2].tab_id, TabId::new("bad-browser").unwrap());
        assert_eq!(notifications[3].tab_id, TabId::new("bad-owner").unwrap());
        for notification in &notifications {
            assert_eq!(notification.reason, Some(CloseTabReason::RecoveryOrphan));
            assert_eq!(notification.workspace_key.as_deref(), Some("ws"));
            assert_eq!(notification.remote_session_id, None);
        }
        let orphan_json = serde_json::to_value(notifications[0]).unwrap();
        assert_eq!(orphan_json["reason"], "recovery-orphan");
        assert_eq!(orphan_json["sessionId"], "s1");

        assert!(store.get(&closed_tab.id).unwrap().is_none());
        assert!(store.get(&shared_id).unwrap().is_none());
        assert!(store
            .get(&TabId::new("bad-browser").unwrap())
            .unwrap()
            .is_none());
        assert!(store
            .get(&TabId::new("bad-owner").unwrap())
            .unwrap()
            .is_none());
        assert!(store.get(&good.shell.tab_id).unwrap().is_some());
        assert!(store.get(&draft.shell.tab_id).unwrap().is_some());
        assert!(store.get(&live.id).unwrap().is_some());
        assert!(store.get(&other_remote.shell.tab_id).unwrap().is_some());
        assert!(store.get(&other_ws.shell.tab_id).unwrap().is_some());

        // The live conflicting tab in the host was not disturbed.
        assert_eq!(
            host.tab(&shared_id).unwrap().owner.workspace_key,
            "ws-other"
        );
        assert_eq!(host.tab_count(), 4);
    }

    #[test]
    fn restored_tab_shell_serde_shape() {
        let shell = RestoredTabShell {
            tab_id: TabId::new("t1").unwrap(),
            workspace_key: "ws".into(),
            remote_session_id: None,
            session_id: "s1".into(),
            browser_id: "iab:1".into(),
            browser_generation: 2,
            origin: TabOrigin::Agent,
            restore_url: Some("https://example.com/".into()),
            title: Some("T".into()),
            favicon_url: None,
            opened_at: 10,
            last_selected_at: None,
        };
        let value = serde_json::to_value(&shell).unwrap();
        assert_eq!(value["tabId"], "t1");
        assert_eq!(value["workspaceKey"], "ws");
        assert!(value.get("remoteSessionId").is_none());
        assert_eq!(value["sessionId"], "s1");
        assert_eq!(value["browserId"], "iab:1");
        assert_eq!(value["browserGeneration"], 2);
        assert_eq!(value["origin"], "agent");
        assert_eq!(value["restoreUrl"], "https://example.com/");
        assert_eq!(value["title"], "T");
        assert!(value["faviconUrl"].is_null());
        assert_eq!(value["openedAt"], 10);
        assert!(value["lastSelectedAt"].is_null());
        let back: RestoredTabShell = serde_json::from_value(value).unwrap();
        assert_eq!(back, shell);
    }

    #[test]
    fn sqlite_tab_store_persists_shells_across_host_restarts() {
        let dir = tempfile::tempdir().unwrap();
        let profile = dir.path().join("profile");
        fs::create_dir_all(&profile).unwrap();
        let path = profile.join("tabs.sqlite3");
        let o = owner("ws", "s1");
        let tab_id;
        {
            let store = Arc::new(SqliteTabStore::open(&path).unwrap());
            let mut host = BrowserHost::new().with_tab_store(store);
            let tab = host
                .create_tab(NewTab::agent(o.clone()).with_opened_at(1))
                .unwrap();
            tab_id = tab.id.clone();
            let report = ResidencyReport {
                owner: o.clone(),
                tab_id: tab.id.clone(),
                selected: true,
                visible: true,
                current_task: true,
                loading: false,
                restore_url: Some("https://example.com/x".into()),
                title: Some("Persisted".into()),
                favicon_url: None,
            };
            host.report_residency(report, 2, 0).unwrap();
            assert!(matches!(
                host.load_url(&tab.id, &o, "https://example.com/y", 0)
                    .unwrap(),
                NavigationVerdict::Web { .. }
            ));
        }
        let store = Arc::new(SqliteTabStore::open(&path).unwrap());
        let mut host = BrowserHost::new().with_tab_store(store.clone());
        let shells = host
            .restore_tabs(
                RestoreTabsRequest {
                    window_label: "main".into(),
                    workspace_key: "ws".into(),
                    remote_session_id: None,
                    session_id: Some("s1".into()),
                },
                0,
            )
            .unwrap();
        assert_eq!(shells.len(), 1);
        assert_eq!(shells[0].tab_id, tab_id);
        assert_eq!(shells[0].title.as_deref(), Some("Persisted"));
        assert_eq!(
            shells[0].restore_url.as_deref(),
            Some("https://example.com/y")
        );
        assert!(host.tab(&tab_id).unwrap().residency.is_suspended());
        host.close_tab(&tab_id, &o).unwrap();
        assert!(store.list().unwrap().is_empty());
    }

    #[test]
    fn agent_tab_ready_notification_is_one_shot_and_user_tab_never_notifies() {
        let mut host = BrowserHost::new();
        let o = owner("ws", "s1");

        // Human tab: first attach never produces a ready candidate.
        let user = host.create_tab(NewTab::user(o.clone())).unwrap();
        assert!(!user.ready_notified);
        assert_eq!(
            host.attach_guest(attach_params(&user, 10), 0),
            GuestAttachResult::ok(1)
        );
        assert!(!host.tab(&user.id).unwrap().ready_notified);
        assert_eq!(host.ready_notification_count(), 0);
        assert!(host.drain_ready_notifications().is_empty());

        // Agent tab: rejected attaches leave `ready_notified` untouched.
        let agent = host
            .create_tab(
                NewTab::agent(o.clone())
                    .with_browser_generation(3)
                    .with_restore_url("https://example.com/"),
            )
            .unwrap();
        assert_eq!(agent.origin, TabOrigin::Agent);
        assert!(!agent.ready_notified);
        let mut bad = attach_params(&agent, 11);
        bad.workspace_key = Some("ws-other".into());
        assert_eq!(
            host.attach_guest(bad, 10),
            GuestAttachResult::rejected(GuestAttachRejectReason::WorkspaceMismatch, false)
        );
        assert!(!host.tab(&agent.id).unwrap().ready_notified);
        assert_eq!(host.ready_notification_count(), 0);
        assert!(host.drain_ready_notifications().is_empty());

        // First successful attach queues exactly one payload with the contract shape.
        assert_eq!(
            host.attach_guest(attach_params(&agent, 12), 20),
            GuestAttachResult::ok(2)
        );
        assert!(host.tab(&agent.id).unwrap().ready_notified);
        assert_eq!(host.ready_notification_count(), 1);
        let expected = BrowserViewReadyPayload {
            activate: true,
            browser_generation: 3,
            ..BrowserViewReadyPayload::from_tab(&agent)
        };
        assert_eq!(host.peek_ready_notifications().front(), Some(&expected));
        assert_eq!(host.drain_ready_notifications(), vec![expected.clone()]);
        assert_eq!(host.ready_notification_count(), 0);
        let expected_json = serde_json::json!({
            "workspaceKey": "ws",
            "sessionId": "s1",
            "tabId": agent.id.as_str(),
            "browserId": "iab:1",
            "browserGeneration": 3,
            "url": "https://example.com/",
            "loading": false
        });
        assert_eq!(serde_json::to_value(&expected).unwrap(), expected_json);
        assert!(serde_json::to_value(&expected)
            .unwrap()
            .get("remoteSessionId")
            .is_none());

        // Re-attach and detach + re-attach never notify again.
        assert_eq!(
            host.attach_guest(attach_params(&agent, 13), 30),
            GuestAttachResult::ok(3)
        );
        assert_eq!(host.ready_notification_count(), 0);
        assert!(host.detach_guest(&agent.id, 13, &o).unwrap());
        assert_eq!(
            host.attach_guest(attach_params(&agent, 14), 40),
            GuestAttachResult::ok(4)
        );
        assert_eq!(host.ready_notification_count(), 0);
        assert!(host.tab(&agent.id).unwrap().ready_notified);

        // Remote-scope agent tab carries remoteSessionId and round-trips through serde.
        let remote_owner = scope("main", "ws", Some("remote-1"), "s1");
        let remote = host
            .create_tab(NewTab::agent(remote_owner).with_browser_generation(9))
            .unwrap();
        assert_eq!(
            host.attach_guest(attach_params(&remote, 20), 50),
            GuestAttachResult::ok(5)
        );
        let payloads = host.drain_ready_notifications();
        assert_eq!(payloads.len(), 1);
        assert_eq!(payloads[0].remote_session_id.as_deref(), Some("remote-1"));
        let json = serde_json::to_value(&payloads[0]).unwrap();
        assert_eq!(json["remoteSessionId"], "remote-1");
        assert_eq!(json["browserId"], "iab:2");
        assert_eq!(json["browserGeneration"], 9);
        let parsed: BrowserViewReadyPayload = serde_json::from_value(json).unwrap();
        assert_eq!(parsed, payloads[0]);
    }

    #[test]
    fn restored_agent_shell_notifies_ready_once_on_first_restore_attach() {
        let store = Arc::new(MemoryTabStore::new());
        store
            .save(&persisted_shell("agent-shell", "main", "ws", None, "s1", 1))
            .unwrap();
        let mut host = BrowserHost::new().with_tab_store(store);
        let shells = host
            .restore_tabs(
                RestoreTabsRequest {
                    window_label: "main".into(),
                    workspace_key: "ws".into(),
                    remote_session_id: None,
                    session_id: Some("s1".into()),
                },
                0,
            )
            .unwrap();
        assert_eq!(shells.len(), 1);
        let id = shells[0].tab_id.clone();
        let restored = host.tab(&id).unwrap().clone();
        assert_eq!(restored.origin, TabOrigin::Agent);
        assert!(restored.residency.is_suspended());
        assert!(!restored.ready_notified);
        assert_eq!(host.ready_notification_count(), 0);

        host.ensure_resident(&id, &restored.owner, 1, 10).unwrap();
        let mut params = attach_params(&restored, 77);
        params.residency_generation = Some(1);
        assert_eq!(host.attach_guest(params, 20), GuestAttachResult::ok(1));
        assert!(host.tab(&id).unwrap().ready_notified);
        let payloads = host.drain_ready_notifications();
        assert_eq!(
            payloads,
            vec![BrowserViewReadyPayload {
                browser_generation: 1,
                ..BrowserViewReadyPayload::from_tab(&restored)
            }]
        );
        // A later re-attach of the restored tab is still idempotent.
        let mut again = attach_params(&restored, 78);
        again.residency_generation = Some(1);
        assert_eq!(host.attach_guest(again, 30), GuestAttachResult::ok(2));
        assert_eq!(host.ready_notification_count(), 0);
    }

    #[test]
    fn with_permissions_exposes_injected_store_and_drives_evaluation() {
        use crate::permissions::{
            PermissionEvaluation, PermissionKey, PermissionRequest, PermissionScope,
            PermissionState, VisitPermissions,
        };

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("site-permissions.json");
        {
            let mut store = PermissionStore::open(&path).unwrap();
            store
                .set(
                    "https://example.com",
                    PermissionKey::new("camera").unwrap(),
                    PermissionState::Deny,
                )
                .unwrap();
        }
        let store = PermissionStore::open(&path).unwrap();
        let host = BrowserHost::new().with_permissions(store);
        assert_eq!(host.permissions().path(), Some(path.as_path()));
        assert_eq!(
            host.permissions().get(
                "https://example.com",
                &PermissionKey::new("camera").unwrap()
            ),
            Some(PermissionState::Deny)
        );

        let request = PermissionRequest {
            origin: "https://example.com".into(),
            top_origin: "https://example.com".into(),
            kinds: vec![PermissionKey::new("camera").unwrap()],
            agent_driven: false,
            preview: false,
            scope: PermissionScope::Profile,
        };
        assert_eq!(
            host.permissions()
                .evaluate_request(&request, &VisitPermissions::new()),
            PermissionEvaluation::Immediate {
                allow: false,
                dismiss: false,
                persist: true
            }
        );

        // A default host keeps the in-memory store with no kept decisions (Ask).
        let default_host = BrowserHost::new();
        assert!(default_host.permissions().list().is_empty());
        assert_eq!(
            default_host
                .permissions()
                .evaluate_request(&request, &VisitPermissions::new()),
            PermissionEvaluation::Ask
        );
    }

    #[test]
    fn ready_notifications_are_discarded_on_close_destroy_and_explicit_removal() {
        let mut host = BrowserHost::new();
        let o = owner("ws", "s1");
        let first = host.create_tab(NewTab::agent(o.clone())).unwrap();
        let second = host.create_tab(NewTab::agent(o.clone())).unwrap();
        let third = host.create_tab(NewTab::agent(o.clone())).unwrap();
        for (tab, web_contents_id) in [(&first, 100), (&second, 101), (&third, 102)] {
            assert!(host
                .attach_guest(attach_params(tab, web_contents_id), 0)
                .is_ok());
        }
        assert_eq!(host.ready_notification_count(), 3);

        // Explicit per-tab removal drops only the matching candidate and is idempotent.
        assert_eq!(host.discard_ready_notifications_for(&second.id), 1);
        assert_eq!(host.discard_ready_notifications_for(&second.id), 0);
        assert_eq!(host.ready_notification_count(), 2);
        assert!(host
            .peek_ready_notifications()
            .iter()
            .all(|payload| payload.tab_id != second.id));

        // Closing a tab drops its pending candidate before it can be emitted.
        let closed = host.close_tab(&first.id, &o).unwrap();
        assert_eq!(closed.id, first.id);
        assert!(host.is_closed(&first.id));
        assert_eq!(host.ready_notification_count(), 1);
        assert!(host
            .peek_ready_notifications()
            .iter()
            .all(|payload| payload.tab_id != first.id));

        // Destroying a tab drops its pending candidate as well.
        host.mark_tab_destroyed(&third.id).unwrap();
        assert_eq!(host.ready_notification_count(), 0);
        assert!(host.drain_ready_notifications().is_empty());

        // Closed / destroyed tabs cannot queue a new ready candidate on later attaches.
        assert!(!host.attach_guest(attach_params(&first, 103), 1).is_ok());
        assert!(!host.attach_guest(attach_params(&third, 104), 1).is_ok());
        assert_eq!(host.ready_notification_count(), 0);
    }

    #[test]
    fn view_state_url_and_title_sanitization_redacts_credentials() {
        assert_eq!(
            sanitize_view_state_url(Some("https://example.com/page?q=1#frag")),
            Some("https://example.com/page?q=1#frag".to_owned())
        );
        assert_eq!(
            sanitize_view_state_url(Some("https://user:secret@example.com:8443/private?a=1")),
            Some("https://example.com:8443/private?a=1".to_owned())
        );
        assert_eq!(
            sanitize_view_state_url(Some("http://user@example.com/")),
            Some("http://example.com/".to_owned())
        );
        assert_eq!(
            sanitize_view_state_url(Some(" ABOUT:BLANK ")),
            Some("about:blank".to_owned())
        );
        for rejected in [
            None,
            Some(""),
            Some("   "),
            Some("file:///C:/secret.html"),
            Some("javascript:alert(1)"),
            Some("witcode-html://1.a.b/index.html"),
            Some("data:text/html,hi"),
            Some("https://example.com/\nX"),
            Some("https://user:secret@/path"),
            Some("https://@/path"),
        ] {
            assert_eq!(sanitize_view_state_url(rejected), None, "{rejected:?}");
        }
        let redacted = sanitize_view_state_url(Some("https://alice:hunter2@example.com/")).unwrap();
        assert!(!redacted.contains("alice"));
        assert!(!redacted.contains("hunter2"));

        assert_eq!(
            sanitize_view_state_title(Some("  Hello\u{0007}World  ")),
            Some("  HelloWorld  ".to_owned())
        );
        assert_eq!(sanitize_view_state_title(Some("")), None);
        assert_eq!(sanitize_view_state_title(None), None);
        let long = "a".repeat(600);
        assert_eq!(
            sanitize_view_state_title(Some(&long))
                .unwrap()
                .chars()
                .count(),
            256
        );
    }

    #[test]
    fn view_state_payload_shape_scope_and_history_flags() {
        let mut host = BrowserHost::new();
        let scope = scope("main", "ws", Some("remote-1"), "s1");
        let tab = host
            .create_tab(
                NewTab::agent(scope.clone())
                    .with_id(TabId::new("tab-state").unwrap())
                    .with_browser_generation(4)
                    .with_restore_url("https://example.com/initial")
                    .with_title("Next Title"),
            )
            .unwrap();
        assert_eq!(
            host.view_history(&tab.id),
            BrowserViewHistory {
                can_go_back: false,
                can_go_forward: false
            }
        );

        // Loading the same URL does not create a new history entry.
        host.load_url(&tab.id, &scope, "https://example.com/initial", 0)
            .unwrap();
        assert_eq!(host.view_history(&tab.id), BrowserViewHistory::default());
        let payload = host.view_state_payload(&tab.id, false).unwrap();
        assert_eq!(
            payload,
            BrowserViewStatePayload {
                workspace_key: "ws".into(),
                remote_session_id: Some("remote-1".into()),
                session_id: "s1".into(),
                tab_id: tab.id.clone(),
                browser_id: "iab:1".into(),
                browser_generation: 4,
                activate: false,
                url: Some("https://example.com/initial".into()),
                title: Some("Next Title".into()),
                loading: true,
                can_go_back: false,
                can_go_forward: false,
            }
        );
        assert_eq!(
            serde_json::to_value(&payload).unwrap(),
            serde_json::json!({
                "workspaceKey": "ws",
                "remoteSessionId": "remote-1",
                "sessionId": "s1",
                "tabId": "tab-state",
                "browserId": "iab:1",
                "browserGeneration": 4,
                "activate": false,
                "url": "https://example.com/initial",
                "title": "Next Title",
                "loading": true,
                "canGoBack": false,
                "canGoForward": false
            })
        );
        let parsed: BrowserViewStatePayload =
            serde_json::from_value(serde_json::to_value(&payload).unwrap()).unwrap();
        assert_eq!(parsed, payload);

        // A different navigation pushes an entry: canGoBack becomes true.
        host.load_url(&tab.id, &scope, "https://example.com/next", 0)
            .unwrap();
        let payload = host.view_state_payload(&tab.id, true).unwrap();
        assert!(payload.activate);
        assert_eq!(payload.url.as_deref(), Some("https://example.com/next"));
        assert!(payload.can_go_back);
        assert!(!payload.can_go_forward);

        // Credential-bearing URLs are stripped in the emitted payload (never leaked).
        host.tabs.get_mut(&tab.id).unwrap().restore_url =
            Some("https://alice:secret@example.com/path#frag".into());
        let payload = host.view_state_payload(&tab.id, false).unwrap();
        assert_eq!(
            payload.url.as_deref(),
            Some("https://example.com/path#frag")
        );
        let json = serde_json::to_string(&payload).unwrap();
        assert!(!json.contains("alice"));
        assert!(!json.contains("secret@"));

        // Owner without a remote session omits `remoteSessionId`.
        let local = host
            .create_tab(NewTab::agent(owner("ws", "s2")).with_title("Local"))
            .unwrap();
        assert_eq!(
            serde_json::to_value(host.view_state_payload(&local.id, false).unwrap()).unwrap(),
            serde_json::json!({
                "workspaceKey": "ws",
                "sessionId": "s2",
                "tabId": local.id.as_str(),
                "browserId": "iab:2",
                "browserGeneration": 1,
                "activate": false,
                "title": "Local",
                "loading": false,
                "canGoBack": false,
                "canGoForward": false
            })
        );
        assert!(host
            .view_state_payload(&TabId::new("missing").unwrap(), true)
            .is_none());
    }

    #[test]
    fn view_history_tracks_back_forward_reload_rollback_and_cleanup() {
        let mut host = BrowserHost::new();
        let o = owner("ws", "s1");
        let tab = host
            .create_tab(
                NewTab::agent(o.clone())
                    .with_id(TabId::new("tab-history").unwrap())
                    .with_restore_url("https://example.com/a"),
            )
            .unwrap();

        host.load_url(&tab.id, &o, "https://example.com/b", 0)
            .unwrap();
        assert_eq!(
            host.view_history(&tab.id),
            BrowserViewHistory {
                can_go_back: true,
                can_go_forward: false
            }
        );
        assert_eq!(
            host.record_history_step(&tab.id, BrowserHistoryStep::Back)
                .unwrap(),
            BrowserViewHistory {
                can_go_back: false,
                can_go_forward: true
            }
        );
        assert_eq!(
            host.record_history_step(&tab.id, BrowserHistoryStep::Forward)
                .unwrap(),
            BrowserViewHistory {
                can_go_back: true,
                can_go_forward: false
            }
        );

        // Back then a fresh navigation discards the forward stack.
        host.record_history_step(&tab.id, BrowserHistoryStep::Back)
            .unwrap();
        host.load_url(&tab.id, &o, "https://example.com/c", 0)
            .unwrap();
        assert_eq!(
            host.view_history(&tab.id),
            BrowserViewHistory {
                can_go_back: true,
                can_go_forward: false
            }
        );
        // Reload leaves history untouched.
        assert_eq!(
            host.record_history_step(&tab.id, BrowserHistoryStep::Reload)
                .unwrap(),
            BrowserViewHistory {
                can_go_back: true,
                can_go_forward: false
            }
        );

        // explicit restore (rollback path).
        host.set_view_history(
            &tab.id,
            BrowserViewHistory {
                can_go_back: true,
                can_go_forward: true,
            },
        )
        .unwrap();
        assert_eq!(
            host.record_history_step(&tab.id, BrowserHistoryStep::Back)
                .unwrap(),
            BrowserViewHistory {
                can_go_back: false,
                can_go_forward: true
            }
        );

        // Closing clears the tab's history and state payload.
        host.close_tab(&tab.id, &o).unwrap();
        assert_eq!(host.view_history(&tab.id), BrowserViewHistory::default());
        assert!(host.view_state_payload(&tab.id, false).is_none());

        // Destroyed tabs reject history steps and clear tracked history.
        let destroyed = host
            .create_tab(NewTab::agent(o.clone()).with_restore_url("https://example.com/x"))
            .unwrap();
        host.mark_tab_destroyed(&destroyed.id).unwrap();
        assert_eq!(
            host.record_history_step(&destroyed.id, BrowserHistoryStep::Back)
                .unwrap_err(),
            HostError::TabDestroyed(destroyed.id.to_string())
        );
        assert_eq!(
            host.set_view_history(&destroyed.id, BrowserViewHistory::default())
                .unwrap_err(),
            HostError::TabDestroyed(destroyed.id.to_string())
        );
        assert_eq!(
            host.view_history(&destroyed.id),
            BrowserViewHistory::default()
        );
    }
}
