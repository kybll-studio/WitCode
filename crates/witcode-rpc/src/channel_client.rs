//! Client side of the channel RPC protocol (mirrors `channelClient.ts`).

use std::collections::HashMap;
use std::sync::atomic::{AtomicI32, Ordering};
use std::sync::{Arc, Mutex};

use tokio::sync::{mpsc, oneshot, watch};

use crate::cancellation::CancellationToken;
use crate::error::{Error, RpcError};
use crate::protocol::{header_int, FrameSink, RequestType, ResponseType};
use crate::serialization::{deserialize, serialize_frame, BufferReader, DecodeError, Value};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ClientState {
    Uninitialized,
    Idle,
    Disposed,
}

struct ClientInner {
    sink: FrameSink,
    state: watch::Sender<ClientState>,
    next_request_id: AtomicI32,
    pending_calls: Mutex<HashMap<i32, oneshot::Sender<Result<Value, Error>>>>,
    events: Mutex<HashMap<i32, mpsc::UnboundedSender<Value>>>,
}

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

fn connection_closed_error() -> Error {
    Error::named("ConnectionClosed", "ChannelClient disposed")
}

/// Rust port of the upstream `ChannelClient`.
///
/// Uses the same binary framing as `@witcode/rpc` so it can talk to the reference
/// TypeScript `ChannelServer` as well as the Rust one.
#[derive(Clone)]
pub struct ChannelClient {
    inner: Arc<ClientInner>,
}

impl ChannelClient {
    pub fn new(sink: FrameSink) -> Self {
        let (state, _receiver) = watch::channel(ClientState::Uninitialized);
        Self {
            inner: Arc::new(ClientInner {
                sink,
                state,
                next_request_id: AtomicI32::new(0),
                pending_calls: Mutex::new(HashMap::new()),
                events: Mutex::new(HashMap::new()),
            }),
        }
    }

    fn current_state(&self) -> ClientState {
        *self.inner.state.borrow()
    }

    fn set_state(&self, state: ClientState) {
        self.inner.state.send_replace(state);
    }

    pub fn is_initialized(&self) -> bool {
        self.current_state() == ClientState::Idle
    }

    /// Waits until the server's `Initialize` response has been received.
    pub async fn wait_initialized(&self) -> Result<(), Error> {
        self.wait_ready(None).await
    }

    /// Returns a channel proxy for `channel_name`.
    pub fn get_channel(&self, channel_name: impl Into<String>) -> Channel {
        Channel {
            client: self.clone(),
            channel_name: channel_name.into(),
        }
    }

    /// Consumes one complete response/event frame.
    pub fn handle_message(&self, frame: &[u8]) -> Result<(), DecodeError> {
        if self.current_state() == ClientState::Disposed {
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
        let Some(response_type) = ResponseType::from_i32(type_value) else {
            return Ok(());
        };

        if response_type == ResponseType::Initialize {
            self.on_initialize();
            return Ok(());
        }

        let id = header_int(&items, 1)?;
        let data = deserialize(&mut reader)?;
        match response_type {
            ResponseType::Initialize => {}
            ResponseType::PromiseSuccess => {
                self.complete_promise(id, Ok(data));
            }
            ResponseType::PromiseError => {
                let error = RpcError::from_value(&data);
                self.complete_promise(id, Err(Error::from(error)));
            }
            ResponseType::PromiseErrorObj => {
                self.complete_promise(id, Err(Error::Thrown(data)));
            }
            ResponseType::EventFire => {
                let mut events = lock(&self.inner.events);
                let failed = match events.get(&id) {
                    Some(sender) => sender.send(data).is_err(),
                    None => false,
                };
                if failed {
                    events.remove(&id);
                }
            }
            ResponseType::EventError => {
                let error = RpcError::from_value(&data);
                {
                    let mut events = lock(&self.inner.events);
                    events.remove(&id);
                }
                tracing::error!(
                    "RPC event subscription failed: {}: {}",
                    error.name,
                    error.message
                );
            }
        }
        Ok(())
    }

    /// Rejects pending calls with `ConnectionClosed`, closes event streams and
    /// ignores further incoming frames (mirrors upstream `dispose`).
    pub fn dispose(&self) {
        if self.current_state() == ClientState::Disposed {
            return;
        }
        // Set state first: callers check it while holding pending_calls/events locks.
        self.set_state(ClientState::Disposed);

        let pending: Vec<oneshot::Sender<Result<Value, Error>>> = {
            let mut calls = lock(&self.inner.pending_calls);
            calls.drain().map(|(_, sender)| sender).collect()
        };
        let error = connection_closed_error();
        for sender in pending {
            let _ = sender.send(Err(error.clone()));
        }

        let events: Vec<mpsc::UnboundedSender<Value>> = {
            let mut events = lock(&self.inner.events);
            events.drain().map(|(_, sender)| sender).collect()
        };
        drop(events);
    }

    fn on_initialize(&self) {
        if self.current_state() == ClientState::Uninitialized {
            self.set_state(ClientState::Idle);
        }
    }

    fn next_request_id(&self) -> i32 {
        self.inner.next_request_id.fetch_add(1, Ordering::Relaxed)
    }

    async fn wait_ready(&self, token: Option<&CancellationToken>) -> Result<(), Error> {
        let mut receiver = self.inner.state.subscribe();
        loop {
            let state = *receiver.borrow();
            match state {
                ClientState::Idle => return Ok(()),
                ClientState::Disposed => return Err(connection_closed_error()),
                ClientState::Uninitialized => {
                    if let Some(token) = token {
                        tokio::select! {
                            changed = receiver.changed() => {
                                if changed.is_err() {
                                    return Err(connection_closed_error());
                                }
                            }
                            _ = token.cancelled() => return Err(Error::new("Cancelled")),
                        }
                    } else if receiver.changed().await.is_err() {
                        return Err(connection_closed_error());
                    }
                }
            }
        }
    }

    fn send_frame(&self, header: &[Value], body: &Value) {
        if self.current_state() == ClientState::Disposed {
            return;
        }
        let frame = serialize_frame(header, body);
        (self.inner.sink)(frame);
    }

    fn send_request(
        &self,
        request_type: RequestType,
        id: i32,
        channel_name: &str,
        name: &str,
        arg: &Value,
    ) {
        self.send_frame(
            &[
                Value::Int(request_type.as_i32()),
                Value::Int(id),
                Value::String(channel_name.to_owned()),
                Value::String(name.to_owned()),
            ],
            arg,
        );
    }

    fn send_cancel_or_dispose(&self, request_type: RequestType, id: i32) {
        self.send_frame(
            &[Value::Int(request_type.as_i32()), Value::Int(id)],
            &Value::Undefined,
        );
    }

    fn complete_promise(&self, id: i32, result: Result<Value, Error>) {
        let sender = {
            let mut calls = lock(&self.inner.pending_calls);
            calls.remove(&id)
        };
        if let Some(sender) = sender {
            let _ = sender.send(result);
        }
    }

    async fn call_channel(
        &self,
        channel_name: &str,
        command: &str,
        arg: Value,
        token: &CancellationToken,
    ) -> Result<Value, Error> {
        if self.current_state() == ClientState::Disposed {
            return Err(Error::new("ChannelClient is disposed"));
        }
        if token.is_cancellation_requested() {
            return Err(Error::new("Cancelled"));
        }
        self.wait_ready(Some(token)).await?;

        let id = self.next_request_id();
        let (sender, mut receiver) = oneshot::channel::<Result<Value, Error>>();
        {
            let mut pending = lock(&self.inner.pending_calls);
            if self.current_state() == ClientState::Disposed {
                return Err(connection_closed_error());
            }
            pending.insert(id, sender);
        }
        self.send_request(RequestType::Promise, id, channel_name, command, &arg);

        enum CallOutcome {
            Response(Result<Result<Value, Error>, oneshot::error::RecvError>),
            Cancelled,
            AwaitBuffered,
        }

        let outcome = tokio::select! {
            response = &mut receiver => CallOutcome::Response(response),
            _ = token.cancelled() => {
                let removed = {
                    let mut pending = lock(&self.inner.pending_calls);
                    pending.remove(&id)
                };
                if removed.is_some() {
                    self.send_cancel_or_dispose(RequestType::PromiseCancel, id);
                    CallOutcome::Cancelled
                } else {
                    CallOutcome::AwaitBuffered
                }
            }
        };

        match outcome {
            CallOutcome::Response(Ok(result)) => result,
            CallOutcome::Response(Err(_)) => Err(connection_closed_error()),
            CallOutcome::Cancelled => Err(Error::new("Cancelled")),
            CallOutcome::AwaitBuffered => match receiver.await {
                Ok(result) => result,
                Err(_) => Err(connection_closed_error()),
            },
        }
    }

    async fn listen_channel(
        &self,
        channel_name: &str,
        event: &str,
        arg: Value,
    ) -> Result<EventSubscription, Error> {
        self.wait_ready(None).await?;
        let id = self.next_request_id();
        let (sender, receiver) = mpsc::unbounded_channel::<Value>();
        {
            let mut events = lock(&self.inner.events);
            if self.current_state() == ClientState::Disposed {
                return Err(connection_closed_error());
            }
            events.insert(id, sender);
        }
        self.send_request(RequestType::EventListen, id, channel_name, event, &arg);
        Ok(EventSubscription {
            client: self.clone(),
            id,
            receiver,
            closed: false,
        })
    }
}

/// Channel proxy bound to one channel name (mirrors `IChannel`).
#[derive(Clone)]
pub struct Channel {
    client: ChannelClient,
    channel_name: String,
}

impl Channel {
    /// Sends a `Promise` request.
    pub async fn call(&self, command: &str, arg: Value) -> Result<Value, Error> {
        self.client
            .call_channel(
                &self.channel_name,
                command,
                arg,
                &CancellationToken::never(),
            )
            .await
    }

    /// Sends a cancellable `Promise` request.
    pub async fn call_with_cancel(
        &self,
        command: &str,
        arg: Value,
        token: CancellationToken,
    ) -> Result<Value, Error> {
        self.client
            .call_channel(&self.channel_name, command, arg, &token)
            .await
    }

    /// Sends an `EventListen` request and returns the event subscription.
    pub async fn listen(&self, event: &str, arg: Value) -> Result<EventSubscription, Error> {
        self.client
            .listen_channel(&self.channel_name, event, arg)
            .await
    }
}

/// Active event listener returned by [`Channel::listen`].
///
/// Dropping or calling [`dispose`] removes the local handler and sends an
/// `EventDispose` request frame for this subscription id.
///
/// [`dispose`]: EventSubscription::dispose
pub struct EventSubscription {
    client: ChannelClient,
    id: i32,
    receiver: mpsc::UnboundedReceiver<Value>,
    closed: bool,
}

impl EventSubscription {
    pub fn id(&self) -> i32 {
        self.id
    }

    /// Receives the next event value, or `None` after disposal / `EventError`.
    pub async fn recv(&mut self) -> Option<Value> {
        self.receiver.recv().await
    }

    /// Closes the subscription and sends `EventDispose`.
    pub fn dispose(mut self) {
        self.close_inner();
    }

    fn close_inner(&mut self) {
        if self.closed {
            return;
        }
        self.closed = true;
        {
            let mut events = lock(&self.client.inner.events);
            events.remove(&self.id);
        }
        if self.client.current_state() != ClientState::Disposed {
            self.client
                .send_cancel_or_dispose(RequestType::EventDispose, self.id);
        }
    }
}

impl Drop for EventSubscription {
    fn drop(&mut self) {
        self.close_inner();
    }
}
