//! Per-device operation log history shared by connect, update, stop and restart.
//!
//! Mirrors upstream `sourceServerOperationLogs.ts`: each operation keeps the
//! latest 100 sanitized entries, merges duplicate progress phases, collapses
//! text transfer progress lines by transfer key, and emits every appended entry
//! through the `onDidAppendOperationLog` listener registry.

use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex};

use crate::error::ServiceResult;
use crate::listeners::ListenerRegistry;
use crate::model::{ConnectionProfile, OperationLog};
use crate::normalize::{
    normalize_remote_connection_error, remote_connection_failure_log_level,
    remote_transfer_progress_key, sanitize_remote_connection_log,
};
use crate::transport::{BoxFuture, TransportContext, TransportLogEvent};

pub const MAX_OPERATION_LOGS: usize = 100;

#[derive(Debug, Clone)]
struct OperationEntry {
    sequence: u64,
    logs: VecDeque<OperationLog>,
}

#[derive(Default)]
struct OperationLogsInner {
    sequence: u64,
    profile_keys: HashMap<String, String>,
    operations: HashMap<String, OperationEntry>,
}

struct RunCursor {
    key: String,
    owner_profile_id: String,
    sequence: u64,
    phase: String,
    active: bool,
}

/// Identity reported back by an operation task once it has settled. Used to
/// re-key the operation history when a connection discovers its Source Server
/// identity.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OperationCompletion {
    pub source_server_id: String,
    pub profile_id: String,
}

fn operation_messages(operation: &str) -> (&'static str, &'static str, &'static str) {
    match operation {
        "connect" => (
            "probe",
            "Checking the remote device",
            "Remote connection ready",
        ),
        "update" => (
            "probe",
            "Checking the remote device",
            "Source Server update completed",
        ),
        "stop" => (
            "stop",
            "Stopping the remote service",
            "Remote service stopped",
        ),
        "restart" => (
            "service-restart",
            "Restarting the remote service",
            "Remote service restarted and reconnected",
        ),
        _ => (
            "operation",
            "Running remote operation",
            "Remote operation completed",
        ),
    }
}

/// Shared operation log store. Wrapped in `Arc` by the management service so
/// transport log sinks can append entries without borrowing the service.
pub struct OperationLogs {
    inner: Mutex<OperationLogsInner>,
    listeners: Arc<ListenerRegistry<OperationLog>>,
    now: Arc<dyn Fn() -> i64 + Send + Sync>,
}

impl OperationLogs {
    pub fn new(now: Arc<dyn Fn() -> i64 + Send + Sync>) -> Self {
        Self {
            inner: Mutex::new(OperationLogsInner::default()),
            listeners: Arc::new(ListenerRegistry::new()),
            now,
        }
    }

    pub fn listeners(&self) -> Arc<ListenerRegistry<OperationLog>> {
        Arc::clone(&self.listeners)
    }

    fn lock_inner(&self) -> std::sync::MutexGuard<'_, OperationLogsInner> {
        self.inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    pub fn read(&self, profile_id: &str, source_server_id: Option<&str>) -> Vec<OperationLog> {
        let inner = self.lock_inner();
        let key = match source_server_id {
            Some(id) => Some(format!("source:{id}")),
            None => inner.profile_keys.get(profile_id).cloned(),
        };
        key.and_then(|key| inner.operations.get(&key).cloned())
            .map(|entry| entry.logs.into_iter().collect())
            .unwrap_or_default()
    }

    pub fn read_for_profile(&self, profile: &ConnectionProfile) -> Vec<OperationLog> {
        self.read(&profile.profile_id, profile.source_server_id.as_deref())
    }

    pub fn remove_profile(&self, profile_id: &str) {
        let mut inner = self.lock_inner();
        if let Some(key) = inner.profile_keys.remove(profile_id) {
            if !inner.profile_keys.values().any(|value| value == &key) {
                inner.operations.remove(&key);
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn emit_log(
        &self,
        cursor: &Arc<Mutex<RunCursor>>,
        operation: &'static str,
        secrets: &[String],
        phase: &str,
        message: &str,
        progress: Option<f64>,
        level: &str,
        forward_to: Option<&TransportContext>,
    ) -> Option<OperationLog> {
        let entry;
        {
            let mut cursor = cursor
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if !cursor.active {
                return None;
            }
            cursor.phase = phase.to_owned();
            let key = cursor.key.clone();
            let owner_profile_id = cursor.owner_profile_id.clone();
            let sequence = cursor.sequence;
            let sanitized = sanitize_remote_connection_log(message, secrets);
            if sanitized.is_empty() {
                return None;
            }
            let timestamp = (self.now)();
            let candidate = OperationLog {
                profile_id: owner_profile_id,
                operation: operation.to_owned(),
                phase: phase.to_owned(),
                level: level.to_owned(),
                message: sanitized,
                progress,
                timestamp,
            };
            let mut inner = self.lock_inner();
            let current = inner.operations.get_mut(&key)?;
            if current.sequence != sequence {
                return None;
            }
            if candidate.progress.is_some() {
                current.logs.retain(|previous| {
                    !(previous.phase == candidate.phase && previous.progress.is_some())
                });
            }
            if let Some(transfer_key) = remote_transfer_progress_key(&candidate.message) {
                current.logs.retain(|previous| {
                    remote_transfer_progress_key(&previous.message).as_deref()
                        != Some(transfer_key.as_str())
                });
            }
            current.logs.push_back(candidate.clone());
            while current.logs.len() > MAX_OPERATION_LOGS {
                current.logs.pop_front();
            }
            entry = candidate;
        }
        self.listeners.emit(&entry);
        if let Some(context) = forward_to {
            context.log(
                &entry.phase,
                entry.message.clone(),
                Some(entry.level.as_str()),
                entry.progress,
            );
        }
        Some(entry)
    }

    /// Runs one management operation under the shared operation log.
    pub fn run<'a, T, F>(
        self: &'a Arc<Self>,
        operation: &'static str,
        profile: &ConnectionProfile,
        secrets: Vec<String>,
        context: Option<TransportContext>,
        task: F,
    ) -> BoxFuture<'a, ServiceResult<T>>
    where
        T: OperationIdentity + Send + 'a,
        F: FnOnce(TransportContext) -> BoxFuture<'a, ServiceResult<T>> + Send + 'a,
    {
        let profile_snapshot = profile.clone();
        Box::pin(async move {
            let messages = operation_messages(operation);
            let initial_key = match &profile_snapshot.source_server_id {
                Some(source_server_id) => format!("source:{source_server_id}"),
                None => format!("profile:{}", profile_snapshot.profile_id),
            };
            let current = {
                let mut inner = self.lock_inner();
                inner.sequence += 1;
                let sequence = inner.sequence;
                let entry = OperationEntry {
                    sequence,
                    logs: VecDeque::new(),
                };
                let previous = inner.operations.insert(initial_key.clone(), entry);
                inner
                    .profile_keys
                    .insert(profile_snapshot.profile_id.clone(), initial_key.clone());
                (sequence, previous)
            };
            let (sequence, previous) = current;
            let cursor = Arc::new(Mutex::new(RunCursor {
                key: initial_key,
                owner_profile_id: profile_snapshot.profile_id.clone(),
                sequence,
                phase: messages.0.to_owned(),
                active: true,
            }));

            self.emit_log(
                &cursor,
                operation,
                &secrets,
                messages.0,
                messages.1,
                None,
                "info",
                context.as_ref(),
            );

            let sink_logs = Arc::clone(self);
            let sink_cursor = Arc::clone(&cursor);
            let sink_secrets = secrets.clone();
            let sink_forward = context.clone();
            let sink: crate::transport::TransportLogSink =
                Arc::new(move |event: TransportLogEvent| {
                    let level = event.level.clone().unwrap_or_else(|| "info".to_owned());
                    let emitted = sink_logs.emit_log(
                        &sink_cursor,
                        operation,
                        &sink_secrets,
                        &event.phase,
                        &event.message,
                        event.progress,
                        &level,
                        None,
                    );
                    if let (Some(entry), Some(context)) = (emitted, &sink_forward) {
                        context.log(
                            &entry.phase,
                            entry.message.clone(),
                            Some(entry.level.as_str()),
                            entry.progress,
                        );
                    }
                });
            let task_context = TransportContext {
                signal: context.as_ref().and_then(|ctx| ctx.signal.clone()),
                on_log: Some(sink),
            };

            let outcome = task(task_context).await;
            match outcome {
                Ok(result) => {
                    let result_source = result.source_server_id().to_owned();
                    let result_profile = result.profile_id().to_owned();
                    let next_key = format!("source:{result_source}");
                    let mut cursor_guard = cursor
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner());
                    let current_key = cursor_guard.key.clone();
                    {
                        let mut inner = self.lock_inner();
                        if next_key != current_key {
                            let current_entry = inner.operations.get(&current_key).cloned();
                            if let Some(current_entry) = current_entry {
                                if current_entry.sequence == sequence {
                                    if profile_snapshot.source_server_id.is_some() {
                                        match previous {
                                            Some(previous) => {
                                                inner
                                                    .operations
                                                    .insert(current_key.clone(), previous);
                                            }
                                            None => {
                                                inner.operations.remove(&current_key);
                                            }
                                        }
                                    } else {
                                        inner.operations.remove(&current_key);
                                    }
                                    let latest_higher = inner
                                        .operations
                                        .get(&next_key)
                                        .is_some_and(|entry| entry.sequence > sequence);
                                    if !latest_higher {
                                        inner.operations.insert(next_key.clone(), current_entry);
                                    }
                                }
                            }
                        }
                        inner
                            .profile_keys
                            .insert(result_profile.clone(), next_key.clone());
                    }
                    cursor_guard.key = next_key;
                    cursor_guard.owner_profile_id = result_profile;
                    drop(cursor_guard);
                    self.emit_log(
                        &cursor,
                        operation,
                        &secrets,
                        "ready",
                        messages.2,
                        Some(1.0),
                        "info",
                        context.as_ref(),
                    );
                    cursor
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner())
                        .active = false;
                    Ok(result)
                }
                Err(error) => {
                    let phase = cursor
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner())
                        .phase
                        .clone();
                    let failure = normalize_remote_connection_error(&error, Some(&phase));
                    let level = remote_connection_failure_log_level(&failure.code);
                    self.emit_log(
                        &cursor,
                        operation,
                        &secrets,
                        &phase,
                        &failure.message,
                        None,
                        level,
                        context.as_ref(),
                    );
                    cursor
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner())
                        .active = false;
                    let sanitized = sanitize_remote_connection_log(&failure.message, &secrets);
                    let message = if sanitized.is_empty() {
                        "Remote connection failed".to_owned()
                    } else {
                        sanitized
                    };
                    let mut next = error;
                    next.message = message;
                    next.code = Some(failure.code);
                    next.retryable = failure.retryable;
                    Err(next)
                }
            }
        })
    }
}

/// Implemented by operation results so the log history can be re-keyed to the
/// effective Source Server and Profile identity.
pub trait OperationIdentity {
    fn source_server_id(&self) -> &str;
    fn profile_id(&self) -> &str;
}

impl OperationIdentity for OperationCompletion {
    fn source_server_id(&self) -> &str {
        &self.source_server_id
    }

    fn profile_id(&self) -> &str {
        &self.profile_id
    }
}
