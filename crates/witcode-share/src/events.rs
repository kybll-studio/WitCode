//! Dynamic progress event emitters (`onDynamicPublishProgress` /
//! `onDynamicImportProgress`), keyed by operation id.

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use serde::Serialize;
use witcode_rpc::{EventListener, Subscription};

use crate::wire::json_to_value;

struct ProgressEmitter {
    listeners: Mutex<Vec<(u64, EventListener)>>,
    next_id: AtomicU64,
}

impl ProgressEmitter {
    fn new() -> Self {
        Self {
            listeners: Mutex::new(Vec::new()),
            next_id: AtomicU64::new(0),
        }
    }

    fn add(&self, listener: EventListener) -> u64 {
        let id = self.next_id.fetch_add(1, Ordering::SeqCst);
        self.listeners
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .push((id, listener));
        id
    }

    /// Removes the listener; returns true when no listeners remain.
    fn remove(&self, id: u64) -> bool {
        let mut listeners = self
            .listeners
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        listeners.retain(|(listener_id, _)| *listener_id != id);
        listeners.is_empty()
    }

    fn fire(&self, payload: &serde_json::Value) {
        let listeners: Vec<EventListener> = self
            .listeners
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .iter()
            .map(|(_, listener)| Arc::clone(listener))
            .collect();
        for listener in listeners {
            listener(json_to_value(payload.clone()));
        }
    }
}

type EmitterMap = Arc<Mutex<HashMap<String, Arc<ProgressEmitter>>>>;

#[derive(Clone)]
pub struct ProgressHub {
    publish: EmitterMap,
    import: EmitterMap,
}

impl Default for ProgressHub {
    fn default() -> Self {
        Self::new()
    }
}

impl ProgressHub {
    pub fn new() -> Self {
        Self {
            publish: Arc::new(Mutex::new(HashMap::new())),
            import: Arc::new(Mutex::new(HashMap::new())),
        }
    }

    pub fn subscribe_publish(&self, operation_id: &str, listener: EventListener) -> Subscription {
        subscribe_in(&self.publish, operation_id, listener)
    }

    pub fn subscribe_import(&self, operation_id: &str, listener: EventListener) -> Subscription {
        subscribe_in(&self.import, operation_id, listener)
    }

    pub fn fire_publish<T: Serialize>(&self, operation_id: &str, payload: &T) {
        fire_in(&self.publish, operation_id, payload);
    }

    pub fn fire_import<T: Serialize>(&self, operation_id: &str, payload: &T) {
        fire_in(&self.import, operation_id, payload);
    }
}

fn subscribe_in(map: &EmitterMap, operation_id: &str, listener: EventListener) -> Subscription {
    let emitter = {
        let mut entries = map.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        let emitter = entries
            .entry(operation_id.to_owned())
            .or_insert_with(|| Arc::new(ProgressEmitter::new()));
        Arc::clone(emitter)
    };
    let listener_id = emitter.add(listener);
    let key = operation_id.to_owned();
    let map = Arc::clone(map);
    Subscription::new(move || {
        let empty = emitter.remove(listener_id);
        if empty {
            let mut entries = map.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
            if let Some(current) = entries.get(&key) {
                if Arc::ptr_eq(current, &emitter) {
                    entries.remove(&key);
                }
            }
        }
    })
}

fn fire_in<T: Serialize>(map: &EmitterMap, operation_id: &str, payload: &T) {
    let emitter = {
        let entries = map.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        entries.get(operation_id).cloned()
    };
    if let Some(emitter) = emitter {
        if let Ok(value) = serde_json::to_value(payload) {
            emitter.fire(&value);
        }
    }
}
