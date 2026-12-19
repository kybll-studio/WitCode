//! Event fan-out hub for the `witcode-task` channel.
//!
//! Upstream keeps several EventEmitters on the task service singleton:
//! - `onDynamicStreamEvent(taskId)` - stream events for one task
//! - `onDynamicTaskEvent(params)` - task-scoped snapshots keyed by workspace/task
//! - `onDynamicTaskReady(taskId)` / `onDynamicTaskTerminalOutcome(taskId)`
//! - `onDynamicWorkspaceEvent(workspace)` - workspace list/config events
//! - `onError` - global error feed
//!
//! Subscriptions are removed when the returned [`witcode_rpc::Subscription`] is
//! disposed.

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};

use serde_json::Value as Json;
use witcode_rpc::{EventListener, Subscription, Value};

#[derive(Clone, Default)]
pub(crate) struct EventHub {
    inner: Arc<EventHubInner>,
}

#[derive(Default)]
struct EventHubInner {
    next_id: AtomicU64,
    task_scoped: Mutex<HashMap<String, HashMap<u64, EventListener>>>,
    global_task: Mutex<HashMap<String, HashMap<u64, EventListener>>>,
    workspace: Mutex<HashMap<String, HashMap<u64, EventListener>>>,
    terminal: Mutex<HashMap<String, HashMap<u64, EventListener>>>,
    ready: Mutex<HashMap<String, HashMap<u64, EventListener>>>,
    errors: Mutex<HashMap<u64, EventListener>>,
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

fn json_to_event_value(value: &Json) -> Value {
    Value::from(value.clone())
}

impl EventHub {
    pub(crate) fn new() -> Self {
        Self::default()
    }

    fn next_id(&self) -> u64 {
        self.inner.next_id.fetch_add(1, Ordering::SeqCst) + 1
    }

    fn insert_keyed(
        map: &Mutex<HashMap<String, HashMap<u64, EventListener>>>,
        key: String,
        listener: EventListener,
        id: u64,
    ) {
        lock(map).entry(key).or_default().insert(id, listener);
    }

    fn remove_keyed(map: &Mutex<HashMap<String, HashMap<u64, EventListener>>>, key: &str, id: u64) {
        let mut guard = lock(map);
        if let Some(listeners) = guard.get_mut(key) {
            listeners.remove(&id);
            if listeners.is_empty() {
                guard.remove(key);
            }
        }
    }

    fn snapshot_keyed(
        map: &Mutex<HashMap<String, HashMap<u64, EventListener>>>,
        key: &str,
    ) -> Vec<EventListener> {
        lock(map)
            .get(key)
            .map(|listeners| listeners.values().cloned().collect())
            .unwrap_or_default()
    }

    pub(crate) fn subscribe_task_scoped(
        &self,
        task_key: &str,
        listener: EventListener,
    ) -> Subscription {
        let id = self.next_id();
        Self::insert_keyed(&self.inner.task_scoped, task_key.to_string(), listener, id);
        let hub = self.clone();
        let key = task_key.to_string();
        Subscription::new(move || {
            Self::remove_keyed(&hub.inner.task_scoped, &key, id);
        })
    }

    pub(crate) fn emit_task_scoped(&self, task_key: &str, event: &Json) {
        let listeners = Self::snapshot_keyed(&self.inner.task_scoped, task_key);
        if listeners.is_empty() {
            return;
        }
        let value = json_to_event_value(event);
        for listener in listeners {
            listener(value.clone());
        }
    }

    pub(crate) fn subscribe_global_task(
        &self,
        task_id: &str,
        listener: EventListener,
    ) -> Subscription {
        let id = self.next_id();
        Self::insert_keyed(&self.inner.global_task, task_id.to_string(), listener, id);
        let hub = self.clone();
        let key = task_id.to_string();
        Subscription::new(move || {
            Self::remove_keyed(&hub.inner.global_task, &key, id);
        })
    }

    pub(crate) fn emit_global_task(&self, task_id: &str, event: &Json) {
        let listeners = Self::snapshot_keyed(&self.inner.global_task, task_id);
        if listeners.is_empty() {
            return;
        }
        let value = json_to_event_value(event);
        for listener in listeners {
            listener(value.clone());
        }
    }

    pub(crate) fn subscribe_workspace(
        &self,
        workspace_key: &str,
        listener: EventListener,
    ) -> Subscription {
        let id = self.next_id();
        Self::insert_keyed(
            &self.inner.workspace,
            workspace_key.to_string(),
            listener,
            id,
        );
        let hub = self.clone();
        let key = workspace_key.to_string();
        Subscription::new(move || {
            Self::remove_keyed(&hub.inner.workspace, &key, id);
        })
    }

    pub(crate) fn emit_workspace(&self, workspace_key: &str, event: &Json) {
        let listeners = Self::snapshot_keyed(&self.inner.workspace, workspace_key);
        if listeners.is_empty() {
            return;
        }
        let value = json_to_event_value(event);
        for listener in listeners {
            listener(value.clone());
        }
    }

    pub(crate) fn subscribe_terminal(
        &self,
        task_id: &str,
        listener: EventListener,
    ) -> Subscription {
        let id = self.next_id();
        Self::insert_keyed(&self.inner.terminal, task_id.to_string(), listener, id);
        let hub = self.clone();
        let key = task_id.to_string();
        Subscription::new(move || {
            Self::remove_keyed(&hub.inner.terminal, &key, id);
        })
    }

    pub(crate) fn emit_terminal(&self, task_id: &str, event: &Json) {
        let listeners = Self::snapshot_keyed(&self.inner.terminal, task_id);
        if listeners.is_empty() {
            return;
        }
        let value = json_to_event_value(event);
        for listener in listeners {
            listener(value.clone());
        }
    }

    pub(crate) fn subscribe_ready(&self, task_id: &str, listener: EventListener) -> Subscription {
        let id = self.next_id();
        Self::insert_keyed(&self.inner.ready, task_id.to_string(), listener, id);
        let hub = self.clone();
        let key = task_id.to_string();
        Subscription::new(move || {
            Self::remove_keyed(&hub.inner.ready, &key, id);
        })
    }

    pub(crate) fn emit_ready(&self, task_id: &str, event: &Json) {
        let listeners = Self::snapshot_keyed(&self.inner.ready, task_id);
        if listeners.is_empty() {
            return;
        }
        let value = json_to_event_value(event);
        for listener in listeners {
            listener(value.clone());
        }
    }

    pub(crate) fn subscribe_errors(&self, listener: EventListener) -> Subscription {
        let id = self.next_id();
        lock(&self.inner.errors).insert(id, listener);
        let hub = self.clone();
        Subscription::new(move || {
            lock(&hub.inner.errors).remove(&id);
        })
    }

    pub(crate) fn emit_error(&self, event: &Json) {
        let listeners: Vec<EventListener> = lock(&self.inner.errors).values().cloned().collect();
        if listeners.is_empty() {
            return;
        }
        let value = json_to_event_value(event);
        for listener in listeners {
            listener(value.clone());
        }
    }
}
