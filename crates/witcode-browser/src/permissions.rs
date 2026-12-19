//! Site permission store: `origin -> permission -> allow|deny`, with JSON persistence at a
//! caller-injected path, RAM-only session decisions, per-tab visit decisions, and the permission
//! decision matrix ported from opencode's `browser-pane/src/prompts/{store,permission,host}.rs`
//! and WitCode's `EmbeddedBrowserSitePermissionsSnapshot` contract.
//!
//! Security rules:
//! - Only trustworthy origins (`https:`, loopback `http:` such as `localhost`, `*.localhost`,
//!   `127.0.0.0/8`, `[::1]`) are ever persisted. Preview origins, whitespace/control-tainted
//!   origins and userinfo-bearing origins are rejected.
//! - `Session` scoped decisions live only in memory until cleared or the app quits.
//! - `VisitOnly` scopes never read or persist kept decisions.
//! - `dismiss` / `cancel` record nothing, so the site can ask again.
//! - Agent-driven tabs never persist permission grants and never inherit kept user permissions.

use std::collections::{BTreeMap, HashMap};
use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::url_policy::{destination_origin, loopback_host, PREVIEW_SCHEME};

/// Permission type for camera access.
pub const PERM_CAMERA: &str = "camera";
/// Permission type for microphone access.
pub const PERM_MICROPHONE: &str = "microphone";
/// Permission type for geolocation.
pub const PERM_GEOLOCATION: &str = "geolocation";
/// opencode's name for geolocation (`PermissionKind::Location`).
pub const PERM_LOCATION: &str = "location";
/// Permission type for notifications.
pub const PERM_NOTIFICATIONS: &str = "notifications";
/// Permission type for reading the clipboard.
pub const PERM_CLIPBOARD_READ: &str = "clipboard-read";
/// Permission type for sanitized clipboard writes.
pub const PERM_CLIPBOARD_SANITIZED_WRITE: &str = "clipboard-sanitized-write";
/// Permission type for MIDI access.
pub const PERM_MIDI: &str = "midi";
/// WitCode media umbrella permission (microphone + camera).
pub const PERM_MEDIA: &str = "media";
/// Permission type for fullscreen.
pub const PERM_FULLSCREEN: &str = "fullscreen";

const MAX_PERMISSION_KEY_LEN: usize = 64;

/// Validated permission key (for example `camera`, `microphone`, `geolocation`, `notifications`,
/// `clipboard-read`, `media`). Validated as ASCII `[A-Za-z0-9._-]`, 1..=64 characters.
#[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize)]
#[serde(transparent)]
pub struct PermissionKey(String);

impl PermissionKey {
    pub fn new(raw: &str) -> Result<Self, PermissionError> {
        let trimmed = raw.trim();
        if trimmed.is_empty()
            || trimmed.len() > MAX_PERMISSION_KEY_LEN
            || trimmed != raw
            || !trimmed
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
        {
            return Err(PermissionError::InvalidPermission(raw.to_owned()));
        }
        Ok(Self(trimmed.to_owned()))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl std::fmt::Display for PermissionKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl<'de> Deserialize<'de> for PermissionKey {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let raw = String::deserialize(deserializer)?;
        Self::new(&raw).map_err(serde::de::Error::custom)
    }
}

/// Stored site permission state (`"allow"` or `"deny"`, matching the WitCode snapshot contract).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum PermissionState {
    Allow,
    Deny,
}

/// Input state from the settings UI (`"allow" | "deny" | "ask"`; `"ask"` removes the entry).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SitePermissionInput {
    Allow,
    Deny,
    Ask,
}

impl SitePermissionInput {
    /// Maps a previously stored profile decision (`None` = no entry) to the settings-UI input
    /// that restores it (used when rolling back a failed store/engine synchronization).
    pub fn from_state(state: Option<PermissionState>) -> Self {
        match state {
            Some(PermissionState::Allow) => Self::Allow,
            Some(PermissionState::Deny) => Self::Deny,
            None => Self::Ask,
        }
    }

    pub fn parse(raw: &str) -> Result<Self, PermissionError> {
        match raw {
            "allow" => Ok(Self::Allow),
            "deny" => Ok(Self::Deny),
            "ask" => Ok(Self::Ask),
            other => Err(PermissionError::InvalidState(other.to_owned())),
        }
    }
}

/// One persisted decision (`SiteDecision` in opencode).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SiteDecision {
    pub origin: String,
    pub permission: PermissionKey,
    pub setting: PermissionState,
}

/// `origin -> permission -> allow|deny` map returned by the settings APIs
/// (`EmbeddedBrowserSitePermissionsSnapshot`).
pub type SitePermissionsSnapshot = BTreeMap<String, BTreeMap<String, PermissionState>>;

/// Partition scope for site permission decisions.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PermissionScope {
    /// Persistent decisions for ordinary (default-context) tabs.
    Profile,
    /// RAM-only decisions for one remote-server context; never written to disk.
    Session(String),
    /// Preview / artifact / private tabs never read or persist kept decisions.
    VisitOnly,
}

/// Browser tab context that determines the permission scope.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum BrowserContext {
    Default,
    RemoteServer { server_id: String },
    Preview,
    Artifact,
    Private,
}

impl PermissionScope {
    pub fn from_context(context: &BrowserContext) -> Self {
        match context {
            BrowserContext::Default => Self::Profile,
            BrowserContext::RemoteServer { server_id } => {
                let sid = server_id.trim();
                if sid.is_empty() {
                    Self::VisitOnly
                } else {
                    Self::Session(sid.to_owned())
                }
            }
            BrowserContext::Preview | BrowserContext::Artifact | BrowserContext::Private => {
                Self::VisitOnly
            }
        }
    }
}

/// Deciding party for permissions.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PermissionDecision {
    AllowAlways,
    AllowSession,
    AllowOnce,
    BlockAlways,
    BlockOnce,
    Dismiss,
    Cancel,
}

/// Immediate evaluation result (`Some((allow, dismiss, persist))` in opencode) or prompt needed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PermissionEvaluation {
    /// Answer without prompting: allow/deny, whether the engine should dismiss (not persist),
    /// and whether the decision should be persisted in Chromium's host content settings.
    Immediate {
        allow: bool,
        dismiss: bool,
        persist: bool,
    },
    /// No kept or visit decision applies; show the permission prompt.
    Ask,
}

/// A permission prompt request evaluated by [`PermissionStore::evaluate_request`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PermissionRequest {
    pub origin: String,
    pub top_origin: String,
    pub kinds: Vec<PermissionKey>,
    pub agent_driven: bool,
    pub preview: bool,
    pub scope: PermissionScope,
}

/// Result of answering a permission prompt.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PermissionResolution {
    pub allow: bool,
    pub dismiss: bool,
    pub persist: bool,
}

/// Per-tab in-memory ("visit") permission decisions. Dropped when the tab closes or its context
/// navigates away; never persisted.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct VisitPermissions {
    map: HashMap<(String, PermissionKey), PermissionState>,
}

impl VisitPermissions {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn get(&self, origin: &str, permission: &PermissionKey) -> Option<PermissionState> {
        self.map
            .get(&(origin.to_owned(), permission.clone()))
            .copied()
    }

    pub fn insert(&mut self, origin: String, permission: PermissionKey, state: PermissionState) {
        self.map.insert((origin, permission), state);
    }

    pub fn remove(&mut self, origin: &str, permission: &PermissionKey) -> Option<PermissionState> {
        self.map.remove(&(origin.to_owned(), permission.clone()))
    }

    pub fn remove_origin(&mut self, origin: &str) -> usize {
        let before = self.map.len();
        self.map.retain(|(o, _), _| o != origin);
        before - self.map.len()
    }

    pub fn clear(&mut self) {
        self.map.clear();
    }

    pub fn is_empty(&self) -> bool {
        self.map.is_empty()
    }

    pub fn len(&self) -> usize {
        self.map.len()
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Error)]
pub enum PermissionError {
    #[error("site permission store I/O failed")]
    Store { path: PathBuf, message: String },
    #[error("invalid permission key")]
    InvalidPermission(String),
    #[error("invalid permission state")]
    InvalidState(String),
    #[error("origin is not trustworthy and cannot be saved")]
    UntrustedOrigin(String),
    #[error("preview origin cannot be saved")]
    PreviewOrigin(String),
    #[error("invalid permission scope")]
    InvalidScope(String),
}

fn store_error(path: &Path, err: io::Error) -> PermissionError {
    PermissionError::Store {
        path: path.to_path_buf(),
        message: err.to_string(),
    }
}

/// Whether `origin` uses the local preview scheme (`witcode-html:`).
pub fn is_preview_origin(origin: &str) -> bool {
    let trimmed = origin.trim();
    let prefix = format!("{PREVIEW_SCHEME}:");
    trimmed.len() >= prefix.len()
        && trimmed.as_bytes()[..prefix.len()].eq_ignore_ascii_case(prefix.as_bytes())
}

/// Canonical `scheme://host[:port]` for an `http:`/`https:` origin without credentials.
pub fn canonical_origin(origin: &str) -> Option<String> {
    let trimmed = origin.trim();
    if trimmed.is_empty() || trimmed.chars().any(|c| c.is_whitespace() || c.is_control()) {
        return None;
    }
    destination_origin(trimmed)
}

fn preview_origin_valid(origin: &str) -> bool {
    let trimmed = origin.trim();
    let rest = trimmed.get(PREVIEW_SCHEME.len() + 1..).unwrap_or_default();
    let Some(authority_rest) = rest.strip_prefix("//") else {
        return false;
    };
    let authority = authority_rest
        .split(['/', '?', '#'])
        .next()
        .unwrap_or_default();
    !authority.is_empty()
        && !authority.contains('@')
        && !authority.contains('\\')
        && !authority
            .chars()
            .any(|c| c.is_whitespace() || c.is_control())
}

/// Whether `origin` is a secure context eligible for site permissions: `https:`, `witcode-html:`
/// preview origins, or loopback `http:` (`localhost`, `*.localhost`, `127.*`, `[::1]`). Rejects
/// userinfo, bare `.localhost`, and non-loopback `http:` origins.
pub fn trustworthy_origin(origin: &str) -> bool {
    let trimmed = origin.trim();
    if trimmed.is_empty() || trimmed.chars().any(|c| c.is_whitespace() || c.is_control()) {
        return false;
    }
    if is_preview_origin(trimmed) {
        return preview_origin_valid(trimmed);
    }
    let Some(norm) = canonical_origin(trimmed) else {
        return false;
    };
    let Some((scheme, rest)) = norm.split_once("://") else {
        return false;
    };
    if scheme.eq_ignore_ascii_case("https") {
        return true;
    }
    if !scheme.eq_ignore_ascii_case("http") {
        return false;
    }
    let host = if rest.starts_with('[') {
        rest.split_once(']')
            .map_or(rest, |(h, _)| &rest[..=h.len()])
    } else {
        rest.split(':').next().unwrap_or(rest)
    };
    loopback_host(host)
}

/// Normalizes an origin for persistence; returns `None` for preview, untrusted, or invalid origins.
pub fn persistable_origin(origin: &str) -> Option<String> {
    let trimmed = origin.trim();
    if trimmed.is_empty() || is_preview_origin(trimmed) {
        return None;
    }
    let norm = canonical_origin(trimmed)?;
    trustworthy_origin(&norm).then_some(norm)
}

/// Validates and normalizes a site-permission origin supplied by the settings UI
/// (`setEmbeddedBrowserSitePermission` / `resetEmbeddedBrowserSitePermission`). Rejects preview
/// and non-trustworthy/malformed origins using the same rules and error variants as persistence.
pub fn validate_site_permission_origin(raw: &str) -> Result<String, PermissionError> {
    persistable_origin(raw).ok_or_else(|| origin_error(raw, ""))
}

fn lookup_origin(origin: &str) -> String {
    canonical_origin(origin).unwrap_or_else(|| origin.trim().to_owned())
}

static WRITE_SEQ: AtomicU64 = AtomicU64::new(1);

#[derive(Debug, Default)]
pub struct PermissionStore {
    path: Option<PathBuf>,
    decisions: Vec<SiteDecision>,
    session_decisions: HashMap<(String, String, PermissionKey), PermissionState>,
    pending_resets: Vec<(String, PermissionKey)>,
}

impl PermissionStore {
    /// In-memory-only store (nothing is written to disk).
    pub fn in_memory() -> Self {
        Self::default()
    }

    /// Opens (or initializes) a JSON-backed store at `path`. A missing file starts empty; a
    /// malformed or unreadable file is an error so callers never silently drop saved revocations.
    pub fn open(path: impl Into<PathBuf>) -> Result<Self, PermissionError> {
        let path = path.into();
        let decisions = load_decisions(&path)?;
        Ok(Self {
            path: Some(path),
            decisions,
            session_decisions: HashMap::new(),
            pending_resets: Vec::new(),
        })
    }

    pub fn path(&self) -> Option<&Path> {
        self.path.as_deref()
    }

    /// Profile decisions in insertion order.
    pub fn list(&self) -> &[SiteDecision] {
        &self.decisions
    }

    /// Snapshot in `origin -> permission -> allow|deny` shape for the settings UI.
    pub fn snapshot(&self) -> SitePermissionsSnapshot {
        let mut snapshot = SitePermissionsSnapshot::new();
        for decision in &self.decisions {
            snapshot
                .entry(decision.origin.clone())
                .or_default()
                .insert(decision.permission.as_str().to_owned(), decision.setting);
        }
        snapshot
    }

    pub fn get(&self, origin: &str, permission: &PermissionKey) -> Option<PermissionState> {
        let origin = lookup_origin(origin);
        self.decisions
            .iter()
            .find(|d| d.origin == origin && d.permission == *permission)
            .map(|d| d.setting)
    }

    pub fn has_any_allowed(&self, permission: &PermissionKey) -> bool {
        self.decisions
            .iter()
            .any(|d| d.permission == *permission && d.setting == PermissionState::Allow)
            || self
                .session_decisions
                .iter()
                .any(|((_, _, p), s)| p == permission && *s == PermissionState::Allow)
    }

    /// Looks up a decision strictly inside `scope`: `Profile` persisted, `Session(server_id)` in
    /// RAM per remote server, `VisitOnly` never inherits.
    pub fn get_scoped(
        &self,
        scope: &PermissionScope,
        origin: &str,
        permission: &PermissionKey,
    ) -> Option<PermissionState> {
        match scope {
            PermissionScope::Profile => self.get(origin, permission),
            PermissionScope::Session(server_id) => {
                let sid = server_id.trim();
                if sid.is_empty() {
                    return None;
                }
                let origin = lookup_origin(origin);
                self.session_decisions
                    .get(&(sid.to_owned(), origin, permission.clone()))
                    .copied()
            }
            PermissionScope::VisitOnly => None,
        }
    }

    fn queue_reset_list(
        resets: &mut Vec<(String, PermissionKey)>,
        origin: &str,
        permission: &PermissionKey,
    ) {
        let pair = (origin.to_owned(), permission.clone());
        if !resets.contains(&pair) {
            resets.push(pair);
        }
    }

    fn apply_profile_decision(
        decisions: &mut Vec<SiteDecision>,
        resets: &mut Vec<(String, PermissionKey)>,
        origin: String,
        permission: PermissionKey,
        setting: PermissionState,
    ) {
        if let Some(index) = decisions
            .iter()
            .position(|d| d.origin == origin && d.permission == permission)
        {
            if decisions[index].setting != setting {
                Self::queue_reset_list(resets, &origin, &permission);
                decisions[index].setting = setting;
            }
        } else {
            decisions.push(SiteDecision {
                origin,
                permission,
                setting,
            });
        }
    }

    fn persist_decisions(&self, decisions: &[SiteDecision]) -> Result<(), PermissionError> {
        let Some(path) = &self.path else {
            return Ok(());
        };
        let mut sorted = decisions.to_vec();
        sorted.sort_by(|a, b| {
            a.origin
                .cmp(&b.origin)
                .then_with(|| a.permission.cmp(&b.permission))
        });
        let json = serde_json::to_string_pretty(&sorted).map_err(|_| PermissionError::Store {
            path: path.clone(),
            message: "failed to serialize site permissions".to_owned(),
        })?;
        write_atomic(path, &json)
    }

    /// Persists a profile-level decision for a trusted, non-preview origin.
    pub fn set(
        &mut self,
        origin: &str,
        permission: PermissionKey,
        setting: PermissionState,
    ) -> Result<(), PermissionError> {
        let Some(normalized) = persistable_origin(origin) else {
            return Err(origin_error(origin, ""));
        };
        let mut next_decisions = self.decisions.clone();
        let mut next_resets = self.pending_resets.clone();
        Self::apply_profile_decision(
            &mut next_decisions,
            &mut next_resets,
            normalized,
            permission,
            setting,
        );
        self.persist_decisions(&next_decisions)?;
        self.decisions = next_decisions;
        self.pending_resets = next_resets;
        Ok(())
    }

    /// Records a decision strictly inside `scope`: `Profile` persists to disk; `Session(server_id)`
    /// stays in RAM until cleared or app quit; `VisitOnly` is ignored.
    pub fn set_scoped(
        &mut self,
        scope: &PermissionScope,
        origin: &str,
        permission: PermissionKey,
        setting: PermissionState,
    ) -> Result<(), PermissionError> {
        let Some(normalized) = persistable_origin(origin) else {
            return Err(origin_error(origin, ""));
        };
        match scope {
            PermissionScope::Profile => self.set(&normalized, permission, setting),
            PermissionScope::Session(server_id) => {
                let sid = server_id.trim();
                if sid.is_empty() {
                    return Err(PermissionError::InvalidScope(
                        "session scope id is empty".to_owned(),
                    ));
                }
                self.session_decisions
                    .insert((sid.to_owned(), normalized, permission), setting);
                Ok(())
            }
            PermissionScope::VisitOnly => Ok(()),
        }
    }

    /// Drops all RAM-only session decisions for `server_id`; returns how many were removed.
    pub fn clear_session(&mut self, server_id: &str) -> usize {
        let sid = server_id.trim();
        if sid.is_empty() {
            return 0;
        }
        let before = self.session_decisions.len();
        self.session_decisions.retain(|(k, _, _), _| k != sid);
        before - self.session_decisions.len()
    }

    /// Removes one profile decision (if present) and queues an engine reset.
    pub fn remove(
        &mut self,
        origin: &str,
        permission: &PermissionKey,
    ) -> Result<bool, PermissionError> {
        let origin = lookup_origin(origin);
        let mut next_decisions = self.decisions.clone();
        let before = next_decisions.len();
        next_decisions.retain(|d| !(d.origin == origin && d.permission == *permission));
        if next_decisions.len() == before {
            return Ok(false);
        }
        let mut next_resets = self.pending_resets.clone();
        Self::queue_reset_list(&mut next_resets, &origin, permission);
        self.persist_decisions(&next_decisions)?;
        self.decisions = next_decisions;
        self.pending_resets = next_resets;
        Ok(true)
    }

    /// Removes every profile decision for `origin`; returns how many were removed.
    pub fn reset_origin(&mut self, origin: &str) -> Result<usize, PermissionError> {
        let origin = lookup_origin(origin);
        let mut next_decisions = self.decisions.clone();
        let mut removed = Vec::new();
        next_decisions.retain(|d| {
            if d.origin == origin {
                removed.push((d.origin.clone(), d.permission.clone()));
                false
            } else {
                true
            }
        });
        if removed.is_empty() {
            return Ok(0);
        }
        let mut next_resets = self.pending_resets.clone();
        for (o, p) in &removed {
            Self::queue_reset_list(&mut next_resets, o, p);
        }
        self.persist_decisions(&next_decisions)?;
        self.decisions = next_decisions;
        self.pending_resets = next_resets;
        Ok(removed.len())
    }

    /// Clears every profile decision; returns how many were removed.
    pub fn clear(&mut self) -> Result<usize, PermissionError> {
        if self.decisions.is_empty() {
            return Ok(0);
        }
        let removed = self.decisions.clone();
        let mut next_resets = self.pending_resets.clone();
        for d in &removed {
            Self::queue_reset_list(&mut next_resets, &d.origin, &d.permission);
        }
        self.persist_decisions(&[])?;
        self.decisions.clear();
        self.pending_resets = next_resets;
        Ok(removed.len())
    }

    /// Settings UI mutation: `"allow" | "deny" | "ask"` for one `(origin, permission)`.
    pub fn set_site_permission(
        &mut self,
        origin: &str,
        permission: &str,
        state: SitePermissionInput,
    ) -> Result<SitePermissionsSnapshot, PermissionError> {
        let permission = PermissionKey::new(permission)?;
        match state {
            SitePermissionInput::Allow => self.set(origin, permission, PermissionState::Allow)?,
            SitePermissionInput::Deny => self.set(origin, permission, PermissionState::Deny)?,
            SitePermissionInput::Ask => {
                self.remove(origin, &permission)?;
            }
        }
        Ok(self.snapshot())
    }

    /// Settings UI mutation: drops every saved permission for one origin.
    pub fn reset_site_permissions_for_origin(
        &mut self,
        origin: &str,
    ) -> Result<SitePermissionsSnapshot, PermissionError> {
        self.reset_origin(origin)?;
        Ok(self.snapshot())
    }

    /// Settings UI mutation: drops every saved permission.
    pub fn clear_site_permissions(&mut self) -> Result<SitePermissionsSnapshot, PermissionError> {
        self.clear()?;
        Ok(self.snapshot())
    }

    /// Drains queued `(origin, permission)` resets to sync into Chromium's host content settings.
    pub fn drain_pending_resets(&mut self) -> Vec<(String, PermissionKey)> {
        std::mem::take(&mut self.pending_resets)
    }

    /// Reloads the persistent profile decisions from disk (for example after Settings edited the
    /// saved JSON). Removed or changed old entries are queued as pending resets. Returns the
    /// changed `(origin, permission)` pairs. On a read/parse error the current decisions are kept.
    pub fn reload_profile(&mut self) -> Result<Vec<(String, PermissionKey)>, PermissionError> {
        let Some(path) = self.path.clone() else {
            return Ok(Vec::new());
        };
        let next = load_decisions(&path)?;
        let mut changed = Vec::new();
        for old in &self.decisions {
            let still_same = next.iter().any(|n| {
                n.origin == old.origin && n.permission == old.permission && n.setting == old.setting
            });
            if !still_same {
                changed.push((old.origin.clone(), old.permission.clone()));
            }
        }
        for pair in &changed {
            Self::queue_reset_list(&mut self.pending_resets, &pair.0, &pair.1);
        }
        self.decisions = next;
        Ok(changed)
    }

    /// Evaluates an incoming permission request against kept and visit decisions.
    pub fn evaluate_request(
        &self,
        request: &PermissionRequest,
        visit: &VisitPermissions,
    ) -> PermissionEvaluation {
        if request.kinds.is_empty()
            || request.origin != request.top_origin
            || !trustworthy_origin(&request.origin)
        {
            return PermissionEvaluation::Immediate {
                allow: false,
                dismiss: true,
                persist: false,
            };
        }
        let is_profile = matches!(request.scope, PermissionScope::Profile);
        let mut all_allowed = true;
        let mut all_kept = true;
        for kind in &request.kinds {
            let kept_val = self.get_scoped(&request.scope, &request.origin, kind);
            let visit_val = visit.get(&request.origin, kind);
            if kept_val == Some(PermissionState::Deny) {
                return PermissionEvaluation::Immediate {
                    allow: false,
                    dismiss: !is_profile,
                    persist: is_profile,
                };
            }
            if visit_val == Some(PermissionState::Deny) {
                return PermissionEvaluation::Immediate {
                    allow: false,
                    dismiss: true,
                    persist: false,
                };
            }
            if kept_val != Some(PermissionState::Allow) {
                all_kept = false;
            }
            // Agent tabs never inherit kept user permissions.
            if request.agent_driven
                || (kept_val != Some(PermissionState::Allow)
                    && visit_val != Some(PermissionState::Allow))
            {
                all_allowed = false;
            }
        }
        if all_allowed {
            return PermissionEvaluation::Immediate {
                allow: true,
                dismiss: false,
                persist: all_kept && is_profile,
            };
        }
        PermissionEvaluation::Ask
    }

    /// Applies a user's answer to a permission prompt, recording profile/session/visit decisions
    /// according to the decision matrix. Returns the reply to send to the engine.
    pub fn answer_permission(
        &mut self,
        request: &PermissionRequest,
        decision: PermissionDecision,
        visit: &mut VisitPermissions,
    ) -> Result<PermissionResolution, PermissionError> {
        let deny_reply = PermissionResolution {
            allow: false,
            dismiss: true,
            persist: false,
        };
        if matches!(
            decision,
            PermissionDecision::Dismiss | PermissionDecision::Cancel
        ) {
            // "Not now" / Escape / cancel keeps nothing so the site can ask again.
            return Ok(deny_reply);
        }
        let allow = matches!(
            decision,
            PermissionDecision::AllowOnce
                | PermissionDecision::AllowAlways
                | PermissionDecision::AllowSession
        );
        let trustworthy =
            trustworthy_origin(&request.origin) && !is_preview_origin(&request.origin);
        let can_keep_profile = !request.agent_driven
            && matches!(request.scope, PermissionScope::Profile)
            && !request.preview
            && trustworthy;
        let can_keep_session = !request.agent_driven
            && matches!(request.scope, PermissionScope::Session(_))
            && !request.preview
            && trustworthy;
        let can_keep = can_keep_profile || can_keep_session;
        let permanent_block =
            matches!(decision, PermissionDecision::BlockAlways) && can_keep_profile;
        let origin = request.origin.clone();

        // Compute the entire answer against local clones first. Profile persistence is a single
        // serialized write; if it fails, no in-memory allow/deny or visit grant is committed
        // (fail-closed: the next request asks again).
        let mut next_decisions = self.decisions.clone();
        let mut next_resets = self.pending_resets.clone();
        let mut next_session = self.session_decisions.clone();
        let mut next_visit = visit.clone();
        let mut profile_changed = false;
        let apply_scoped = |scope: &PermissionScope,
                            setting: PermissionState,
                            decisions: &mut Vec<SiteDecision>,
                            resets: &mut Vec<(String, PermissionKey)>,
                            session: &mut HashMap<
            (String, String, PermissionKey),
            PermissionState,
        >|
         -> Result<bool, PermissionError> {
            match scope {
                PermissionScope::Profile => {
                    let normalized =
                        persistable_origin(&origin).ok_or_else(|| origin_error(&origin, ""))?;
                    for kind in &request.kinds {
                        Self::apply_profile_decision(
                            decisions,
                            resets,
                            normalized.clone(),
                            kind.clone(),
                            setting,
                        );
                    }
                    Ok(!request.kinds.is_empty())
                }
                PermissionScope::Session(server_id) => {
                    let sid = server_id.trim();
                    if sid.is_empty() {
                        return Err(PermissionError::InvalidScope(
                            "session scope id is empty".to_owned(),
                        ));
                    }
                    let normalized =
                        persistable_origin(&origin).ok_or_else(|| origin_error(&origin, ""))?;
                    for kind in &request.kinds {
                        session.insert((sid.to_owned(), normalized.clone(), kind.clone()), setting);
                    }
                    Ok(false)
                }
                PermissionScope::VisitOnly => Ok(false),
            }
        };

        if !(request.agent_driven && allow) {
            match decision {
                PermissionDecision::AllowAlways if can_keep => {
                    profile_changed |= apply_scoped(
                        &request.scope,
                        PermissionState::Allow,
                        &mut next_decisions,
                        &mut next_resets,
                        &mut next_session,
                    )?;
                }
                PermissionDecision::AllowSession => match &request.scope {
                    // Remote-server decisions stay in RAM, per remote session.
                    PermissionScope::Session(_) if can_keep_session => {
                        profile_changed |= apply_scoped(
                            &request.scope,
                            PermissionState::Allow,
                            &mut next_decisions,
                            &mut next_resets,
                            &mut next_session,
                        )?;
                    }
                    // Profile, visit-only and untrusted origins: allow for this visit only.
                    _ => {
                        for kind in &request.kinds {
                            next_visit.insert(origin.clone(), kind.clone(), PermissionState::Allow);
                        }
                    }
                },
                PermissionDecision::BlockAlways if can_keep => {
                    profile_changed |= apply_scoped(
                        &request.scope,
                        PermissionState::Deny,
                        &mut next_decisions,
                        &mut next_resets,
                        &mut next_session,
                    )?;
                }
                PermissionDecision::AllowOnce | PermissionDecision::AllowAlways => {
                    for kind in &request.kinds {
                        next_visit.insert(origin.clone(), kind.clone(), PermissionState::Allow);
                    }
                }
                PermissionDecision::BlockOnce | PermissionDecision::BlockAlways => {
                    for kind in &request.kinds {
                        next_visit.insert(origin.clone(), kind.clone(), PermissionState::Deny);
                    }
                }
                PermissionDecision::Dismiss | PermissionDecision::Cancel => {}
            }
        }
        if profile_changed {
            self.persist_decisions(&next_decisions)?;
        }
        self.decisions = next_decisions;
        self.pending_resets = next_resets;
        self.session_decisions = next_session;
        *visit = next_visit;
        let dismiss = !allow && !permanent_block;
        let persist = can_keep_profile
            && matches!(
                decision,
                PermissionDecision::AllowAlways | PermissionDecision::BlockAlways
            );
        Ok(PermissionResolution {
            allow,
            dismiss,
            persist,
        })
    }
}

fn origin_error(origin: &str, _unused: &str) -> PermissionError {
    let trimmed = origin.trim();
    if is_preview_origin(trimmed) {
        PermissionError::PreviewOrigin(origin.to_owned())
    } else {
        PermissionError::UntrustedOrigin(origin.to_owned())
    }
}

fn load_decisions(path: &Path) -> Result<Vec<SiteDecision>, PermissionError> {
    let raw = match fs::read_to_string(path) {
        Ok(raw) => raw,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(err) => return Err(store_error(path, err)),
    };
    if raw.trim().is_empty() {
        return Ok(Vec::new());
    }
    let parsed: Vec<SiteDecision> =
        serde_json::from_str(&raw).map_err(|err| PermissionError::Store {
            path: path.to_path_buf(),
            message: format!("invalid site permission JSON: {err}"),
        })?;
    let mut out: Vec<SiteDecision> = Vec::with_capacity(parsed.len());
    for decision in parsed {
        let Some(origin) = persistable_origin(&decision.origin) else {
            continue;
        };
        if let Some(existing) = out
            .iter_mut()
            .find(|d| d.origin == origin && d.permission == decision.permission)
        {
            existing.setting = decision.setting;
        } else {
            out.push(SiteDecision {
                origin,
                permission: decision.permission,
                setting: decision.setting,
            });
        }
    }
    Ok(out)
}

fn write_atomic(path: &Path, contents: &str) -> Result<(), PermissionError> {
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            fs::create_dir_all(parent).map_err(|err| store_error(path, err))?;
        }
    }
    let file_name = path
        .file_name()
        .and_then(|name| name.to_str())
        .ok_or_else(|| PermissionError::Store {
            path: path.to_path_buf(),
            message: "permission store path has no file name".to_owned(),
        })?;
    let seq = WRITE_SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp = path.with_file_name(format!(".{file_name}.tmp-{}-{seq}", std::process::id()));
    let write_result = (|| -> io::Result<()> {
        let mut file = fs::File::create(&tmp)?;
        file.write_all(contents.as_bytes())?;
        file.sync_all()
    })();
    if let Err(err) = write_result {
        let _ = fs::remove_file(&tmp);
        return Err(store_error(path, err));
    }
    if let Err(err) = fs::rename(&tmp, path) {
        let _ = fs::remove_file(&tmp);
        return Err(store_error(path, err));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(raw: &str) -> PermissionKey {
        PermissionKey::new(raw).unwrap()
    }

    fn profile_request(origin: &str, kinds: &[&str]) -> PermissionRequest {
        PermissionRequest {
            origin: origin.to_owned(),
            top_origin: origin.to_owned(),
            kinds: kinds.iter().map(|k| key(k)).collect(),
            agent_driven: false,
            preview: false,
            scope: PermissionScope::Profile,
        }
    }

    #[test]
    fn permission_key_validation_and_serde() {
        assert_eq!(key("camera").as_str(), "camera");
        assert_eq!(key("clipboard-read").as_str(), "clipboard-read");
        for bad in [
            "",
            " ",
            " camera",
            "camera ",
            "a b",
            "a/b",
            "a:b",
            "a\nb",
            &"x".repeat(65),
        ] {
            assert!(
                PermissionKey::new(bad).is_err(),
                "expected invalid: {bad:?}"
            );
        }
        let json = serde_json::to_string(&key("geolocation")).unwrap();
        assert_eq!(json, "\"geolocation\"");
        let parsed: PermissionKey = serde_json::from_str("\"notifications\"").unwrap();
        assert_eq!(parsed.as_str(), "notifications");
        assert!(serde_json::from_str::<PermissionKey>("\"bad key\"").is_err());
    }

    #[test]
    fn trustworthy_origin_matrix() {
        for good in [
            "https://example.com",
            "https://example.com:8443",
            "http://localhost",
            "http://localhost:3000",
            "http://app.localhost",
            "http://127.0.0.1:8080",
            "http://127.1",
            "http://[::1]:5173",
            "witcode-html://1.deadbeef.cafebabe/preview/index.html",
        ] {
            assert!(trustworthy_origin(good), "expected trustworthy: {good}");
        }
        for bad in [
            "",
            "http://example.com",
            "http://localhost.evil.com",
            "http://.localhost",
            "http://localhost@evil.com",
            "https://user:pass@example.com",
            "file:///C:/x.html",
            "ftp://example.com",
            "javascript:alert(1)",
            "about:blank",
            "witcode-html:///path",
            "witcode-html://user@host/path",
            " https://example.com ",
            "https://example.com\u{0000}",
        ] {
            let trusted = trustworthy_origin(bad);
            if bad == " https://example.com " {
                assert!(trusted, "trimmed https origin is trustworthy");
            } else {
                assert!(!trusted, "expected untrusted: {bad:?}");
            }
        }
        assert_eq!(
            canonical_origin("HTTPS://Example.COM:443/a"),
            Some("https://example.com:443".into())
        );
        assert_eq!(persistable_origin("witcode-html://1.a.b/x"), None);
        assert_eq!(
            persistable_origin("http://localhost:3000"),
            Some("http://localhost:3000".into())
        );
        assert_eq!(persistable_origin("http://example.com"), None);
    }

    #[test]
    fn validate_site_permission_origin_and_settings_crud_semantics() {
        // Settings UI origin validation normalizes trusted origins and classifies rejections.
        assert_eq!(
            validate_site_permission_origin("https://Example.COM").unwrap(),
            "https://example.com"
        );
        assert_eq!(
            validate_site_permission_origin("http://localhost:3000").unwrap(),
            "http://localhost:3000"
        );
        assert_eq!(
            validate_site_permission_origin("  https://example.com  ").unwrap(),
            "https://example.com"
        );
        assert_eq!(
            validate_site_permission_origin("witcode-html://1.a.b/x"),
            Err(PermissionError::PreviewOrigin(
                "witcode-html://1.a.b/x".into()
            ))
        );
        assert_eq!(
            validate_site_permission_origin("http://example.com"),
            Err(PermissionError::UntrustedOrigin(
                "http://example.com".into()
            ))
        );
        assert_eq!(
            validate_site_permission_origin("https://user:pw@example.com"),
            Err(PermissionError::UntrustedOrigin(
                "https://user:pw@example.com".into()
            ))
        );
        assert!(matches!(
            validate_site_permission_origin(""),
            Err(PermissionError::UntrustedOrigin(_))
        ));

        assert_eq!(
            SitePermissionInput::parse("allow").unwrap(),
            SitePermissionInput::Allow
        );
        assert_eq!(
            SitePermissionInput::parse("deny").unwrap(),
            SitePermissionInput::Deny
        );
        assert_eq!(
            SitePermissionInput::parse("ask").unwrap(),
            SitePermissionInput::Ask
        );
        assert!(matches!(
            SitePermissionInput::parse("always"),
            Err(PermissionError::InvalidState(_))
        ));

        // Settings CRUD: set (allow/deny), ask removes, reset clears one origin, clear-all empties.
        let mut store = PermissionStore::in_memory();
        let origin = validate_site_permission_origin("https://example.com").unwrap();
        store
            .set_site_permission(&origin, "camera", SitePermissionInput::Deny)
            .unwrap();
        let snapshot = store
            .set_site_permission(&origin, "geolocation", SitePermissionInput::Allow)
            .unwrap();
        assert_eq!(
            serde_json::to_value(&snapshot).unwrap(),
            serde_json::json!({
                "https://example.com": {
                    "camera": "deny",
                    "geolocation": "allow"
                }
            })
        );
        assert_eq!(
            snapshot["https://example.com"]["camera"],
            PermissionState::Deny
        );
        assert_eq!(
            snapshot["https://example.com"]["geolocation"],
            PermissionState::Allow
        );

        let after_ask = store
            .set_site_permission(&origin, "camera", SitePermissionInput::Ask)
            .unwrap();
        assert!(!after_ask["https://example.com"].contains_key("camera"));
        assert_eq!(
            after_ask["https://example.com"]["geolocation"],
            PermissionState::Allow
        );

        // Untrusted origins are rejected before recording anything.
        assert!(store
            .set_site_permission("http://example.com", "camera", SitePermissionInput::Allow)
            .is_err());

        let after_reset = store.reset_site_permissions_for_origin(&origin).unwrap();
        assert!(after_reset.is_empty());

        store
            .set_site_permission("https://a.example", "camera", SitePermissionInput::Allow)
            .unwrap();
        store
            .set_site_permission(
                "https://b.example",
                "notifications",
                SitePermissionInput::Deny,
            )
            .unwrap();
        assert!(store.clear_site_permissions().unwrap().is_empty());
        assert!(store.snapshot().is_empty());
    }

    #[test]
    fn set_get_snapshot_remove_reset_clear() {
        let mut store = PermissionStore::in_memory();
        assert!(store.snapshot().is_empty());
        store
            .set(
                "https://example.com",
                key("notifications"),
                PermissionState::Allow,
            )
            .unwrap();
        store
            .set("https://example.com", key("camera"), PermissionState::Deny)
            .unwrap();
        store
            .set_site_permission(
                "http://localhost:3000",
                "clipboard-read",
                SitePermissionInput::Allow,
            )
            .unwrap();
        assert_eq!(
            store.get("https://example.com", &key("notifications")),
            Some(PermissionState::Allow)
        );
        assert_eq!(
            store.get("https://example.com", &key("camera")),
            Some(PermissionState::Deny)
        );
        assert!(!store.has_any_allowed(&key("camera")));
        assert!(store.has_any_allowed(&key("notifications")));

        let snapshot = store.snapshot();
        assert_eq!(
            snapshot["https://example.com"]["notifications"],
            PermissionState::Allow
        );
        assert_eq!(
            snapshot["https://example.com"]["camera"],
            PermissionState::Deny
        );
        assert_eq!(
            snapshot["http://localhost:3000"]["clipboard-read"],
            PermissionState::Allow
        );

        // Re-setting a value to the same state does not queue a reset; changing it does.
        store.drain_pending_resets();
        store
            .set(
                "https://example.com",
                key("notifications"),
                PermissionState::Allow,
            )
            .unwrap();
        assert!(store.drain_pending_resets().is_empty());
        store
            .set_site_permission(
                "https://example.com",
                "notifications",
                SitePermissionInput::Ask,
            )
            .unwrap();
        assert_eq!(
            store.drain_pending_resets(),
            vec![("https://example.com".into(), key("notifications"))]
        );
        assert_eq!(
            store.get("https://example.com", &key("notifications")),
            None
        );

        assert_eq!(store.reset_origin("https://example.com").unwrap(), 1);
        assert_eq!(store.get("https://example.com", &key("camera")), None);
        assert!(store.snapshot().contains_key("http://localhost:3000"));
        let cleared = store.clear_site_permissions().unwrap();
        assert!(cleared.is_empty());
    }

    #[test]
    fn untrusted_and_preview_origins_are_not_stored() {
        let mut store = PermissionStore::in_memory();
        assert_eq!(
            store.set("http://example.com", key("camera"), PermissionState::Allow),
            Err(PermissionError::UntrustedOrigin(
                "http://example.com".into()
            ))
        );
        assert_eq!(
            store.set(
                "witcode-html://1.a.b/x",
                key("camera"),
                PermissionState::Allow
            ),
            Err(PermissionError::PreviewOrigin(
                "witcode-html://1.a.b/x".into()
            ))
        );
        assert_eq!(
            store.set(
                "https://user:pw@example.com",
                key("camera"),
                PermissionState::Allow
            ),
            Err(PermissionError::UntrustedOrigin(
                "https://user:pw@example.com".into()
            ))
        );
        assert!(store
            .set_site_permission("http://example.com", "camera", SitePermissionInput::Deny)
            .is_err());
        assert!(store.snapshot().is_empty());
        assert!(store.list().is_empty());
        // Session decisions also refuse untrusted origins.
        let scope = PermissionScope::Session("remote-1".into());
        assert!(store
            .set_scoped(
                &scope,
                "http://example.com",
                key("camera"),
                PermissionState::Allow
            )
            .is_err());
        assert!(store.clear_session("remote-1") == 0);
    }

    #[test]
    fn session_scope_is_memory_only_and_isolated() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("site-permissions.json");
        let mut store = PermissionStore::open(&path).unwrap();
        let s1 = PermissionScope::Session("remote-1".into());
        let s2 = PermissionScope::Session("remote-2".into());
        store
            .set_scoped(
                &s1,
                "https://example.com",
                key("camera"),
                PermissionState::Allow,
            )
            .unwrap();
        assert_eq!(
            store.get_scoped(&s1, "https://example.com", &key("camera")),
            Some(PermissionState::Allow)
        );
        assert_eq!(
            store.get_scoped(&s2, "https://example.com", &key("camera")),
            None
        );
        assert_eq!(
            store.get_scoped(
                &PermissionScope::Profile,
                "https://example.com",
                &key("camera")
            ),
            None
        );
        assert_eq!(
            store.get_scoped(
                &PermissionScope::VisitOnly,
                "https://example.com",
                &key("camera")
            ),
            None
        );
        assert!(store.snapshot().is_empty());
        assert!(!path.exists());
        assert!(store.has_any_allowed(&key("camera")));

        // Empty session ids are rejected.
        let empty = PermissionScope::Session("  ".into());
        assert!(matches!(
            store.set_scoped(
                &empty,
                "https://example.com",
                key("camera"),
                PermissionState::Allow
            ),
            Err(PermissionError::InvalidScope(_))
        ));
        assert_eq!(store.clear_session("remote-1"), 1);
        assert_eq!(
            store.get_scoped(&s1, "https://example.com", &key("camera")),
            None
        );
    }

    #[test]
    fn json_persistence_roundtrip_and_filtering() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("nested").join("site-permissions.json");
        {
            let mut store = PermissionStore::open(&path).unwrap();
            store
                .set(
                    "https://example.com",
                    key("notifications"),
                    PermissionState::Allow,
                )
                .unwrap();
            store
                .set(
                    "https://example.com",
                    key("geolocation"),
                    PermissionState::Deny,
                )
                .unwrap();
            store
                .set(
                    "http://127.0.0.1:8080",
                    key("clipboard-read"),
                    PermissionState::Allow,
                )
                .unwrap();
        }
        let raw = fs::read_to_string(&path).unwrap();
        let parsed: serde_json::Value = serde_json::from_str(&raw).unwrap();
        assert!(parsed.is_array());
        assert_eq!(parsed.as_array().unwrap().len(), 3);

        let mut reopened = PermissionStore::open(&path).unwrap();
        assert_eq!(
            reopened.get("https://example.com", &key("notifications")),
            Some(PermissionState::Allow)
        );
        assert_eq!(
            reopened.get("https://example.com", &key("geolocation")),
            Some(PermissionState::Deny)
        );
        assert_eq!(
            reopened.get("http://127.0.0.1:8080", &key("clipboard-read")),
            Some(PermissionState::Allow)
        );

        // Hand-edited file with untrusted/preview entries gets filtered, valid entries deduped.
        let tampered = r#"[
            {"origin":"http://evil.example","permission":"camera","setting":"allow"},
            {"origin":"witcode-html://1.a.b/x","permission":"camera","setting":"allow"},
            {"origin":"https://Example.COM","permission":"camera","setting":"allow"},
            {"origin":"https://example.com","permission":"camera","setting":"deny"}
        ]"#;
        fs::write(&path, tampered).unwrap();
        reopened.reload_profile().unwrap();
        assert_eq!(reopened.get("http://evil.example", &key("camera")), None);
        assert_eq!(reopened.get("witcode-html://1.a.b/x", &key("camera")), None);
        assert_eq!(
            reopened.get("https://example.com", &key("camera")),
            Some(PermissionState::Deny)
        );
    }

    #[test]
    fn corrupted_store_file_fails_open_call_and_keeps_state_on_reload() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("perms.json");
        fs::write(&path, "{not json").unwrap();
        assert!(matches!(
            PermissionStore::open(&path),
            Err(PermissionError::Store { .. })
        ));

        // Empty file is treated as empty decisions.
        fs::write(&path, "  ").unwrap();
        assert!(PermissionStore::open(&path).unwrap().list().is_empty());

        let mut store = PermissionStore::open(&path).unwrap();
        store
            .set("https://example.com", key("camera"), PermissionState::Allow)
            .unwrap();
        fs::write(&path, "[broken").unwrap();
        assert!(store.reload_profile().is_err());
        assert_eq!(
            store.get("https://example.com", &key("camera")),
            Some(PermissionState::Allow)
        );
    }

    #[test]
    fn reload_profile_reports_changed_pairs() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("perms.json");
        let mut store = PermissionStore::open(&path).unwrap();
        store
            .set("https://a.example", key("camera"), PermissionState::Allow)
            .unwrap();
        store
            .set(
                "https://a.example",
                key("microphone"),
                PermissionState::Allow,
            )
            .unwrap();
        store.drain_pending_resets();

        let edited = r#"[
            {"origin":"https://a.example","permission":"camera","setting":"allow"},
            {"origin":"https://b.example","permission":"notifications","setting":"deny"}
        ]"#;
        fs::write(&path, edited).unwrap();
        let changed = store.reload_profile().unwrap();
        assert_eq!(
            changed,
            vec![("https://a.example".into(), key("microphone"))]
        );
        assert_eq!(
            store.get("https://b.example", &key("notifications")),
            Some(PermissionState::Deny)
        );
        let resets = store.drain_pending_resets();
        assert_eq!(
            resets,
            vec![("https://a.example".into(), key("microphone"))]
        );

        let mut mem = PermissionStore::in_memory();
        assert!(mem.reload_profile().unwrap().is_empty());
    }

    #[test]
    fn evaluate_matrix() {
        let mut store = PermissionStore::in_memory();
        let visit = VisitPermissions::new();

        // Empty kinds, cross-origin, untrusted -> immediate deny + dismiss.
        let mut req = profile_request("https://example.com", &[]);
        assert_eq!(
            store.evaluate_request(&req, &visit),
            PermissionEvaluation::Immediate {
                allow: false,
                dismiss: true,
                persist: false
            }
        );
        req.kinds = vec![key("camera")];
        req.top_origin = "https://other.example".into();
        assert_eq!(
            store.evaluate_request(&req, &visit),
            PermissionEvaluation::Immediate {
                allow: false,
                dismiss: true,
                persist: false
            }
        );
        let untrusted = profile_request("http://example.com", &["camera"]);
        assert_eq!(
            store.evaluate_request(&untrusted, &visit),
            PermissionEvaluation::Immediate {
                allow: false,
                dismiss: true,
                persist: false
            }
        );

        // No decision -> Ask.
        let req = profile_request("https://example.com", &["camera", "microphone"]);
        assert_eq!(
            store.evaluate_request(&req, &visit),
            PermissionEvaluation::Ask
        );

        // Profile Allow -> immediate allow returning persist=true (engine already has it).
        store
            .set("https://example.com", key("camera"), PermissionState::Allow)
            .unwrap();
        assert_eq!(
            store.evaluate_request(&req, &visit),
            PermissionEvaluation::Ask
        );
        store
            .set(
                "https://example.com",
                key("microphone"),
                PermissionState::Allow,
            )
            .unwrap();
        assert_eq!(
            store.evaluate_request(&req, &visit),
            PermissionEvaluation::Immediate {
                allow: true,
                dismiss: false,
                persist: true
            }
        );

        // Agent-driven tabs never inherit kept user permissions.
        let mut agent_req = req.clone();
        agent_req.agent_driven = true;
        assert_eq!(
            store.evaluate_request(&agent_req, &visit),
            PermissionEvaluation::Ask
        );

        // Profile Deny -> immediate deny not dismissed, persisted.
        store
            .set("https://example.com", key("camera"), PermissionState::Deny)
            .unwrap();
        assert_eq!(
            store.evaluate_request(&req, &visit),
            PermissionEvaluation::Immediate {
                allow: false,
                dismiss: false,
                persist: true
            }
        );

        // Session Deny -> immediate deny with dismiss=true (never persisted by engine).
        let mut session_req = profile_request("https://example.com", &["camera"]);
        session_req.scope = PermissionScope::Session("remote-1".into());
        // Profile deny does not apply to Session scope.
        assert_eq!(
            store.evaluate_request(&session_req, &visit),
            PermissionEvaluation::Ask
        );
        store
            .set("https://example.com", key("camera"), PermissionState::Allow)
            .unwrap();
        store
            .set_scoped(
                &session_req.scope,
                "https://example.com",
                key("camera"),
                PermissionState::Deny,
            )
            .unwrap();
        assert_eq!(
            store.evaluate_request(&session_req, &visit),
            PermissionEvaluation::Immediate {
                allow: false,
                dismiss: true,
                persist: false
            }
        );

        // Visit deny -> immediate deny dismiss; visit allow -> immediate allow no persist.
        let visit_req = profile_request("http://localhost:3000", &["notifications"]);
        let mut visit = VisitPermissions::new();
        visit.insert(
            "http://localhost:3000".into(),
            key("notifications"),
            PermissionState::Deny,
        );
        assert_eq!(
            store.evaluate_request(&visit_req, &visit),
            PermissionEvaluation::Immediate {
                allow: false,
                dismiss: true,
                persist: false
            }
        );
        visit.insert(
            "http://localhost:3000".into(),
            key("notifications"),
            PermissionState::Allow,
        );
        assert_eq!(
            store.evaluate_request(&visit_req, &visit),
            PermissionEvaluation::Immediate {
                allow: true,
                dismiss: false,
                persist: false
            }
        );

        // VisitOnly scope never reads kept decisions but honors visit decisions.
        let mut visit_only = profile_request("https://example.com", &["camera"]);
        visit_only.scope = PermissionScope::VisitOnly;
        assert_eq!(
            store.evaluate_request(&visit_only, &visit),
            PermissionEvaluation::Ask
        );
        visit.insert(
            "https://example.com".into(),
            key("camera"),
            PermissionState::Allow,
        );
        assert_eq!(
            store.evaluate_request(&visit_only, &visit),
            PermissionEvaluation::Immediate {
                allow: true,
                dismiss: false,
                persist: false
            }
        );

        // Kept Block wins over visit Allow.
        let mut blocked = profile_request("https://example.com", &["camera"]);
        blocked.scope = PermissionScope::Profile;
        store
            .set("https://example.com", key("camera"), PermissionState::Deny)
            .unwrap();
        visit.insert(
            "https://example.com".into(),
            key("camera"),
            PermissionState::Allow,
        );
        assert_eq!(
            store.evaluate_request(&blocked, &visit),
            PermissionEvaluation::Immediate {
                allow: false,
                dismiss: false,
                persist: true
            }
        );

        // Untrusted origins are always denied without prompting.
        let bad = profile_request("https://user:pw@example.com", &["camera"]);
        assert_eq!(
            store.evaluate_request(&bad, &visit),
            PermissionEvaluation::Immediate {
                allow: false,
                dismiss: true,
                persist: false
            }
        );
    }

    #[test]
    fn answer_permission_matrix() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("perms.json");
        let mut store = PermissionStore::open(&path).unwrap();
        let req = profile_request("https://example.com", &["camera", "microphone"]);
        let mut visit = VisitPermissions::new();

        // Dismiss and Cancel record nothing.
        for decision in [PermissionDecision::Dismiss, PermissionDecision::Cancel] {
            let reply = store.answer_permission(&req, decision, &mut visit).unwrap();
            assert_eq!(
                reply,
                PermissionResolution {
                    allow: false,
                    dismiss: true,
                    persist: false
                }
            );
            assert!(visit.is_empty());
            assert!(store.list().is_empty());
            assert!(!path.exists());
        }

        // AllowOnce -> visit only, no persistence.
        let reply = store
            .answer_permission(&req, PermissionDecision::AllowOnce, &mut visit)
            .unwrap();
        assert_eq!(
            reply,
            PermissionResolution {
                allow: true,
                dismiss: false,
                persist: false
            }
        );
        assert_eq!(
            visit.get("https://example.com", &key("camera")),
            Some(PermissionState::Allow)
        );
        assert_eq!(
            visit.get("https://example.com", &key("microphone")),
            Some(PermissionState::Allow)
        );
        assert!(store.list().is_empty());
        assert!(!path.exists());

        // BlockOnce -> visit deny.
        visit.clear();
        let reply = store
            .answer_permission(&req, PermissionDecision::BlockOnce, &mut visit)
            .unwrap();
        assert_eq!(
            reply,
            PermissionResolution {
                allow: false,
                dismiss: true,
                persist: false
            }
        );
        assert_eq!(
            visit.get("https://example.com", &key("camera")),
            Some(PermissionState::Deny)
        );
        assert!(store.list().is_empty());

        // BlockAlways profile -> persisted deny, dismiss=false, persist=true.
        visit.clear();
        let reply = store
            .answer_permission(&req, PermissionDecision::BlockAlways, &mut visit)
            .unwrap();
        assert_eq!(
            reply,
            PermissionResolution {
                allow: false,
                dismiss: false,
                persist: true
            }
        );
        assert_eq!(
            store.get("https://example.com", &key("camera")),
            Some(PermissionState::Deny)
        );
        assert_eq!(
            store.get("https://example.com", &key("microphone")),
            Some(PermissionState::Deny)
        );
        assert!(path.exists());

        // AllowAlways profile -> persisted allow, dismiss=false, persist=true.
        let reply = store
            .answer_permission(&req, PermissionDecision::AllowAlways, &mut visit)
            .unwrap();
        assert_eq!(
            reply,
            PermissionResolution {
                allow: true,
                dismiss: false,
                persist: true
            }
        );
        assert_eq!(
            store.get("https://example.com", &key("camera")),
            Some(PermissionState::Allow)
        );
        assert!(visit.is_empty());

        // AllowSession on a Profile tab: memory-only per-tab, not persisted.
        let mut store2 = PermissionStore::open(&path).unwrap();
        let other = profile_request("https://other.example", &["notifications"]);
        let reply = store2
            .answer_permission(&other, PermissionDecision::AllowSession, &mut visit)
            .unwrap();
        assert_eq!(
            reply,
            PermissionResolution {
                allow: true,
                dismiss: false,
                persist: false
            }
        );
        assert_eq!(
            visit.get("https://other.example", &key("notifications")),
            Some(PermissionState::Allow)
        );
        assert_eq!(
            store2.get("https://other.example", &key("notifications")),
            None
        );
        let on_disk = fs::read_to_string(&path).unwrap();
        assert!(!on_disk.contains("other.example"));

        // AllowSession on a remote-server tab: RAM session decision only.
        let mut session_req = profile_request("https://remote.example", &["geolocation"]);
        session_req.scope = PermissionScope::Session("remote-1".into());
        visit.clear();
        let reply = store2
            .answer_permission(&session_req, PermissionDecision::AllowSession, &mut visit)
            .unwrap();
        assert_eq!(
            reply,
            PermissionResolution {
                allow: true,
                dismiss: false,
                persist: false
            }
        );
        assert_eq!(
            store2.get_scoped(
                &session_req.scope,
                "https://remote.example",
                &key("geolocation")
            ),
            Some(PermissionState::Allow)
        );
        assert_eq!(
            store2.get_scoped(
                &PermissionScope::Profile,
                "https://remote.example",
                &key("geolocation")
            ),
            None
        );
        assert!(visit.is_empty());
        assert!(!fs::read_to_string(&path)
            .unwrap()
            .contains("remote.example"));

        // BlockAlways on a remote server is RAM-only and dismiss=true (not permanently persisted).
        let reply = store2
            .answer_permission(&session_req, PermissionDecision::BlockAlways, &mut visit)
            .unwrap();
        assert_eq!(
            reply,
            PermissionResolution {
                allow: false,
                dismiss: true,
                persist: false
            }
        );
        assert_eq!(
            store2.get_scoped(
                &session_req.scope,
                "https://remote.example",
                &key("geolocation")
            ),
            Some(PermissionState::Deny)
        );
        assert!(visit.is_empty());

        // Agent-driven tab: AllowAlways is one-time (not recorded, not persisted).
        let mut agent = profile_request("https://agent.example", &["camera"]);
        agent.agent_driven = true;
        visit.clear();
        let reply = store
            .answer_permission(&agent, PermissionDecision::AllowAlways, &mut visit)
            .unwrap();
        assert_eq!(
            reply,
            PermissionResolution {
                allow: true,
                dismiss: false,
                persist: false
            }
        );
        assert!(visit.is_empty());
        assert!(store2
            .get("https://agent.example", &key("camera"))
            .is_none());

        // Agent-driven tab: BlockAlways is visit-only, never persisted.
        let reply = store2
            .answer_permission(&agent, PermissionDecision::BlockAlways, &mut visit)
            .unwrap();
        assert_eq!(
            reply,
            PermissionResolution {
                allow: false,
                dismiss: true,
                persist: false
            }
        );
        assert_eq!(
            visit.get("https://agent.example", &key("camera")),
            Some(PermissionState::Deny)
        );
        assert!(store2
            .get("https://agent.example", &key("camera"))
            .is_none());

        // Preview tab: AllowAlways is visit-only, never persisted even for https origin.
        let mut preview = profile_request("https://preview.example", &["geolocation"]);
        preview.preview = true;
        visit.clear();
        let reply = store2
            .answer_permission(&preview, PermissionDecision::AllowAlways, &mut visit)
            .unwrap();
        assert_eq!(
            reply,
            PermissionResolution {
                allow: true,
                dismiss: false,
                persist: false
            }
        );
        assert_eq!(
            visit.get("https://preview.example", &key("geolocation")),
            Some(PermissionState::Allow)
        );
        assert!(store2
            .get("https://preview.example", &key("geolocation"))
            .is_none());

        // Untrusted origin: AllowAlways allowed for this visit, never persisted.
        let untrusted = profile_request("http://untrusted.example", &["camera"]);
        visit.clear();
        let reply = store2
            .answer_permission(&untrusted, PermissionDecision::AllowAlways, &mut visit)
            .unwrap();
        assert_eq!(
            reply,
            PermissionResolution {
                allow: true,
                dismiss: false,
                persist: false
            }
        );
        assert_eq!(
            visit.get("http://untrusted.example", &key("camera")),
            Some(PermissionState::Allow)
        );
        assert!(store2
            .get("http://untrusted.example", &key("camera"))
            .is_none());
        assert!(store2
            .list()
            .iter()
            .all(|d| d.origin != "http://untrusted.example"));

        // VisitOnly tab: block once is visit only.
        let mut visit_only = profile_request("http://localhost:4000", &["notifications"]);
        visit_only.scope = PermissionScope::VisitOnly;
        visit.clear();
        let reply = store2
            .answer_permission(&visit_only, PermissionDecision::BlockAlways, &mut visit)
            .unwrap();
        assert_eq!(
            reply,
            PermissionResolution {
                allow: false,
                dismiss: true,
                persist: false
            }
        );
        assert_eq!(
            visit.get("http://localhost:4000", &key("notifications")),
            Some(PermissionState::Deny)
        );
        assert!(store2
            .get("http://localhost:4000", &key("notifications"))
            .is_none());
    }

    #[test]
    fn visit_permissions_operations() {
        let mut visit = VisitPermissions::new();
        assert!(visit.is_empty());
        visit.insert(
            "https://a.example".into(),
            key("camera"),
            PermissionState::Allow,
        );
        visit.insert(
            "https://a.example".into(),
            key("microphone"),
            PermissionState::Deny,
        );
        visit.insert(
            "https://b.example".into(),
            key("camera"),
            PermissionState::Allow,
        );
        assert_eq!(visit.len(), 3);
        assert_eq!(
            visit.get("https://a.example", &key("camera")),
            Some(PermissionState::Allow)
        );
        assert_eq!(
            visit.remove("https://a.example", &key("camera")),
            Some(PermissionState::Allow)
        );
        assert_eq!(visit.remove_origin("https://a.example"), 1);
        assert_eq!(visit.len(), 1);
        visit.clear();
        assert!(visit.is_empty());
    }

    #[test]
    fn write_failure_keeps_memory_and_redacts_errors() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("perms.json");
        let mut store = PermissionStore::open(&path).unwrap();
        store
            .set("https://example.com", key("camera"), PermissionState::Allow)
            .unwrap();
        store
            .set(
                "https://example.com",
                key("notifications"),
                PermissionState::Deny,
            )
            .unwrap();
        store.drain_pending_resets();

        // Turn the destination into a directory so the atomic rename onto `path` fails.
        fs::remove_file(&path).unwrap();
        fs::create_dir(&path).unwrap();

        let err = store
            .set("https://example.com", key("camera"), PermissionState::Deny)
            .unwrap_err();
        assert!(matches!(err, PermissionError::Store { .. }));
        let message = err.to_string();
        assert_eq!(message, "site permission store I/O failed");
        assert!(!message.contains("perms.json"));
        assert!(!message.contains(&dir.path().display().to_string()));
        assert_eq!(
            store.get("https://example.com", &key("camera")),
            Some(PermissionState::Allow)
        );
        assert!(store.drain_pending_resets().is_empty());

        // A new key is not added when persistence fails.
        assert!(store
            .set(
                "https://example.com",
                key("microphone"),
                PermissionState::Allow
            )
            .is_err());
        assert_eq!(store.get("https://example.com", &key("microphone")), None);
        assert!(store.drain_pending_resets().is_empty());

        // remove / reset_origin / clear fail without mutating memory or queuing resets.
        assert!(store.remove("https://example.com", &key("camera")).is_err());
        assert_eq!(
            store.get("https://example.com", &key("camera")),
            Some(PermissionState::Allow)
        );
        assert!(store.reset_origin("https://example.com").is_err());
        assert_eq!(
            store.get("https://example.com", &key("notifications")),
            Some(PermissionState::Deny)
        );
        assert!(store.clear().is_err());
        assert_eq!(store.list().len(), 2);
        assert!(store.drain_pending_resets().is_empty());

        // answer_permission: AllowAlways/BlockAlways profile roll back fully on write failure.
        let mut visit = VisitPermissions::new();
        let allow_req = profile_request("https://new.example", &["camera"]);
        assert!(store
            .answer_permission(&allow_req, PermissionDecision::AllowAlways, &mut visit)
            .is_err());
        assert!(visit.is_empty());
        assert!(store.get("https://new.example", &key("camera")).is_none());

        let block_req = profile_request("https://example.com", &["microphone"]);
        assert!(store
            .answer_permission(&block_req, PermissionDecision::BlockAlways, &mut visit)
            .is_err());
        assert!(visit.is_empty());
        assert_eq!(store.get("https://example.com", &key("microphone")), None);
        assert_eq!(store.list().len(), 2);
        assert!(store.drain_pending_resets().is_empty());

        // Remote session decisions are RAM-only and never attempt disk I/O.
        let mut session_req = profile_request("https://remote.example", &["geolocation"]);
        session_req.scope = PermissionScope::Session("remote-1".into());
        let reply = store
            .answer_permission(&session_req, PermissionDecision::AllowSession, &mut visit)
            .unwrap();
        assert_eq!(
            reply,
            PermissionResolution {
                allow: true,
                dismiss: false,
                persist: false
            }
        );
        assert_eq!(
            store.get_scoped(
                &session_req.scope,
                "https://remote.example",
                &key("geolocation")
            ),
            Some(PermissionState::Allow)
        );

        // Untrusted origin AllowSession on a profile tab is visit-only, never an error or write.
        let untrusted = profile_request("http://untrusted.example/?token=secret", &["camera"]);
        let reply = store
            .answer_permission(&untrusted, PermissionDecision::AllowSession, &mut visit)
            .unwrap();
        assert_eq!(
            reply,
            PermissionResolution {
                allow: true,
                dismiss: false,
                persist: false
            }
        );
        assert_eq!(
            visit.get("http://untrusted.example/?token=secret", &key("camera")),
            Some(PermissionState::Allow)
        );

        // Error displays never echo raw origins, keys, queries, credentials or local paths.
        let bad = PermissionKey::new("secret bad key").unwrap_err();
        assert_eq!(bad.to_string(), "invalid permission key");
        assert!(!bad.to_string().contains("secret"));
        let untrusted_err = store
            .set(
                "http://untrusted.example/private?token=abc",
                key("camera"),
                PermissionState::Allow,
            )
            .unwrap_err();
        assert_eq!(
            untrusted_err.to_string(),
            "origin is not trustworthy and cannot be saved"
        );
        assert!(!untrusted_err.to_string().contains("token"));
        let preview_err = store
            .set(
                "witcode-html://preview-origin.test/?token=abc",
                key("camera"),
                PermissionState::Allow,
            )
            .unwrap_err();
        assert_eq!(preview_err.to_string(), "preview origin cannot be saved");
        assert!(!preview_err.to_string().contains("token"));
        let invalid_scope = PermissionError::InvalidScope("secret-scope".into());
        assert_eq!(invalid_scope.to_string(), "invalid permission scope");
        assert!(!invalid_scope.to_string().contains("secret"));
        let mut empty_session = profile_request("https://example.com", &["camera"]);
        empty_session.scope = PermissionScope::Session("   ".into());
        let scope_err = store
            .answer_permission(&empty_session, PermissionDecision::AllowSession, &mut visit)
            .unwrap_err();
        assert!(matches!(scope_err, PermissionError::InvalidScope(_)));
        assert_eq!(scope_err.to_string(), "invalid permission scope");
        let invalid_state = SitePermissionInput::parse("secret-state").unwrap_err();
        assert_eq!(invalid_state.to_string(), "invalid permission state");
        assert!(!invalid_state.to_string().contains("secret"));
    }
}
