//! Generic request/response hub between the native host and out-of-process
//! peers (desktop UI/main process, extension host supervisor, session agent).
//!
//! The hub is transport agnostic: a peer subscribes with a listener callback,
//! receives [`HostChannelMessage`] values (requests with correlation ids and
//! fire-and-forget notifications) and answers requests through
//! [`HostChannelHub::respond`]. Requests fail closed:
//!
//! - no subscribed peer => `unavailable` error immediately (never a fabricated
//!   result and never an unbounded wait),
//! - a peer that disconnects while requests are in flight fails those requests
//!   with `unavailable`,
//! - a peer that never answers hits the per-hub timeout (`timeout` error).

use std::collections::{BTreeMap, HashMap};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{mpsc, Arc, Mutex, MutexGuard};
use std::time::Duration;

use serde_json::Value as Json;
use tokio::sync::oneshot;
use witcode_extensions::HostSubscription;
use witcode_rpc::Error;

/// Error returned by a failing hub request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HostChannelError {
    pub code: String,
    pub message: String,
}

impl HostChannelError {
    pub fn new(code: impl Into<String>, message: impl Into<String>) -> Self {
        Self {
            code: code.into(),
            message: message.into(),
        }
    }

    /// Converts into a generic RPC error carrying the structured code.
    pub fn to_rpc_error(&self) -> Error {
        Error::named("Error", self.message.clone()).with_code(self.code.clone())
    }
}

impl std::fmt::Display for HostChannelError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(formatter, "{}: {}", self.code, self.message)
    }
}

impl std::error::Error for HostChannelError {}

/// A message delivered to a subscribed peer.
#[derive(Debug, Clone)]
pub enum HostChannelMessage {
    /// Request that must be answered through [`HostChannelHub::respond`].
    Request {
        request_id: u64,
        method: String,
        params: Json,
    },
    /// Fire-and-forget notification (for example tool-call cancellation).
    Notification { method: String, params: Json },
}

/// Listener invoked for every outbound message.
pub type HostChannelListener = Arc<dyn Fn(HostChannelMessage) + Send + Sync>;

enum PendingResponder {
    Async(oneshot::Sender<Result<Json, HostChannelError>>),
    Sync(mpsc::Sender<Result<Json, HostChannelError>>),
}

fn deliver(responder: PendingResponder, result: Result<Json, HostChannelError>) {
    match responder {
        PendingResponder::Async(sender) => {
            let _ = sender.send(result);
        }
        PendingResponder::Sync(sender) => {
            let _ = sender.send(result);
        }
    }
}

/// Removes the pending entry when dropped.
///
/// The hub registers a responder before awaiting it; when the caller cancels the
/// request (drops the future, for example a `select!` cancellation or a tool-call
/// timeout) no response, hub timeout or peer disconnect ever runs, so the entry
/// and its oneshot sender would otherwise leak. This guard covers every exit path.
struct PendingRequestGuard {
    state: Arc<Mutex<HubState>>,
    request_id: u64,
}

impl PendingRequestGuard {
    fn new(state: Arc<Mutex<HubState>>, request_id: u64) -> Self {
        Self { state, request_id }
    }
}

impl Drop for PendingRequestGuard {
    fn drop(&mut self) {
        lock(&self.state).pending.remove(&self.request_id);
    }
}

struct HubState {
    next_request_id: u64,
    next_listener_id: u64,
    listeners: BTreeMap<u64, HostChannelListener>,
    pending: HashMap<u64, PendingResponder>,
}

/// Shared request/response hub for one peer role.
pub struct HostChannelHub {
    role: String,
    timeout_ms: AtomicU64,
    state: Arc<Mutex<HubState>>,
}

impl std::fmt::Debug for HostChannelHub {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("HostChannelHub")
            .field("role", &self.role)
            .field("timeout_ms", &self.timeout_ms.load(Ordering::SeqCst))
            .field("listeners", &self.listener_count())
            .field("pending", &self.pending_count())
            .finish()
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

impl HostChannelHub {
    pub fn new(role: impl Into<String>) -> Self {
        Self {
            role: role.into(),
            timeout_ms: AtomicU64::new(30_000),
            state: Arc::new(Mutex::new(HubState {
                next_request_id: 0,
                next_listener_id: 0,
                listeners: BTreeMap::new(),
                pending: HashMap::new(),
            })),
        }
    }

    pub fn with_timeout(self, timeout: Duration) -> Self {
        self.set_timeout(timeout);
        self
    }

    /// Peer role label used in error messages (`plugin-ui`, `extension-host`, ...).
    pub fn role(&self) -> &str {
        &self.role
    }

    /// Per-request timeout; `Duration::ZERO` makes requests time out immediately.
    pub fn set_timeout(&self, timeout: Duration) {
        let millis = timeout.as_millis().try_into().unwrap_or(u64::MAX);
        self.timeout_ms.store(millis, Ordering::SeqCst);
    }

    pub fn timeout(&self) -> Duration {
        Duration::from_millis(self.timeout_ms.load(Ordering::SeqCst))
    }

    /// Number of subscribed peers.
    pub fn listener_count(&self) -> usize {
        lock(&self.state).listeners.len()
    }

    /// `true` when at least one peer is connected.
    pub fn is_connected(&self) -> bool {
        self.listener_count() > 0
    }

    /// Number of requests currently waiting for a response.
    pub fn pending_count(&self) -> usize {
        lock(&self.state).pending.len()
    }

    /// Whether `request_id` is still waiting for a response.
    ///
    /// Used by queued fallback handlers to skip side effects for requests that
    /// another listener already answered (or that timed out).
    pub fn is_pending(&self, request_id: u64) -> bool {
        lock(&self.state).pending.contains_key(&request_id)
    }

    /// Subscribes a peer. Dropping the returned subscription disconnects it; when
    /// the last peer disconnects all in-flight requests fail with `unavailable`.
    pub fn subscribe(&self, listener: HostChannelListener) -> HostSubscription {
        let state = Arc::clone(&self.state);
        let role = self.role.clone();
        let id = {
            let mut guard = lock(&state);
            let id = guard.next_listener_id;
            guard.next_listener_id += 1;
            guard.listeners.insert(id, listener);
            id
        };
        HostSubscription::new(move || {
            let pending = {
                let mut guard = lock(&state);
                guard.listeners.remove(&id);
                if guard.listeners.is_empty() {
                    Some(std::mem::take(&mut guard.pending))
                } else {
                    None
                }
            };
            if let Some(pending) = pending {
                for responder in pending.into_values() {
                    deliver(
                        responder,
                        Err(HostChannelError::new(
                            "unavailable",
                            format!("{role} peer disconnected before responding"),
                        )),
                    );
                }
            }
        })
    }

    fn snapshot_listeners(&self) -> Vec<HostChannelListener> {
        lock(&self.state).listeners.values().cloned().collect()
    }

    fn begin_request(
        &self,
        method: &str,
        responder: PendingResponder,
    ) -> Result<u64, HostChannelError> {
        let mut guard = lock(&self.state);
        if guard.listeners.is_empty() {
            return Err(self.unavailable(method));
        }
        let request_id = guard.next_request_id;
        guard.next_request_id += 1;
        guard.pending.insert(request_id, responder);
        Ok(request_id)
    }

    fn deliver_request(
        &self,
        request_id: u64,
        method: &str,
        params: Json,
        listeners: Vec<HostChannelListener>,
    ) {
        let message = HostChannelMessage::Request {
            request_id,
            method: method.to_owned(),
            params,
        };
        for listener in listeners {
            listener(message.clone());
        }
    }

    fn unavailable(&self, method: &str) -> HostChannelError {
        HostChannelError::new(
            "unavailable",
            format!(
                "no {} peer is connected: cannot deliver `{method}`",
                self.role
            ),
        )
    }

    fn timeout_error(&self, method: &str) -> HostChannelError {
        HostChannelError::new(
            "timeout",
            format!(
                "{} peer did not answer `{method}` within {} ms",
                self.role,
                self.timeout().as_millis()
            ),
        )
    }

    /// Sends a request and awaits the peer's response.
    pub async fn request(&self, method: &str, params: Json) -> Result<Json, HostChannelError> {
        let (sender, receiver) = oneshot::channel();
        let request_id = self.begin_request(method, PendingResponder::Async(sender))?;
        // Cleanup on every exit path, including cancellation by the caller dropping this future.
        let _pending = PendingRequestGuard::new(Arc::clone(&self.state), request_id);
        let listeners = self.snapshot_listeners();
        self.deliver_request(request_id, method, params, listeners);

        match tokio::time::timeout(self.timeout(), receiver).await {
            Ok(Ok(result)) => result,
            Ok(Err(_)) => Err(HostChannelError::new(
                "unavailable",
                format!("{} peer dropped the `{method}` response channel", self.role),
            )),
            Err(_) => Err(self.timeout_error(method)),
        }
    }

    /// Blocking variant used by the synchronous extension backend traits.
    ///
    /// The wait is bounded by the hub timeout, so a missing peer cannot hang a
    /// request pipeline indefinitely.
    pub fn request_sync(&self, method: &str, params: Json) -> Result<Json, HostChannelError> {
        let (sender, receiver) = mpsc::channel();
        let request_id = self.begin_request(method, PendingResponder::Sync(sender))?;
        // Cleanup on every exit path, including unwinding after a listener panic.
        let _pending = PendingRequestGuard::new(Arc::clone(&self.state), request_id);
        let listeners = self.snapshot_listeners();
        self.deliver_request(request_id, method, params, listeners);

        match receiver.recv_timeout(self.timeout()) {
            Ok(result) => result,
            Err(mpsc::RecvTimeoutError::Timeout) => Err(self.timeout_error(method)),
            Err(mpsc::RecvTimeoutError::Disconnected) => Err(HostChannelError::new(
                "unavailable",
                format!("{} peer dropped the `{method}` response channel", self.role),
            )),
        }
    }

    /// Broadcasts a notification to every connected peer.
    pub fn notify(&self, method: &str, params: Json) -> Result<(), HostChannelError> {
        let listeners = self.snapshot_listeners();
        if listeners.is_empty() {
            return Err(self.unavailable(method));
        }
        let message = HostChannelMessage::Notification {
            method: method.to_owned(),
            params,
        };
        for listener in listeners {
            listener(message.clone());
        }
        Ok(())
    }

    /// Delivers a response for `request_id`. Returns `false` when the request was
    /// already answered, timed out or never existed.
    pub fn respond(&self, request_id: u64, result: Result<Json, HostChannelError>) -> bool {
        let responder = lock(&self.state).pending.remove(&request_id);
        match responder {
            Some(responder) => {
                deliver(responder, result);
                true
            }
            None => false,
        }
    }

    /// Convenience wrapper: successful response.
    pub fn respond_ok(&self, request_id: u64, value: Json) -> bool {
        self.respond(request_id, Ok(value))
    }

    /// Convenience wrapper: structured error response.
    pub fn respond_err(
        &self,
        request_id: u64,
        code: impl Into<String>,
        message: impl Into<String>,
    ) -> bool {
        self.respond(request_id, Err(HostChannelError::new(code, message)))
    }
}

impl Default for HostChannelHub {
    fn default() -> Self {
        Self::new("host")
    }
}

impl witcode_plugin_ui::PluginUiHostChannel for HostChannelHub {
    fn request<'a>(
        &'a self,
        method: &'a str,
        params: Json,
    ) -> witcode_plugin_ui::PluginUiChannelFuture<'a, Json> {
        Box::pin(async move {
            HostChannelHub::request(self, method, params)
                .await
                .map_err(|error| witcode_plugin_ui::bridge_error(&error.code, error.message))
        })
    }

    fn notify(&self, method: &str, params: Json) -> Result<(), Error> {
        HostChannelHub::notify(self, method, params)
            .map_err(|error| witcode_plugin_ui::bridge_error(&error.code, error.message))
    }
}
