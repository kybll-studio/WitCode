//! Pure Rust core for WitCode Web remote control (`witcode-web-remote`).
//!
//! Phase R0 foundation: no network I/O and no platform bindings. It provides:
//!
//! - [`controller`]: `WebRemoteController` state machine orchestration and contract-shaped status /
//!   start payloads (`getWebRemoteControlStatus`-compatible idle payload).
//! - [`state`]: pure transition table over `WebRemoteControlStatusKind` states, failure reasons and
//!   WebSocket close-code mapping.
//! - [`pairing`]: one-time 16-byte base64url pairing codes with 5-minute TTL and capacity limit.
//! - [`token`]: HMAC-SHA256 `<expiry>.<mac>` session tokens bound to `windowControlSessionId` +
//!   `deviceToken`, with expiry/tamper/revocation checks.
//! - [`security`]: https-or-loopback endpoint validation, origin policy, query-ticket refusal,
//!   connection/frame/backpressure limits.
//! - [`relay`]: `RelayTransport` / `RelayLink` traits, Relay V2 wire codec
//!   (`relay::frame`) and an in-memory loopback transport (`relay::loopback`).
//! - [`server`]: real loopback HTTP/1.1 + WebSocket server (Phase R1) binding only `127.0.0.1` /
//!   `[::1]`, with Relay V2 handshake/frame handling, `WebRemoteController` pairing/token auth,
//!   Origin/Host/query-ticket guards and [`server::LoopbackHostHandler`] host integration.
//! - [`rpc_frame`]: pure logic for the raw RPC fragmentation bridge (`rpc-frame` strict
//!   schema + outbound fragment encoder + inbound single-assembly state machine, `rpc-frame-ack`
//!   validation/tracking and `bridge-degraded` helpers), ported from the shared TS transport.
#![forbid(unsafe_code)]

pub mod controller;
pub mod pairing;
pub mod relay;
pub mod rpc_frame;
pub mod security;
pub mod server;
pub mod state;
pub mod token;

pub use controller::{
    extract_pairing_code, ControllerError, RemoteSettings, StartContext, TransportSettings,
    WebRemoteControlStatus, WebRemoteController, WebRemoteFailure, WebRemoteStartResult,
    TOKEN_KIND_WINDOW_PAIRING,
};
pub use pairing::{PairingCode, PairingCodeStore, PairingConfig, PairingError, RateLimitConfig};
pub use relay::frame;
pub use relay::loopback::LoopbackTransport;
pub use relay::{
    build_connect_url, is_safe_pairing_code, try_build_connect_url, RelayLink, RelayTransport,
    TransportError, TransportKind,
};
pub use security::{
    validate_endpoint_url, validate_ws_upgrade_url, validate_ws_upgrade_url_for_path, EndpointUrl,
    LoopbackHost, Origin, OriginPolicy, RelayV2Endpoints, RemoteLimits, SecurityError,
};
pub use server::{
    ChannelHandler, ConnectionId, LoopbackHostHandler, LoopbackServer, LoopbackServerConfig,
    NoopHandler, ServerError, ServerEvent, ServerHandle, TimeSource, PAIRING_CODE_HEADER,
};
pub use state::{
    failure_reason_from_close_code, transition, ControllerEffects, ControllerEvent, RemoteState,
    Transition, TransitionError, WebRemoteFailureReason,
};
pub use token::{
    generate_device_token, generate_session_id, IssuedToken, TokenAuthority, TokenError,
    VerifiedToken, WindowBinding,
};
