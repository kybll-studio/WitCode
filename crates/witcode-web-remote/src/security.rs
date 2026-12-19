//! Endpoint, origin, query-ticket and resource-limit policy for Web remote control.
//!
//! Ported from opencode's pairing/browser-tunnel guardrails and aligned with WitCode's
//! web-remote contract:
//!
//! - Only `https://` URLs or explicit loopback URLs (`http://127.0.0.1[:port]` and
//!   `http://[::1][:port]`, plus the `ws://` equivalents for WebSocket endpoints) are accepted.
//! - URLs carrying userinfo (`user:pass@host`) are rejected so credentials can never leak into a
//!   QR code, log line or connect URL.
//! - Query tickets are refused on authentication/WebSocket endpoints: the pairing code lives in the
//!   URL fragment (`#pair=<code>`), which browsers never send to the server, and session tokens
//!   travel in headers (or the first `auth_init` frame), never in a query string.
//! - Browser `Origin` headers must exactly match a configured origin (scheme + host + port); missing
//!   or opaque (`null`) origins are refused (fail-closed).
//! - Connection count, frame size and outbound queue depth/bytes are bounded.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

/// Default maximum concurrent relay/loopback connections (device + terminals).
pub const DEFAULT_MAX_CONNECTIONS: usize = 8;
/// Default maximum encoded frame size (512 KiB).
pub const DEFAULT_MAX_FRAME_BYTES: usize = 512 * 1024;
/// Default maximum queued outbound frames per link before backpressure.
pub const DEFAULT_MAX_OUTBOUND_FRAMES: usize = 64;
/// Default maximum queued outbound bytes per link before backpressure.
pub const DEFAULT_MAX_OUTBOUND_BYTES: usize = 4 * 1024 * 1024;
/// Default maximum active (unexpired) one-time pairing codes.
pub const DEFAULT_MAX_PAIRING_CODES: usize = 1000;
/// Default one-time pairing code TTL: 5 minutes (opencode `pairing.ts`).
pub const DEFAULT_PAIRING_TTL_SECS: u64 = 300;
/// Default window-pairing session token TTL: 24 hours.
pub const DEFAULT_SESSION_TTL_SECS: u64 = 24 * 60 * 60;

/// Query parameter names that must never carry a credential. Kept for diagnostics/tests; any
/// query string is refused on authentication endpoints.
pub const TICKET_QUERY_PARAMS: &[&str] = &[
    "ticket",
    "t",
    "token",
    "auth_token",
    "pair",
    "pair_code",
    "code",
];

/// Errors from URL/origin/limit validation.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum SecurityError {
    #[error("endpoint URL is empty or contains control characters")]
    EmptyOrInvalidUrl,
    #[error("endpoint URL contains forbidden characters")]
    ForbiddenUrlCharacters,
    #[error("endpoint URL carries userinfo credentials")]
    UserinfoNotAllowed,
    #[error("endpoint URL has an unsupported or missing scheme")]
    UnsupportedScheme,
    #[error("non-loopback endpoints must use https")]
    InsecureScheme,
    #[error("loopback endpoints must use 127.0.0.1 or [::1]")]
    InvalidLoopbackHost,
    #[error("endpoint host is missing or invalid")]
    InvalidHost,
    #[error("endpoint port is invalid")]
    InvalidPort,
    #[error("endpoint URL must not carry a query or fragment")]
    QueryOrFragmentNotAllowed,
    #[error("endpoint path is not allowed")]
    InvalidPath,
    #[error("query tickets are refused on authentication endpoints")]
    QueryTicketRefused,
    #[error("origin header is missing")]
    MissingOrigin,
    #[error("origin header is invalid or opaque")]
    InvalidOrigin,
    #[error("origin is not allowed")]
    OriginNotAllowed,
    #[error("connection limit reached")]
    ConnectionLimit,
    #[error("frame exceeds the configured maximum size")]
    FrameTooLarge,
    #[error("outbound backpressure limit reached")]
    Backpressure,
    #[error("invalid resource limits")]
    InvalidLimits,
}

/// Which loopback host family is used.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum LoopbackHost {
    V4,
    V6,
}

impl LoopbackHost {
    /// Host component as written inside a URL authority.
    pub fn url_host(self) -> &'static str {
        match self {
            Self::V4 => "127.0.0.1",
            Self::V6 => "[::1]",
        }
    }
}

/// A validated `scheme://host[:port]` origin (no path, query or fragment).
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct Origin {
    /// Lowercase scheme: `https` or `http` (http only for loopback).
    scheme: String,
    /// Lowercase host (already bracketed for IPv6, e.g. `[::1]`).
    host: String,
    /// Explicit port, or `None` when the default port for the scheme applies.
    port: Option<u16>,
    /// Whether the host is loopback (`127.0.0.1` or `[::1]`).
    loopback: bool,
}

impl Origin {
    pub fn scheme(&self) -> &str {
        &self.scheme
    }

    pub fn host(&self) -> &str {
        &self.host
    }

    pub fn port(&self) -> Option<u16> {
        self.port
    }

    pub fn is_loopback(&self) -> bool {
        self.loopback
    }

    /// Canonical origin string (`scheme://host[:port]`), default ports omitted.
    pub fn as_string(&self) -> String {
        match self.port {
            Some(port) => format!("{}://{}:{}", self.scheme, self.host, port),
            None => format!("{}://{}", self.scheme, self.host),
        }
    }

    /// Effective port (explicit or scheme default).
    pub fn effective_port(&self) -> u16 {
        self.port.unwrap_or(match self.scheme.as_str() {
            "https" | "wss" => 443,
            "http" | "ws" => 80,
            _ => 0,
        })
    }

    /// WebSocket URL origin for this origin (`ws:` for loopback http, `wss:` for https).
    pub fn websocket_scheme(&self) -> &'static str {
        if self.scheme == "https" {
            "wss"
        } else {
            "ws"
        }
    }
}

/// A validated base endpoint URL (`scheme://host[:port][/path]`), no query/fragment/userinfo.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EndpointUrl {
    origin: Origin,
    path: String,
}

impl EndpointUrl {
    /// Origin of the endpoint.
    pub fn origin(&self) -> &Origin {
        &self.origin
    }

    /// Normalized path (always starts with `/`, no trailing slash unless root).
    pub fn path(&self) -> &str {
        &self.path
    }

    /// Reassembled base URL without a trailing slash (root is `scheme://host[:port]`).
    pub fn as_string(&self) -> String {
        let origin = self.origin.as_string();
        if self.path == "/" {
            origin
        } else {
            format!("{origin}{}", self.path)
        }
    }

    /// Joins a contract path (`/api/...`) onto this base endpoint.
    pub fn join(&self, absolute_path: &str) -> String {
        let origin = self.origin.as_string();
        if self.path == "/" {
            format!("{origin}{absolute_path}")
        } else {
            let base = self.path.trim_end_matches('/');
            format!("{origin}{base}{absolute_path}")
        }
    }

    /// WebSocket URL for the same endpoint path.
    pub fn websocket_url(&self) -> String {
        let origin = format!(
            "{}://{}",
            self.origin.websocket_scheme(),
            match self.origin.port {
                Some(port) => format!("{}:{}", self.origin.host, port),
                None => self.origin.host.clone(),
            }
        );
        if self.path == "/" {
            origin
        } else {
            format!("{origin}{}", self.path)
        }
    }
}

/// Validates a base endpoint URL. Only `https://` or loopback `http://127.0.0.1` /
/// `http://[::1]` are allowed; userinfo, query strings and fragments are rejected.
pub fn validate_endpoint_url(raw: &str) -> Result<EndpointUrl, SecurityError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.chars().any(|c| c.is_control()) {
        return Err(SecurityError::EmptyOrInvalidUrl);
    }
    if trimmed.chars().any(|c| c.is_whitespace() || c == '\\') {
        return Err(SecurityError::ForbiddenUrlCharacters);
    }
    let (scheme, rest) = trimmed
        .split_once("://")
        .ok_or(SecurityError::UnsupportedScheme)?;
    let scheme = scheme.to_ascii_lowercase();
    if scheme != "http" && scheme != "https" {
        return Err(SecurityError::UnsupportedScheme);
    }
    let (authority_and_path, has_query_or_fragment) = split_query_fragment(rest);
    if has_query_or_fragment {
        return Err(SecurityError::QueryOrFragmentNotAllowed);
    }
    let (authority, path_raw) = match authority_and_path.find('/') {
        Some(idx) => (&authority_and_path[..idx], &authority_and_path[idx..]),
        None => (authority_and_path, "/"),
    };
    let origin = parse_origin_authority(&scheme, authority)?;
    let path = normalize_path(path_raw)?;
    Ok(EndpointUrl { origin, path })
}

/// Validates a relay base URL and returns the Relay V2 HTTP/WS endpoints derived from it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RelayV2Endpoints {
    base: EndpointUrl,
}

impl RelayV2Endpoints {
    pub fn new(base_url: &str) -> Result<Self, SecurityError> {
        let base = validate_endpoint_url(base_url)?;
        Ok(Self { base })
    }

    pub fn base(&self) -> &EndpointUrl {
        &self.base
    }

    /// `POST /api/v1/remote/device`
    pub fn register_url(&self) -> String {
        self.base.join(crate::relay::frame::HTTP_REGISTER_PATH)
    }

    /// `GET /api/v1/remote/device`
    pub fn list_url(&self) -> String {
        self.base.join(crate::relay::frame::HTTP_REGISTER_PATH)
    }

    /// `POST /api/v1/remote/device/delete`
    pub fn delete_url(&self) -> String {
        self.base.join(crate::relay::frame::HTTP_DELETE_PATH)
    }

    /// `POST /api/v1/remote/token`
    pub fn token_url(&self) -> String {
        self.base.join(crate::relay::frame::HTTP_TOKEN_PATH)
    }

    /// WebSocket URL (`wss://…/api/v1/remote/ws2` or `ws://127.0.0.1…/api/v1/remote/ws2`).
    pub fn websocket_url(&self) -> String {
        format!(
            "{}{}",
            self.base.websocket_url(),
            crate::relay::frame::WS_PATH
        )
    }

    /// Validates the derived WebSocket upgrade URL (rejects query tickets and fragments).
    pub fn validate_websocket_url(&self) -> Result<(), SecurityError> {
        validate_ws_upgrade_url(&self.websocket_url()).map(|_| ())
    }
}

/// Validates a WebSocket upgrade URL: `wss://` any host or `ws://` loopback only, no userinfo,
/// no query string at all (so query tickets are refused), and no fragment.
///
/// # Path-agnostic helper
///
/// This validates scheme/authority/query/fragment only and accepts any path. Production callers
/// that know the required route (for example `/api/v1/remote/ws2`) MUST use
/// [`validate_ws_upgrade_url_for_path`] (or an equivalent exact route match) so prefix-matching or
/// traversal paths are not accepted.
pub fn validate_ws_upgrade_url(raw: &str) -> Result<Origin, SecurityError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.chars().any(|c| c.is_control()) {
        return Err(SecurityError::EmptyOrInvalidUrl);
    }
    if trimmed.chars().any(|c| c.is_whitespace() || c == '\\') {
        return Err(SecurityError::ForbiddenUrlCharacters);
    }
    let (scheme, rest) = trimmed
        .split_once("://")
        .ok_or(SecurityError::UnsupportedScheme)?;
    let scheme = scheme.to_ascii_lowercase();
    let http_scheme = match scheme.as_str() {
        "wss" => "https",
        "ws" => "http",
        _ => return Err(SecurityError::UnsupportedScheme),
    };
    let (without_fragment, has_fragment) = match rest.split_once('#') {
        Some((before, _)) => (before, true),
        None => (rest, false),
    };
    if has_fragment {
        return Err(SecurityError::QueryOrFragmentNotAllowed);
    }
    let (authority_and_path, has_query) = match without_fragment.split_once('?') {
        Some((before, _)) => (before, true),
        None => (without_fragment, false),
    };
    if has_query || query_contains_ticket(without_fragment) {
        return Err(SecurityError::QueryTicketRefused);
    }
    let authority = match authority_and_path.find('/') {
        Some(idx) => &authority_and_path[..idx],
        None => authority_and_path,
    };
    parse_origin_authority(http_scheme, authority)
}

/// Validates a WebSocket upgrade URL and requires its path to equal `expected_path` exactly
/// (e.g. `/api/v1/remote/ws2`). Kept separate from [`validate_ws_upgrade_url`] so the base
/// validator stays path-agnostic for callers/tests; the loopback server also checks the exact
/// route path before upgrading.
///
/// # Production entry point
///
/// Production WebSocket upgrade handling for a known endpoint MUST use this exact-path validator
/// (or enforce an equivalent exact route match before calling [`validate_ws_upgrade_url`]); do not
/// accept upgrades using the path-agnostic helper alone.
pub fn validate_ws_upgrade_url_for_path(
    raw: &str,
    expected_path: &str,
) -> Result<Origin, SecurityError> {
    if expected_path.is_empty() || !expected_path.starts_with('/') {
        return Err(SecurityError::InvalidPath);
    }
    let origin = validate_ws_upgrade_url(raw)?;
    let trimmed = raw.trim();
    let rest = trimmed
        .split_once("://")
        .map(|(_, rest)| rest)
        .ok_or(SecurityError::UnsupportedScheme)?;
    // Query and fragment were already rejected above; the remainder is authority[/path].
    let path = match rest.find('/') {
        Some(idx) => &rest[idx..],
        None => "",
    };
    if path != expected_path {
        return Err(SecurityError::InvalidPath);
    }
    Ok(origin)
}

/// Returns true when a raw URL/query string carries a ticket-like query parameter. This is a
/// belt-and-braces check; [`validate_ws_upgrade_url`] already refuses any query string.
pub fn query_contains_ticket(raw: &str) -> bool {
    let query = match raw.split_once('?') {
        Some((_, q)) => q.split('#').next().unwrap_or(q),
        None => return false,
    };
    for pair in query.split(['&', ';']) {
        let name = pair.split('=').next().unwrap_or(pair);
        let decoded = percent_decode_simple(name);
        let normalized = decoded.trim().to_ascii_lowercase();
        if TICKET_QUERY_PARAMS.iter().any(|p| *p == normalized) {
            return true;
        }
    }
    false
}

/// Policy for browser `Origin` headers on WS/HTTP upgrade requests.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OriginPolicy {
    allowed: Vec<Origin>,
}

impl OriginPolicy {
    /// Builds a policy from already-validated origins.
    pub fn new(allowed: Vec<Origin>) -> Self {
        Self { allowed }
    }

    /// Derives the allowed origin from a validated endpoint (its scheme + host + port).
    pub fn for_endpoint(endpoint: &EndpointUrl) -> Self {
        Self {
            allowed: vec![endpoint.origin().clone()],
        }
    }

    /// Loopback server policy allowing both `http://127.0.0.1:<port>` and `http://[::1]:<port>`.
    ///
    /// Retained for backward compatibility; prefer [`Self::for_loopback_host`] to bind the policy
    /// to the actual listener address family.
    pub fn for_loopback(port: u16) -> Result<Self, SecurityError> {
        if port == 0 {
            return Err(SecurityError::InvalidPort);
        }
        let v4 = parse_origin_authority("http", &format!("127.0.0.1:{port}"))?;
        let v6 = parse_origin_authority("http", &format!("[::1]:{port}"))?;
        Ok(Self {
            allowed: vec![v4, v6],
        })
    }

    /// Loopback server policy narrowed to the actual bound address family: only
    /// `http://127.0.0.1:<port>` for [`LoopbackHost::V4`] or `http://[::1]:<port>` for
    /// [`LoopbackHost::V6`].
    pub fn for_loopback_host(host: LoopbackHost, port: u16) -> Result<Self, SecurityError> {
        if port == 0 {
            return Err(SecurityError::InvalidPort);
        }
        let origin = parse_origin_authority("http", &format!("{}:{port}", host.url_host()))?;
        Ok(Self {
            allowed: vec![origin],
        })
    }

    /// Adds an explicit relay origin (`https://host[:port]` or loopback http).
    pub fn allow_origin(mut self, origin: &str) -> Result<Self, SecurityError> {
        let parsed = parse_origin(origin)?;
        if !self.allowed.contains(&parsed) {
            self.allowed.push(parsed);
        }
        Ok(self)
    }

    /// Allowed origins, canonicalized.
    pub fn allowed(&self) -> &[Origin] {
        &self.allowed
    }

    /// Validates an `Origin` header value. Missing or opaque origins are refused.
    pub fn validate(&self, origin_header: Option<&str>) -> Result<&Origin, SecurityError> {
        let raw = origin_header.ok_or(SecurityError::MissingOrigin)?;
        let parsed = parse_origin(raw)?;
        self.allowed
            .iter()
            .find(|allowed| **allowed == parsed)
            .ok_or(SecurityError::OriginNotAllowed)
    }
}

/// Parses a bare origin (`https://host[:port]`, `http://loopback[:port]`), no path/query/fragment.
pub fn parse_origin(raw: &str) -> Result<Origin, SecurityError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.chars().any(|c| c.is_control()) {
        return Err(SecurityError::InvalidOrigin);
    }
    if trimmed.chars().any(|c| c.is_whitespace() || c == '\\') {
        return Err(SecurityError::InvalidOrigin);
    }
    let (scheme, rest) = trimmed
        .split_once("://")
        .ok_or(SecurityError::InvalidOrigin)?;
    if rest.contains('/') || rest.contains('?') || rest.contains('#') {
        return Err(SecurityError::InvalidOrigin);
    }
    parse_origin_authority(&scheme.to_ascii_lowercase(), rest)
}

fn parse_origin_authority(scheme: &str, authority: &str) -> Result<Origin, SecurityError> {
    if scheme != "http" && scheme != "https" {
        return Err(SecurityError::UnsupportedScheme);
    }
    if authority.is_empty() {
        return Err(SecurityError::InvalidHost);
    }
    if authority.contains('@') {
        return Err(SecurityError::UserinfoNotAllowed);
    }
    let (host, port) = split_host_port(authority)?;
    // Normalize default ports so `https://host:443` and `https://host` are the same origin.
    let port = match (scheme, port) {
        ("https", Some(443)) | ("http", Some(80)) => None,
        _ => port,
    };
    if host.is_empty() {
        return Err(SecurityError::InvalidHost);
    }
    let host_lower = host.to_ascii_lowercase();
    let is_v4_loopback = host_lower == "127.0.0.1";
    let is_v6_loopback = host_lower == "[::1]";
    let loopback = is_v4_loopback || is_v6_loopback;
    if scheme == "http" && !loopback {
        return Err(SecurityError::InsecureScheme);
    }
    if host_lower.starts_with('[') {
        // Only the exact `[::1]` IPv6 loopback literal is accepted.
        if !is_v6_loopback {
            return Err(if scheme == "http" {
                SecurityError::InvalidLoopbackHost
            } else {
                SecurityError::InvalidHost
            });
        }
    } else if !is_valid_hostname(&host_lower) {
        return Err(SecurityError::InvalidHost);
    }
    Ok(Origin {
        scheme: scheme.to_owned(),
        host: host_lower,
        port,
        loopback,
    })
}

fn split_host_port(authority: &str) -> Result<(&str, Option<u16>), SecurityError> {
    if let Some(rest) = authority.strip_prefix('[') {
        let close = rest.find(']').ok_or(SecurityError::InvalidHost)?;
        let host_end = close + 2;
        let host = &authority[..host_end];
        let after = &authority[host_end..];
        if after.is_empty() {
            return Ok((host, None));
        }
        let port_raw = after.strip_prefix(':').ok_or(SecurityError::InvalidHost)?;
        return Ok((host, Some(parse_port(port_raw)?)));
    }
    match authority.rsplit_once(':') {
        Some((host, port_raw)) => {
            if host.contains(':') {
                return Err(SecurityError::InvalidHost);
            }
            Ok((host, Some(parse_port(port_raw)?)))
        }
        None => Ok((authority, None)),
    }
}

fn parse_port(raw: &str) -> Result<u16, SecurityError> {
    if raw.is_empty() || raw.len() > 5 || !raw.bytes().all(|b| b.is_ascii_digit()) {
        return Err(SecurityError::InvalidPort);
    }
    let port = raw.parse::<u16>().map_err(|_| SecurityError::InvalidPort)?;
    if port == 0 {
        return Err(SecurityError::InvalidPort);
    }
    Ok(port)
}

fn is_valid_hostname(host: &str) -> bool {
    if host.is_empty() || host.len() > 253 {
        return false;
    }
    if host == "localhost" {
        return true;
    }
    // Reject IPv4-like hosts that are not exactly 127.0.0.1 (e.g. 127.0.0.2, 0.0.0.0).
    let looks_ipv4 = host
        .split('.')
        .all(|label| !label.is_empty() && label.bytes().all(|b| b.is_ascii_digit()));
    if looks_ipv4 {
        return host == "127.0.0.1";
    }
    let labels: Vec<&str> = host.split('.').collect();
    if labels.is_empty() {
        return false;
    }
    labels.iter().all(|label| {
        !label.is_empty()
            && label.len() <= 63
            && !label.starts_with('-')
            && !label.ends_with('-')
            && label
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
    })
}

fn split_query_fragment(rest: &str) -> (&str, bool) {
    match rest.find(['?', '#']) {
        Some(idx) => (&rest[..idx], true),
        None => (rest, false),
    }
}

fn normalize_path(raw: &str) -> Result<String, SecurityError> {
    if raw.is_empty() || raw == "/" {
        return Ok("/".to_owned());
    }
    if raw.contains("//") || raw.contains("..") {
        return Err(SecurityError::ForbiddenUrlCharacters);
    }
    if has_encoded_path_special(raw) {
        return Err(SecurityError::ForbiddenUrlCharacters);
    }
    let mut decoded = raw.to_owned();
    for _ in 0..2 {
        decoded = percent_decode_simple(&decoded);
        if decoded.contains("..")
            || decoded.contains("//")
            || decoded.contains('\\')
            || decoded.contains('?')
            || decoded.contains('#')
            || decoded.chars().any(|c| c.is_control())
        {
            return Err(SecurityError::ForbiddenUrlCharacters);
        }
    }
    let trimmed = raw.trim_end_matches('/');
    if trimmed.is_empty() {
        return Ok("/".to_owned());
    }
    Ok(trimmed.to_owned())
}

/// Rejects percent-encodings of dot, slash, backslash and `%` itself (`%2e`, `%2f`, `%5c`,
/// `%25`, any case) in a base path so encoded traversal/separator variants cannot sneak through a
/// decoder or reverse proxy.
fn has_encoded_path_special(raw: &str) -> bool {
    let bytes = raw.as_bytes();
    let mut index = 0;
    while index + 2 < bytes.len() {
        if bytes[index] == b'%' {
            let hi = (bytes[index + 1] as char).to_ascii_lowercase();
            let lo = (bytes[index + 2] as char).to_ascii_lowercase();
            if matches!((hi, lo), ('2', 'e') | ('2', 'f') | ('5', 'c') | ('2', '5')) {
                return true;
            }
            index += 3;
            continue;
        }
        index += 1;
    }
    false
}

fn percent_decode_simple(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            let hi = (bytes[i + 1] as char).to_digit(16);
            let lo = (bytes[i + 2] as char).to_digit(16);
            if let (Some(hi), Some(lo)) = (hi, lo) {
                out.push(((hi << 4) | lo) as u8);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// Resource limits for the remote-control transport and pairing store.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RemoteLimits {
    pub max_connections: usize,
    pub max_frame_bytes: usize,
    pub max_outbound_frames: usize,
    pub max_outbound_bytes: usize,
    pub max_pairing_codes: usize,
    pub pairing_ttl_secs: u64,
    pub session_ttl_secs: u64,
}

impl Default for RemoteLimits {
    fn default() -> Self {
        Self {
            max_connections: DEFAULT_MAX_CONNECTIONS,
            max_frame_bytes: DEFAULT_MAX_FRAME_BYTES,
            max_outbound_frames: DEFAULT_MAX_OUTBOUND_FRAMES,
            max_outbound_bytes: DEFAULT_MAX_OUTBOUND_BYTES,
            max_pairing_codes: DEFAULT_MAX_PAIRING_CODES,
            pairing_ttl_secs: DEFAULT_PAIRING_TTL_SECS,
            session_ttl_secs: DEFAULT_SESSION_TTL_SECS,
        }
    }
}

impl RemoteLimits {
    /// Rejects zero values so a misconfigured limit never disables a guard.
    pub fn validate(&self) -> Result<(), SecurityError> {
        let positive = self.max_connections > 0
            && self.max_frame_bytes > 0
            && self.max_outbound_frames > 0
            && self.max_outbound_bytes > 0
            && self.max_pairing_codes > 0
            && self.pairing_ttl_secs > 0
            && self.session_ttl_secs > 0;
        if positive {
            Ok(())
        } else {
            Err(SecurityError::InvalidLimits)
        }
    }
}

/// Shared connection counter; permits release their slot on drop.
#[derive(Clone, Debug)]
pub struct ConnectionLimiter {
    max: usize,
    current: Arc<AtomicUsize>,
}

impl ConnectionLimiter {
    pub fn new(max: usize) -> Result<Self, SecurityError> {
        if max == 0 {
            return Err(SecurityError::InvalidLimits);
        }
        Ok(Self {
            max,
            current: Arc::new(AtomicUsize::new(0)),
        })
    }

    pub fn try_acquire(&self) -> Result<ConnectionPermit, SecurityError> {
        loop {
            let current = self.current.load(Ordering::Acquire);
            if current >= self.max {
                return Err(SecurityError::ConnectionLimit);
            }
            if self
                .current
                .compare_exchange(current, current + 1, Ordering::AcqRel, Ordering::Acquire)
                .is_ok()
            {
                return Ok(ConnectionPermit {
                    current: Arc::clone(&self.current),
                });
            }
        }
    }

    pub fn active(&self) -> usize {
        self.current.load(Ordering::Acquire)
    }

    pub fn max(&self) -> usize {
        self.max
    }
}

/// RAII permit for one connection slot.
#[derive(Debug)]
pub struct ConnectionPermit {
    current: Arc<AtomicUsize>,
}

impl Drop for ConnectionPermit {
    fn drop(&mut self) {
        self.current.fetch_sub(1, Ordering::AcqRel);
    }
}

/// Bounded FIFO queue enforcing frame-count and byte backpressure limits.
#[derive(Debug)]
pub struct BackpressureQueue<T> {
    items: VecDeque<(T, usize)>,
    bytes: usize,
    max_frames: usize,
    max_bytes: usize,
}

impl<T> BackpressureQueue<T> {
    pub fn new(max_frames: usize, max_bytes: usize) -> Result<Self, SecurityError> {
        if max_frames == 0 || max_bytes == 0 {
            return Err(SecurityError::InvalidLimits);
        }
        Ok(Self {
            items: VecDeque::new(),
            bytes: 0,
            max_frames,
            max_bytes,
        })
    }

    pub fn push(&mut self, item: T, size_bytes: usize) -> Result<(), SecurityError> {
        if self.items.len() >= self.max_frames
            || self.bytes.saturating_add(size_bytes) > self.max_bytes
        {
            return Err(SecurityError::Backpressure);
        }
        self.bytes += size_bytes;
        self.items.push_back((item, size_bytes));
        Ok(())
    }

    pub fn pop(&mut self) -> Option<T> {
        let (item, size) = self.items.pop_front()?;
        self.bytes -= size;
        Some(item)
    }

    pub fn len(&self) -> usize {
        self.items.len()
    }

    pub fn is_empty(&self) -> bool {
        self.items.is_empty()
    }

    pub fn bytes(&self) -> usize {
        self.bytes
    }

    pub fn clear(&mut self) {
        self.items.clear();
        self.bytes = 0;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn accepts_https_endpoints() {
        let ep = validate_endpoint_url("https://relay.example.com:8443/base/").unwrap();
        assert_eq!(ep.as_string(), "https://relay.example.com:8443/base");
        assert_eq!(ep.origin().host(), "relay.example.com");
        assert_eq!(ep.origin().port(), Some(8443));
        assert!(!ep.origin().is_loopback());
        assert_eq!(
            ep.join("/api/v1/remote/ws2"),
            "https://relay.example.com:8443/base/api/v1/remote/ws2"
        );
        assert_eq!(ep.websocket_url(), "wss://relay.example.com:8443/base");
        let root = validate_endpoint_url("https://relay.example.com").unwrap();
        assert_eq!(root.as_string(), "https://relay.example.com");
        assert_eq!(
            root.join("/api/v1/remote/device"),
            "https://relay.example.com/api/v1/remote/device"
        );
    }

    #[test]
    fn accepts_only_explicit_loopback_for_http() {
        for ok in [
            "http://127.0.0.1:4311",
            "http://127.0.0.1",
            "http://[::1]:4311",
            "http://[::1]",
            "https://127.0.0.1:4311",
        ] {
            let ep = validate_endpoint_url(ok).unwrap_or_else(|e| panic!("{ok}: {e}"));
            assert!(ep.origin().is_loopback(), "{ok}");
        }
        for bad in [
            "http://example.com",
            "http://localhost:4311",
            "http://127.0.0.2:4311",
            "http://0.0.0.0:4311",
            "http://[fe80::1]:4311",
            "ftp://127.0.0.1:4311",
            "ws://127.0.0.1:4311",
            "127.0.0.1:4311",
        ] {
            assert!(
                validate_endpoint_url(bad).is_err(),
                "expected rejection: {bad}"
            );
        }
    }

    #[test]
    fn rejects_userinfo_query_fragment_and_bad_ports() {
        for bad in [
            "https://user:pass@relay.example.com",
            "https://user@relay.example.com",
            "https://relay.example.com?ticket=abc",
            "https://relay.example.com/#frag",
            "http://127.0.0.1:0",
            "http://127.0.0.1:99999",
            "http://127.0.0.1:abc",
            "http://127.0.0.1:",
            "https://relay.example.com/path/../x",
            "https://rel ay.example.com",
        ] {
            assert!(
                validate_endpoint_url(bad).is_err(),
                "expected rejection: {bad}"
            );
        }
    }

    #[test]
    fn ws_upgrade_rejects_any_query_ticket_or_fragment() {
        assert!(validate_ws_upgrade_url("wss://relay.example.com/api/v1/remote/ws2").is_ok());
        assert!(validate_ws_upgrade_url("ws://127.0.0.1:4311/api/v1/remote/ws2").is_ok());
        assert!(validate_ws_upgrade_url("ws://[::1]:4311/api/v1/remote/ws2").is_ok());
        for bad in [
            "wss://relay.example.com/api/v1/remote/ws2?ticket=abc",
            "ws://127.0.0.1:4311/ws?TICKET=abc",
            "ws://127.0.0.1:4311/ws?t%69cket=abc",
            "ws://127.0.0.1:4311/ws?foo=1",
            "wss://relay.example.com/ws#pair=abc",
            "ws://example.com/ws",
            "wss://user:pass@relay.example.com/ws",
        ] {
            assert!(
                validate_ws_upgrade_url(bad).is_err(),
                "expected rejection: {bad}"
            );
        }
        assert!(query_contains_ticket("ws://127.0.0.1/ws?ticket=abc"));
        assert!(query_contains_ticket("ws://127.0.0.1/ws?auth_token=x"));
        assert!(query_contains_ticket("ws://127.0.0.1/ws?a=1;pair_code=2"));
        assert!(!query_contains_ticket("ws://127.0.0.1/ws?path=%2Ftmp"));
    }

    #[test]
    fn relay_v2_endpoints_follow_contract_paths() {
        let ep = RelayV2Endpoints::new("https://remote.example.com").unwrap();
        assert_eq!(
            ep.register_url(),
            "https://remote.example.com/api/v1/remote/device"
        );
        assert_eq!(
            ep.list_url(),
            "https://remote.example.com/api/v1/remote/device"
        );
        assert_eq!(
            ep.delete_url(),
            "https://remote.example.com/api/v1/remote/device/delete"
        );
        assert_eq!(
            ep.token_url(),
            "https://remote.example.com/api/v1/remote/token"
        );
        assert_eq!(
            ep.websocket_url(),
            "wss://remote.example.com/api/v1/remote/ws2"
        );
        ep.validate_websocket_url().unwrap();
        assert!(RelayV2Endpoints::new("http://remote.example.com").is_err());
        assert!(RelayV2Endpoints::new("https://remote.example.com?ticket=1").is_err());
    }

    #[test]
    fn origin_policy_enforces_exact_origin_and_rejects_missing() {
        let policy = OriginPolicy::for_loopback(4311).unwrap();
        assert!(policy.validate(Some("http://127.0.0.1:4311")).is_ok());
        assert!(policy.validate(Some("http://[::1]:4311")).is_ok());
        for bad in [
            None,
            Some("null"),
            Some("http://127.0.0.1:4312"),
            Some("https://127.0.0.1:4311"),
            Some("http://localhost:4311"),
            Some("http://127.0.0.1:4311/path"),
            Some("http://127.0.0.1:4311, http://evil.example"),
            Some("ws://127.0.0.1:4311"),
            Some("https://evil.example"),
        ] {
            assert!(policy.validate(bad).is_err(), "expected rejection: {bad:?}");
        }

        let endpoint = validate_endpoint_url("https://relay.example.com").unwrap();
        let relay_policy = OriginPolicy::for_endpoint(&endpoint);
        assert!(relay_policy
            .validate(Some("https://relay.example.com"))
            .is_ok());
        assert!(relay_policy
            .validate(Some("https://RELAY.example.com:443"))
            .is_ok());
        assert!(relay_policy
            .validate(Some("http://relay.example.com"))
            .is_err());
        assert!(relay_policy
            .validate(Some("https://relay.example.com:8443"))
            .is_err());
    }

    #[test]
    fn loopback_origin_policy_rejects_port_zero() {
        assert_eq!(
            OriginPolicy::for_loopback(0).unwrap_err(),
            SecurityError::InvalidPort
        );
    }

    #[test]
    fn loopback_origin_policy_for_host_is_narrowed_to_address_family() {
        let v4 = OriginPolicy::for_loopback_host(LoopbackHost::V4, 4311).unwrap();
        assert!(v4.validate(Some("http://127.0.0.1:4311")).is_ok());
        assert!(v4.validate(Some("http://[::1]:4311")).is_err());
        let v6 = OriginPolicy::for_loopback_host(LoopbackHost::V6, 4311).unwrap();
        assert!(v6.validate(Some("http://[::1]:4311")).is_ok());
        assert!(v6.validate(Some("http://127.0.0.1:4311")).is_err());
        assert_eq!(
            OriginPolicy::for_loopback_host(LoopbackHost::V4, 0).unwrap_err(),
            SecurityError::InvalidPort
        );
    }

    #[test]
    fn encoded_path_traversal_and_separators_are_rejected() {
        for ok in [
            "https://relay.example.com/base",
            "https://relay.example.com/base/v1/",
            "http://127.0.0.1:4311/base",
        ] {
            validate_endpoint_url(ok).unwrap_or_else(|err| panic!("{ok}: {err}"));
        }
        for bad in [
            "https://relay.example.com/base/%2e%2e/x",
            "https://relay.example.com/base/%2E%2e/x",
            "https://relay.example.com/base/%2e%2E/x",
            "https://relay.example.com/base%2f..%2fx",
            "https://relay.example.com/base%2Fx",
            "https://relay.example.com/base%2F%2Fx",
            "https://relay.example.com/base%5cx",
            "https://relay.example.com/base/%252e%252e/x",
            "https://relay.example.com/base%3fx",
        ] {
            assert!(
                validate_endpoint_url(bad).is_err(),
                "expected rejection: {bad}"
            );
        }
    }

    #[test]
    fn ws_upgrade_path_helper_requires_exact_ws2_path() {
        let origin = validate_ws_upgrade_url_for_path(
            "wss://relay.example.com/api/v1/remote/ws2",
            "/api/v1/remote/ws2",
        )
        .unwrap();
        assert_eq!(origin.as_string(), "https://relay.example.com");
        assert!(validate_ws_upgrade_url_for_path(
            "ws://127.0.0.1:4311/api/v1/remote/ws2",
            "/api/v1/remote/ws2"
        )
        .is_ok());
        for bad in [
            "wss://relay.example.com/api/v1/remote/ws3",
            "wss://relay.example.com/ws2",
            "wss://relay.example.com",
            "wss://relay.example.com/api/v1/remote/ws2/",
            "wss://relay.example.com/api/v1/remote/ws2?ticket=1",
            "wss://relay.example.com/api/v1/remote/ws2#pair=abc",
        ] {
            assert!(
                validate_ws_upgrade_url_for_path(bad, "/api/v1/remote/ws2").is_err(),
                "expected rejection: {bad}"
            );
        }
        assert_eq!(
            validate_ws_upgrade_url_for_path(
                "wss://relay.example.com/api/v1/remote/ws2",
                "api/v1/remote/ws2"
            )
            .unwrap_err(),
            SecurityError::InvalidPath
        );
    }

    #[test]
    fn limits_validate_and_connection_limiter_releases_on_drop() {
        assert!(RemoteLimits::default().validate().is_ok());
        let limits = RemoteLimits {
            max_connections: 0,
            ..RemoteLimits::default()
        };
        assert_eq!(limits.validate().unwrap_err(), SecurityError::InvalidLimits);

        let limiter = ConnectionLimiter::new(2).unwrap();
        let p1 = limiter.try_acquire().unwrap();
        let p2 = limiter.try_acquire().unwrap();
        assert_eq!(limiter.active(), 2);
        assert_eq!(
            limiter.try_acquire().unwrap_err(),
            SecurityError::ConnectionLimit
        );
        drop(p1);
        assert_eq!(limiter.active(), 1);
        let _p3 = limiter.try_acquire().unwrap();
        drop(p2);
        assert_eq!(limiter.active(), 1);
    }

    #[test]
    fn backpressure_queue_bounds_frames_and_bytes() {
        let mut q: BackpressureQueue<u32> = BackpressureQueue::new(2, 10).unwrap();
        q.push(1, 4).unwrap();
        q.push(2, 6).unwrap();
        assert_eq!(q.bytes(), 10);
        assert_eq!(q.push(3, 1).unwrap_err(), SecurityError::Backpressure);
        assert_eq!(q.pop(), Some(1));
        assert_eq!(q.bytes(), 6);
        q.push(3, 4).unwrap();
        assert_eq!(q.push(4, 5).unwrap_err(), SecurityError::Backpressure);
        q.clear();
        assert!(q.is_empty());
        assert_eq!(q.bytes(), 0);
        assert!(BackpressureQueue::<u8>::new(0, 1).is_err());
        assert!(BackpressureQueue::<u8>::new(1, 0).is_err());
    }
}
