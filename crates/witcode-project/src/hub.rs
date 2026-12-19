//! In-process change hub for the Host state broadcast channels
//! (`state:projects` / `state:task-groups`).
//!
//! Mirrors the subset of the upstream `IBroadcastService` consumed by
//! `window-project-changes` and the project/task-group services.

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use witcode_rpc::{EventListener, Subscription, Value};

pub const STATE_PROJECTS: &str = "state:projects";
pub const STATE_TASK_GROUPS: &str = "state:task-groups";

#[derive(Default)]
pub struct ChangeHub {
    next_id: AtomicU64,
    listeners: Mutex<HashMap<String, HashMap<u64, EventListener>>>,
}

impl ChangeHub {
    pub fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }

    /// Subscribes to change notifications for `channel`.
    pub fn subscribe(self: &Arc<Self>, channel: &str, listener: EventListener) -> Subscription {
        let id = self.next_id.fetch_add(1, Ordering::SeqCst) + 1;
        {
            let mut guard = self
                .listeners
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            guard
                .entry(channel.to_owned())
                .or_default()
                .insert(id, listener);
        }
        let hub = Arc::clone(self);
        let channel = channel.to_owned();
        Subscription::new(move || {
            let mut guard = hub
                .listeners
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if let Some(entries) = guard.get_mut(&channel) {
                entries.remove(&id);
                if entries.is_empty() {
                    guard.remove(&channel);
                }
            }
        })
    }

    /// Notifies all listeners of `channel`. `state:projects` / `state:task-groups`
    /// are `Event<void>`, encoded as `Value::Undefined` on the wire.
    pub fn notify(&self, channel: &str) {
        let listeners: Vec<EventListener> = {
            let guard = self
                .listeners
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            guard
                .get(channel)
                .map(|entries| entries.values().cloned().collect())
                .unwrap_or_default()
        };
        for listener in listeners {
            listener(Value::Undefined);
        }
    }

    pub fn notify_projects(&self) {
        self.notify(STATE_PROJECTS);
    }

    pub fn notify_task_groups(&self) {
        self.notify(STATE_TASK_GROUPS);
    }
}
