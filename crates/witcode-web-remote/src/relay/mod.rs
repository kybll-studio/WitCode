//! Transport abstraction for Web remote control (`RelayTransport`).
//!
//! R0 ships the pure-logic pieces: the trait, the Relay V2 wire codec ([`frame`]) and a real
//! in-memory [`loopback::LoopbackTransport`] implementing local direct-connect semantics (pairing
//! handshake, `auth_init`/`auth_ack`/`pair_status_query`/`data` routing, bounded queues and frame
//! limits). A real network server / Relay V2 WebSocket client needs new dependencies (`axum` or
//! `tokio-tungstenite`), which are not in `Cargo.lock`; see `tmp/phase1/g8/r0-report.md`.

pub mod frame;
pub mod loopback;

use crate::security::{EndpointUrl, RemoteLimits, SecurityError};

/// Transport mode.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum TransportKind {
    /// Local direct connection on `127.0.0.1` / `[::1]`; no public network.
    Loopback,
    /// Self-hosted Relay V2 (`/api/v1/remote/device`, `/token`, WS `/api/v1/remote/ws2`).
    RelayV2,
}

/// Errors from the transport layer.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum TransportError {
    #[error("security check failed: {0}")]
    Security(#[from] SecurityError),
    #[error("frame codec failed: {0}")]
    Frame(#[from] frame::FrameError),
    #[error("connection limit reached")]
    ConnectionLimit,
    #[error("connection for this device already exists")]
    DeviceConflict,
    #[error("link is not authenticated; send auth_init first")]
    NotAuthenticated,
    #[error("protocol violation: {0}")]
    ProtocolViolation(String),
    #[error("outbound backpressure limit reached")]
    Backpressure,
    #[error("link is closed")]
    Closed,
    #[error("transport is not implemented for this mode")]
    NotImplemented,
}

/// Device-side (or terminal-side) link returned by [`RelayTransport::connect_device`].
pub trait RelayLink: Send {
    /// Sends a contract-validated frame. For the first frame this must be `auth_init`.
    fn send(&mut self, message: &frame::ClientMessage, now_secs: u64)
        -> Result<(), TransportError>;
    /// Pops the next queued inbound frame, or `Ok(None)` when the inbox is empty.
    fn recv(&mut self) -> Result<Option<frame::ServerMessage>, TransportError>;
    /// Closes the link and releases its connection slot. Idempotent.
    fn close(&mut self);
    /// Whether the link is still open.
    fn is_open(&self) -> bool;
}

/// Abstraction over how a desktop controller reaches the mobile client.
pub trait RelayTransport: Send + Sync {
    /// Transport mode.
    fn kind(&self) -> TransportKind;

    /// Validated endpoint (https or loopback).
    fn endpoint(&self) -> &EndpointUrl;

    /// WebSocket URL used by the device side (`…/api/v1/remote/ws2`).
    fn device_ws_url(&self) -> String;

    /// URL embedded in the QR code / connect link. The one-time pairing code is placed in the
    /// fragment (`#pair=<code>`) so it is never transmitted as a query ticket.
    fn connect_url(&self, pairing_code: &str) -> String {
        build_connect_url(self.endpoint(), pairing_code)
    }

    /// Opens the device-side link, enforcing connection/frame/backpressure limits.
    fn connect_device(&self, limits: &RemoteLimits) -> Result<Box<dyn RelayLink>, TransportError>;
}

/// Builds `{endpoint}/remote#pair=<code>`; the code is a base64url token and never a query param.
///
/// Returns an empty string (fail-closed) when `pairing_code` is not URL-safe per
/// [`is_safe_pairing_code`], so unsafe codes never reach a QR code, log line or clipboard. Use
/// [`try_build_connect_url`] when an explicit error is preferred.
pub fn build_connect_url(endpoint: &EndpointUrl, pairing_code: &str) -> String {
    try_build_connect_url(endpoint, pairing_code).unwrap_or_default()
}

/// Checked variant of [`build_connect_url`]: rejects codes that are not safe to embed in a URL
/// fragment (empty, too long, or containing URL delimiters/whitespace/control characters).
pub fn try_build_connect_url(
    endpoint: &EndpointUrl,
    pairing_code: &str,
) -> Result<String, SecurityError> {
    if !is_safe_pairing_code(pairing_code) {
        return Err(SecurityError::ForbiddenUrlCharacters);
    }
    Ok(format!(
        "{}/remote#pair={pairing_code}",
        endpoint.as_string()
    ))
}

/// Maximum allowed length of a pairing code accepted into a connect URL.
pub const MAX_PAIRING_CODE_LEN: usize = 64;

/// Returns true when `code` is safe to embed in a connect URL fragment (URL-safe base64url).
pub fn is_safe_pairing_code(code: &str) -> bool {
    !code.is_empty()
        && code.len() <= MAX_PAIRING_CODE_LEN
        && code
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::security::validate_endpoint_url;

    #[test]
    fn connect_url_rejects_unsafe_pairing_codes() {
        let endpoint = validate_endpoint_url("https://relay.example.com").unwrap();
        assert_eq!(
            build_connect_url(&endpoint, "AAAAAAAAAAAAAAAAAAAAAA"),
            "https://relay.example.com/remote#pair=AAAAAAAAAAAAAAAAAAAAAA"
        );
        assert_eq!(
            try_build_connect_url(&endpoint, "abc_-1").unwrap(),
            "https://relay.example.com/remote#pair=abc_-1"
        );
        for bad in [
            "",
            "abc#def",
            "abc?x=1",
            "abc def",
            "abc&x=1",
            "abc\n",
            &"a".repeat(MAX_PAIRING_CODE_LEN + 1),
        ] {
            assert_eq!(
                build_connect_url(&endpoint, bad),
                "",
                "expected empty URL for {bad:?}"
            );
            assert_eq!(
                try_build_connect_url(&endpoint, bad).unwrap_err(),
                SecurityError::ForbiddenUrlCharacters,
                "{bad:?}"
            );
        }
    }
}
