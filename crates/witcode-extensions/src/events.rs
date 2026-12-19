//! Minimal thread-safe broadcast primitives shared by plugin progress events and the
//! extension event streams.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use serde_json::Value as Json;
use witcode_rpc::{EventListener, Subscription};

use crate::wire::json_to_value;

/// Raw JSON event listener.
pub type JsonListener = Arc<dyn Fn(Json) + Send + Sync + 'static>;

struct ListenerEntry {
    id: u64,
    listener: JsonListener,
    on_dispose: Option<Box<dyn FnOnce() + Send + Sync + 'static>>,
}

#[derive(Default)]
struct EventBusInner {
    listeners: Mutex<Vec<ListenerEntry>>,
    next_id: AtomicU64,
}

/// Broadcasts JSON values to currently registered listeners. Cheap to clone.
#[derive(Clone, Default)]
pub struct EventBus {
    inner: Arc<EventBusInner>,
}

impl EventBus {
    pub fn new() -> Self {
        Self::default()
    }

    /// Registers a listener. The returned guard removes it on drop.
    pub fn subscribe(&self, listener: JsonListener) -> EventBusGuard {
        self.subscribe_with_dispose(listener, None)
    }

    /// Registers a listener with an additional disposal callback executed after removal.
    pub fn subscribe_with_dispose(
        &self,
        listener: JsonListener,
        on_dispose: Option<Box<dyn FnOnce() + Send + Sync + 'static>>,
    ) -> EventBusGuard {
        let id = self.inner.next_id.fetch_add(1, Ordering::SeqCst) + 1;
        {
            let mut listeners = self.inner.listeners.lock().unwrap();
            listeners.push(ListenerEntry {
                id,
                listener,
                on_dispose,
            });
        }
        EventBusGuard {
            inner: Arc::clone(&self.inner),
            id,
            disposed: false,
        }
    }

    /// Number of active listeners.
    pub fn listener_count(&self) -> usize {
        self.inner.listeners.lock().unwrap().len()
    }

    /// Emits a JSON payload to every active listener (outside the registry lock).
    pub fn emit(&self, value: &Json) {
        let listeners: Vec<JsonListener> = {
            let guards = self.inner.listeners.lock().unwrap();
            guards.iter().map(|entry| entry.listener.clone()).collect()
        };
        for listener in listeners {
            listener(value.clone());
        }
    }

    /// Subscribes a wire-level listener (RPC event listener).
    pub fn subscribe_wire(&self, listener: EventListener) -> EventBusGuard {
        self.subscribe(wire_listener(listener))
    }

    /// Subscribes a wire-level listener with an extra disposal callback (used for relays).
    pub fn subscribe_wire_with_dispose(
        &self,
        listener: EventListener,
        on_dispose: Box<dyn FnOnce() + Send + Sync + 'static>,
    ) -> EventBusGuard {
        self.subscribe_with_dispose(wire_listener(listener), Some(on_dispose))
    }
}

/// Guard that unregisters a listener when dropped.
pub struct EventBusGuard {
    inner: Arc<EventBusInner>,
    id: u64,
    disposed: bool,
}

impl EventBusGuard {
    pub fn dispose(mut self) {
        if !self.disposed {
            self.disposed = true;
            Self::remove(&self.inner, self.id);
        }
    }
}

impl EventBusGuard {
    fn remove(inner: &EventBusInner, id: u64) {
        let removed = {
            let mut listeners = inner.listeners.lock().unwrap();
            listeners
                .iter()
                .position(|entry| entry.id == id)
                .map(|position| listeners.remove(position))
        };
        if let Some(entry) = removed {
            if let Some(callback) = entry.on_dispose {
                callback();
            }
        }
    }
}

impl Drop for EventBusGuard {
    fn drop(&mut self) {
        if !self.disposed {
            self.disposed = true;
            Self::remove(&self.inner, self.id);
        }
    }
}

/// Converts a wire listener closure so it can be stored in an `EventBus`.
pub fn wire_listener(listener: EventListener) -> JsonListener {
    Arc::new(move |json: Json| {
        listener(json_to_value(json));
    })
}

/// Converts an `EventBusGuard` into a disposal handle for `ServerChannel::listen`.
pub fn guard_into_subscription(guard: EventBusGuard) -> Subscription {
    Subscription::new(move || guard.dispose())
}

/// Converts a JSON value into a wire value.
pub fn to_wire_value(value: &Json) -> witcode_rpc::Value {
    json_to_value(value.clone())
}
