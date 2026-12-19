//! Real loopback HTTP/1.1 + WebSocket server for Web remote control (Phase R1).
//!
//! This module turns the Phase R0 pure-logic pieces ([`WebRemoteController`], pairing codes,
//! session tokens, `OriginPolicy`, `RemoteLimits`, Relay V2 frame codec) into a real socket server
//! bound exclusively to `127.0.0.1` or `[::1]`.
//!
//! # Routes (aligned with `ui/vendor/witcode/shared/src/web-remote-relay/contract.ts`)
//!
//! * `POST /api/v1/remote/token` — contract `WEB_REMOTE_CONTROL_RELAY_V2_HTTP.token`
//!   (`contract.ts:118-123`, request schema `token: z.strictObject({ role })` at `contract.ts:131`).
//!   The strict JSON body must be `{"role":"terminal"}` (the only role a paired window can take).
//!   The one-time pairing code is carried in the `X-Witcode-Pair-Code` request header — never in a
//!   query string (the QR URL keeps it in the fragment `#pair=<code>`, which browsers do not send
//!   to the server). Success returns the contract response envelope
//!   `{"code":0,"msg":"ok","data":{...}}` (`contract.ts:141-163`) with:
//!   `token`, `expires_in`, `expires_at`, `window_control_session_id`, `token_kind`
//!   (`"window-pairing"`). The token is the R0 `<expiry>.<base64url(HMAC-SHA256)>` session token
//!   bound to the active window (not the 16-byte Relay V2 relay token), because authorization is
//!   performed by [`WebRemoteController`] / `TokenAuthority`.
//! * `GET /api/v1/remote/ws2` (WebSocket upgrade) — contract `WEB_REMOTE_CONTROL_RELAY_V2_WS_PATH`
//!   (`contract.ts:124`) and R0 `relay::frame::WS_PATH`. Authentication uses the session token from
//!   the token exchange via `Authorization: Bearer <token>` (never a query ticket). The first
//!   WebSocket text frame must be the contract `auth_init` frame
//!   (`contract.ts:19-24`); after `mark_mobile_connected` succeeds the server replies with
//!   `auth_ack { pair_status: "matched" }` (`contract.ts:75-81`). Subsequent frames follow the
//!   Relay V2 contract (`contract.ts:32-40`, `82-104`):
//!   `pair_status_query` → `pair_status_ack`; `data` → host handler (immediate reply or pushed via
//!   [`ServerHandle`]); malformed/unauthenticated frames are rejected with an `error` frame
//!   (`contract.ts:93-98`) and/or a WebSocket close code.
//!
//! Relay V2 relay-registry routes (`/api/v1/remote/device`, `/api/v1/remote/device/delete`,
//! `contract.ts:119-121`) are **not** implemented on the loopback server (they belong to a relay
//! server): requests to them return `404`. Serving the static mobile web app at `/remote` is also
//! outside the R1 network-layer scope; the connect URL format matches R0
//! (`{origin}/remote#pair=<code>`).
//!
//! # Security guards (fail-closed)
//!
//! * Listener binds only loopback (`127.0.0.1` / `[::1]`); `port = 0` binds an ephemeral port and
//!   [`LoopbackServer::bound_addr`] returns the assigned address.
//! * Every request: `Host` must equal `127.0.0.1:<port>` or `[::1]:<port>` (DNS rebinding guard);
//!   any query string (`?`) is refused with `400` (so query tickets can never reach auth);
//!   `Origin` must validate through R0 [`OriginPolicy::for_loopback_host`] for the bound address
//!   family (missing/`null`/bad origins are refused with `403`); request headers are capped
//!   (`max_http_header_bytes`, 431) and bodies are capped (`max_http_body_bytes`, 413).
//! * Every response carries `Cache-Control: no-store` and `X-Content-Type-Options: nosniff`.
//! * Connection count is bounded by R0 `ConnectionLimiter` / `RemoteLimits::max_connections`
//!   (extra TCP connections receive `503` with a JSON error envelope and are closed).
//! * Client WebSocket frames must be masked; frame size (`max_frame_bytes`), reassembled message
//!   size and fragment count (`max_fragments_per_message`) are bounded; reserved opcodes/bits,
//!   fragmented or oversized control frames are rejected with RFC 6455 close codes
//!   (`1002`/`1003`/`1007`/`1009`). Session/auth failures use R0 contract close codes from
//!   `state.rs` / `web-remote-control.ts:214-221`:
//!   `4004` session-not-found, `4009` session-conflict, `4010` desktop-disconnected,
//!   `4011` session-expired, `4012` workspace-closed (host-initiated via
//!   [`ServerHandle::close_terminal`]), `4013` invalid-mobile-connection.
//! * Every authenticated frame re-verifies the session token and controller state; tokens are
//!   never trusted past expiry, revocation/stop, or a window binding change.
//!
//! # Host wiring (`src-tauri` integration steps)
//!
//! 1. Keep one `Arc<Mutex<WebRemoteController>>` shared between the existing Tauri commands and
//!    [`LoopbackServer`]. Create it with `RemoteSettings::loopback(host, port)` (for an ephemeral
//!    port, initially any valid loopback port, then apply `RemoteSettings::loopback(host,
//!    server.bound_port())` through [`WebRemoteController::apply_settings`] before `start`).
//! 2. Implement [`LoopbackHostHandler`] (or use [`ChannelHandler`]) and start the server:
//!    `LoopbackServer::start(LoopbackServerConfig::new(host, port).with_limits(limits), controller,
//!    Arc::new(handler))`. Pass the same `RemoteLimits` as the controller settings.
//! 3. Use [`LoopbackServer::connect_url`] / [`ServerHandle::connect_url`] (or the controller's
//!    `connectUrl` when the configured port equals the bound port) as the QR / connect URL; the
//!    pairing code stays in the fragment.
//! 4. In the handler, forward [`ServerEvent::TerminalConnected`] / [`ServerEvent::TerminalData`] /
//!    [`ServerEvent::TerminalDisconnected`] into the existing web-remote payload bridge (parse the
//!    JSON `payload` with its `witcode_type` / `requestId` and dispatch to Main/Renderer). Return
//!    `Some(payload)` for an immediate `data` reply, or keep a [`ServerHandle`] (from
//!    [`LoopbackServer::handle`]) and push asynchronously with [`ServerHandle::send_data`] /
//!    [`ServerHandle::broadcast`]. The handler runs on the server runtime thread and must not
//!    block.
//! 5. When the controller stops, auth is lost, settings change or the window closes, call
//!    [`LoopbackServer::stop`] (graceful shutdown closes active terminals with `4010`) or
//!    [`ServerHandle::close_terminal`] with the appropriate contract close code (`4012` workspace
//!    closed, `4010` desktop disconnected, ...). Controller-side revocation is also detected on
//!    the next frame and closes the terminal with the mapped code.
//! 6. Publish controller status changes through the existing `onWebRemoteControlStatusChanged`
//!    channel; `TerminalConnected`/`TerminalDisconnected` correspond to `mobileConnected`
//!    transitions (`running` ⇄ `active`).

mod http;
mod sha1;
mod ws;

use std::collections::HashMap;
use std::fmt;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde_json::{json, Value};
use tokio::io::{AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::tcp::{OwnedReadHalf, OwnedWriteHalf};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::watch;
use tokio::time::timeout;

use crate::controller::{ControllerError, WebRemoteController, TOKEN_KIND_WINDOW_PAIRING};
use crate::pairing::PairingError;
use crate::relay::frame::{
    decode_client_message, encode_server_message, parse_http_request, ClientMessage, FrameError,
    HttpOperation, HttpRequest as RelayHttpRequest, PairStatus, RelayErrorCode, RelayRole,
    ServerMessage, HTTP_TOKEN_PATH, WS_PATH,
};
use crate::security::{
    BackpressureQueue, ConnectionLimiter, ConnectionPermit, LoopbackHost, OriginPolicy,
    RemoteLimits, SecurityError,
};
use crate::state::{
    ControllerEvent, RemoteState, TransitionError, CLOSE_CODE_DESKTOP_DISCONNECTED,
    CLOSE_CODE_INVALID_MOBILE_CONNECTION, CLOSE_CODE_SESSION_CONFLICT, CLOSE_CODE_SESSION_EXPIRED,
    CLOSE_CODE_SESSION_NOT_FOUND,
};
use crate::token::TokenError;

/// Default deadline for reading an HTTP request head (and request body).
pub const DEFAULT_HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);
/// Default deadline for the first WebSocket frame (`auth_init`).
pub const DEFAULT_FIRST_FRAME_TIMEOUT: Duration = Duration::from_secs(10);
/// Default grace period for connection tasks during [`LoopbackServer::stop`].
pub const DEFAULT_SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(2);
/// Default maximum HTTP request head size (request line + headers).
pub const DEFAULT_MAX_HTTP_HEADER_BYTES: usize = 16 * 1024;
/// Default maximum HTTP request body size.
pub const DEFAULT_MAX_HTTP_BODY_BYTES: usize = 64 * 1024;
/// Default maximum number of fragments in one WebSocket data message.
pub const DEFAULT_MAX_FRAGMENTS_PER_MESSAGE: usize = 1024;
/// Header used to carry the one-time pairing code to `POST /api/v1/remote/token`.
pub const PAIRING_CODE_HEADER: &str = "X-Witcode-Pair-Code";

/// Returns the current Unix time in seconds.
pub fn unix_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs())
        .unwrap_or(0)
}

/// Injectable clock used for token/pairing/frame timestamps and controller calls.
#[derive(Clone)]
pub struct TimeSource(Arc<dyn Fn() -> u64 + Send + Sync + 'static>);

impl TimeSource {
    /// Wall-clock Unix seconds.
    pub fn system() -> Self {
        Self(Arc::new(unix_now))
    }

    /// Constant Unix seconds (tests / deterministic hosts).
    pub fn fixed(secs: u64) -> Self {
        Self(Arc::new(move || secs))
    }

    /// Custom time source.
    pub fn from_fn<F>(source: F) -> Self
    where
        F: Fn() -> u64 + Send + Sync + 'static,
    {
        Self(Arc::new(source))
    }

    /// Current time in Unix seconds.
    pub fn now(&self) -> u64 {
        (self.0)()
    }
}

impl Default for TimeSource {
    fn default() -> Self {
        Self::system()
    }
}

impl fmt::Debug for TimeSource {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("TimeSource")
    }
}

/// Configuration for [`LoopbackServer`].
#[derive(Clone, Debug)]
pub struct LoopbackServerConfig {
    /// Loopback host family to bind (`127.0.0.1` or `[::1]`).
    pub host: LoopbackHost,
    /// TCP port; `0` binds an ephemeral port (see [`LoopbackServer::bound_port`]).
    pub port: u16,
    /// Resource limits (connection count, frame size, outbound backpressure).
    pub limits: RemoteLimits,
    /// Deadline for reading an HTTP request head/body.
    pub handshake_timeout: Duration,
    /// Deadline for the first WebSocket frame (`auth_init`).
    pub first_frame_timeout: Duration,
    /// How long [`LoopbackServer::stop`] waits for active connection tasks.
    pub shutdown_timeout: Duration,
    /// Maximum HTTP request head size in bytes.
    pub max_http_header_bytes: usize,
    /// Maximum HTTP request body size in bytes.
    pub max_http_body_bytes: usize,
    /// Maximum WebSocket fragments per data message.
    pub max_fragments_per_message: usize,
    /// Clock used for protocol timestamps and controller calls.
    pub time_source: TimeSource,
}

impl LoopbackServerConfig {
    /// Loopback config with default limits/timeouts and the system clock.
    pub fn new(host: LoopbackHost, port: u16) -> Self {
        Self {
            host,
            port,
            limits: RemoteLimits::default(),
            handshake_timeout: DEFAULT_HANDSHAKE_TIMEOUT,
            first_frame_timeout: DEFAULT_FIRST_FRAME_TIMEOUT,
            shutdown_timeout: DEFAULT_SHUTDOWN_TIMEOUT,
            max_http_header_bytes: DEFAULT_MAX_HTTP_HEADER_BYTES,
            max_http_body_bytes: DEFAULT_MAX_HTTP_BODY_BYTES,
            max_fragments_per_message: DEFAULT_MAX_FRAGMENTS_PER_MESSAGE,
            time_source: TimeSource::system(),
        }
    }

    /// Sets resource limits.
    pub fn with_limits(mut self, limits: RemoteLimits) -> Self {
        self.limits = limits;
        self
    }

    /// Sets the clock.
    pub fn with_time_source(mut self, time_source: TimeSource) -> Self {
        self.time_source = time_source;
        self
    }

    /// Sets the HTTP head/body read deadline.
    pub fn with_handshake_timeout(mut self, timeout: Duration) -> Self {
        self.handshake_timeout = timeout;
        self
    }

    /// Sets the first WebSocket frame (`auth_init`) deadline.
    pub fn with_first_frame_timeout(mut self, timeout: Duration) -> Self {
        self.first_frame_timeout = timeout;
        self
    }

    /// Sets the graceful shutdown grace period.
    pub fn with_shutdown_timeout(mut self, timeout: Duration) -> Self {
        self.shutdown_timeout = timeout;
        self
    }

    /// Sets the maximum HTTP header size.
    pub fn with_max_http_header_bytes(mut self, bytes: usize) -> Self {
        self.max_http_header_bytes = bytes;
        self
    }

    /// Sets the maximum HTTP body size.
    pub fn with_max_http_body_bytes(mut self, bytes: usize) -> Self {
        self.max_http_body_bytes = bytes;
        self
    }

    /// Sets the maximum WebSocket fragments per message.
    pub fn with_max_fragments_per_message(mut self, fragments: usize) -> Self {
        self.max_fragments_per_message = fragments;
        self
    }

    fn validate(&self) -> Result<(), ServerError> {
        self.limits.validate()?;
        if self.max_http_header_bytes == 0
            || self.max_http_body_bytes == 0
            || self.max_fragments_per_message == 0
        {
            return Err(ServerError::InvalidConfig(
                "size limits must be greater than zero".to_owned(),
            ));
        }
        if self.handshake_timeout.is_zero() || self.first_frame_timeout.is_zero() {
            return Err(ServerError::InvalidConfig(
                "handshake and first-frame timeouts must be greater than zero".to_owned(),
            ));
        }
        Ok(())
    }
}

/// Errors from [`LoopbackServer`] / [`ServerHandle`] operations.
#[derive(Debug, thiserror::Error)]
pub enum ServerError {
    #[error("invalid loopback server configuration: {0}")]
    InvalidConfig(String),
    #[error(transparent)]
    Security(#[from] SecurityError),
    #[error("failed to bind loopback listener: {0}")]
    Bind(#[from] std::io::Error),
    #[error("loopback server runtime failed: {0}")]
    Runtime(String),
    #[error("loopback server has stopped")]
    Stopped,
    #[error("unknown or unauthenticated terminal connection")]
    UnknownTerminal,
    #[error("terminal connection closed")]
    Closed,
    #[error("frame codec failed: {0}")]
    Frame(#[from] FrameError),
    #[error("outbound backpressure limit reached")]
    Backpressure,
}

/// Opaque connection identifier assigned by the server.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct ConnectionId(pub u64);

impl fmt::Display for ConnectionId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "conn-{}", self.0)
    }
}

/// Events delivered to the host handler / channel for authenticated terminals.
#[derive(Clone, Debug, PartialEq)]
pub enum ServerEvent {
    /// A terminal completed `auth_init` and the controller transitioned to `active`.
    TerminalConnected {
        connection_id: ConnectionId,
        terminal_sid: String,
        window_control_session_id: String,
    },
    /// A Relay V2 `data` frame arrived from an authenticated terminal. Returning
    /// `Some(payload)` from [`LoopbackHostHandler::on_event`] sends an immediate `data` reply.
    TerminalData {
        connection_id: ConnectionId,
        terminal_sid: String,
        payload: Value,
    },
    /// An authenticated terminal disconnected (client close, error close, host close, shutdown).
    TerminalDisconnected {
        connection_id: ConnectionId,
        terminal_sid: String,
        close_code: Option<u16>,
    },
}

/// Host callback interface for authenticated terminal traffic.
///
/// Called synchronously on the server runtime thread: implementations must return quickly and
/// offload slow work. Push asynchronously with [`ServerHandle::send_data`] /
/// [`ServerHandle::broadcast`] / [`ServerHandle::send_to_terminal`].
pub trait LoopbackHostHandler: Send + Sync + 'static {
    /// Handles a [`ServerEvent`]. Return `Some(payload)` from a [`ServerEvent::TerminalData`]
    /// event to reply with a Relay V2 `data` frame on the same terminal; the return value is
    /// ignored for other events.
    fn on_event(&self, event: ServerEvent) -> Option<Value>;
}

/// Handler that ignores every event (useful for tests / fire-and-forget hosts).
#[derive(Clone, Copy, Debug, Default)]
pub struct NoopHandler;

impl LoopbackHostHandler for NoopHandler {
    fn on_event(&self, _event: ServerEvent) -> Option<Value> {
        None
    }
}

/// Handler that forwards every [`ServerEvent`] to a `std::sync::mpsc` channel.
#[derive(Clone, Debug)]
pub struct ChannelHandler {
    sender: std::sync::mpsc::Sender<ServerEvent>,
}

impl ChannelHandler {
    /// Wraps an existing sender.
    pub fn new(sender: std::sync::mpsc::Sender<ServerEvent>) -> Self {
        Self { sender }
    }

    /// Creates a `(handler, receiver)` pair.
    pub fn channel() -> (Self, std::sync::mpsc::Receiver<ServerEvent>) {
        let (sender, receiver) = std::sync::mpsc::channel();
        (Self::new(sender), receiver)
    }
}

impl LoopbackHostHandler for ChannelHandler {
    fn on_event(&self, event: ServerEvent) -> Option<Value> {
        let _ = self.sender.send(event);
        None
    }
}

struct QueueState {
    queue: BackpressureQueue<Vec<u8>>,
    closed: bool,
}

struct OutboundQueue {
    inner: Mutex<QueueState>,
    notify: tokio::sync::Notify,
}

impl OutboundQueue {
    fn new(limits: &RemoteLimits) -> Result<Self, ServerError> {
        let queue = BackpressureQueue::new(limits.max_outbound_frames, limits.max_outbound_bytes)?;
        Ok(Self {
            inner: Mutex::new(QueueState {
                queue,
                closed: false,
            }),
            notify: tokio::sync::Notify::new(),
        })
    }

    fn push(&self, frame: Vec<u8>, size: usize) -> Result<(), ServerError> {
        {
            let mut guard = lock(&self.inner);
            if guard.closed {
                return Err(ServerError::Closed);
            }
            guard
                .queue
                .push(frame, size)
                .map_err(|_| ServerError::Backpressure)?;
        }
        self.notify.notify_one();
        Ok(())
    }

    fn close(&self) {
        {
            let mut guard = lock(&self.inner);
            guard.closed = true;
        }
        self.notify.notify_one();
    }

    async fn pop(&self) -> Option<Vec<u8>> {
        loop {
            let notified = self.notify.notified();
            {
                let mut guard = lock(&self.inner);
                if let Some(frame) = guard.queue.pop() {
                    return Some(frame);
                }
                if guard.closed {
                    return None;
                }
            }
            notified.await;
        }
    }
}

struct CloseSignal {
    directive: Mutex<Option<(u16, String)>>,
    notify: tokio::sync::Notify,
}

impl CloseSignal {
    fn new() -> Self {
        Self {
            directive: Mutex::new(None),
            notify: tokio::sync::Notify::new(),
        }
    }

    fn request(&self, code: u16, reason: impl Into<String>) {
        {
            let mut guard = lock(&self.directive);
            if guard.is_none() {
                *guard = Some((code, reason.into()));
            }
        }
        self.notify.notify_one();
    }

    fn take(&self) -> Option<(u16, String)> {
        lock(&self.directive).take()
    }
}

struct TerminalEntry {
    #[allow(dead_code)]
    terminal_sid: String,
    outbound: Arc<OutboundQueue>,
    close: Arc<CloseSignal>,
}

struct ConnectionState {
    active_terminal: Option<ConnectionId>,
    terminals: HashMap<ConnectionId, TerminalEntry>,
}

struct ServerInner {
    bound_addr: SocketAddr,
    host: LoopbackHost,
    port: u16,
    limits: RemoteLimits,
    origin_policy: OriginPolicy,
    limiter: ConnectionLimiter,
    controller: Arc<Mutex<WebRemoteController>>,
    handler: Arc<dyn LoopbackHostHandler>,
    time: TimeSource,
    config: LoopbackServerConfig,
    stopped: AtomicBool,
    next_connection_id: AtomicU64,
    connections: Mutex<ConnectionState>,
}

impl ServerInner {
    fn host_header(&self) -> String {
        format!("{}:{}", self.host.url_host(), self.port)
    }

    fn local_origin(&self) -> String {
        format!("http://{}", self.host_header())
    }

    fn connect_url(&self, pairing_code: &str) -> String {
        // Same shape as `relay::build_connect_url`: code stays in the URL fragment. Unsafe codes
        // are rejected fail-closed (empty URL).
        if !crate::relay::is_safe_pairing_code(pairing_code) {
            return String::new();
        }
        format!("{}/remote#pair={pairing_code}", self.local_origin())
    }

    fn send_to_terminal(
        &self,
        connection_id: ConnectionId,
        message: &ServerMessage,
    ) -> Result<(), ServerError> {
        if self.stopped.load(Ordering::SeqCst) {
            return Err(ServerError::Stopped);
        }
        let payload = encode_server_message(message, self.limits.max_frame_bytes)?;
        let frame = ws::encode_frame(ws::OPCODE_TEXT, &payload);
        let size = payload.len();
        let outbound = {
            let guard = lock(&self.connections);
            guard
                .terminals
                .get(&connection_id)
                .map(|entry| Arc::clone(&entry.outbound))
                .ok_or(ServerError::UnknownTerminal)?
        };
        outbound.push(frame, size)
    }

    fn broadcast(&self, message: &ServerMessage) -> Result<usize, ServerError> {
        if self.stopped.load(Ordering::SeqCst) {
            return Err(ServerError::Stopped);
        }
        let payload = encode_server_message(message, self.limits.max_frame_bytes)?;
        let frame = ws::encode_frame(ws::OPCODE_TEXT, &payload);
        let size = payload.len();
        let targets: Vec<Arc<OutboundQueue>> = {
            let guard = lock(&self.connections);
            guard
                .terminals
                .values()
                .map(|entry| Arc::clone(&entry.outbound))
                .collect()
        };
        if targets.is_empty() {
            return Ok(0);
        }
        let mut delivered = 0;
        let mut last_error = None;
        for outbound in targets {
            match outbound.push(frame.clone(), size) {
                Ok(()) => delivered += 1,
                Err(err) => last_error = Some(err),
            }
        }
        if delivered == 0 {
            if let Some(err) = last_error {
                return Err(err);
            }
        }
        Ok(delivered)
    }

    fn close_terminal(
        &self,
        connection_id: ConnectionId,
        code: u16,
        reason: String,
    ) -> Result<(), ServerError> {
        if self.stopped.load(Ordering::SeqCst) {
            return Err(ServerError::Stopped);
        }
        let close = {
            let guard = lock(&self.connections);
            guard
                .terminals
                .get(&connection_id)
                .map(|entry| Arc::clone(&entry.close))
                .ok_or(ServerError::UnknownTerminal)?
        };
        close.request(code, reason);
        Ok(())
    }
}

/// Real loopback HTTP/1.1 + WebSocket server.
pub struct LoopbackServer {
    inner: Arc<ServerInner>,
    shutdown_tx: watch::Sender<bool>,
    thread: Option<std::thread::JoinHandle<()>>,
}

/// Cloneable handle for pushing frames to terminals and querying the server from any thread.
#[derive(Clone)]
pub struct ServerHandle {
    inner: Arc<ServerInner>,
}

impl fmt::Debug for ServerHandle {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ServerHandle")
            .field("bound_addr", &self.inner.bound_addr)
            .finish()
    }
}

impl ServerHandle {
    /// Actual bound loopback address.
    pub fn bound_addr(&self) -> SocketAddr {
        self.inner.bound_addr
    }

    /// Actual bound port.
    pub fn bound_port(&self) -> u16 {
        self.inner.port
    }

    /// `host:port` authority for the `Host` header (e.g. `127.0.0.1:4311` / `[::1]:4311`).
    pub fn host_header(&self) -> String {
        self.inner.host_header()
    }

    /// Loopback origin (`http://127.0.0.1:<port>` / `http://[::1]:<port>`).
    pub fn local_origin(&self) -> String {
        self.inner.local_origin()
    }

    /// `{origin}/remote#pair=<code>` connect URL (pairing code only in the fragment).
    pub fn connect_url(&self, pairing_code: &str) -> String {
        self.inner.connect_url(pairing_code)
    }

    /// Currently open TCP connections (including handshakes), bounded by `max_connections`.
    pub fn active_connections(&self) -> usize {
        self.inner.limiter.active()
    }

    /// Authenticated terminal connection ids.
    pub fn connection_ids(&self) -> Vec<ConnectionId> {
        let guard = lock(&self.inner.connections);
        let mut ids: Vec<ConnectionId> = guard.terminals.keys().copied().collect();
        ids.sort();
        ids
    }

    /// Sends a validated Relay V2 server frame to one authenticated terminal.
    pub fn send_to_terminal(
        &self,
        connection_id: ConnectionId,
        message: &ServerMessage,
    ) -> Result<(), ServerError> {
        self.inner.send_to_terminal(connection_id, message)
    }

    /// Sends a Relay V2 `data` frame with the current `server_ts`.
    pub fn send_data(
        &self,
        connection_id: ConnectionId,
        payload: Value,
    ) -> Result<(), ServerError> {
        let message = ServerMessage::Data {
            payload,
            server_ts: Some(self.inner.time.now()),
        };
        self.send_to_terminal(connection_id, &message)
    }

    /// Broadcasts a validated Relay V2 server frame to every authenticated terminal.
    pub fn broadcast(&self, message: &ServerMessage) -> Result<usize, ServerError> {
        self.inner.broadcast(message)
    }

    /// Broadcasts a Relay V2 `data` frame to every authenticated terminal.
    pub fn broadcast_data(&self, payload: Value) -> Result<usize, ServerError> {
        let message = ServerMessage::Data {
            payload,
            server_ts: Some(self.inner.time.now()),
        };
        self.broadcast(&message)
    }

    /// Asks one terminal connection to close with a WebSocket close code (e.g. `4012`).
    pub fn close_terminal(
        &self,
        connection_id: ConnectionId,
        code: u16,
        reason: impl Into<String>,
    ) -> Result<(), ServerError> {
        self.inner
            .close_terminal(connection_id, code, reason.into())
    }
}

impl LoopbackServer {
    /// Binds the loopback listener and starts the server thread.
    ///
    /// `controller` must be the same `Arc<Mutex<WebRemoteController>>` used by the host commands;
    /// see the module docs for the ephemeral-port wiring order.
    pub fn start(
        config: LoopbackServerConfig,
        controller: Arc<Mutex<WebRemoteController>>,
        handler: Arc<dyn LoopbackHostHandler>,
    ) -> Result<Self, ServerError> {
        config.validate()?;
        let ip: IpAddr = match config.host {
            LoopbackHost::V4 => IpAddr::V4(Ipv4Addr::LOCALHOST),
            LoopbackHost::V6 => IpAddr::V6(Ipv6Addr::LOCALHOST),
        };
        let std_listener = std::net::TcpListener::bind(SocketAddr::new(ip, config.port))?;
        let bound_addr = std_listener.local_addr()?;
        if !bound_addr.ip().is_loopback() {
            return Err(ServerError::InvalidConfig(
                "listener address must be loopback".to_owned(),
            ));
        }
        let port = bound_addr.port();
        std_listener.set_nonblocking(true)?;

        let origin_policy = OriginPolicy::for_loopback_host(config.host, port)?;
        let limiter = ConnectionLimiter::new(config.limits.max_connections)?;
        let time = config.time_source.clone();
        let shutdown_timeout = config.shutdown_timeout;
        let inner = Arc::new(ServerInner {
            bound_addr,
            host: config.host,
            port,
            limits: config.limits.clone(),
            origin_policy,
            limiter,
            controller,
            handler,
            time,
            config,
            stopped: AtomicBool::new(false),
            next_connection_id: AtomicU64::new(1),
            connections: Mutex::new(ConnectionState {
                active_terminal: None,
                terminals: HashMap::new(),
            }),
        });
        let (shutdown_tx, shutdown_rx) = watch::channel(false);
        let (ready_tx, ready_rx) = std::sync::mpsc::sync_channel::<Result<(), ServerError>>(1);
        let thread_inner = Arc::clone(&inner);
        let thread_name = format!("witcode-web-remote-loopback-{port}");
        let thread = std::thread::Builder::new()
            .name(thread_name)
            .spawn(move || {
                let runtime = match tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                {
                    Ok(runtime) => {
                        let _ = ready_tx.send(Ok(()));
                        runtime
                    }
                    Err(err) => {
                        let _ = ready_tx.send(Err(ServerError::Runtime(err.to_string())));
                        return;
                    }
                };
                runtime.block_on(run_server(
                    thread_inner,
                    std_listener,
                    shutdown_rx,
                    shutdown_timeout,
                ));
            })
            .map_err(|err| ServerError::Runtime(err.to_string()))?;

        match ready_rx.recv() {
            Ok(Ok(())) => Ok(Self {
                inner,
                shutdown_tx,
                thread: Some(thread),
            }),
            Ok(Err(err)) => {
                let _ = thread.join();
                Err(err)
            }
            Err(_) => {
                let _ = thread.join();
                Err(ServerError::Runtime(
                    "server thread exited during startup".to_owned(),
                ))
            }
        }
    }

    /// Cloneable handle for outbound pushes / queries.
    pub fn handle(&self) -> ServerHandle {
        ServerHandle {
            inner: Arc::clone(&self.inner),
        }
    }

    /// Actual bound loopback address.
    pub fn bound_addr(&self) -> SocketAddr {
        self.inner.bound_addr
    }

    /// Actual bound port.
    pub fn bound_port(&self) -> u16 {
        self.inner.port
    }

    /// `host:port` authority for the `Host` header.
    pub fn host_header(&self) -> String {
        self.inner.host_header()
    }

    /// Loopback origin (`http://127.0.0.1:<port>` / `http://[::1]:<port>`).
    pub fn local_origin(&self) -> String {
        self.inner.local_origin()
    }

    /// `{origin}/remote#pair=<code>` connect URL.
    pub fn connect_url(&self, pairing_code: &str) -> String {
        self.inner.connect_url(pairing_code)
    }

    /// Currently open TCP connections (including handshakes).
    pub fn active_connections(&self) -> usize {
        self.inner.limiter.active()
    }

    /// Authenticated terminal connection ids.
    pub fn connection_ids(&self) -> Vec<ConnectionId> {
        self.handle().connection_ids()
    }

    /// Sends a validated Relay V2 server frame to one authenticated terminal.
    pub fn send_to_terminal(
        &self,
        connection_id: ConnectionId,
        message: &ServerMessage,
    ) -> Result<(), ServerError> {
        self.inner.send_to_terminal(connection_id, message)
    }

    /// Sends a Relay V2 `data` frame with the current `server_ts`.
    pub fn send_data(
        &self,
        connection_id: ConnectionId,
        payload: Value,
    ) -> Result<(), ServerError> {
        self.handle().send_data(connection_id, payload)
    }

    /// Broadcasts a validated Relay V2 server frame to every authenticated terminal.
    pub fn broadcast(&self, message: &ServerMessage) -> Result<usize, ServerError> {
        self.inner.broadcast(message)
    }

    /// Broadcasts a Relay V2 `data` frame to every authenticated terminal.
    pub fn broadcast_data(&self, payload: Value) -> Result<usize, ServerError> {
        self.handle().broadcast_data(payload)
    }

    /// Asks one terminal connection to close with a WebSocket close code.
    pub fn close_terminal(
        &self,
        connection_id: ConnectionId,
        code: u16,
        reason: impl Into<String>,
    ) -> Result<(), ServerError> {
        self.inner
            .close_terminal(connection_id, code, reason.into())
    }

    /// Whether the server thread is still serving.
    pub fn is_running(&self) -> bool {
        self.thread.is_some() && !self.inner.stopped.load(Ordering::SeqCst)
    }

    /// Stops accepting connections and gracefully closes active terminals with `4010`
    /// (`desktop-disconnected`). Idempotent.
    pub fn stop(&mut self) {
        self.inner.stopped.store(true, Ordering::SeqCst);
        let _ = self.shutdown_tx.send(true);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

impl Drop for LoopbackServer {
    fn drop(&mut self) {
        self.stop();
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

async fn run_server(
    shared: Arc<ServerInner>,
    std_listener: std::net::TcpListener,
    mut shutdown_rx: watch::Receiver<bool>,
    shutdown_timeout: Duration,
) {
    let listener = match TcpListener::from_std(std_listener) {
        Ok(listener) => listener,
        Err(_) => {
            shared.stopped.store(true, Ordering::SeqCst);
            return;
        }
    };
    loop {
        tokio::select! {
            biased;
            changed = shutdown_rx.changed() => {
                if changed.is_err() || *shutdown_rx.borrow() {
                    break;
                }
            }
            accepted = listener.accept() => {
                match accepted {
                    Ok((stream, _peer)) => {
                        let conn_id = ConnectionId(
                            shared.next_connection_id.fetch_add(1, Ordering::Relaxed),
                        );
                        match shared.limiter.try_acquire() {
                            Ok(permit) => {
                                let task_shared = Arc::clone(&shared);
                                let task_shutdown = shutdown_rx.clone();
                                tokio::spawn(async move {
                                    handle_connection(
                                        task_shared,
                                        stream,
                                        conn_id,
                                        permit,
                                        task_shutdown,
                                    )
                                    .await;
                                });
                            }
                            Err(_) => {
                                tokio::spawn(async move {
                                    reject_connection_limit(stream).await;
                                });
                            }
                        }
                    }
                    Err(_) => {
                        tokio::time::sleep(Duration::from_millis(10)).await;
                    }
                }
            }
        }
    }
    shared.stopped.store(true, Ordering::SeqCst);
    drop(listener);
    let deadline = std::time::Instant::now() + shutdown_timeout;
    while shared.limiter.active() > 0 && std::time::Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
}

async fn reject_connection_limit(mut stream: TcpStream) {
    let response = http::HttpResponse::error(&http::HttpFailure::new(
        503,
        http::ERR_CONNECTION_LIMIT,
        "connection limit reached",
    ));
    let bytes = response.to_bytes();
    let _ = timeout(Duration::from_secs(1), stream.write_all(&bytes)).await;
    let _ = stream.shutdown().await;
    let _ = timeout(Duration::from_millis(80), async {
        let mut buf = [0u8; 4096];
        let mut total = 0usize;
        loop {
            match stream.read(&mut buf).await {
                Ok(0) | Err(_) => break,
                Ok(read) => {
                    total = total.saturating_add(read);
                    if total >= 64 * 1024 {
                        break;
                    }
                }
            }
        }
    })
    .await;
}

async fn write_http_response(
    write_half: &mut OwnedWriteHalf,
    response: &http::HttpResponse,
) -> bool {
    let bytes = response.to_bytes();
    matches!(
        timeout(Duration::from_secs(2), write_half.write_all(&bytes)).await,
        Ok(Ok(()))
    )
}

async fn drain_input<R: AsyncReadExt + Unpin>(
    reader: &mut R,
    max_wait: Duration,
    max_bytes: usize,
) {
    let _ = timeout(max_wait, async {
        let mut buf = [0u8; 4096];
        let mut total = 0usize;
        loop {
            match reader.read(&mut buf).await {
                Ok(0) | Err(_) => break,
                Ok(read) => {
                    total = total.saturating_add(read);
                    if total >= max_bytes {
                        break;
                    }
                }
            }
        }
    })
    .await;
}

async fn finish_http_connection(
    write_half: &mut OwnedWriteHalf,
    reader: &mut BufReader<OwnedReadHalf>,
) {
    let _ = write_half.shutdown().await;
    drain_input(reader, Duration::from_millis(80), 64 * 1024).await;
}

async fn handle_connection(
    shared: Arc<ServerInner>,
    stream: TcpStream,
    conn_id: ConnectionId,
    _permit: ConnectionPermit,
    mut shutdown: watch::Receiver<bool>,
) {
    let _ = stream.set_nodelay(true);
    let (read_half, mut write_half) = stream.into_split();
    let mut reader = BufReader::new(read_half);
    if *shutdown.borrow() {
        return;
    }

    let head_future = http::read_request_head(&mut reader, shared.config.max_http_header_bytes);
    let head_result = tokio::select! {
        biased;
        _ = shutdown.changed() => return,
        result = timeout(shared.config.handshake_timeout, head_future) => match result {
            Ok(inner) => inner,
            Err(_) => Err(http::HttpFailure::new(
                408,
                http::ERR_REQUEST_TIMEOUT,
                "request timed out",
            )),
        },
    };
    let request = match head_result {
        Ok(request) => request,
        Err(failure) => {
            let response = http::HttpResponse::error(&failure);
            if write_http_response(&mut write_half, &response).await {
                finish_http_connection(&mut write_half, &mut reader).await;
            }
            return;
        }
    };

    let route = handle_request(&shared, &mut reader, &request, &shutdown).await;
    match route {
        RouteResult::Response(response) => {
            if write_http_response(&mut write_half, &response).await {
                finish_http_connection(&mut write_half, &mut reader).await;
            }
        }
        RouteResult::Upgrade {
            accept,
            window_id,
            token,
        } => {
            let response = http::HttpResponse::upgrade(&accept);
            if !write_http_response(&mut write_half, &response).await {
                return;
            }
            handle_ws_session(
                shared, reader, write_half, conn_id, window_id, token, shutdown,
            )
            .await;
        }
    }
}

enum RouteResult {
    Response(http::HttpResponse),
    Upgrade {
        accept: String,
        window_id: String,
        token: String,
    },
}

fn method_not_allowed(allow: &str) -> http::HttpResponse {
    http::HttpResponse::error(
        &http::HttpFailure::new(405, http::ERR_METHOD_NOT_ALLOWED, "method not allowed")
            .with_header("Allow", allow),
    )
}

async fn handle_request(
    shared: &Arc<ServerInner>,
    reader: &mut BufReader<OwnedReadHalf>,
    request: &http::HttpRequest,
    shutdown: &watch::Receiver<bool>,
) -> RouteResult {
    if let Err(failure) = http::validate_host(request, shared.port) {
        return RouteResult::Response(http::HttpResponse::error(&failure));
    }
    let origin_header = match request.single_header("origin") {
        Ok(value) => value,
        Err(failure) => return RouteResult::Response(http::HttpResponse::error(&failure)),
    };
    if let Err(err) = shared.origin_policy.validate(origin_header) {
        let failure = http::HttpFailure::new(
            403,
            http::ERR_ORIGIN_NOT_ALLOWED,
            format!("origin rejected: {err}"),
        );
        return RouteResult::Response(http::HttpResponse::error(&failure));
    }
    match (request.method.as_str(), request.path.as_str()) {
        ("POST", HTTP_TOKEN_PATH) => {
            RouteResult::Response(handle_token_request(shared, request, reader, shutdown).await)
        }
        ("GET", WS_PATH) => handle_ws_upgrade(shared, request),
        (_, HTTP_TOKEN_PATH) => RouteResult::Response(method_not_allowed("POST")),
        (_, WS_PATH) => RouteResult::Response(method_not_allowed("GET")),
        _ => RouteResult::Response(http::HttpResponse::error(&http::HttpFailure::new(
            404,
            http::ERR_NOT_FOUND,
            "not found",
        ))),
    }
}

async fn handle_token_request(
    shared: &Arc<ServerInner>,
    request: &http::HttpRequest,
    reader: &mut BufReader<OwnedReadHalf>,
    shutdown: &watch::Receiver<bool>,
) -> http::HttpResponse {
    let body = match read_json_body(shared, request, reader, shutdown).await {
        Ok(body) => body,
        Err(failure) => return http::HttpResponse::error(&failure),
    };
    let parsed = match parse_http_request(HttpOperation::Token, &body) {
        Ok(parsed) => parsed,
        Err(err) => {
            return http::HttpResponse::error(&http::HttpFailure::new(
                400,
                http::ERR_BAD_REQUEST,
                format!("invalid token request: {err}"),
            ));
        }
    };
    let RelayHttpRequest::Token { role } = parsed else {
        return http::HttpResponse::error(&http::HttpFailure::new(
            400,
            http::ERR_BAD_REQUEST,
            "invalid token request",
        ));
    };
    if role != RelayRole::Terminal {
        return http::HttpResponse::error(&http::HttpFailure::new(
            400,
            http::ERR_BAD_REQUEST,
            "loopback pairing only supports role terminal",
        ));
    }
    let pairing_code = match request.single_header("x-witcode-pair-code") {
        Ok(Some(value)) => value.trim(),
        Ok(None) => {
            return http::HttpResponse::error(&http::HttpFailure::new(
                400,
                http::ERR_BAD_REQUEST,
                format!("missing {PAIRING_CODE_HEADER} header"),
            ));
        }
        Err(failure) => return http::HttpResponse::error(&failure),
    };
    if pairing_code.is_empty() || pairing_code.len() > 128 {
        return http::HttpResponse::error(&http::HttpFailure::new(
            400,
            http::ERR_BAD_REQUEST,
            format!("invalid {PAIRING_CODE_HEADER} header"),
        ));
    }

    let now = shared.time.now();
    let outcome = {
        let mut controller = lock(&shared.controller);
        match controller.window_binding() {
            None => Err((controller.state(), ControllerError::NoActiveSession)),
            Some(binding) => match controller.consume_pairing_code(pairing_code, &binding, now) {
                Ok(issued) => Ok((issued, binding)),
                Err(err) => Err((controller.state(), err)),
            },
        }
    };
    match outcome {
        Ok((issued, binding)) => {
            let expires_in = issued.expires_at.saturating_sub(now);
            let data = json!({
                "token": issued.token,
                "expires_in": expires_in,
                "expires_at": issued.expires_at,
                "window_control_session_id": binding.window_control_session_id,
                "token_kind": TOKEN_KIND_WINDOW_PAIRING,
            });
            http::HttpResponse::ok_data(data)
        }
        Err((state, err)) => pairing_error_response(state, &err),
    }
}

fn pairing_error_response(state: RemoteState, err: &ControllerError) -> http::HttpResponse {
    let failure = match err {
        ControllerError::Pairing(PairingError::InvalidCode | PairingError::Expired) => {
            http::HttpFailure::new(
                401,
                i64::from(CLOSE_CODE_INVALID_MOBILE_CONNECTION),
                "pairing code is invalid or expired",
            )
        }
        ControllerError::Pairing(PairingError::RateLimited) => http::HttpFailure::new(
            429,
            i64::from(CLOSE_CODE_INVALID_MOBILE_CONNECTION),
            "too many failed pairing attempts; try again later",
        ),
        ControllerError::NoActiveSession => http::HttpFailure::new(
            409,
            i64::from(CLOSE_CODE_SESSION_NOT_FOUND),
            "no active remote session",
        ),
        ControllerError::SessionBindingMismatch => http::HttpFailure::new(
            409,
            i64::from(CLOSE_CODE_SESSION_NOT_FOUND),
            "session binding mismatch",
        ),
        ControllerError::PairingUnavailable => {
            if state == RemoteState::Active {
                http::HttpFailure::new(
                    409,
                    i64::from(CLOSE_CODE_SESSION_CONFLICT),
                    "pairing unavailable: session already active",
                )
            } else {
                http::HttpFailure::new(
                    409,
                    i64::from(CLOSE_CODE_SESSION_NOT_FOUND),
                    "pairing unavailable: no running session",
                )
            }
        }
        ControllerError::Token(TokenError::Expired) => http::HttpFailure::new(
            401,
            i64::from(CLOSE_CODE_SESSION_EXPIRED),
            "session expired",
        ),
        ControllerError::Token(_) => http::HttpFailure::new(
            401,
            i64::from(CLOSE_CODE_INVALID_MOBILE_CONNECTION),
            "pairing failed",
        ),
        _ => http::HttpFailure::new(500, http::ERR_INTERNAL, "internal server error"),
    };
    http::HttpResponse::error(&failure)
}

async fn read_json_body(
    shared: &Arc<ServerInner>,
    request: &http::HttpRequest,
    reader: &mut BufReader<OwnedReadHalf>,
    shutdown: &watch::Receiver<bool>,
) -> Result<Value, http::HttpFailure> {
    if request.single_header("transfer-encoding")?.is_some() {
        return Err(http::HttpFailure::new(
            400,
            http::ERR_BAD_REQUEST,
            "Transfer-Encoding is not supported",
        ));
    }
    let content_type = request
        .single_header("content-type")?
        .map(str::trim)
        .unwrap_or_default();
    let media_type = content_type.split(';').next().unwrap_or_default().trim();
    if !media_type.eq_ignore_ascii_case("application/json") {
        return Err(http::HttpFailure::new(
            415,
            http::ERR_UNSUPPORTED_MEDIA_TYPE,
            "Content-Type must be application/json",
        ));
    }
    let length = match request.single_header("content-length")? {
        Some(raw) => {
            let raw = raw.trim();
            if raw.is_empty() || raw.len() > 10 || !raw.bytes().all(|b| b.is_ascii_digit()) {
                return Err(http::HttpFailure::new(
                    400,
                    http::ERR_BAD_REQUEST,
                    "invalid Content-Length",
                ));
            }
            raw.parse::<usize>().map_err(|_| {
                http::HttpFailure::new(400, http::ERR_BAD_REQUEST, "invalid Content-Length")
            })?
        }
        None => 0,
    };
    if length > shared.config.max_http_body_bytes {
        return Err(http::HttpFailure::new(
            413,
            http::ERR_PAYLOAD_TOO_LARGE,
            "request body too large",
        ));
    }

    let mut body = vec![0u8; length];
    let mut body_shutdown = shutdown.clone();
    let read = tokio::select! {
        biased;
        _ = body_shutdown.changed() => {
            return Err(http::HttpFailure::new(
                400,
                http::ERR_BAD_REQUEST,
                "server is stopping",
            ));
        }
        result = timeout(shared.config.handshake_timeout, reader.read_exact(&mut body)) => result,
    };
    match read {
        Ok(Ok(_)) => {}
        Ok(Err(_)) => {
            return Err(http::HttpFailure::new(
                400,
                http::ERR_BAD_REQUEST,
                "failed to read request body",
            ));
        }
        Err(_) => {
            return Err(http::HttpFailure::new(
                408,
                http::ERR_REQUEST_TIMEOUT,
                "request body timed out",
            ));
        }
    }
    serde_json::from_slice(&body).map_err(|_| {
        http::HttpFailure::new(400, http::ERR_BAD_REQUEST, "invalid JSON request body")
    })
}

fn extract_bearer_token(request: &http::HttpRequest) -> Result<&str, http::HttpFailure> {
    let unauthorized = |message: &str| {
        http::HttpFailure::new(
            401,
            i64::from(CLOSE_CODE_INVALID_MOBILE_CONNECTION),
            message,
        )
    };
    let header = match request.single_header("authorization")? {
        Some(value) => value.trim(),
        None => return Err(unauthorized("missing session token")),
    };
    let Some((scheme, rest)) = header.split_once(' ') else {
        return Err(unauthorized("invalid Authorization header"));
    };
    if !scheme.eq_ignore_ascii_case("bearer") {
        return Err(unauthorized("invalid Authorization scheme"));
    }
    let token = rest.trim();
    if token.is_empty() || token.len() > 160 || token.bytes().any(|b| b <= 0x20 || b == 0x7f) {
        return Err(unauthorized("invalid session token"));
    }
    Ok(token)
}

fn auth_failure_http(err: &ControllerError) -> (i64, &'static str) {
    match err {
        ControllerError::Token(TokenError::Expired) => {
            (i64::from(CLOSE_CODE_SESSION_EXPIRED), "session expired")
        }
        ControllerError::NoActiveSession | ControllerError::SessionBindingMismatch => {
            (i64::from(CLOSE_CODE_SESSION_NOT_FOUND), "session not found")
        }
        ControllerError::Token(_) => (
            i64::from(CLOSE_CODE_INVALID_MOBILE_CONNECTION),
            "invalid session token",
        ),
        _ => (
            i64::from(CLOSE_CODE_INVALID_MOBILE_CONNECTION),
            "invalid session",
        ),
    }
}

fn handle_ws_upgrade(shared: &Arc<ServerInner>, request: &http::HttpRequest) -> RouteResult {
    let accept = match http::validate_ws_upgrade(request) {
        Ok(accept) => accept,
        Err(failure) => return RouteResult::Response(http::HttpResponse::error(&failure)),
    };
    let token = match extract_bearer_token(request) {
        Ok(token) => token,
        Err(failure) => return RouteResult::Response(http::HttpResponse::error(&failure)),
    };
    let now = shared.time.now();
    let verified = {
        let controller = lock(&shared.controller);
        match controller.window_binding() {
            Some(binding) => controller
                .authorize_session_token(token, &binding, now)
                .map(|_| binding.window_control_session_id),
            None => Err(ControllerError::NoActiveSession),
        }
    };
    match verified {
        Ok(window_id) => RouteResult::Upgrade {
            accept,
            window_id,
            token: token.to_owned(),
        },
        Err(err) => {
            let (code, msg) = auth_failure_http(&err);
            RouteResult::Response(http::HttpResponse::error(&http::HttpFailure::new(
                401, code, msg,
            )))
        }
    }
}

struct AuthReject {
    close_code: u16,
    reason: &'static str,
    error_code: RelayErrorCode,
    message: String,
}

struct SessionLost {
    close_code: u16,
    reason: &'static str,
}

struct WsSession {
    shared: Arc<ServerInner>,
    conn_id: ConnectionId,
    window_id: String,
    token: String,
    terminal_sid: String,
    outbound: Arc<OutboundQueue>,
    close_signal: Arc<CloseSignal>,
}

impl WsSession {
    fn send_message(&self, message: &ServerMessage) -> Result<(), ()> {
        let payload =
            encode_server_message(message, self.shared.limits.max_frame_bytes).map_err(|_| ())?;
        let frame = ws::encode_frame(ws::OPCODE_TEXT, &payload);
        let size = payload.len();
        self.outbound.push(frame, size).map_err(|_| ())
    }

    fn send_error(&self, code: RelayErrorCode, message: &str) {
        let error = ServerMessage::Error {
            code,
            message: Some(message.to_owned()),
            server_ts: Some(self.shared.time.now()),
        };
        let _ = self.send_message(&error);
    }

    fn send_pong(&self, payload: &[u8]) -> Result<(), ()> {
        let frame = ws::encode_frame(ws::OPCODE_PONG, payload);
        let size = payload.len();
        self.outbound.push(frame, size).map_err(|_| ())
    }

    fn authenticate(&self, device_sid: &str) -> Result<(), AuthReject> {
        let session_not_found = |message: &str| AuthReject {
            close_code: CLOSE_CODE_SESSION_NOT_FOUND,
            reason: "session-not-found",
            error_code: RelayErrorCode::AuthFailed,
            message: message.to_owned(),
        };
        let now = self.shared.time.now();
        let mut controller = lock(&self.shared.controller);
        let Some(binding) = controller.window_binding() else {
            return Err(session_not_found("session not found"));
        };
        if binding.window_control_session_id != self.window_id {
            return Err(session_not_found("session changed"));
        }
        controller
            .authorize_session_token(&self.token, &binding, now)
            .map_err(|err| auth_reject_from_controller(&err))?;
        let Some(session_id) = controller.status().session_id else {
            return Err(session_not_found("session not found"));
        };
        if session_id != device_sid {
            return Err(session_not_found("unknown device session"));
        }
        controller
            .mark_mobile_connected(&self.window_id, &self.token, now)
            .map_err(|err| auth_reject_from_controller(&err))?;
        let mut connections = lock(&self.shared.connections);
        connections.active_terminal = Some(self.conn_id);
        connections.terminals.insert(
            self.conn_id,
            TerminalEntry {
                terminal_sid: self.terminal_sid.clone(),
                outbound: Arc::clone(&self.outbound),
                close: Arc::clone(&self.close_signal),
            },
        );
        Ok(())
    }

    fn revalidate(&self) -> Result<(), SessionLost> {
        let now = self.shared.time.now();
        let controller = lock(&self.shared.controller);
        let Some(binding) = controller.window_binding() else {
            return Err(SessionLost {
                close_code: CLOSE_CODE_SESSION_NOT_FOUND,
                reason: "session-not-found",
            });
        };
        if binding.window_control_session_id != self.window_id {
            return Err(SessionLost {
                close_code: CLOSE_CODE_SESSION_NOT_FOUND,
                reason: "session-not-found",
            });
        }
        if let Err(err) = controller.authorize_session_token(&self.token, &binding, now) {
            return Err(match err {
                ControllerError::Token(TokenError::Expired) => SessionLost {
                    close_code: CLOSE_CODE_SESSION_EXPIRED,
                    reason: "session-expired",
                },
                ControllerError::Token(_) => SessionLost {
                    close_code: CLOSE_CODE_INVALID_MOBILE_CONNECTION,
                    reason: "invalid-mobile-connection",
                },
                _ => SessionLost {
                    close_code: CLOSE_CODE_SESSION_NOT_FOUND,
                    reason: "session-not-found",
                },
            });
        }
        if controller.state() != RemoteState::Active {
            return Err(SessionLost {
                close_code: CLOSE_CODE_DESKTOP_DISCONNECTED,
                reason: "desktop-disconnected",
            });
        }
        let connections = lock(&self.shared.connections);
        if connections.active_terminal != Some(self.conn_id) {
            return Err(SessionLost {
                close_code: CLOSE_CODE_SESSION_CONFLICT,
                reason: "session-conflict",
            });
        }
        Ok(())
    }

    fn disconnect(&self, close_code: Option<u16>) {
        {
            let mut controller = lock(&self.shared.controller);
            let mut connections = lock(&self.shared.connections);
            connections.terminals.remove(&self.conn_id);
            if connections.active_terminal == Some(self.conn_id) {
                connections.active_terminal = None;
                let _ = controller.mark_mobile_disconnected(&self.window_id);
            }
        }
        let _ = self
            .shared
            .handler
            .on_event(ServerEvent::TerminalDisconnected {
                connection_id: self.conn_id,
                terminal_sid: self.terminal_sid.clone(),
                close_code,
            });
    }
}

fn auth_reject_from_controller(err: &ControllerError) -> AuthReject {
    match err {
        ControllerError::Token(TokenError::Expired) => AuthReject {
            close_code: CLOSE_CODE_SESSION_EXPIRED,
            reason: "session-expired",
            error_code: RelayErrorCode::AuthFailed,
            message: "session expired".to_owned(),
        },
        ControllerError::NoActiveSession | ControllerError::SessionBindingMismatch => AuthReject {
            close_code: CLOSE_CODE_SESSION_NOT_FOUND,
            reason: "session-not-found",
            error_code: RelayErrorCode::AuthFailed,
            message: "session not found".to_owned(),
        },
        ControllerError::Token(_) => AuthReject {
            close_code: CLOSE_CODE_INVALID_MOBILE_CONNECTION,
            reason: "invalid-mobile-connection",
            error_code: RelayErrorCode::AuthFailed,
            message: "invalid session token".to_owned(),
        },
        ControllerError::Transition(TransitionError::InvalidTransition {
            from: RemoteState::Active,
            event: ControllerEvent::MobileConnected,
        }) => AuthReject {
            close_code: CLOSE_CODE_SESSION_CONFLICT,
            reason: "session-conflict",
            error_code: RelayErrorCode::Kicked,
            message: "session conflict".to_owned(),
        },
        ControllerError::Transition(_) => AuthReject {
            close_code: CLOSE_CODE_DESKTOP_DISCONNECTED,
            reason: "desktop-disconnected",
            error_code: RelayErrorCode::AuthFailed,
            message: "session is not active".to_owned(),
        },
        _ => AuthReject {
            close_code: CLOSE_CODE_INVALID_MOBILE_CONNECTION,
            reason: "invalid-mobile-connection",
            error_code: RelayErrorCode::AuthFailed,
            message: "authentication failed".to_owned(),
        },
    }
}

enum WsWake {
    Shutdown,
    CloseSignal,
    Timeout,
    Frame(Result<ws::WsMessage, ws::WsError>),
}

async fn handle_ws_session(
    shared: Arc<ServerInner>,
    reader: BufReader<OwnedReadHalf>,
    write_half: OwnedWriteHalf,
    conn_id: ConnectionId,
    window_id: String,
    token: String,
    mut shutdown: watch::Receiver<bool>,
) {
    let limits = shared.limits.clone();
    let outbound = match OutboundQueue::new(&limits) {
        Ok(queue) => Arc::new(queue),
        Err(_) => return,
    };
    let close_signal = Arc::new(CloseSignal::new());
    let writer_outbound = Arc::clone(&outbound);
    let mut writer_task = tokio::spawn(async move {
        let mut write_half = write_half;
        while let Some(frame) = writer_outbound.pop().await {
            if write_half.write_all(&frame).await.is_err() {
                break;
            }
        }
        let _ = write_half.shutdown().await;
    });

    let session = WsSession {
        shared: Arc::clone(&shared),
        conn_id,
        window_id: window_id.clone(),
        token,
        terminal_sid: format!("terminal-{}", conn_id.0),
        outbound: Arc::clone(&outbound),
        close_signal: Arc::clone(&close_signal),
    };
    let mut ws_reader = ws::WsReader::new(
        reader,
        limits.max_frame_bytes,
        shared.config.max_fragments_per_message,
    );
    let mut authenticated = false;
    let mut close_plan: Option<(u16, String)> = None;

    if *shutdown.borrow() {
        close_plan = Some((
            CLOSE_CODE_DESKTOP_DISCONNECTED,
            "desktop-disconnected".to_owned(),
        ));
    } else {
        let deadline = std::time::Instant::now() + shared.config.first_frame_timeout;
        loop {
            let now_instant = std::time::Instant::now();
            if now_instant >= deadline {
                session.send_error(RelayErrorCode::AuthFailed, "auth_init timeout");
                close_plan = Some((
                    CLOSE_CODE_INVALID_MOBILE_CONNECTION,
                    "auth timeout".to_owned(),
                ));
                break;
            }
            let remaining = deadline - now_instant;
            let wake = tokio::select! {
                biased;
                _ = shutdown.changed() => WsWake::Shutdown,
                result = timeout(remaining, ws_reader.read_message()) => match result {
                    Ok(message) => WsWake::Frame(message),
                    Err(_) => WsWake::Timeout,
                },
            };
            let message = match wake {
                WsWake::Shutdown => {
                    close_plan = Some((
                        CLOSE_CODE_DESKTOP_DISCONNECTED,
                        "desktop-disconnected".to_owned(),
                    ));
                    break;
                }
                WsWake::Timeout | WsWake::CloseSignal => {
                    session.send_error(RelayErrorCode::AuthFailed, "auth_init timeout");
                    close_plan = Some((
                        CLOSE_CODE_INVALID_MOBILE_CONNECTION,
                        "auth timeout".to_owned(),
                    ));
                    break;
                }
                WsWake::Frame(Ok(message)) => message,
                WsWake::Frame(Err(err)) => {
                    if let Some(code) = err.close_code() {
                        close_plan = Some((code, err.reason()));
                    }
                    break;
                }
            };
            match message {
                ws::WsMessage::Ping(payload) => {
                    if session.send_pong(&payload).is_err() {
                        close_plan =
                            Some((ws::WS_CLOSE_TRY_AGAIN_LATER, "backpressure".to_owned()));
                        break;
                    }
                }
                ws::WsMessage::Pong(_) => {}
                ws::WsMessage::Close(code, _reason) => {
                    close_plan = Some((code.unwrap_or(ws::WS_CLOSE_NORMAL), String::new()));
                    break;
                }
                ws::WsMessage::Binary(_) => {
                    close_plan = Some((
                        ws::WS_CLOSE_UNSUPPORTED_DATA,
                        "binary frames are not supported".to_owned(),
                    ));
                    break;
                }
                ws::WsMessage::Text(text) => {
                    match decode_client_message(text.as_bytes(), limits.max_frame_bytes) {
                        Err(FrameError::FrameTooLarge { .. }) => {
                            close_plan =
                                Some((ws::WS_CLOSE_MESSAGE_TOO_BIG, "frame too large".to_owned()));
                            break;
                        }
                        Err(err) => {
                            session.send_error(
                                RelayErrorCode::WrongParam,
                                &format!("invalid frame: {err}"),
                            );
                            close_plan = Some((
                                CLOSE_CODE_INVALID_MOBILE_CONNECTION,
                                "invalid-mobile-connection".to_owned(),
                            ));
                            break;
                        }
                        Ok(ClientMessage::AuthInit { device_sid, .. }) => {
                            match session.authenticate(&device_sid) {
                                Ok(()) => {
                                    let ack = ServerMessage::AuthAck {
                                        device_sid: device_sid.clone(),
                                        terminal_sid: Some(session.terminal_sid.clone()),
                                        pair_status: PairStatus::Matched,
                                        server_ts: Some(shared.time.now()),
                                    };
                                    if session.send_message(&ack).is_err() {
                                        close_plan = Some((
                                            ws::WS_CLOSE_TRY_AGAIN_LATER,
                                            "backpressure".to_owned(),
                                        ));
                                        break;
                                    }
                                    authenticated = true;
                                    let _ =
                                        shared.handler.on_event(ServerEvent::TerminalConnected {
                                            connection_id: conn_id,
                                            terminal_sid: session.terminal_sid.clone(),
                                            window_control_session_id: session.window_id.clone(),
                                        });
                                    break;
                                }
                                Err(reject) => {
                                    session.send_error(reject.error_code, &reject.message);
                                    close_plan =
                                        Some((reject.close_code, reject.reason.to_owned()));
                                    break;
                                }
                            }
                        }
                        Ok(_) => {
                            session.send_error(RelayErrorCode::WrongParam, "auth_init required");
                            close_plan = Some((
                                CLOSE_CODE_INVALID_MOBILE_CONNECTION,
                                "invalid-mobile-connection".to_owned(),
                            ));
                            break;
                        }
                    }
                }
            }
        }
    }

    if authenticated && close_plan.is_none() {
        loop {
            if *shutdown.borrow() {
                close_plan = Some((
                    CLOSE_CODE_DESKTOP_DISCONNECTED,
                    "desktop-disconnected".to_owned(),
                ));
                break;
            }
            if let Some(directive) = close_signal.take() {
                close_plan = Some(directive);
                break;
            }
            let wake = tokio::select! {
                biased;
                _ = shutdown.changed() => WsWake::Shutdown,
                _ = close_signal.notify.notified() => WsWake::CloseSignal,
                result = ws_reader.read_message() => WsWake::Frame(result),
            };
            let message = match wake {
                WsWake::Shutdown => {
                    close_plan = Some((
                        CLOSE_CODE_DESKTOP_DISCONNECTED,
                        "desktop-disconnected".to_owned(),
                    ));
                    break;
                }
                WsWake::CloseSignal => continue,
                WsWake::Timeout => continue,
                WsWake::Frame(Ok(message)) => message,
                WsWake::Frame(Err(err)) => {
                    if let Some(code) = err.close_code() {
                        close_plan = Some((code, err.reason()));
                    }
                    break;
                }
            };
            match message {
                ws::WsMessage::Ping(payload) => {
                    if session.send_pong(&payload).is_err() {
                        close_plan =
                            Some((ws::WS_CLOSE_TRY_AGAIN_LATER, "backpressure".to_owned()));
                        break;
                    }
                }
                ws::WsMessage::Pong(_) => {}
                ws::WsMessage::Close(code, _reason) => {
                    close_plan = Some((code.unwrap_or(ws::WS_CLOSE_NORMAL), String::new()));
                    break;
                }
                ws::WsMessage::Binary(_) => {
                    close_plan = Some((
                        ws::WS_CLOSE_UNSUPPORTED_DATA,
                        "binary frames are not supported".to_owned(),
                    ));
                    break;
                }
                ws::WsMessage::Text(text) => {
                    if let Err(lost) = session.revalidate() {
                        session.send_error(RelayErrorCode::AuthFailed, lost.reason);
                        close_plan = Some((lost.close_code, lost.reason.to_owned()));
                        break;
                    }
                    match decode_client_message(text.as_bytes(), limits.max_frame_bytes) {
                        Err(FrameError::FrameTooLarge { .. }) => {
                            close_plan =
                                Some((ws::WS_CLOSE_MESSAGE_TOO_BIG, "frame too large".to_owned()));
                            break;
                        }
                        Err(err) => {
                            session.send_error(
                                RelayErrorCode::WrongParam,
                                &format!("invalid frame: {err}"),
                            );
                            close_plan = Some((
                                CLOSE_CODE_INVALID_MOBILE_CONNECTION,
                                "invalid-mobile-connection".to_owned(),
                            ));
                            break;
                        }
                        Ok(ClientMessage::AuthInit { .. }) => {
                            session.send_error(RelayErrorCode::WrongParam, "duplicate auth_init");
                            close_plan = Some((
                                CLOSE_CODE_INVALID_MOBILE_CONNECTION,
                                "invalid-mobile-connection".to_owned(),
                            ));
                            break;
                        }
                        Ok(ClientMessage::PairStatusQuery { .. }) => {
                            let ack = ServerMessage::PairStatusAck {
                                terminal_sid: Some(session.terminal_sid.clone()),
                                pair_status: PairStatus::Matched,
                                server_ts: Some(shared.time.now()),
                            };
                            if session.send_message(&ack).is_err() {
                                close_plan =
                                    Some((ws::WS_CLOSE_TRY_AGAIN_LATER, "backpressure".to_owned()));
                                break;
                            }
                        }
                        Ok(ClientMessage::Data { payload, .. }) => {
                            let response = shared.handler.on_event(ServerEvent::TerminalData {
                                connection_id: conn_id,
                                terminal_sid: session.terminal_sid.clone(),
                                payload,
                            });
                            if let Some(reply) = response {
                                let message = ServerMessage::Data {
                                    payload: reply,
                                    server_ts: Some(shared.time.now()),
                                };
                                if session.send_message(&message).is_err() {
                                    close_plan = Some((
                                        ws::WS_CLOSE_TRY_AGAIN_LATER,
                                        "backpressure".to_owned(),
                                    ));
                                    break;
                                }
                            }
                        }
                    }
                }
            }
        }
    }

    if let Some((code, reason)) = &close_plan {
        let frame = ws::encode_close(Some(*code), reason);
        let size = frame.len();
        let _ = outbound.push(frame, size);
    }
    outbound.close();
    if timeout(Duration::from_millis(500), &mut writer_task)
        .await
        .is_err()
    {
        writer_task.abort();
    }
    let mut reader = ws_reader.into_inner();
    drain_input(&mut reader, Duration::from_millis(80), 64 * 1024).await;
    if authenticated {
        session.disconnect(close_plan.as_ref().map(|(code, _)| *code));
    }
}
