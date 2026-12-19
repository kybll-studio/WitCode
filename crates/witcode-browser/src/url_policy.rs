//! Browser URL policy, workspace `file://` confinement, local path safety and preview grant routing.
//!
//! Ported from opencode's `packages/desktop/crates/browser-policy/src/{lib.rs,preview.rs,local_path.rs,download.rs,network.rs}`
//! and adapted to WitCode's contract:
//!
//! - Top-level navigation allows only credential-free `http:` / `https:` URLs, `about:blank`, and
//!   signed `witcode-html://` preview grants verified by [`PreviewGrantSigner`].
//! - Raw `file://` URLs are refused unconditionally (including nested `view-source:file:`,
//!   `blob:file:` and `filesystem:file:` wrappers). Local workspace files open exclusively through
//!   signed preview grants.
//! - Local filesystem path policy refuses UNC/SMB shares, Windows device namespaces, NTFS alternate
//!   data streams (`:stream`), DOS device names (`CON`, `PRN`, `NUL`, `COM1`, `LPT1`, `COM¹`…),
//!   control/bidi characters and traversal segments before any filesystem call.

use std::path::{Path, PathBuf};

use crate::preview_grant::{PreviewGrantError, PreviewGrantSigner, ResolvedPreview};

/// Custom display/preview scheme used for local HTML previews (`platform.ts` `BROWSER_LOCAL_PREVIEW_SCHEME`).
pub const PREVIEW_SCHEME: &str = "witcode-html";

/// Why a navigation was refused.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Refusal {
    /// `http:` / `https:` URL carrying a username or password (`browser.address.credentials`).
    Credentials,
    /// Raw `file://` URL (always refused; `browser.address.file`).
    FileScheme,
    /// `witcode-html://` preview URL failed signature, expiration, or path confinement checks
    /// (`browser.address.preview`).
    PreviewGrant,
    /// Non-web or local URL (`browser.address.workspace`).
    Workspace,
    /// Preview refused because the workspace is `$HOME` (`browser.address.home`).
    HomeWorkspace,
    /// Preview refused because the workspace root is too broad (`browser.address.broad_workspace`).
    BroadWorkspace,
    /// Non-web or malformed URL (`browser.address.web`).
    Web,
    /// Generic client block (`ERR_BLOCKED_BY_CLIENT`).
    Blocked,
}

impl Refusal {
    pub fn code(self) -> &'static str {
        match self {
            Self::Credentials => "browser.address.credentials",
            Self::FileScheme => "browser.address.file",
            Self::PreviewGrant => "browser.address.preview",
            Self::Workspace => "browser.address.workspace",
            Self::HomeWorkspace => "browser.address.home",
            Self::BroadWorkspace => "browser.address.broad_workspace",
            Self::Web => "browser.address.web",
            Self::Blocked => "ERR_BLOCKED_BY_CLIENT",
        }
    }

    /// Error text returned to agent tools.
    pub fn agent_message(self, has_roots: bool) -> &'static str {
        match self {
            Self::Credentials => {
                "URLs with a user name or password are not supported. Remove them from the URL."
            }
            Self::FileScheme => {
                "Raw file URLs are not supported. Open local HTML through a signed workspace preview."
            }
            Self::PreviewGrant => {
                "This local preview URL is invalid, expired, or outside the approved workspace."
            }
            Self::HomeWorkspace => {
                "Local file previews are disabled when the session folder is your home directory. Open a project folder instead."
            }
            Self::BroadWorkspace => {
                "Local file previews are disabled because this session's folder is too broad. Open a project folder instead."
            }
            Self::Workspace | Self::Web | Self::Blocked => {
                if has_roots {
                    "Only HTTP, HTTPS, about:blank, and signed workspace preview URLs are supported."
                } else {
                    "Only HTTP, HTTPS, and about:blank URLs are supported."
                }
            }
        }
    }
}

/// Result of a successful navigation policy check.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum NavigationVerdict {
    /// Credential-free `http:` / `https:` destination; `origin` is `scheme://host[:port]` lowercased.
    Web { origin: String },
    /// Blank initial document.
    AboutBlank,
    /// Verified signed local preview grant.
    Preview {
        source_file_url: String,
        source_path: PathBuf,
        expires_at: u64,
    },
}

/// Navigation policy with an optional preview grant verifier.
#[derive(Clone, Default)]
pub struct UrlPolicy {
    preview_signer: Option<PreviewGrantSigner>,
}

impl UrlPolicy {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn with_preview_signer(signer: PreviewGrantSigner) -> Self {
        Self {
            preview_signer: Some(signer),
        }
    }

    pub fn set_preview_signer(&mut self, signer: Option<PreviewGrantSigner>) {
        self.preview_signer = signer;
    }

    pub fn preview_signer(&self) -> Option<&PreviewGrantSigner> {
        self.preview_signer.as_ref()
    }

    /// Validates a top-level navigation destination (`browserViewLoadUrl`, `browserViewRestoreTabs`).
    pub fn check_navigation(
        &self,
        input: &str,
        now_unix_secs: u64,
    ) -> Result<NavigationVerdict, Refusal> {
        let trimmed = input.trim();
        if trimmed.is_empty() || trimmed.chars().any(char::is_control) {
            return Err(Refusal::Web);
        }
        if trimmed.eq_ignore_ascii_case("about:blank") {
            return Ok(NavigationVerdict::AboutBlank);
        }
        if is_preview_scheme(trimmed) {
            let Some(signer) = &self.preview_signer else {
                return Err(Refusal::PreviewGrant);
            };
            return match signer.verify(trimmed, now_unix_secs) {
                Ok(resolved) => Ok(NavigationVerdict::Preview {
                    source_file_url: resolved.file_url,
                    source_path: resolved.path,
                    expires_at: resolved.expires_at,
                }),
                Err(_) => Err(Refusal::PreviewGrant),
            };
        }
        match banned_scheme_kind(trimmed) {
            Some(BannedScheme::File) => return Err(Refusal::FileScheme),
            Some(BannedScheme::Preview) => return Err(Refusal::PreviewGrant),
            None => {}
        }
        if is_http_with_credentials(trimmed) {
            return Err(Refusal::Credentials);
        }
        match destination_origin(trimmed) {
            Some(origin) => Ok(NavigationVerdict::Web { origin }),
            None => Err(Refusal::Web),
        }
    }

    /// Returns the URL unchanged when it is allowed for a persisted restore slot, otherwise `None`.
    pub fn sanitize_restore_url(&self, input: &str, now_unix_secs: u64) -> Option<String> {
        self.check_navigation(input, now_unix_secs)
            .ok()
            .map(|_| input.trim().to_owned())
    }

    /// Verifies a `witcode-html://` URL and returns its resolved preview resource.
    pub fn resolve_preview(
        &self,
        url: &str,
        now_unix_secs: u64,
    ) -> Result<ResolvedPreview, PreviewGrantError> {
        let Some(signer) = &self.preview_signer else {
            return Err(PreviewGrantError::InvalidUrl);
        };
        signer.verify(url, now_unix_secs)
    }

    /// Privileged `resolveBrowserPreviewSource`: returns the source `file:///` URL or `None`.
    pub fn resolve_preview_source(&self, url: &str, now_unix_secs: u64) -> Option<String> {
        self.preview_signer
            .as_ref()
            .and_then(|signer| signer.resolve_preview_source(url, now_unix_secs))
    }
}

/// Origin of an allowed `http:` or `https:` destination without credentials.
pub fn destination_origin(input: &str) -> Option<String> {
    let trimmed = input.trim();
    let (scheme, rest) = split_http_scheme(trimmed)?;
    authority_origin(scheme, rest)
}

/// Origin of a credential-free `ws:` / `wss:` WebSocket endpoint, or `None` when malformed or
/// carrying embedded credentials. WebSocket URLs are only allowed as sub-resources (never as
/// frames, main-frame navigations, or downloads).
fn websocket_origin(input: &str) -> Option<String> {
    let trimmed = input.trim();
    let (scheme, rest) = split_ws_scheme(trimmed)?;
    authority_origin(scheme, rest)
}

fn authority_origin(scheme: &str, rest: &str) -> Option<String> {
    let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
    if authority.is_empty()
        || authority.contains('\\')
        || authority.contains('@')
        || authority.to_ascii_lowercase().contains("%40")
        || authority
            .chars()
            .any(|c| c.is_whitespace() || c.is_control())
    {
        return None;
    }
    let host_port = parse_host_port(authority)?;
    Some(format!("{scheme}://{host_port}"))
}

fn authority_has_credentials(authority: &str) -> bool {
    if authority.is_empty()
        || authority
            .chars()
            .any(|c| c.is_whitespace() || c.is_control())
    {
        return false;
    }
    if authority.contains('@') {
        let Some((_, host_port)) = authority.rsplit_once('@') else {
            return false;
        };
        return parse_host_port(host_port).is_some();
    }
    authority.to_ascii_lowercase().contains("%40")
}

/// Whether `input` is an `http:` or `https:` URL refused solely for embedded credentials.
pub fn is_http_with_credentials(input: &str) -> bool {
    let trimmed = input.trim();
    let Some((_, rest)) = split_http_scheme(trimmed) else {
        return false;
    };
    let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
    authority_has_credentials(authority)
}

fn is_websocket_with_credentials(input: &str) -> bool {
    let trimmed = input.trim();
    let Some((_, rest)) = split_ws_scheme(trimmed) else {
        return false;
    };
    let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
    authority_has_credentials(authority)
}

pub fn is_file_scheme(input: &str) -> bool {
    let trimmed = input.trim();
    trimmed.len() >= 5 && trimmed.as_bytes()[..5].eq_ignore_ascii_case(b"file:")
}

pub fn is_preview_scheme(input: &str) -> bool {
    let trimmed = input.trim();
    let prefix = format!("{PREVIEW_SCHEME}:");
    trimmed.len() >= prefix.len()
        && trimmed.as_bytes()[..prefix.len()].eq_ignore_ascii_case(prefix.as_bytes())
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum BannedScheme {
    File,
    Preview,
}

/// Whether `url` uses a banned raw scheme (`file:` or nested `witcode-html:`), including nested
/// prefixes such as `view-source:file:`, `filesystem:file:`, `blob:file:`, or `blob:witcode-html:`.
pub fn has_banned_scheme(url: &str) -> bool {
    banned_scheme_kind(url).is_some()
}

fn banned_scheme_kind(url: &str) -> Option<BannedScheme> {
    let mut cur = url.trim();
    loop {
        if is_file_scheme(cur) {
            return Some(BannedScheme::File);
        }
        if is_preview_scheme(cur) {
            return Some(BannedScheme::Preview);
        }
        let next = ["view-source:", "filesystem:", "blob:"]
            .iter()
            .find_map(|p| {
                (cur.len() >= p.len()
                    && cur.as_bytes()[..p.len()].eq_ignore_ascii_case(p.as_bytes()))
                .then(|| cur[p.len()..].trim())
            });
        cur = next?;
    }
}

/// Whether `stem` (the part before the first `.`, ignoring trailing spaces) is a reserved Windows
/// DOS device name, including the superscript port forms `COM¹`–`COM³` and `LPT¹`–`LPT³`.
pub fn is_windows_device_name(stem: &str) -> bool {
    let trimmed = stem.trim_end();
    let mut chars = trimmed.chars();
    let prefix: String = chars
        .by_ref()
        .take(3)
        .map(|c| c.to_ascii_lowercase())
        .collect();
    if matches!(prefix.as_str(), "com" | "lpt") {
        if let Some(digit) = chars.next() {
            if chars.next().is_none()
                && matches!(digit, '0'..='9' | '\u{00B9}' | '\u{00B2}' | '\u{00B3}')
            {
                return true;
            }
        }
    }
    matches!(
        trimmed.to_ascii_lowercase().as_str(),
        "con" | "conin$" | "conout$" | "prn" | "aux" | "nul"
    )
}

/// Returns `true` if `raw` is unsafe to pass to any local filesystem API on this host OS.
pub fn is_unc_or_device_path(raw: &str) -> bool {
    is_unc_or_device_path_for(raw, cfg!(windows))
}

/// Platform-parameterized variant of [`is_unc_or_device_path`].
pub fn is_unc_or_device_path_for(raw: &str, windows: bool) -> bool {
    if raw.is_empty() || raw.len() > 4096 || has_control_or_bidi(raw) {
        return true;
    }
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return true;
    }
    if has_unc_or_device_prefix(trimmed) || is_unc_file_uri(trimmed) {
        return true;
    }
    if trimmed
        .get(..5)
        .is_some_and(|s| s.eq_ignore_ascii_case("file:"))
    {
        return true;
    }
    let normalized = trimmed.replace('\\', "/");
    if windows {
        let after_drive = if is_drive_prefix(&normalized) {
            if normalized.as_bytes().get(2) != Some(&b'/') {
                return true;
            }
            &normalized[3..]
        } else {
            normalized.as_str()
        };
        if after_drive.contains(':') {
            return true;
        }
        for seg in after_drive.split('/') {
            if seg.is_empty() || seg == "." || seg == ".." {
                continue;
            }
            let clean = seg.trim_end_matches(['.', ' ']);
            let stem = clean.split('.').next().unwrap_or(clean);
            if is_windows_device_name(stem) {
                return true;
            }
        }
    } else if is_unix_autofs_path(&normalized) {
        return true;
    }
    false
}

pub fn is_unix_autofs_path(normalized: &str) -> bool {
    const ROOTS: &[&str] = &["/net", "/network", "/misc", "/afs"];
    let lower = normalized.to_ascii_lowercase();
    if ROOTS.iter().any(|r| {
        lower == *r
            || lower
                .strip_prefix(r)
                .is_some_and(|rest| rest.starts_with('/'))
    }) {
        return true;
    }
    if let Some(rest) = lower.strip_prefix("/run/user/") {
        if let Some((_, tail)) = rest.split_once('/') {
            if tail == "gvfs" || tail.starts_with("gvfs/") {
                return true;
            }
        }
    }
    false
}

fn has_control_or_bidi(s: &str) -> bool {
    s.chars().any(|c| {
        let n = c as u32;
        n <= 0x1f
            || (0x7f..=0x9f).contains(&n)
            || matches!(n, 0x061c | 0x200e | 0x200f | 0x202a..=0x202e | 0x2066..=0x2069 | 0xfeff)
    })
}

fn has_unc_or_device_prefix(s: &str) -> bool {
    let b = s.as_bytes();
    if b.len() >= 2 && matches!(b[0], b'/' | b'\\') && matches!(b[1], b'/' | b'\\') {
        return true;
    }
    b.len() >= 4
        && matches!(b[0], b'/' | b'\\')
        && b[1] == b'?'
        && b[2] == b'?'
        && matches!(b[3], b'/' | b'\\')
}

fn is_unc_file_uri(s: &str) -> bool {
    let b = s.as_bytes();
    if b.len() < 6 || !b[..5].eq_ignore_ascii_case(b"file:") {
        return false;
    }
    if b[5] == b'\\' {
        return true;
    }
    let Some(after) = strip_file_scheme_slashes(s) else {
        return has_unc_or_device_prefix(&s[5..]);
    };
    if after.is_empty() {
        return false;
    }
    if after.starts_with('\\') || has_unc_or_device_prefix(after) || is_dot_or_q_device(after) {
        return true;
    }
    if let Some(rest) = after.strip_prefix('/') {
        return rest.starts_with(['/', '\\'])
            || is_dot_or_q_device(rest)
            || has_unc_or_device_prefix(&format!("/{rest}"));
    }
    let host = after.split(['/', '\\', '?', '#']).next().unwrap_or("");
    if !host.eq_ignore_ascii_case("localhost") {
        return true;
    }
    let tail = &after[host.len()..];
    if tail.starts_with('\\') || has_unc_or_device_prefix(tail) {
        return true;
    }
    if let Some(rest) = tail.strip_prefix('/') {
        return rest.starts_with(['/', '\\']) || is_dot_or_q_device(rest);
    }
    false
}

fn is_dot_or_q_device(s: &str) -> bool {
    let b = s.as_bytes();
    (b.len() >= 2 && matches!(b[0], b'?' | b'.') && matches!(b[1], b'/' | b'\\'))
        || (b.len() >= 3 && b[0] == b'?' && b[1] == b'?' && matches!(b[2], b'/' | b'\\'))
}

fn is_drive_prefix(s: &str) -> bool {
    let b = s.as_bytes();
    b.len() >= 2 && b[0].is_ascii_alphabetic() && b[1] == b':'
}

fn strip_file_scheme_slashes(s: &str) -> Option<&str> {
    let b = s.as_bytes();
    if b.len() >= 7
        && b[..5].eq_ignore_ascii_case(b"file:")
        && matches!(b[5], b'/' | b'\\')
        && matches!(b[6], b'/' | b'\\')
    {
        Some(&s[7..])
    } else {
        None
    }
}

/// Decoded, dot-resolved local filesystem path of a `file://` URL with no host, or `None` for
/// remote/UNC hosts, encoded separators, or invalid paths. Uses current platform rules.
pub fn local_file_path(input: &str) -> Option<String> {
    local_file_path_for(input, cfg!(windows))
}

/// Platform-parameterized variant of [`local_file_path`], useful for cross-platform tests.
pub fn local_file_path_for(input: &str, windows: bool) -> Option<String> {
    let trimmed = input.trim();
    if trimmed.len() < 8 || !trimmed.as_bytes()[..7].eq_ignore_ascii_case(b"file://") {
        return None;
    }
    let after = &trimmed[7..];
    let raw_path = after.split(['?', '#']).next().unwrap_or(after);
    // Empty authority requires a single leading slash (`file:///...`); reject `file://host/...` and
    // `file:////unc/...`.
    if !raw_path.starts_with('/') || raw_path.starts_with("//") {
        return None;
    }
    if contains_escaped_sep_or_nul(raw_path) {
        return None;
    }
    let decoded = percent_decode(raw_path)?;
    if decoded.chars().any(char::is_control) {
        return None;
    }
    let normalized = decoded.replace('\\', "/");
    if windows {
        resolve_windows_file_path(&normalized)
    } else {
        resolve_unix_file_path(&normalized)
    }
}

/// Whether `input` is a local `file://` URL inside `roots` after lexical and physical
/// (symlink/junction-resolved) containment checks.
pub fn file_url_within(input: &str, roots: &[String]) -> bool {
    if roots.is_empty() {
        return false;
    }
    let Some(target) = local_file_path(input) else {
        return false;
    };
    roots.iter().any(|root| path_within_root(&target, root))
}

/// Lexical + physical containment of an absolute local path inside a safe local workspace root.
pub fn path_within_root(target_lex: &str, root: &str) -> bool {
    if !is_safe_local_workspace_root(root, None) {
        return false;
    }
    verify_within_root(target_lex, root)
}

fn verify_within_root(target: &str, root: &str) -> bool {
    if is_unc_or_device_path(root) || is_unc_or_device_path(target) {
        return false;
    }
    let Ok(canon_root) = std::fs::canonicalize(root) else {
        return false;
    };
    let Some(canon_root) = strip_verbatim_prefix(&canon_root) else {
        return false;
    };
    let Ok(canon_target) = std::fs::canonicalize(target) else {
        return false;
    };
    let Some(canon_target) = strip_verbatim_prefix(&canon_target) else {
        return false;
    };
    path_within_os(&canon_target, &canon_root)
}

pub(crate) fn strip_verbatim_prefix(canon: &Path) -> Option<PathBuf> {
    #[cfg(windows)]
    {
        let s = canon.to_str()?;
        if s.starts_with(r"\\?\UNC\") || s.starts_with(r"\\?\unc\") {
            return None;
        }
        if let Some(rest) = s.strip_prefix(r"\\?\") {
            return Some(PathBuf::from(rest));
        }
        Some(canon.to_path_buf())
    }
    #[cfg(not(windows))]
    {
        Some(canon.to_path_buf())
    }
}

pub fn path_within_os(candidate: &Path, root: &Path) -> bool {
    #[cfg(any(windows, target_os = "macos"))]
    {
        let mut cand = candidate.components();
        for rc in root.components() {
            let Some(cc) = cand.next() else {
                return false;
            };
            if !cc
                .as_os_str()
                .to_string_lossy()
                .eq_ignore_ascii_case(&rc.as_os_str().to_string_lossy())
            {
                return false;
            }
        }
        true
    }
    #[cfg(not(any(windows, target_os = "macos")))]
    {
        candidate.starts_with(root)
    }
}

pub fn allowed_destination(input: &str) -> bool {
    // Raw `file://` URLs are banned unconditionally; local workspace files open exclusively via
    // signed `witcode-html://` preview grants.
    destination_origin(input).is_some()
}

/// Adds the missing scheme for programmatic / agent URLs, plus `:port` shorthand.
pub fn with_scheme(input: &str) -> String {
    let value = input.trim();
    if value.is_empty() || value.eq_ignore_ascii_case("about:blank") {
        return "about:blank".into();
    }
    if is_port_shorthand(value) {
        return format!("http://localhost{value}");
    }
    if has_scheme_slash_slash(value) || has_opaque_scheme(value) {
        return value.to_owned();
    }
    let scheme = if is_loopback_authority(value) {
        "http"
    } else {
        "https"
    };
    format!("{scheme}://{value}")
}

fn refusal_raw(trimmed: &str) -> Option<Refusal> {
    if trimmed.eq_ignore_ascii_case("about:blank") || allowed_destination(trimmed) {
        return None;
    }
    if is_preview_scheme(trimmed) {
        return Some(Refusal::PreviewGrant);
    }
    if is_http_with_credentials(trimmed) {
        return Some(Refusal::Credentials);
    }
    if is_file_scheme(trimmed) {
        return Some(Refusal::FileScheme);
    }
    Some(Refusal::Web)
}

/// Why the pane refuses `input`, or `None` when allowed.
pub fn refusal(input: &str) -> Option<Refusal> {
    refusal_raw(&with_scheme(input))
}

/// Normalizes `input` for agent tools, returning a refusal message on failure.
pub fn normalize_url(input: &str) -> Result<String, String> {
    let url = with_scheme(input);
    match refusal(&url) {
        Some(why) => Err(why.agent_message(false).to_owned()),
        None => Ok(url),
    }
}

/// Frame navigation & redirect guard.
///
/// Main frames use the strict navigation allow-list (credential-free `http:`/`https:`,
/// `about:blank`; signed `witcode-html:` previews are handled by [`UrlPolicy`]). Subframes use an
/// explicit scheme allow-list — `about:blank`, `about:srcdoc` (the URL WebView2 reports for
/// `<iframe srcdoc>`), credential-free `http:`/`https:`, `data:`, and `blob:` URLs whose inner
/// origin is `null/` or credential-free `http:`/`https:` — and deny every other scheme (`file:`,
/// `witcode-html:`, `chrome:`, `chrome-extension:`, `chrome-untrusted:`, `devtools:`,
/// `javascript:`, `view-source:`, `filesystem:`, `ws:`/`wss:`, and arbitrary custom schemes) by
/// default. Main frames still refuse `about:srcdoc`, `data:` and `blob:`.
pub fn frame_guard(url: &str, is_main_frame: bool) -> Option<Refusal> {
    let trimmed = url.trim();
    if trimmed.eq_ignore_ascii_case("about:blank") {
        return None;
    }
    match banned_scheme_kind(trimmed) {
        Some(BannedScheme::File) => return Some(Refusal::FileScheme),
        Some(BannedScheme::Preview) => return Some(Refusal::PreviewGrant),
        None => {}
    }
    if is_main_frame {
        return refusal_raw(trimmed);
    }
    subframe_guard(trimmed)
}

fn subframe_guard(trimmed: &str) -> Option<Refusal> {
    // `about:srcdoc` is the exact (case-insensitive) URL Chromium/WebView2 reports for
    // `<iframe srcdoc>` frame navigations. Never widen this to an `about:` prefix.
    if trimmed.eq_ignore_ascii_case("about:blank") || trimmed.eq_ignore_ascii_case("about:srcdoc") {
        return None;
    }
    if trimmed.chars().any(char::is_control) {
        return Some(Refusal::Web);
    }
    if is_http_with_credentials(trimmed) {
        return Some(Refusal::Credentials);
    }
    if destination_origin(trimmed).is_some() {
        return None;
    }
    if strip_ascii_prefix(trimmed, "data:").is_some() {
        return None;
    }
    if let Some(rest) = strip_ascii_prefix(trimmed, "blob:") {
        return blob_origin_refusal(rest.trim());
    }
    Some(Refusal::Web)
}

fn blob_origin_refusal(inner: &str) -> Option<Refusal> {
    if inner.is_empty() {
        return Some(Refusal::Web);
    }
    if strip_ascii_prefix(inner, "null/").is_some() {
        return None;
    }
    if is_http_with_credentials(inner) {
        return Some(Refusal::Credentials);
    }
    if destination_origin(inner).is_some() {
        return None;
    }
    Some(Refusal::Web)
}

/// Sub-resource & WebSocket guard: uses the explicit subframe allow-list (`about:blank`,
/// `about:srcdoc`, credential-free `http:`/`https:`, `data:`, and valid `blob:` URLs) plus
/// credential-free `ws:`/`wss:` WebSocket endpoints. WebView2 classifies WebSocket handshakes as
/// `COREWEBVIEW2_WEB_RESOURCE_CONTEXT_WEBSOCKET` under `WebResourceRequested` filters matching
/// `*`, so `ws:`/`wss:` are admitted here as sub-resource/connection URLs only — never as frames,
/// main-frame navigations, or downloads. Raw `file:`, nested `witcode-html:`, browser-internal
/// schemes (`chrome:`, `chrome-extension:`, `chrome-untrusted:`, `devtools:`, `view-source:`,
/// `filesystem:`), credentialed URLs and unknown custom schemes are refused by default.
pub fn subresource_allowed(url: &str) -> bool {
    let trimmed = url.trim();
    if banned_scheme_kind(trimmed).is_some() {
        return false;
    }
    if trimmed.chars().any(char::is_control) {
        return false;
    }
    if split_ws_scheme(trimmed).is_some() {
        return !is_websocket_with_credentials(trimmed) && websocket_origin(trimmed).is_some();
    }
    subframe_guard(trimmed).is_none()
}

/// Strict allow-list for download URLs:
/// - `http:` / `https:` without embedded credentials,
/// - `data:` URLs,
/// - `blob:` URLs whose inner origin is `null/` or credential-free `http:`/`https:`.
///
/// Unconditionally rejects `file:`, `witcode-html:`, `chrome-extension:`, `chrome:`, `devtools:`,
/// credentialed `http(s):`, `blob:chrome-extension:`, `blob:witcode-html:`, and `blob:file:`.
pub fn download_url_allowed(url: &str) -> bool {
    let trimmed = url.trim();
    if trimmed.is_empty() || trimmed.chars().any(char::is_control) {
        return false;
    }
    if destination_origin(trimmed).is_some() {
        return true;
    }
    if strip_ascii_prefix(trimmed, "data:").is_some() {
        return true;
    }
    if let Some(rest) = strip_ascii_prefix(trimmed, "blob:") {
        return strip_ascii_prefix(rest, "null/").is_some() || destination_origin(rest).is_some();
    }
    false
}

fn strip_ascii_prefix<'a>(s: &'a str, prefix: &str) -> Option<&'a str> {
    let head = s.as_bytes().get(..prefix.len())?;
    head.eq_ignore_ascii_case(prefix.as_bytes())
        .then(|| &s[prefix.len()..])
}

/// Workspace root safety classification for preview confinement.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WorkspaceRootSafety {
    Safe,
    Home,
    Broad,
    Invalid,
}

/// Lexical classification of whether `root` is narrow enough to confine previews.
pub fn classify_workspace_root(root: &str, home: Option<&str>) -> WorkspaceRootSafety {
    let Some(lex) = normalize_root_lex(root) else {
        return WorkspaceRootSafety::Invalid;
    };
    if is_broad_root_lex(&lex) {
        return WorkspaceRootSafety::Broad;
    }
    if let Some(home_lex) = home.and_then(normalize_root_lex) {
        if eq_path_lex(&lex, &home_lex) {
            return WorkspaceRootSafety::Home;
        }
        if is_home_broad_lex(&lex, &home_lex) {
            return WorkspaceRootSafety::Broad;
        }
    }
    WorkspaceRootSafety::Safe
}

pub fn is_safe_workspace_root(root: &str, home: Option<&str>) -> bool {
    classify_workspace_root(root, home) == WorkspaceRootSafety::Safe
}

/// Local-machine workspace root check: refuses UNC/device namespaces, verifies the physical root
/// and applies the broad/home checks to the resolved path.
pub fn is_safe_local_workspace_root(root: &str, home: Option<&str>) -> bool {
    if !is_safe_workspace_root(root, home) {
        return false;
    }
    if is_unc_or_device_path(root) {
        return false;
    }
    let Ok(canon) = std::fs::canonicalize(root) else {
        return false;
    };
    let Some(verified) = strip_verbatim_prefix(&canon) else {
        return false;
    };
    let Some(verified_str) = verified.to_str() else {
        return false;
    };
    if !is_safe_workspace_root(verified_str, home) {
        return false;
    }
    if let Some(h_raw) = home {
        if let Ok(canon_home) = std::fs::canonicalize(h_raw) {
            if let Some(canon_home) = strip_verbatim_prefix(&canon_home) {
                if let Some(canon_home_str) = canon_home.to_str() {
                    if !is_safe_workspace_root(verified_str, Some(canon_home_str)) {
                        return false;
                    }
                }
            }
        }
    }
    true
}

fn normalize_root_lex(root: &str) -> Option<String> {
    let trimmed = root.trim();
    if trimmed.is_empty() || trimmed.chars().any(char::is_control) {
        return None;
    }
    let norm_raw = trimmed.replace('\\', "/");
    if norm_raw.starts_with("//./") || norm_raw.starts_with("/??/") {
        return None;
    }
    let stripped = if let Some(after_ext) = norm_raw.strip_prefix("//?/") {
        let ab = after_ext.as_bytes();
        if ab.len() < 3 || !ab[0].is_ascii_alphabetic() || ab[1] != b':' || ab[2] != b'/' {
            return None;
        }
        after_ext
    } else {
        norm_raw.as_str()
    };
    let stripped = if stripped.len() >= 3
        && stripped.as_bytes()[0] == b'/'
        && stripped.as_bytes()[1].is_ascii_alphabetic()
        && stripped.as_bytes()[2] == b':'
    {
        &stripped[1..]
    } else {
        stripped
    };
    if stripped.starts_with("///") {
        return None;
    }
    let sb = stripped.as_bytes();
    let is_drive_abs =
        sb.len() >= 3 && sb[0].is_ascii_alphabetic() && sb[1] == b':' && sb[2] == b'/';
    let is_drive_bare = sb.len() == 2 && sb[0].is_ascii_alphabetic() && sb[1] == b':';
    let is_slash_abs = stripped.starts_with('/');
    if !(is_drive_abs || is_drive_bare || is_slash_abs) {
        return None;
    }
    let clean = if stripped == "/" {
        "/"
    } else {
        stripped.trim_end_matches('/')
    };
    if clean.is_empty() {
        return None;
    }
    let body = clean.strip_prefix("//").unwrap_or(clean);
    if body.is_empty() || body.contains("//") {
        return None;
    }
    if clean.split('/').any(|seg| seg == "." || seg == "..") {
        return None;
    }
    Some(if cfg!(windows) {
        clean.to_ascii_lowercase()
    } else {
        clean.to_owned()
    })
}

fn is_broad_root_lex(lex: &str) -> bool {
    let lower = lex.to_ascii_lowercase();
    if lower == "/" {
        return true;
    }
    if lower.len() == 2 && lower.as_bytes()[0].is_ascii_alphabetic() && lower.as_bytes()[1] == b':'
    {
        return true;
    }
    if let Some(rest) = lower.strip_prefix("//") {
        return rest.split('/').filter(|s| !s.is_empty()).count() <= 2;
    }
    if matches!(
        lower.as_str(),
        "/users" | "/home" | "/var/home" | "/var" | "/private/var"
    ) {
        return true;
    }
    if lower.len() >= 3
        && lower.as_bytes()[0].is_ascii_alphabetic()
        && lower.as_bytes()[1] == b':'
        && lower.as_bytes()[2] == b'/'
    {
        let tail = &lower[2..];
        if tail == "/users" {
            return true;
        }
        const WIN_SYSTEM_TREES: &[&str] = &[
            "/windows",
            "/program files",
            "/program files (x86)",
            "/programdata",
            "/system volume information",
        ];
        if WIN_SYSTEM_TREES
            .iter()
            .any(|sys| tail == *sys || tail.starts_with(&format!("{sys}/")))
        {
            return true;
        }
    }
    const UNIX_SYSTEM_TREES: &[&str] = &[
        "/etc",
        "/private/etc",
        "/system",
        "/library",
        "/usr",
        "/bin",
        "/sbin",
        "/dev",
        "/proc",
        "/sys",
        "/boot",
        "/root",
    ];
    UNIX_SYSTEM_TREES
        .iter()
        .any(|sys| lower == *sys || lower.starts_with(&format!("{sys}/")))
}

fn eq_path_lex(a: &str, b: &str) -> bool {
    if cfg!(any(windows, target_os = "macos")) {
        a.eq_ignore_ascii_case(b)
    } else {
        a == b
    }
}

fn is_home_broad_lex(lex: &str, home_lex: &str) -> bool {
    if home_lex.len() > lex.len()
        && home_lex.as_bytes()[lex.len()] == b'/'
        && if cfg!(any(windows, target_os = "macos")) {
            home_lex.as_bytes()[..lex.len()].eq_ignore_ascii_case(lex.as_bytes())
        } else {
            home_lex.as_bytes()[..lex.len()] == *lex.as_bytes()
        }
    {
        return true;
    }
    const SYSTEM_SUFFIXES: &[&str] = &[
        "",
        "/Desktop",
        "/Documents",
        "/Downloads",
        "/AppData",
        "/AppData/Local",
        "/AppData/Roaming",
        "/Library",
    ];
    SYSTEM_SUFFIXES.iter().any(|suffix| {
        let candidate = if suffix.is_empty() {
            home_lex.to_owned()
        } else {
            format!("{home_lex}{suffix}")
        };
        if cfg!(any(windows, target_os = "macos")) {
            lex.eq_ignore_ascii_case(&candidate)
        } else {
            lex == candidate
        }
    })
}

/// Whether a portable workspace-relative path is valid: rejects drive letters, empty/dot segments,
/// backslashes, control characters and (when `windows_rules` is true) Windows colons, trailing
/// dots/spaces and DOS device names including superscript `COM¹..³`/`LPT¹..³`.
pub fn preview_path_valid(path: &str, windows_rules: bool) -> bool {
    if path.is_empty() {
        return false;
    }
    let bytes = path.as_bytes();
    if bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' {
        return false;
    }
    path.split('/').all(|part| {
        !part.is_empty()
            && part != "."
            && part != ".."
            && !part.chars().any(|c| c == '\\' || c.is_control())
            && (!windows_rules || valid_windows_segment(part))
    })
}

/// Whether any segment is a hidden (leading `.`) or sensitive filename.
pub fn is_hidden_or_secret_path(path: &str, windows_rules: bool) -> bool {
    let norm = path.replace('\\', "/");
    let rel = norm.trim_start_matches('/');
    rel.split('/')
        .any(|part| !part.is_empty() && is_hidden_or_secret_segment(part, windows_rules))
}

fn is_hidden_or_secret_segment(part: &str, win_rules: bool) -> bool {
    if part.starts_with('.') {
        return true;
    }
    let lower = part.to_ascii_lowercase();
    matches!(
        lower.as_str(),
        "id_rsa" | "id_dsa" | "id_ecdsa" | "id_ed25519" | "credentials"
    ) || lower.starts_with("secrets.")
        || lower.ends_with(".pem")
        || lower.ends_with(".key")
        || lower.ends_with(".pfx")
        || lower.ends_with(".p12")
        || (win_rules && is_windows_device_name(lower.split('.').next().unwrap_or(&lower)))
}

pub fn is_html_path(path: &str) -> bool {
    let base = path.rsplit(['/', '\\']).next().unwrap_or(path);
    let lower = base.to_ascii_lowercase();
    lower.ends_with(".html") || lower.ends_with(".htm")
}

/// Returns whether a workspace root path uses Windows drive/UNC syntax.
pub fn root_is_windows(root: &str) -> bool {
    let t = root.trim();
    let b = t.as_bytes();
    (b.len() >= 2 && b[0].is_ascii_alphabetic() && b[1] == b':')
        || t.starts_with(r"\\")
        || t.starts_with("//")
}

fn valid_windows_segment(seg: &str) -> bool {
    if seg.contains(':') || seg.ends_with('.') || seg.ends_with(' ') {
        return false;
    }
    let stem = seg.split('.').next().unwrap_or(seg);
    !is_windows_device_name(stem)
}

fn resolve_windows_file_path(path: &str) -> Option<String> {
    let bytes = path.as_bytes();
    if bytes.len() < 3 || bytes[0] != b'/' || !bytes[1].is_ascii_alphabetic() || bytes[2] != b':' {
        return None;
    }
    if bytes.len() > 3 && bytes[3] != b'/' {
        return None;
    }
    let drive = bytes[1] as char;
    let rest = if bytes.len() > 3 { &path[4..] } else { "" };
    let mut stack: Vec<&str> = Vec::new();
    for seg in rest.split('/') {
        if seg.is_empty() || seg == "." {
            continue;
        }
        if seg == ".." {
            stack.pop()?;
            continue;
        }
        if !valid_windows_segment(seg) {
            return None;
        }
        stack.push(seg);
    }
    if stack.is_empty() {
        Some(format!("{drive}:"))
    } else {
        Some(format!("{drive}:/{}", stack.join("/")))
    }
}

fn resolve_unix_file_path(path: &str) -> Option<String> {
    let rest = path.strip_prefix('/')?;
    let mut stack: Vec<&str> = Vec::new();
    for seg in rest.split('/') {
        if seg.is_empty() || seg == "." {
            continue;
        }
        if seg == ".." {
            stack.pop()?;
            continue;
        }
        if seg.chars().any(char::is_control) {
            return None;
        }
        stack.push(seg);
    }
    Some(format!("/{}", stack.join("/")))
}

#[inline]
pub(crate) fn push_encoded_segment(out: &mut String, seg: &str) {
    const UPPER_HEX: &[u8; 16] = b"0123456789ABCDEF";
    for b in seg.bytes() {
        if b.is_ascii_alphanumeric()
            || matches!(
                b,
                b'-' | b'_' | b'.' | b'!' | b'~' | b'*' | b'\'' | b'(' | b')'
            )
        {
            out.push(b as char);
        } else {
            out.push('%');
            out.push(UPPER_HEX[(b >> 4) as usize] as char);
            out.push(UPPER_HEX[(b & 0x0f) as usize] as char);
        }
    }
}

#[inline]
pub(crate) fn push_encoded_rel_path(out: &mut String, path: &str) {
    for (i, seg) in path.split('/').enumerate() {
        if i > 0 {
            out.push('/');
        }
        push_encoded_segment(out, seg);
    }
}

/// Encodes each path segment for URLs while preserving `/` separators.
pub fn encode_rel_path(path: &str) -> String {
    let mut out = String::with_capacity(path.len());
    push_encoded_rel_path(&mut out, path);
    out
}

/// Percent-encodes a whole string for use as a single URL path segment.
pub(crate) fn encode_path_segment_all(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    push_encoded_segment(&mut out, s);
    out
}

/// Builds a `file:///` display URL from a local root path and workspace-relative path.
pub fn local_display_url(root: &str, rel_path: &str, suffix: &str) -> String {
    let clean = root.trim_end_matches(['/', '\\']);
    let leading_slash = clean.starts_with(['/', '\\']);
    let mut out = String::with_capacity(8 + clean.len() + 1 + rel_path.len() + suffix.len());
    out.push_str(if leading_slash { "file://" } else { "file:///" });
    for (i, seg) in clean.split(['/', '\\']).enumerate() {
        if i > 0 {
            out.push('/');
        }
        if i == 0
            && seg.len() == 2
            && seg.as_bytes()[0].is_ascii_alphabetic()
            && seg.as_bytes()[1] == b':'
        {
            out.push_str(seg);
        } else {
            push_encoded_segment(&mut out, seg);
        }
    }
    if !rel_path.is_empty() {
        out.push('/');
        push_encoded_rel_path(&mut out, rel_path);
    }
    out.push_str(suffix);
    out
}

pub(crate) fn contains_escaped_sep_or_nul(raw: &str) -> bool {
    let bytes = raw.as_bytes();
    let mut i = 0;
    while i + 2 < bytes.len() {
        if bytes[i] == b'%' {
            let pair = [
                bytes[i + 1].to_ascii_lowercase(),
                bytes[i + 2].to_ascii_lowercase(),
            ];
            if matches!(&pair, b"2f" | b"5c" | b"00") {
                return true;
            }
            i += 3;
        } else {
            i += 1;
        }
    }
    false
}

pub(crate) fn percent_decode(raw: &str) -> Option<String> {
    let bytes = raw.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            if i + 2 >= bytes.len() {
                return None;
            }
            let hi = (bytes[i + 1] as char).to_digit(16)?;
            let lo = (bytes[i + 2] as char).to_digit(16)?;
            out.push(((hi << 4) | lo) as u8);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8(out).ok()
}

fn is_loopback_authority(value: &str) -> bool {
    let authority = value.split(['/', '\\', '?', '#']).next().unwrap_or("");
    if authority.contains('@') {
        return false;
    }
    let host = if let Some(rest) = authority.strip_prefix('[') {
        let Some(end) = rest.find(']') else {
            return false;
        };
        &authority[..=end + 1]
    } else {
        authority.split(':').next().unwrap_or("")
    };
    loopback_host(host)
}

fn is_port_shorthand(value: &str) -> bool {
    let Some(rest) = value.strip_prefix(':') else {
        return false;
    };
    let port = rest.split(['/', '?', '#']).next().unwrap_or("");
    !port.is_empty() && port.parse::<u16>().is_ok_and(|p| p > 0)
}

fn split_http_scheme(input: &str) -> Option<(&'static str, &str)> {
    if input.len() >= 7 && input.as_bytes()[..7].eq_ignore_ascii_case(b"http://") {
        return Some(("http", &input[7..]));
    }
    if input.len() >= 8 && input.as_bytes()[..8].eq_ignore_ascii_case(b"https://") {
        return Some(("https", &input[8..]));
    }
    None
}

fn split_ws_scheme(input: &str) -> Option<(&'static str, &str)> {
    if input.len() >= 5 && input.as_bytes()[..5].eq_ignore_ascii_case(b"ws://") {
        return Some(("ws", &input[5..]));
    }
    if input.len() >= 6 && input.as_bytes()[..6].eq_ignore_ascii_case(b"wss://") {
        return Some(("wss", &input[6..]));
    }
    None
}

fn split_scheme_slash_slash(input: &str) -> Option<(&str, &str)> {
    let (scheme, rest) = input.split_once("://")?;
    let mut chars = scheme.chars();
    let first = chars.next()?;
    if !first.is_ascii_alphabetic()
        || !chars.all(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '-' | '.'))
    {
        return None;
    }
    Some((scheme, rest))
}

fn has_scheme_slash_slash(input: &str) -> bool {
    split_scheme_slash_slash(input).is_some()
}

fn has_opaque_scheme(input: &str) -> bool {
    let Some((scheme, _)) = input.split_once(':') else {
        return false;
    };
    matches!(
        scheme.to_ascii_lowercase().as_str(),
        "about"
            | "data"
            | "javascript"
            | "vbscript"
            | "blob"
            | "file"
            | "mailto"
            | "tel"
            | "view-source"
            | "chrome"
            | "chrome-extension"
            | "devtools"
            | "ws"
            | "wss"
            | "witcode-html"
            | "workspace"
            | "artifact"
    )
}

fn parse_host_port(authority: &str) -> Option<String> {
    if authority.starts_with('[') {
        let end = authority.find(']')?;
        let ipv6 = &authority[1..end];
        if ipv6.is_empty()
            || !ipv6
                .chars()
                .all(|c| c.is_ascii_hexdigit() || c == ':' || c == '.')
        {
            return None;
        }
        let tail = &authority[end + 1..];
        if tail.is_empty() {
            return Some(authority[..=end].to_ascii_lowercase());
        }
        let port_str = tail.strip_prefix(':')?;
        let port: u16 = port_str.parse().ok()?;
        return Some(format!("[{}]:{port}", ipv6.to_ascii_lowercase()));
    }
    let (host, port) = match authority.split_once(':') {
        Some((h, "")) => (h, None),
        Some((h, p)) => (h, Some(p.parse::<u16>().ok()?)),
        None => (authority, None),
    };
    if host.is_empty()
        || host.contains(':')
        || host.chars().any(|c| {
            matches!(c, '/' | '\\' | '?' | '#' | '@' | '[' | ']' | '%')
                || c.is_whitespace()
                || c.is_control()
        })
    {
        return None;
    }
    match port {
        Some(p) => Some(format!("{}:{p}", host.to_ascii_lowercase())),
        None => Some(host.to_ascii_lowercase()),
    }
}

/// Parses IPv4 permissively according to BSD `inet_aton` / WHATWG URL host rules.
fn parse_ipv4_permissive(hostname: &str) -> Option<std::net::Ipv4Addr> {
    if hostname.is_empty() || hostname.ends_with('.') {
        return None;
    }
    let parts: Vec<&str> = hostname.split('.').collect();
    if parts.is_empty() || parts.len() > 4 {
        return None;
    }
    let mut vals = [0u32; 4];
    for (i, part) in parts.iter().enumerate() {
        if part.is_empty() {
            return None;
        }
        let val = if let Some(hex) = part.strip_prefix("0x").or_else(|| part.strip_prefix("0X")) {
            if hex.is_empty() {
                0
            } else {
                u32::from_str_radix(hex, 16).ok()?
            }
        } else if part.len() > 1 && part.starts_with('0') {
            if !part.bytes().all(|b| (b'0'..=b'7').contains(&b)) {
                return None;
            }
            u32::from_str_radix(part, 8).ok()?
        } else {
            if !part.bytes().all(|b| b.is_ascii_digit()) {
                return None;
            }
            part.parse::<u32>().ok()?
        };
        vals[i] = val;
    }
    let ip_u32 = match parts.len() {
        1 => vals[0],
        2 => {
            if vals[0] > 0xff || vals[1] > 0x00ff_ffff {
                return None;
            }
            (vals[0] << 24) | vals[1]
        }
        3 => {
            if vals[0] > 0xff || vals[1] > 0xff || vals[2] > 0xffff {
                return None;
            }
            (vals[0] << 24) | (vals[1] << 16) | vals[2]
        }
        4 => {
            if vals.iter().any(|&v| v > 0xff) {
                return None;
            }
            (vals[0] << 24) | (vals[1] << 16) | (vals[2] << 8) | vals[3]
        }
        _ => return None,
    };
    Some(std::net::Ipv4Addr::from(ip_u32))
}

fn parse_ipv6_host(hostname: &str) -> Option<std::net::Ipv6Addr> {
    let unbracketed = hostname
        .strip_prefix('[')
        .and_then(|s| s.strip_suffix(']'))
        .unwrap_or(hostname);
    let no_zone = unbracketed.split('%').next().unwrap_or(unbracketed);
    no_zone.parse::<std::net::Ipv6Addr>().ok()
}

/// Whether `hostname` names a loopback address (`localhost`, `*.localhost`, `127.0.0.0/8` in any
/// canonical or permissive `inet_aton` form, `::1`, or IPv4-mapped `::ffff:127.0.0.0/104`).
pub fn loopback_host(hostname: &str) -> bool {
    let h = hostname.trim().trim_end_matches('.');
    if h.is_empty() {
        return false;
    }
    if h.eq_ignore_ascii_case("localhost") {
        return true;
    }
    if h.len() > 10 && h.as_bytes()[h.len() - 10..].eq_ignore_ascii_case(b".localhost") {
        return true;
    }
    if let Some(v6) = parse_ipv6_host(h) {
        return v6.is_loopback()
            || v6.to_ipv4_mapped().is_some_and(|v4| v4.is_loopback())
            || v6.to_ipv4().is_some_and(|v4| v4.is_loopback());
    }
    if let Some(v4) = parse_ipv4_permissive(h) {
        return v4.is_loopback();
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn signer() -> PreviewGrantSigner {
        PreviewGrantSigner::new(b"witcode-url-policy-test-key-0123456789").unwrap()
    }

    #[test]
    fn navigation_allows_web_and_about_blank() {
        let policy = UrlPolicy::new();
        assert_eq!(
            policy
                .check_navigation("https://Example.COM/path?q=1#frag", 0)
                .unwrap(),
            NavigationVerdict::Web {
                origin: "https://example.com".into()
            }
        );
        assert_eq!(
            policy
                .check_navigation("http://localhost:3000/", 0)
                .unwrap(),
            NavigationVerdict::Web {
                origin: "http://localhost:3000".into()
            }
        );
        assert_eq!(
            policy.check_navigation("  about:blank  ", 0).unwrap(),
            NavigationVerdict::AboutBlank
        );
        assert_eq!(
            policy.check_navigation("about:blank#x", 0).unwrap_err(),
            Refusal::Web
        );
        assert_eq!(policy.check_navigation("", 0).unwrap_err(), Refusal::Web);
        assert_eq!(
            policy
                .check_navigation("https://example.com/\u{0000}", 0)
                .unwrap_err(),
            Refusal::Web
        );
    }

    #[test]
    fn navigation_rejects_credentials_and_non_web_schemes() {
        let policy = UrlPolicy::new();
        assert_eq!(
            policy
                .check_navigation("https://user:pass@example.com/", 0)
                .unwrap_err(),
            Refusal::Credentials
        );
        assert_eq!(
            policy
                .check_navigation("https://user%40example.com/", 0)
                .unwrap_err(),
            Refusal::Credentials
        );
        assert_eq!(
            policy
                .check_navigation("http://example.com%40evil.com/", 0)
                .unwrap_err(),
            Refusal::Credentials
        );
        assert_eq!(
            policy
                .check_navigation("javascript:alert(1)", 0)
                .unwrap_err(),
            Refusal::Web
        );
        assert_eq!(
            policy
                .check_navigation("data:text/html,<h1>x</h1>", 0)
                .unwrap_err(),
            Refusal::Web
        );
        assert_eq!(
            policy.check_navigation("chrome://settings", 0).unwrap_err(),
            Refusal::Web
        );
        assert_eq!(
            policy
                .check_navigation("blob:https://example.com/x", 0)
                .unwrap_err(),
            Refusal::Web
        );
        assert_eq!(
            policy
                .check_navigation("https://example.com\\@evil.com", 0)
                .unwrap_err(),
            Refusal::Credentials
        );
        assert_eq!(
            policy
                .check_navigation("https://example.com:99999/", 0)
                .unwrap_err(),
            Refusal::Web
        );
    }

    #[test]
    fn raw_file_urls_are_always_rejected() {
        let policy = UrlPolicy::with_preview_signer(signer());
        for url in [
            "file:///C:/Users/me/project/index.html",
            "FILE:///etc/passwd",
            "file://localhost/C:/x.html",
            "view-source:file:///C:/x.html",
            "blob:file:///C:/x.html",
            "filesystem:file:///C:/x.html",
            "view-source:view-source:file:///C:/x.html",
            "blob:filesystem:file:///C:/x.html",
        ] {
            assert_eq!(
                policy.check_navigation(url, 0).unwrap_err(),
                Refusal::FileScheme,
                "url: {url}"
            );
            assert!(has_banned_scheme(url), "url: {url}");
            assert!(!subresource_allowed(url), "url: {url}");
        }
        assert_eq!(
            policy
                .check_navigation("file:///tmp/x.html", 0)
                .unwrap_err()
                .code(),
            "browser.address.file"
        );
        assert_eq!(Refusal::Credentials.code(), "browser.address.credentials");
        assert_eq!(Refusal::PreviewGrant.code(), "browser.address.preview");
        assert_eq!(Refusal::Web.code(), "browser.address.web");
        assert!(Refusal::FileScheme
            .agent_message(true)
            .contains("Raw file URLs"));
    }

    #[test]
    fn preview_policy_verifies_signed_urls_and_rejects_forgeries() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("site");
        fs::create_dir_all(&root).unwrap();
        fs::write(root.join("index.html"), "<h1>ok</h1>").unwrap();
        let signer = signer();
        let policy = UrlPolicy::with_preview_signer(signer.clone());
        let url = signer.sign(&root, "index.html", 1_000).unwrap();
        match policy.check_navigation(&url, 999).unwrap() {
            NavigationVerdict::Preview {
                source_file_url,
                source_path,
                expires_at,
            } => {
                assert_eq!(expires_at, 1_000);
                assert!(source_file_url.starts_with("file:///"));
                assert!(source_file_url.ends_with("/index.html"));
                let expected =
                    strip_verbatim_prefix(&fs::canonicalize(root.join("index.html")).unwrap())
                        .unwrap();
                assert_eq!(source_path, expected);
            }
            other => panic!("expected preview verdict, got {other:?}"),
        }
        assert_eq!(
            policy.check_navigation(&url, 1_000).unwrap_err(),
            Refusal::PreviewGrant
        );
        let tampered = url.replace("index.html", "other.html");
        assert_eq!(
            policy.check_navigation(&tampered, 999).unwrap_err(),
            Refusal::PreviewGrant
        );
        assert!(policy.resolve_preview_source(&url, 999).is_some());
        assert!(policy.resolve_preview_source(&url, 1_000).is_none());
        assert!(policy.resolve_preview(&url, 1_000).is_err());

        let other_policy =
            UrlPolicy::with_preview_signer(PreviewGrantSigner::new(b"different-key").unwrap());
        assert_eq!(
            other_policy.check_navigation(&url, 999).unwrap_err(),
            Refusal::PreviewGrant
        );
        let empty = UrlPolicy::new();
        assert_eq!(
            empty.check_navigation(&url, 999).unwrap_err(),
            Refusal::PreviewGrant
        );
        assert_eq!(
            policy
                .check_navigation(&format!("view-source:{url}"), 999)
                .unwrap_err(),
            Refusal::PreviewGrant
        );
        assert_eq!(
            Refusal::PreviewGrant.agent_message(true),
            "This local preview URL is invalid, expired, or outside the approved workspace."
        );
    }

    #[test]
    fn destination_origin_and_credentials_helpers() {
        assert_eq!(
            destination_origin("https://Example.COM:8443/a"),
            Some("https://example.com:8443".into())
        );
        assert_eq!(
            destination_origin("  HTTP://LocalHost:80/x "),
            Some("http://localhost:80".into())
        );
        assert_eq!(
            destination_origin("https://[::1]:3000/x"),
            Some("https://[::1]:3000".into())
        );
        assert_eq!(destination_origin("https://user@example.com"), None);
        assert_eq!(destination_origin("https://example.com%40evil.com"), None);
        assert_eq!(destination_origin("file:///etc/passwd"), None);
        assert_eq!(destination_origin("https://example.com\\x"), None);
        assert!(is_http_with_credentials("https://user:pass@example.com"));
        assert!(is_http_with_credentials("https://user%40example.com"));
        assert!(!is_http_with_credentials("https://example.com"));
        assert!(!is_http_with_credentials("ftp://user:pass@example.com"));
        assert!(is_file_scheme("  FiLe:///x"));
        assert!(!is_file_scheme("filesystem:file:///x"));
        assert!(is_preview_scheme("WITCODE-HTML://1.a.b/x"));
        assert!(!is_preview_scheme("witcode-htmlx://1.a.b/x"));
        assert!(!has_banned_scheme("blob:https://example.com/1"));
        assert!(has_banned_scheme("blob:file:///x"));
        assert!(has_banned_scheme("blob:witcode-html://1.a.b/x"));
        assert!(!has_banned_scheme("https://example.com/x"));
    }

    #[test]
    fn local_file_url_decoding_and_platform_rules() {
        assert_eq!(
            local_file_path_for("file:///C:/Users/a%20b/../c.txt", true),
            Some("C:/Users/c.txt".into())
        );
        assert_eq!(
            local_file_path_for("file:///etc/./passwd", false),
            Some("/etc/passwd".into())
        );
        assert_eq!(local_file_path_for("file:///../x", false), None);
        assert_eq!(local_file_path_for("file://host/share/x", true), None);
        assert_eq!(local_file_path_for("file:////unc/share", true), None);
        assert_eq!(local_file_path_for("file:///a%2Fb", false), None);
        assert_eq!(local_file_path_for("file:///a%5Cb", false), None);
        assert_eq!(local_file_path_for("file:///a%00b", false), None);
        assert_eq!(local_file_path_for("file:///C:/CON.txt", true), None);
        assert_eq!(local_file_path_for("file:///C:/x:stream", true), None);
        assert_eq!(local_file_path_for("file:///C:/sub/nul.html", true), None);
        assert_eq!(local_file_path_for("file:///C:/trail./a.txt", true), None);
        assert_eq!(
            local_file_path_for("file:///C:/ok/a.txt?x=1#f", true),
            Some("C:/ok/a.txt".into())
        );
        assert_eq!(local_file_path_for("file:///etc/passwd", true), None);
        assert_eq!(local_file_path_for("https://example.com/x", true), None);
    }

    #[test]
    fn file_url_containment_requires_existing_canonical_target_inside_root() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("proj");
        fs::create_dir_all(root.join("pages")).unwrap();
        fs::write(root.join("pages/index.html"), "ok").unwrap();
        let outside = dir.path().join("outside.html");
        fs::write(&outside, "no").unwrap();
        let root_str = root.to_string_lossy().replace('\\', "/");
        let inside_path = root.join("pages").join("index.html");
        let inside_str = inside_path.to_string_lossy().replace('\\', "/");
        let inside_url = local_display_url(&inside_str, "", "");
        assert!(file_url_within(
            &inside_url,
            std::slice::from_ref(&root_str)
        ));
        assert!(path_within_root(&inside_str, &root_str));
        let outside_str = outside.to_string_lossy().replace('\\', "/");
        let outside_url = local_display_url(&outside_str, "", "");
        assert!(!file_url_within(
            &outside_url,
            std::slice::from_ref(&root_str)
        ));
        assert!(!path_within_root(&outside_str, &root_str));
        assert!(!file_url_within(&inside_url, &[]));
        assert!(!file_url_within(&inside_url, &["C:/Windows".into()]));
        assert!(!path_within_root(&inside_str, "/"));
    }

    #[test]
    fn windows_device_names_unc_and_ads_rejected() {
        for good in [
            "CON", "con", "NUL", "aux", "PRN", "COM1", "com9", "LPT1", "LPT9", "COM0", "COM¹",
            "COM²", "LPT³", "CONIN$", "CONOUT$", "con ",
        ] {
            assert!(is_windows_device_name(good), "expected device: {good}");
        }
        for bad in [
            "COM10", "LPT0x", "COM", "LPT", "CONSOLE", "NUL2", "COM¹¹", "", "PRN2", "AUX1",
        ] {
            assert!(!is_windows_device_name(bad), "expected non-device: {bad}");
        }
        for unsafe_path in [
            r"\\server\share\file",
            "//server/share/file",
            r"\\?\C:\Windows\system32",
            r"\\.\pipe\name",
            r"C:\x:stream",
            r"C:\sub\CON",
            r"C:\sub\nul.txt",
            "C:x",
            "file:///C:/x",
            "FILE:///etc/passwd",
            "bad\u{202e}name",
            "",
            "   ",
        ] {
            assert!(
                is_unc_or_device_path_for(unsafe_path, true),
                "expected windows unsafe: {unsafe_path}"
            );
        }
        assert!(!is_unc_or_device_path_for(
            r"C:\Users\me\proj\index.html",
            true
        ));
        assert!(is_unc_or_device_path_for("/net/share/x", false));
        assert!(is_unc_or_device_path_for(
            "/run/user/1000/gvfs/smb/x",
            false
        ));
        assert!(!is_unc_or_device_path_for(
            "/home/user/proj/index.html",
            false
        ));
        assert!(!is_unc_or_device_path_for("C:/Users/me/index.html", false));
        assert!(is_unc_or_device_path_for("//server/share", false));
        assert!(is_unc_or_device_path_for("/afs/x", false));
        assert!(!is_unc_or_device_path_for("/netflix", false));
    }

    #[test]
    fn workspace_root_classification() {
        assert_eq!(
            classify_workspace_root("", None),
            WorkspaceRootSafety::Invalid
        );
        assert_eq!(
            classify_workspace_root("/", None),
            WorkspaceRootSafety::Broad
        );
        assert_eq!(
            classify_workspace_root("/etc", None),
            WorkspaceRootSafety::Broad
        );
        assert_eq!(
            classify_workspace_root("/usr/local/x", None),
            WorkspaceRootSafety::Broad
        );
        assert_eq!(
            classify_workspace_root("/tmp/project", None),
            WorkspaceRootSafety::Safe
        );
        assert_eq!(
            classify_workspace_root("/tmp/../x", None),
            WorkspaceRootSafety::Invalid
        );
        assert_eq!(
            classify_workspace_root("/home/user", Some("/home/user")),
            WorkspaceRootSafety::Home
        );
        assert_eq!(
            classify_workspace_root("/home/user/Downloads", Some("/home/user")),
            WorkspaceRootSafety::Broad
        );
        assert_eq!(
            classify_workspace_root("/home/user/Downloads/x", Some("/home/user")),
            WorkspaceRootSafety::Safe
        );
        assert_eq!(
            classify_workspace_root("/home/user/project", Some("/home/user")),
            WorkspaceRootSafety::Safe
        );
        #[cfg(windows)]
        {
            assert_eq!(
                classify_workspace_root(r"C:\", None),
                WorkspaceRootSafety::Broad
            );
            assert_eq!(
                classify_workspace_root(r"C:\Windows\System32", None),
                WorkspaceRootSafety::Broad
            );
            assert_eq!(
                classify_workspace_root(r"C:\Users", None),
                WorkspaceRootSafety::Broad
            );
            assert_eq!(
                classify_workspace_root(r"\\server\share", None),
                WorkspaceRootSafety::Broad
            );
            assert_eq!(
                classify_workspace_root(r"C:\dev\proj", None),
                WorkspaceRootSafety::Safe
            );
            assert_eq!(
                classify_workspace_root(r"C:\Users\me\x", None),
                WorkspaceRootSafety::Safe
            );
        }
        assert!(is_safe_workspace_root("/tmp/project", None));
        assert!(!is_safe_workspace_root("/", None));

        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("proj");
        fs::create_dir_all(&root).unwrap();
        let root_str = root.to_string_lossy().replace('\\', "/");
        assert!(is_safe_local_workspace_root(&root_str, None));
        assert!(!is_safe_local_workspace_root(
            "/definitely/not/existing/root",
            None
        ));
        assert!(!is_safe_local_workspace_root(r"\\server\share", None));
    }

    #[test]
    fn preview_path_html_and_hidden_rules() {
        assert!(preview_path_valid("index.html", true));
        assert!(preview_path_valid("pages/sub/index.html", true));
        for bad in [
            "",
            "/abs/index.html",
            "a//b.html",
            "a/./b.html",
            "a/../b.html",
            "a\\b.html",
            "C:foo.html",
            "a/b\u{0000}.html",
        ] {
            assert!(!preview_path_valid(bad, false), "expected invalid: {bad:?}");
            assert!(!preview_path_valid(bad, true), "expected invalid: {bad:?}");
        }
        for bad in [
            "CON.html",
            "sub/nul.htm",
            "COM1.html",
            "LPT¹.html",
            "file.html:stream",
            "trail.",
            "trail ",
            "a/aux",
        ] {
            assert!(
                !preview_path_valid(bad, true),
                "expected invalid windows: {bad}"
            );
        }
        assert!(preview_path_valid("CON.html", false));
        assert!(preview_path_valid("a/COM1.html", false));

        assert!(is_html_path("index.html"));
        assert!(is_html_path("dir/INDEX.HTM"));
        assert!(!is_html_path("index.html.js"));
        assert!(!is_html_path("index"));
        assert!(!is_html_path("html"));

        for hidden in [
            ".env",
            "a/.git/config",
            "id_rsa",
            "dir/credentials",
            "secrets.json",
            "cert.pem",
            "key.key",
            "x.PFX",
            "a.p12",
        ] {
            assert!(
                is_hidden_or_secret_path(hidden, false),
                "expected hidden: {hidden}"
            );
        }
        assert!(!is_hidden_or_secret_path("pages/index.html", true));
        assert!(is_hidden_or_secret_path("CON.html", true));
        assert!(!is_hidden_or_secret_path("CON.html", false));
    }

    #[test]
    fn with_scheme_refusal_and_normalize_url() {
        assert_eq!(with_scheme("example.com"), "https://example.com");
        assert_eq!(
            with_scheme("example.com:8443/a"),
            "https://example.com:8443/a"
        );
        assert_eq!(with_scheme("localhost:3000"), "http://localhost:3000");
        assert_eq!(with_scheme(":3000"), "http://localhost:3000");
        assert_eq!(with_scheme("127.0.0.1:8080/x"), "http://127.0.0.1:8080/x");
        assert_eq!(with_scheme("[::1]:3000"), "http://[::1]:3000");
        assert_eq!(
            with_scheme("app.localhost:5173"),
            "http://app.localhost:5173"
        );
        assert_eq!(with_scheme("about:blank"), "about:blank");
        assert_eq!(with_scheme(""), "about:blank");
        assert_eq!(with_scheme("https://example.com"), "https://example.com");
        assert_eq!(with_scheme("file:///C:/x"), "file:///C:/x");
        assert_eq!(with_scheme("javascript:alert(1)"), "javascript:alert(1)");

        assert_eq!(refusal("example.com"), None);
        assert_eq!(refusal("https://example.com"), None);
        assert_eq!(refusal("about:blank"), None);
        assert_eq!(refusal("file:///C:/x"), Some(Refusal::FileScheme));
        assert_eq!(
            refusal("witcode-html://1.a.b/x"),
            Some(Refusal::PreviewGrant)
        );
        assert_eq!(refusal("javascript:alert(1)"), Some(Refusal::Web));
        assert_eq!(
            refusal("https://u:p@example.com"),
            Some(Refusal::Credentials)
        );

        assert_eq!(normalize_url("example.com").unwrap(), "https://example.com");
        assert_eq!(
            normalize_url("localhost:5173").unwrap(),
            "http://localhost:5173"
        );
        let file_err = normalize_url("file:///C:/x").unwrap_err();
        assert!(file_err.contains("Raw file URLs"));
        let cred_err = normalize_url("https://user:pw@example.com").unwrap_err();
        assert!(cred_err.contains("user name or password"));
        assert!(normalize_url("javascript:alert(1)").is_err());
    }

    #[test]
    fn frame_guard_subresource_and_download_rules() {
        assert_eq!(frame_guard("about:blank", true), None);
        assert_eq!(frame_guard("about:blank", false), None);
        // `<iframe srcdoc>` frame navigations report about:srcdoc: allowed for subframes only,
        // exact token (case-insensitive, surrounding whitespace trimmed) and never main frames.
        assert_eq!(frame_guard("about:srcdoc", false), None);
        assert_eq!(frame_guard("  ABOUT:SRCDOC  ", false), None);
        assert_eq!(frame_guard("about:srcdoc", true), Some(Refusal::Web));
        for refused_about in [
            "about:srcdoc/extra",
            "about:srcdoc?x=1",
            "about:srcdoc#fragment",
            "about:srcdoc\nhttps://example.com/",
            "about:blank#fragment",
            "about:",
            "about:version",
        ] {
            assert!(
                frame_guard(refused_about, false).is_some(),
                "{refused_about:?} must be refused for subframes"
            );
        }
        assert_eq!(frame_guard("file:///C:/x", true), Some(Refusal::FileScheme));
        assert_eq!(
            frame_guard("file:///C:/x", false),
            Some(Refusal::FileScheme)
        );
        assert_eq!(
            frame_guard("blob:file:///C:/x", false),
            Some(Refusal::FileScheme)
        );
        assert_eq!(
            frame_guard("witcode-html://1.a.b/x", true),
            Some(Refusal::PreviewGrant)
        );
        assert_eq!(
            frame_guard("filesystem:witcode-html://1.a.b/x", false),
            Some(Refusal::PreviewGrant)
        );
        assert_eq!(frame_guard("javascript:alert(1)", true), Some(Refusal::Web));
        assert_eq!(
            frame_guard("https://u:p@example.com/", true),
            Some(Refusal::Credentials)
        );
        assert_eq!(
            frame_guard("https://u:p@example.com/", false),
            Some(Refusal::Credentials)
        );
        assert_eq!(
            frame_guard("https://example.com%40evil.example/", false),
            Some(Refusal::Credentials)
        );
        assert_eq!(frame_guard("https://example.com/", true), None);
        assert_eq!(frame_guard("https://example.com/", false), None);
        assert_eq!(frame_guard("http://127.0.0.1:8080/frame", false), None);
        assert_eq!(frame_guard("chrome://settings", false), Some(Refusal::Web));
        assert_eq!(frame_guard("devtools://x", false), Some(Refusal::Web));
        assert_eq!(
            frame_guard("chrome-untrusted://x", false),
            Some(Refusal::Web)
        );
        assert_eq!(
            frame_guard("chrome-extension://abcdef/popup.html", false),
            Some(Refusal::Web)
        );
        assert_eq!(
            frame_guard("custom-scheme://host/path", false),
            Some(Refusal::Web)
        );
        assert_eq!(
            frame_guard("javascript:alert(1)", false),
            Some(Refusal::Web)
        );
        assert_eq!(
            frame_guard("view-source:https://example.com", false),
            Some(Refusal::Web)
        );
        assert_eq!(frame_guard("data:text/html,x", false), None);
        assert_eq!(frame_guard("data:text/html,x", true), Some(Refusal::Web));
        assert_eq!(frame_guard("blob:https://example.com/1234", false), None);
        assert_eq!(frame_guard("blob:null/1234", false), None);
        assert_eq!(
            frame_guard("blob:https://u:p@example.com/1234", false),
            Some(Refusal::Credentials)
        );
        assert_eq!(
            frame_guard("blob:chrome-extension://id/1234", false),
            Some(Refusal::Web)
        );
        assert_eq!(
            frame_guard("blob:https://example.com/1234", true),
            Some(Refusal::Web)
        );
        // WebSocket endpoints are sub-resource/connection URLs only: never frames or main frames.
        assert_eq!(
            frame_guard("wss://example.com/socket", false),
            Some(Refusal::Web)
        );
        assert_eq!(
            frame_guard("ws://127.0.0.1:8080/socket", true),
            Some(Refusal::Web)
        );
        assert_eq!(
            frame_guard("wss://user:pass@example.com/socket", false),
            Some(Refusal::Web)
        );

        assert!(subresource_allowed("https://example.com/x.js"));
        assert!(subresource_allowed("http://127.0.0.1:8080/app.js"));
        assert!(subresource_allowed("data:image/png;base64,AA=="));
        assert!(subresource_allowed("blob:https://example.com/1234"));
        assert!(subresource_allowed("blob:null/1234"));
        assert!(subresource_allowed("about:srcdoc"));
        assert!(subresource_allowed("wss://example.com/socket"));
        assert!(subresource_allowed("WS://127.0.0.1:8080/socket"));
        assert!(subresource_allowed(" wss://[::1]:8443/ws "));
        assert!(!subresource_allowed("wss://user:pass@example.com/socket"));
        assert!(!subresource_allowed(
            "ws://example.com%40evil.example/socket"
        ));
        assert!(!subresource_allowed("ws://example.com\\evil/socket"));
        assert!(!subresource_allowed("ws:///socket"));
        assert!(!subresource_allowed("ws://example.com:99999/socket"));
        assert!(!subresource_allowed("ws:example.com/socket"));
        assert!(!subresource_allowed("ws://example.com/so\ncket"));
        assert!(!subresource_allowed("blob:ws://example.com/socket"));
        assert!(!subresource_allowed("https://u:p@example.com/x.js"));
        assert!(!subresource_allowed("file:///C:/x"));
        assert!(!subresource_allowed("view-source:file:///C:/x"));
        assert!(!subresource_allowed("blob:witcode-html://1.a.b/x"));
        assert!(!subresource_allowed("blob:https://u:p@example.com/1234"));
        assert!(!subresource_allowed("blob:chrome-extension://id/x"));
        assert!(!subresource_allowed("chrome-extension://id/x.js"));
        assert!(!subresource_allowed("chrome-untrusted://x/y.js"));
        assert!(!subresource_allowed("chrome://settings"));
        assert!(!subresource_allowed("devtools://x/y.js"));
        assert!(!subresource_allowed("custom-scheme://host/x.js"));
        assert!(!subresource_allowed("javascript:alert(1)"));

        assert!(download_url_allowed("http://example.com/a.txt"));
        assert!(download_url_allowed("https://example.com/a.txt"));
        assert!(download_url_allowed("data:text/plain,hi"));
        assert!(download_url_allowed("blob:https://example.com/uuid"));
        assert!(download_url_allowed("blob:null/uuid"));
        assert!(!download_url_allowed("file:///C:/secret.txt"));
        assert!(!download_url_allowed("witcode-html://1.a.b/x"));
        assert!(!download_url_allowed("blob:file:///C:/secret.txt"));
        assert!(!download_url_allowed("blob:witcode-html://1.a.b/x"));
        assert!(!download_url_allowed("blob:chrome-extension://id/x"));
        assert!(!download_url_allowed("chrome-extension://id/x"));
        assert!(!download_url_allowed("https://user:pw@example.com/a"));
        assert!(!download_url_allowed("javascript:alert(1)"));
        assert!(!download_url_allowed(""));
        assert!(!download_url_allowed("https://example.com/a\nb"));
        assert!(!download_url_allowed("wss://example.com/socket"));
        assert!(!download_url_allowed("about:srcdoc"));
    }

    #[test]
    fn loopback_host_matrix() {
        for good in [
            "localhost",
            "LOCALHOST",
            "localhost.",
            "app.localhost",
            "a.b.localhost",
            "127.0.0.1",
            "127.1",
            "127.0.1.1",
            "2130706433",
            "0x7f000001",
            "0177.0.0.1",
            "[::1]",
            "::1",
            "::ffff:127.0.0.1",
        ] {
            assert!(loopback_host(good), "expected loopback: {good}");
        }
        for bad in [
            "",
            "example.com",
            "localhost.evil.com",
            ".localhost",
            "128.0.0.1",
            "10.0.0.1",
            "127",
            "127.0.0.256",
            "[::2]",
            "127.0.0.1.evil.com",
        ] {
            assert!(!loopback_host(bad), "expected non-loopback: {bad}");
        }
    }
}
