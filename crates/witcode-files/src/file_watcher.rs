//! `fileService` watcher channel handler (`file-watcher`, mirrors upstream
//! `fileWatcher/fileWatcherService.ts`).
//!
//! Uses the `notify` crate for real OS filesystem notifications. Coalescing
//! follows upstream: trailing debounce (150 ms) plus a max-wait timer (1000 ms),
//! a single confirmed changed path is passed through, and rename batches verify
//! that the watched target identity (device/inode or Windows file index) did not
//! change before emitting. If the identity changed or the watcher errors, a
//! final `{ dirPath }` event is emitted and the watcher is disposed.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use notify::event::ModifyKind;
use notify::{Event, EventKind, RecommendedWatcher, RecursiveMode, Watcher};
use witcode_rpc::{
    BoxFuture, CancellationToken, Error, EventListener, ServerChannel, Subscription, Value,
};
use witcode_shared::channels::service_channels;

use crate::error::{invalid_params, plain_error};
use crate::util::{
    call_args, is_same_or_under, normalize_lexical, optional_bool_field, path_to_string,
    require_arg, require_object, require_string_field, resolve_lexical_path,
};

pub const DEFAULT_DEBOUNCE_MS: u64 = 150;
pub const DEFAULT_MAX_WAIT_MS: u64 = 1_000;

#[derive(Debug, Clone)]
pub struct FileWatcherServiceOptions {
    pub debounce_ms: u64,
    pub max_wait_ms: u64,
}

impl Default for FileWatcherServiceOptions {
    fn default() -> Self {
        Self {
            debounce_ms: DEFAULT_DEBOUNCE_MS,
            max_wait_ms: DEFAULT_MAX_WAIT_MS,
        }
    }
}

enum Command {
    Raw {
        paths: Vec<String>,
        unknown: bool,
        rename: bool,
    },
    Error(String),
    Stop,
}

struct TargetIdentity {
    handle: same_file::Handle,
    is_dir: bool,
}

struct WatcherEntry {
    id: String,
    path: String,
    alive: AtomicBool,
    listeners: Mutex<BTreeMap<u64, EventListener>>,
    next_listener: AtomicU64,
    stop_tx: Mutex<Option<mpsc::Sender<Command>>>,
}

struct WatcherInner {
    watchers: Mutex<BTreeMap<String, Arc<WatcherEntry>>>,
    next_id: AtomicU64,
    debounce: Duration,
    max_wait: Duration,
}

/// Native Rust implementation of the `file-watcher` service channel.
pub struct FileWatcherService {
    inner: Arc<WatcherInner>,
}

impl Default for FileWatcherService {
    fn default() -> Self {
        Self::new()
    }
}

impl Drop for FileWatcherService {
    fn drop(&mut self) {
        self.dispose_all();
    }
}

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

fn cleanup_entry(inner: &WatcherInner, id: &str, entry: &Arc<WatcherEntry>, notify_stop: bool) {
    entry.alive.store(false, Ordering::SeqCst);
    {
        let mut watchers = lock(&inner.watchers);
        if watchers
            .get(id)
            .is_some_and(|existing| Arc::ptr_eq(existing, entry))
        {
            watchers.remove(id);
        }
    }
    if notify_stop {
        if let Some(tx) = lock(&entry.stop_tx).take() {
            let _ = tx.send(Command::Stop);
        }
    }
    lock(&entry.listeners).clear();
}

fn emit_to_listeners(entry: &WatcherEntry, payload: Value) {
    let listeners: Vec<EventListener> = lock(&entry.listeners).values().cloned().collect();
    for listener in listeners {
        listener(payload.clone());
    }
}

fn classify_event(event: Event, watch_abs: &Path) -> Option<(Vec<String>, bool, bool)> {
    let rename = match event.kind {
        EventKind::Access(_) => return None,
        EventKind::Create(_) | EventKind::Remove(_) => true,
        EventKind::Modify(ModifyKind::Name(_)) => true,
        EventKind::Modify(_) => false,
        EventKind::Any | EventKind::Other => true,
    };
    if event.paths.is_empty() {
        return Some((Vec::new(), true, rename));
    }
    let mut changed_paths = Vec::new();
    let mut unknown = false;
    for path in event.paths {
        let absolute = if path.is_absolute() {
            normalize_lexical(&path)
        } else {
            normalize_lexical(&watch_abs.join(&path))
        };
        if absolute == watch_abs || !is_same_or_under(watch_abs, &absolute) {
            unknown = true;
            continue;
        }
        changed_paths.push(path_to_string(&absolute));
    }
    Some((changed_paths, unknown, rename))
}

fn identity_still_valid(path: &str, initial: &TargetIdentity) -> bool {
    let Ok(current) = same_file::Handle::from_path(path) else {
        return false;
    };
    if current != initial.handle {
        return false;
    }
    match std::fs::metadata(path) {
        Ok(metadata) => metadata.is_dir() == initial.is_dir,
        Err(_) => false,
    }
}

fn watcher_worker(
    inner: Arc<WatcherInner>,
    entry: Arc<WatcherEntry>,
    mut watcher: RecommendedWatcher,
    rx: mpsc::Receiver<Command>,
    initial_identity: TargetIdentity,
    debounce: Duration,
    max_wait: Duration,
) {
    let watch_abs = resolve_lexical_path(&entry.path);
    let mut pending_paths: BTreeSet<String> = BTreeSet::new();
    let mut has_unknown = false;
    let mut saw_rename = false;
    let mut debounce_deadline: Option<Instant> = None;
    let mut max_deadline: Option<Instant> = None;

    loop {
        if !entry.alive.load(Ordering::SeqCst) {
            break;
        }
        let deadline = match (debounce_deadline, max_deadline) {
            (Some(left), Some(right)) => Some(left.min(right)),
            (Some(only), None) | (None, Some(only)) => Some(only),
            (None, None) => None,
        };
        let received = match deadline {
            Some(deadline) => {
                let now = Instant::now();
                let wait = deadline.saturating_duration_since(now);
                if wait.is_zero() {
                    Err(mpsc::RecvTimeoutError::Timeout)
                } else {
                    rx.recv_timeout(wait)
                }
            }
            None => rx.recv().map_err(|_| mpsc::RecvTimeoutError::Disconnected),
        };

        match received {
            Ok(Command::Raw {
                paths,
                unknown,
                rename,
            }) => {
                for path in paths {
                    pending_paths.insert(path);
                }
                if unknown {
                    has_unknown = true;
                }
                if rename {
                    saw_rename = true;
                }
                let now = Instant::now();
                debounce_deadline = Some(now + debounce);
                if max_deadline.is_none() {
                    max_deadline = Some(now + max_wait);
                }
            }
            Ok(Command::Error(message)) => {
                tracing::warn!(
                    "[file-watcher] watcher error for '{}': {message}; emitting final event and cleaning up",
                    entry.path
                );
                let payload = Value::Object(vec![(
                    "dirPath".to_owned(),
                    Value::String(entry.path.clone()),
                )]);
                emit_to_listeners(&entry, payload);
                break;
            }
            Ok(Command::Stop) => break,
            Err(mpsc::RecvTimeoutError::Timeout) => {
                debounce_deadline = None;
                max_deadline = None;
                let changed_paths = std::mem::take(&mut pending_paths);
                let unknown = std::mem::replace(&mut has_unknown, false);
                let rename = std::mem::replace(&mut saw_rename, false);

                if rename && !identity_still_valid(&entry.path, &initial_identity) {
                    tracing::warn!(
                        "[file-watcher] watched target identity changed; emitting final event and closing watcher: {}",
                        entry.path
                    );
                    let payload = Value::Object(vec![(
                        "dirPath".to_owned(),
                        Value::String(entry.path.clone()),
                    )]);
                    emit_to_listeners(&entry, payload);
                    break;
                }
                let only_changed_path = if !unknown && changed_paths.len() == 1 {
                    changed_paths.iter().next().cloned()
                } else {
                    None
                };
                let mut fields = vec![("dirPath".to_owned(), Value::String(entry.path.clone()))];
                if let Some(changed_path) = only_changed_path {
                    fields.push(("changedPath".to_owned(), Value::String(changed_path)));
                }
                emit_to_listeners(&entry, Value::Object(fields));
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => break,
        }
    }

    entry.alive.store(false, Ordering::SeqCst);
    {
        let mut watchers = lock(&inner.watchers);
        if watchers
            .get(&entry.id)
            .is_some_and(|existing| Arc::ptr_eq(existing, &entry))
        {
            watchers.remove(&entry.id);
        }
    }
    {
        let mut stop = lock(&entry.stop_tx);
        stop.take();
    }
    lock(&entry.listeners).clear();
    let _ = watcher.unwatch(&watch_abs);
    let _ = &mut watcher;
    tracing::debug!("[file-watcher] watcher '{}' stopped", entry.id);
}

impl FileWatcherService {
    pub fn new() -> Self {
        Self::with_options(FileWatcherServiceOptions::default())
    }

    pub fn with_options(options: FileWatcherServiceOptions) -> Self {
        Self {
            inner: Arc::new(WatcherInner {
                watchers: Mutex::new(BTreeMap::new()),
                next_id: AtomicU64::new(0),
                debounce: Duration::from_millis(options.debounce_ms),
                max_wait: Duration::from_millis(options.max_wait_ms),
            }),
        }
    }

    fn watch_sync(&self, path: &str, recursive: bool) -> Result<Value, Error> {
        // Upstream allocates the id before validating/watching the path, so a
        // failed watch still consumes an id.
        let id = self
            .inner
            .next_id
            .fetch_add(1, Ordering::SeqCst)
            .to_string();
        let format_error =
            |message: String| plain_error(format!("无法监视目录 '{path}': {message}"));
        let metadata = std::fs::metadata(path).map_err(|error| format_error(error.to_string()))?;
        let identity_handle =
            same_file::Handle::from_path(path).map_err(|error| format_error(error.to_string()))?;
        let target_identity = TargetIdentity {
            handle: identity_handle,
            is_dir: metadata.is_dir(),
        };
        let watch_abs = resolve_lexical_path(path);
        let (tx, rx) = mpsc::channel::<Command>();
        let callback_tx = tx.clone();
        let callback_watch_abs = watch_abs.clone();
        let mut notify_watcher =
            notify::recommended_watcher(move |result: notify::Result<Event>| {
                let command = match result {
                    Ok(event) => match classify_event(event, &callback_watch_abs) {
                        Some((paths, unknown, rename)) => Command::Raw {
                            paths,
                            unknown,
                            rename,
                        },
                        None => return,
                    },
                    Err(error) => Command::Error(error.to_string()),
                };
                let _ = callback_tx.send(command);
            })
            .map_err(|error| format_error(error.to_string()))?;
        let mode = if recursive {
            RecursiveMode::Recursive
        } else {
            RecursiveMode::NonRecursive
        };
        notify_watcher
            .watch(Path::new(path), mode)
            .map_err(|error| format_error(error.to_string()))?;

        let entry = Arc::new(WatcherEntry {
            id: id.clone(),
            path: path.to_owned(),
            alive: AtomicBool::new(true),
            listeners: Mutex::new(BTreeMap::new()),
            next_listener: AtomicU64::new(0),
            stop_tx: Mutex::new(Some(tx)),
        });
        lock(&self.inner.watchers).insert(id.clone(), Arc::clone(&entry));

        let inner = Arc::clone(&self.inner);
        let worker_entry = Arc::clone(&entry);
        let debounce = self.inner.debounce;
        let max_wait = self.inner.max_wait;
        let spawn_result = thread::Builder::new()
            .name(format!("witcode-file-watcher-{id}"))
            .spawn(move || {
                watcher_worker(
                    inner,
                    worker_entry,
                    notify_watcher,
                    rx,
                    target_identity,
                    debounce,
                    max_wait,
                );
            });
        if let Err(error) = spawn_result {
            cleanup_entry(&self.inner, &id, &entry, false);
            return Err(format_error(format!(
                "failed to spawn watcher thread: {error}"
            )));
        }

        Ok(Value::Object(vec![("id".to_owned(), Value::String(id))]))
    }

    fn unwatch_sync(&self, id: &str) {
        let entry = lock(&self.inner.watchers).get(id).cloned();
        if let Some(entry) = entry {
            cleanup_entry(&self.inner, id, &entry, true);
        }
    }

    /// Stops all watchers (host shutdown cleanup).
    pub fn dispose_all(&self) {
        let entries: Vec<Arc<WatcherEntry>> =
            lock(&self.inner.watchers).values().cloned().collect();
        for entry in entries {
            cleanup_entry(&self.inner, &entry.id, &entry, true);
        }
        lock(&self.inner.watchers).clear();
    }

    pub fn active_watcher_count(&self) -> usize {
        lock(&self.inner.watchers).len()
    }

    /// Dispatches one RPC method call.
    pub async fn dispatch(&self, command: &str, arg: Value) -> Result<Value, Error> {
        let args = call_args(&arg)?;
        match command {
            "watch" => {
                let params = require_object(require_arg(args, command)?, command)?;
                let path = require_string_field(params, "path", command)?;
                let recursive = optional_bool_field(params, "recursive", command)?.unwrap_or(false);
                self.watch_sync(&path, recursive)
            }
            "unwatch" => {
                let params = require_object(require_arg(args, command)?, command)?;
                let id = require_string_field(params, "id", command)?;
                self.unwatch_sync(&id);
                Ok(Value::Undefined)
            }
            "disposeAll" => {
                self.dispose_all();
                Ok(Value::Undefined)
            }
            "onDynamicChange" => Err(invalid_params(
                command,
                "onDynamicChange is an event subscription, not a callable method",
            )),
            other => Err(plain_error(format!("Method not found: {other}"))),
        }
    }
}

impl<C: Send + Sync + 'static> ServerChannel<C> for FileWatcherService {
    fn call<'a>(
        &'a self,
        _ctx: Arc<C>,
        command: &'a str,
        arg: Value,
        _cancellation_token: CancellationToken,
    ) -> BoxFuture<'a, Result<Value, Error>> {
        let command = command.to_owned();
        Box::pin(async move { self.dispatch(&command, arg).await })
    }

    fn listen(
        &self,
        _ctx: Arc<C>,
        event: &str,
        arg: Value,
        listener: EventListener,
    ) -> Result<Subscription, Error> {
        if event != "onDynamicChange" {
            return Err(plain_error(format!("Event not found: {event}")));
        }
        let id = match arg {
            Value::String(id) => id,
            _ => {
                tracing::warn!(
                    "[file-watcher] ignoring onDynamicChange subscription without watcher id"
                );
                return Ok(Subscription::empty());
            }
        };
        let entry = lock(&self.inner.watchers).get(&id).cloned();
        let Some(entry) = entry.filter(|entry| entry.alive.load(Ordering::SeqCst)) else {
            tracing::warn!("[file-watcher] ignoring subscription for stale watcher id: {id}");
            return Ok(Subscription::empty());
        };
        let listener_id = entry.next_listener.fetch_add(1, Ordering::SeqCst);
        lock(&entry.listeners).insert(listener_id, listener);
        Ok(Subscription::new(move || {
            lock(&entry.listeners).remove(&listener_id);
        }))
    }
}

/// Registers the `file-watcher` channel on a [`witcode_rpc::ChannelServer`].
pub fn register_file_watcher_service<C: Send + Sync + 'static>(
    server: &witcode_rpc::ChannelServer<C>,
    service: Arc<FileWatcherService>,
) {
    server.register_channel(service_channels::FILE_WATCHER, service);
}
