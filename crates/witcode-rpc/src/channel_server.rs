//! Server side of the channel RPC protocol (mirrors `channelServer.ts`).

use std::collections::HashMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::Duration;

use tokio::task::JoinHandle;

use crate::cancellation::{CancellationToken, CancellationTokenSource};
use crate::error::{event_error_payload, Error};
use crate::protocol::{header_int, header_string, FrameSink, RequestType, ResponseType};
use crate::serialization::{deserialize, serialize_frame, BufferReader, DecodeError, Value};

/// Boxed future returned by [`ServerChannel::call`].
pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// Callback invoked by a channel subscription whenever it emits an event value.
pub type EventListener = Arc<dyn Fn(Value) + Send + Sync + 'static>;

/// Disposal handle returned by [`ServerChannel::listen`].
pub struct Subscription {
    dispose: Option<Box<dyn FnOnce() + Send + Sync + 'static>>,
}

impl Subscription {
    pub fn new(dispose: impl FnOnce() + Send + Sync + 'static) -> Self {
        Self {
            dispose: Some(Box::new(dispose)),
        }
    }

    pub fn empty() -> Self {
        Self { dispose: None }
    }

    pub fn dispose(mut self) {
        self.dispose_inner();
    }

    fn dispose_inner(&mut self) {
        if let Some(dispose) = self.dispose.take() {
            dispose();
        }
    }
}

impl Drop for Subscription {
    fn drop(&mut self) {
        self.dispose_inner();
    }
}

/// Channel implementation registered with [`ChannelServer`].
///
/// Mirrors `IServerChannel` from `channels.shared.ts`: `call` handles promise
/// requests (async), `listen` subscribes to events and returns a disposal handle.
pub trait ServerChannel<C: Send + Sync + 'static = String>: Send + Sync + 'static {
    fn call<'a>(
        &'a self,
        ctx: Arc<C>,
        command: &'a str,
        arg: Value,
        cancellation_token: CancellationToken,
    ) -> BoxFuture<'a, Result<Value, Error>>;

    fn listen(
        &self,
        ctx: Arc<C>,
        event: &str,
        arg: Value,
        listener: EventListener,
    ) -> Result<Subscription, Error>;
}

enum ActiveRequest {
    Promise { source: CancellationTokenSource },
    Subscription(Subscription),
}

enum PendingKind {
    Promise {
        id: i32,
        channel_name: String,
        name: String,
        arg: Value,
    },
    EventListen {
        id: i32,
        channel_name: String,
        name: String,
        arg: Value,
    },
}

impl PendingKind {
    fn id(&self) -> i32 {
        match self {
            Self::Promise { id, .. } | Self::EventListen { id, .. } => *id,
        }
    }

    fn channel_name(&self) -> &str {
        match self {
            Self::Promise { channel_name, .. } | Self::EventListen { channel_name, .. } => {
                channel_name
            }
        }
    }
}

struct PendingEntry {
    kind: PendingKind,
    timer: Option<JoinHandle<()>>,
}

struct ServerInner<C: Send + Sync + 'static> {
    channels: RwLock<HashMap<String, Arc<dyn ServerChannel<C>>>>,
    active_requests: Mutex<HashMap<i32, ActiveRequest>>,
    pending_requests: Mutex<HashMap<String, Vec<PendingEntry>>>,
    ctx: Arc<C>,
    sink: FrameSink,
    timeout_delay: Duration,
    disposed: AtomicBool,
}

/// Rust port of the upstream `ChannelServer`.
///
/// The server consumes complete binary frames via [`handle_message`], dispatches
/// requests to registered channels, and writes response/event frames to the
/// configured [`FrameSink`].
///
/// [`handle_message`]: ChannelServer::handle_message
pub struct ChannelServer<C: Send + Sync + 'static = String> {
    inner: Arc<ServerInner<C>>,
}

impl<C: Send + Sync + 'static> Clone for ChannelServer<C> {
    fn clone(&self) -> Self {
        Self {
            inner: Arc::clone(&self.inner),
        }
    }
}

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

impl<C: Send + Sync + 'static> ChannelServer<C> {
    /// Creates a server and immediately emits the `Initialize` response frame.
    pub fn new(sink: FrameSink, ctx: C) -> Self {
        Self::with_options(sink, ctx, Duration::from_millis(1000), false)
    }

    /// Creates a server with a custom unknown-channel timeout and optional
    /// deferred `Initialize` frame (call [`ready`] once the transport is wired).
    ///
    /// [`ready`]: ChannelServer::ready
    pub fn with_options(
        sink: FrameSink,
        ctx: C,
        timeout_delay: Duration,
        defer_init: bool,
    ) -> Self {
        let server = Self {
            inner: Arc::new(ServerInner {
                channels: RwLock::new(HashMap::new()),
                active_requests: Mutex::new(HashMap::new()),
                pending_requests: Mutex::new(HashMap::new()),
                ctx: Arc::new(ctx),
                sink,
                timeout_delay,
                disposed: AtomicBool::new(false),
            }),
        };
        if !defer_init {
            server.ready();
        }
        server
    }

    /// Emits the `Initialize` response frame (`ResponseType::Initialize`).
    pub fn ready(&self) {
        self.send(
            &[Value::Int(ResponseType::Initialize.as_i32())],
            &Value::Undefined,
        );
    }

    /// Returns the shared context passed to channel handlers.
    pub fn context(&self) -> Arc<C> {
        Arc::clone(&self.inner.ctx)
    }

    /// Registers a channel and immediately flushes requests that arrived
    /// before registration (upstream schedules the flush on the next tick).
    pub fn register_channel(
        &self,
        channel_name: impl Into<String>,
        channel: Arc<dyn ServerChannel<C>>,
    ) {
        let channel_name = channel_name.into();
        {
            let mut channels = self
                .inner
                .channels
                .write()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            channels.insert(channel_name.clone(), channel);
        }
        self.flush_pending_requests(&channel_name);
    }

    /// Consumes one complete binary RPC frame.
    pub fn handle_message(&self, frame: &[u8]) -> Result<(), DecodeError> {
        if self.inner.disposed.load(Ordering::SeqCst) {
            return Ok(());
        }

        let mut reader = BufferReader::new(frame);
        let header = deserialize(&mut reader)?;
        let items = match header {
            Value::Array(items) => items,
            _ => {
                return Err(DecodeError::InvalidHeader(
                    "header must be an array".to_owned(),
                ));
            }
        };
        let Some(type_value) = items.first().and_then(Value::as_i32) else {
            return Err(DecodeError::InvalidHeader(
                "header[0] must be an integer".to_owned(),
            ));
        };
        let Some(request_type) = RequestType::from_i32(type_value) else {
            // Response frames received on a bidirectional protocol are ignored.
            return Ok(());
        };

        match request_type {
            RequestType::Promise => {
                let id = header_int(&items, 1)?;
                let channel_name = header_string(&items, 2)?;
                let name = header_string(&items, 3)?;
                let arg = deserialize(&mut reader)?;
                self.on_promise(id, channel_name, name, arg);
            }
            RequestType::EventListen => {
                let id = header_int(&items, 1)?;
                let channel_name = header_string(&items, 2)?;
                let name = header_string(&items, 3)?;
                let arg = deserialize(&mut reader)?;
                self.on_event_listen(id, channel_name, name, arg);
            }
            RequestType::PromiseCancel | RequestType::EventDispose => {
                let id = header_int(&items, 1)?;
                self.dispose_active_request(id);
            }
        }
        Ok(())
    }

    /// Cancels all in-flight requests/subscriptions and stops emitting frames.
    pub fn dispose(&self) {
        if self.inner.disposed.swap(true, Ordering::SeqCst) {
            return;
        }
        let active: Vec<ActiveRequest> = {
            let mut active = lock(&self.inner.active_requests);
            active.drain().map(|(_, request)| request).collect()
        };
        for request in active {
            match request {
                ActiveRequest::Promise { source } => source.cancel(),
                ActiveRequest::Subscription(subscription) => subscription.dispose(),
            }
        }
        let pending: Vec<PendingEntry> = {
            let mut pending = lock(&self.inner.pending_requests);
            pending.drain().flat_map(|(_, entries)| entries).collect()
        };
        for mut entry in pending {
            if let Some(timer) = entry.timer.take() {
                timer.abort();
            }
        }
    }

    fn send(&self, header: &[Value], body: &Value) {
        if self.inner.disposed.load(Ordering::SeqCst) {
            return;
        }
        let frame = serialize_frame(header, body);
        (self.inner.sink)(frame);
    }

    fn send_response(&self, response_type: ResponseType, id: i32, body: Value) {
        self.send(&[Value::Int(response_type.as_i32()), Value::Int(id)], &body);
    }

    fn lookup_channel(&self, channel_name: &str) -> Option<Arc<dyn ServerChannel<C>>> {
        self.inner
            .channels
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .get(channel_name)
            .cloned()
    }

    fn on_promise(&self, id: i32, channel_name: String, name: String, arg: Value) {
        let Some(channel) = self.lookup_channel(&channel_name) else {
            self.collect_pending_request(PendingKind::Promise {
                id,
                channel_name,
                name,
                arg,
            });
            return;
        };

        let source = CancellationTokenSource::new();
        let token = source.token();
        {
            let mut active = lock(&self.inner.active_requests);
            active.insert(
                id,
                ActiveRequest::Promise {
                    source: source.clone(),
                },
            );
        }

        let server = self.clone();
        let ctx = Arc::clone(&self.inner.ctx);
        let token_for_handler = token;
        tokio::spawn(async move {
            let result = {
                let future = channel.call(ctx, &name, arg, token_for_handler);
                future.await
            };
            match result {
                Ok(data) => server.send_response(ResponseType::PromiseSuccess, id, data),
                Err(Error::Rpc(error)) => {
                    server.send_response(ResponseType::PromiseError, id, error.to_value());
                }
                Err(Error::Thrown(value)) => {
                    server.send_response(ResponseType::PromiseErrorObj, id, value);
                }
            }
            server.finish_promise_request(id, &source);
        });
    }

    fn finish_promise_request(&self, id: i32, source: &CancellationTokenSource) {
        let token = source.token();
        {
            let mut active = lock(&self.inner.active_requests);
            let matches_current = matches!(
                active.get(&id),
                Some(ActiveRequest::Promise { source: current }) if current.token().same(&token)
            );
            if matches_current {
                active.remove(&id);
            }
        }
        // Mirrors `disposable.dispose()` in the upstream `finally` block.
        source.cancel();
    }

    fn on_event_listen(&self, id: i32, channel_name: String, name: String, arg: Value) {
        let Some(channel) = self.lookup_channel(&channel_name) else {
            self.collect_pending_request(PendingKind::EventListen {
                id,
                channel_name,
                name,
                arg,
            });
            return;
        };

        let server = self.clone();
        let listener: EventListener = Arc::new(move |data: Value| {
            server.send_response(ResponseType::EventFire, id, data);
        });
        let ctx = Arc::clone(&self.inner.ctx);
        match channel.listen(ctx, &name, arg, listener) {
            Ok(subscription) => {
                let mut active = lock(&self.inner.active_requests);
                active.insert(id, ActiveRequest::Subscription(subscription));
            }
            Err(error) => {
                self.send_response(ResponseType::EventError, id, event_error_payload(&error));
            }
        }
    }

    fn dispose_active_request(&self, id: i32) {
        let removed = {
            let mut active = lock(&self.inner.active_requests);
            active.remove(&id)
        };
        if let Some(request) = removed {
            match request {
                ActiveRequest::Promise { source } => source.cancel(),
                ActiveRequest::Subscription(subscription) => subscription.dispose(),
            }
        }
    }

    fn collect_pending_request(&self, kind: PendingKind) {
        let channel_name = kind.channel_name().to_owned();
        let request_id = kind.id();
        let delay = self.inner.timeout_delay;
        let server = self.clone();
        let timer_channel = channel_name.clone();

        let mut pending = lock(&self.inner.pending_requests);
        let entries = pending.entry(channel_name).or_default();
        entries.push(PendingEntry { kind, timer: None });
        let index = entries.len() - 1;
        let timer = tokio::spawn(async move {
            tokio::time::sleep(delay).await;
            server.on_pending_timeout(&timer_channel, request_id);
        });
        entries[index].timer = Some(timer);
    }

    fn on_pending_timeout(&self, channel_name: &str, id: i32) {
        let removed = {
            let mut pending = lock(&self.inner.pending_requests);
            let Some(entries) = pending.get_mut(channel_name) else {
                return;
            };
            let Some(position) = entries.iter().position(|entry| entry.kind.id() == id) else {
                return;
            };
            let entry = entries.remove(position);
            if entries.is_empty() {
                pending.remove(channel_name);
            }
            entry.kind
        };

        tracing::error!("Unknown channel: {channel_name}");
        if let PendingKind::Promise {
            id, channel_name, ..
        } = removed
        {
            let message = format!(
                "Channel name '{}' timed out after {}ms",
                channel_name,
                self.inner.timeout_delay.as_millis()
            );
            let payload = Value::Object(vec![
                (
                    "name".to_owned(),
                    Value::String("Unknown channel".to_owned()),
                ),
                ("message".to_owned(), Value::String(message)),
            ]);
            self.send_response(ResponseType::PromiseError, id, payload);
        }
    }

    fn flush_pending_requests(&self, channel_name: &str) {
        let entries = {
            let mut pending = lock(&self.inner.pending_requests);
            pending.remove(channel_name)
        };
        let Some(entries) = entries else {
            return;
        };
        for mut entry in entries {
            if let Some(timer) = entry.timer.take() {
                timer.abort();
            }
            match entry.kind {
                PendingKind::Promise {
                    id,
                    channel_name,
                    name,
                    arg,
                } => self.on_promise(id, channel_name, name, arg),
                PendingKind::EventListen {
                    id,
                    channel_name,
                    name,
                    arg,
                } => self.on_event_listen(id, channel_name, name, arg),
            }
        }
    }
}
