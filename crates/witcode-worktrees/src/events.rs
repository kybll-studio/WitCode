//! Small in-process event emitter backing the RPC `listen` subscriptions.

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use witcode_rpc::{EventListener, Subscription, Value};

#[derive(Default)]
struct WireInner {
    next_id: AtomicU64,
    listeners: Mutex<HashMap<u64, EventListener>>,
}

/// Cloneable event emitter. Listeners are invoked synchronously outside the
/// registry lock so a callback may safely subscribe/dispose or read state.
#[derive(Clone, Default)]
pub struct WireEmitter {
    inner: Arc<WireInner>,
}

impl WireEmitter {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn subscribe(&self, listener: EventListener) -> Subscription {
        let id = self.inner.next_id.fetch_add(1, Ordering::SeqCst) + 1;
        self.inner
            .listeners
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .insert(id, listener);
        let inner = Arc::clone(&self.inner);
        Subscription::new(move || {
            inner
                .listeners
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .remove(&id);
        })
    }

    pub fn fire(&self, value: Value) {
        let listeners: Vec<EventListener> = self
            .inner
            .listeners
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .values()
            .cloned()
            .collect();
        for listener in listeners {
            listener(value.clone());
        }
    }

    pub fn listener_count(&self) -> usize {
        self.inner
            .listeners
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .len()
    }
}
