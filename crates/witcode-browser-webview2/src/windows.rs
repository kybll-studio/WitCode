//! Windows/Tauri implementation of [`Engine`] backed by WebView2 child webviews.
//!
//! Thread model: Tauri's `Window::add_child` and `Webview::with_webview` marshal work onto the
//! UI thread themselves; every method here blocks the calling worker thread on a bounded channel
//! until the UI thread reports a result, so none of these methods may be called from the UI
//! thread. COM event handlers push into a shared `EventQueueState` (a bounded ordinary queue with
//! per-key coalescing plus a separate fatal queue whose entries are never evicted) that
//! [`TauriEngine::drain_events`] empties; CDP completions are correlated through
//! [`PendingRequests`] so late completions after a timeout or a guest replacement are dropped.

use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::os::windows::ffi::OsStrExt as _;
use std::path::PathBuf;
use std::sync::mpsc::{self, RecvTimeoutError};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use base64::Engine as _;
use serde_json::{json, Value};
use tauri::{
    AppHandle, LogicalPosition, LogicalSize, Manager, Position, Rect, Size, Url, Webview,
    WebviewUrl,
};
use webview2_com::Microsoft::Web::WebView2::Win32::{
    ICoreWebView2, ICoreWebView2Controller, ICoreWebView2Deferral, ICoreWebView2DownloadOperation,
    ICoreWebView2DownloadStartingEventArgs, ICoreWebView2NavigationCompletedEventArgs2,
    ICoreWebView2PermissionRequestedEventArgs, ICoreWebView2PermissionRequestedEventArgs2,
    ICoreWebView2PermissionSettingCollectionView, ICoreWebView2Profile2, ICoreWebView2Profile4,
    ICoreWebView2Settings, ICoreWebView2Settings3, ICoreWebView2Settings4, ICoreWebView2_13,
    ICoreWebView2_2, ICoreWebView2_4, COREWEBVIEW2_BROWSING_DATA_KINDS,
    COREWEBVIEW2_BROWSING_DATA_KINDS_CACHE_STORAGE, COREWEBVIEW2_BROWSING_DATA_KINDS_DISK_CACHE,
    COREWEBVIEW2_BROWSING_DATA_KINDS_SERVICE_WORKERS,
    COREWEBVIEW2_CAPTURE_PREVIEW_IMAGE_FORMAT_PNG, COREWEBVIEW2_DOWNLOAD_INTERRUPT_REASON,
    COREWEBVIEW2_MOVE_FOCUS_REASON_PROGRAMMATIC, COREWEBVIEW2_PERMISSION_KIND,
    COREWEBVIEW2_PERMISSION_KIND_CAMERA, COREWEBVIEW2_PERMISSION_KIND_CLIPBOARD_READ,
    COREWEBVIEW2_PERMISSION_KIND_GEOLOCATION, COREWEBVIEW2_PERMISSION_KIND_MICROPHONE,
    COREWEBVIEW2_PERMISSION_KIND_NOTIFICATIONS, COREWEBVIEW2_PERMISSION_STATE,
    COREWEBVIEW2_PERMISSION_STATE_ALLOW, COREWEBVIEW2_PERMISSION_STATE_DEFAULT,
    COREWEBVIEW2_PERMISSION_STATE_DENY, COREWEBVIEW2_WEB_ERROR_STATUS,
    COREWEBVIEW2_WEB_RESOURCE_CONTEXT, COREWEBVIEW2_WEB_RESOURCE_CONTEXT_ALL,
    COREWEBVIEW2_WEB_RESOURCE_CONTEXT_DOCUMENT,
};
use webview2_com::{
    BytesReceivedChangedEventHandler, CallDevToolsProtocolMethodCompletedHandler,
    CapturePreviewCompletedHandler, ClearBrowsingDataCompletedHandler,
    DocumentTitleChangedEventHandler, DownloadStartingEventHandler,
    GetNonDefaultPermissionSettingsCompletedHandler, NavigationCompletedEventHandler,
    NavigationStartingEventHandler, NewWindowRequestedEventHandler,
    PermissionRequestedEventHandler, ProcessFailedEventHandler, SetPermissionStateCompletedHandler,
    SourceChangedEventHandler, StateChangedEventHandler, WebResourceRequestedEventHandler,
};
use windows::Win32::Foundation::HGLOBAL;
use windows::Win32::System::Com::{
    CoTaskMemFree, IStream, StructuredStorage::CreateStreamOnHGlobal, STREAM_SEEK_SET,
};
use windows_core::{Interface, BOOL, PCWSTR, PWSTR};
use witcode_browser::url_policy::UrlPolicy;

use crate::context::{clear_context_data, data_root_for_context_directory};
use crate::engine::{
    Bounds, CaptureClip, DataClearKind, DownloadResolve, Engine, EngineCallError, EngineEvent,
    EngineViewState, GuestSpec, ProfilePermissionRecord, ProfilePermissionState,
};
use crate::events::{
    download_progress_status, enforce_cancel, evaluate_frame_navigation,
    evaluate_main_frame_navigation, main_frame_navigation_allowed, navigation_outcome_from_reads,
    plan_permission_request, process_failed_kind_name, resource_request_refusal,
    should_emit_download_progress, suggested_download_name, MainFrameNavigationDecision,
    PermissionRequestPlan,
};
use crate::requests::{PendingRequests, TakeOutcome};

const INSTALL_TIMEOUT: Duration = Duration::from_secs(15);
const CONTROL_TIMEOUT: Duration = Duration::from_secs(10);
const CLEAR_BROWSING_DATA_TIMEOUT: Duration = Duration::from_secs(10);
const GUEST_CLEANUP_TIMEOUT: Duration = Duration::from_secs(5);
/// Upper bound on concurrently held `DownloadStarting` deferrals (fail-closed beyond this).
const MAX_PENDING_DOWNLOADS: usize = 16;
/// Upper bound on concurrently held `PermissionRequested` deferrals (fail-closed beyond this).
const MAX_PENDING_PERMISSIONS: usize = 32;
/// Upper bound on ordinary queued WebView2 events drained by the 200 ms pump. Per-key state
/// events coalesce (latest wins); when the queue is full the oldest remaining normal event is
/// dropped so a slow consumer cannot grow memory without bound. Fatal interception failures live
/// in a separate queue so state storms can never evict fail-closed remediation.
const MAX_QUEUED_EVENTS: usize = 1024;
/// Soft warning threshold for queued fatal `InterceptionFailed` events. Fatal events are never
/// evicted (not by normal events and not by further fatal events), so fail-closed remediation is
/// never lost: duplicates for the same `(key, handler)` coalesce and the queue is bounded in
/// practice by distinct failing guest keys times fatal-capable handlers. Crossing this threshold
/// is counted in `fatal_over_cap_total` and reported in the throttled summary log.
const MAX_QUEUED_FATAL_EVENTS: usize = 1024;
/// Minimum interval between event-queue summary log lines (at most one line per window).
const EVENT_DROP_LOG_INTERVAL_MS: u64 = 5_000;

struct GuestHandle {
    webview: Arc<Webview>,
    visible: bool,
    generation: u64,
    label: String,
    data_directory: PathBuf,
    /// Signed local-preview navigation grant: only this canonical source file may be loaded as a
    /// main-frame `file:` document until `expires_at` (Unix seconds).
    preview: Option<PreviewGrantState>,
}

#[derive(Clone, Debug)]
struct PreviewGrantState {
    source_path: PathBuf,
    expires_at: u64,
}

#[derive(Default)]
struct EngineState {
    guests: HashMap<String, GuestHandle>,
    /// Guests whose top-level document is between `NavigationStarting` and
    /// `NavigationCompleted`. WebView2 has no `IsLoading` property, so loading state is derived
    /// from the real navigation events instead of being fabricated.
    loading: HashSet<String>,
    /// Instance tokens assigned before handler installation; events carrying them are accepted
    /// while the guest is still being created and dropped once the token is gone.
    creating: HashMap<String, u64>,
    next_seq: u64,
    next_generation: u64,
}

type EventQueue = Arc<Mutex<EventQueueState>>;

/// Unwraps the engine's internal guest-instance token wrapper.
fn untag(event: &EngineEvent) -> &EngineEvent {
    match event {
        EngineEvent::Tagged { event, .. } => untag(event),
        other => other,
    }
}

/// `true` for failures the platform layer must remediate by destroying the guest.
fn is_fatal_event(event: &EngineEvent) -> bool {
    matches!(
        untag(event),
        EngineEvent::InterceptionFailed { fatal: true, .. }
    )
}

fn event_kind_name(event: &EngineEvent) -> &'static str {
    match untag(event) {
        EngineEvent::NavigationStarted { .. } => "NavigationStarted",
        EngineEvent::NavigationCompleted { .. } => "NavigationCompleted",
        EngineEvent::SourceChanged { .. } => "SourceChanged",
        EngineEvent::TitleChanged { .. } => "TitleChanged",
        EngineEvent::NewWindowRequested { .. } => "NewWindowRequested",
        EngineEvent::PermissionRequested { .. } => "PermissionRequested",
        EngineEvent::DownloadStarting { .. } => "DownloadStarting",
        EngineEvent::DownloadProgress { .. } => "DownloadProgress",
        EngineEvent::ProcessFailed { .. } => "ProcessFailed",
        EngineEvent::InterceptionFailed { .. } => "InterceptionFailed",
        EngineEvent::Tagged { .. } => "Tagged",
    }
}

#[derive(PartialEq, Eq, Hash)]
enum OwnedCoalesceKey {
    Source(String),
    Title(String),
    NavigationStarted(String, bool),
    NavigationCompleted(String),
    InterceptionFailed(String, &'static str),
}

fn owned_coalesce_key(event: &EngineEvent) -> Option<OwnedCoalesceKey> {
    match untag(event) {
        EngineEvent::SourceChanged { key, .. } => Some(OwnedCoalesceKey::Source(key.clone())),
        EngineEvent::TitleChanged { key, .. } => Some(OwnedCoalesceKey::Title(key.clone())),
        EngineEvent::NavigationStarted { key, cancelled, .. } => {
            Some(OwnedCoalesceKey::NavigationStarted(key.clone(), *cancelled))
        }
        EngineEvent::NavigationCompleted { key, .. } => {
            Some(OwnedCoalesceKey::NavigationCompleted(key.clone()))
        }
        EngineEvent::InterceptionFailed {
            key,
            handler,
            fatal: false,
            ..
        } => Some(OwnedCoalesceKey::InterceptionFailed(key.clone(), handler)),
        _ => None,
    }
}

fn fatal_coalesce_key(event: &EngineEvent) -> Option<(&str, &'static str)> {
    match untag(event) {
        EngineEvent::InterceptionFailed {
            key,
            handler,
            fatal: true,
            ..
        } => Some((key.as_str(), handler)),
        _ => None,
    }
}

#[derive(Default)]
struct EventQueueState {
    /// Ordinary state/notification events keyed by insertion sequence. Bounded; coalescible
    /// per-key state replaces its previous entry (moving to the newest position) in O(log n)
    /// through `normal_coalesce`, and the oldest remaining non-coalescible entry is dropped when
    /// the queue is full so a slow consumer cannot grow memory without bound.
    normal: BTreeMap<u64, EngineEvent>,
    normal_coalesce: HashMap<OwnedCoalesceKey, u64>,
    next_normal_seq: u64,
    /// Fatal interception failures. Never evicted — neither by normal events nor by further
    /// fatal events — so fail-closed remediation cannot be starved or silently lost. Duplicates
    /// for the same `(key, handler)` coalesce; size is bounded in practice by distinct failing
    /// guest keys times fatal-capable handlers. Exceeding the soft threshold is counted and
    /// surfaced in the throttled summary log.
    fatal: VecDeque<EngineEvent>,
    dropped_normal: u64,
    dropped_fatal: u64,
    /// Fatal events queued while the fatal queue was already at/over `MAX_QUEUED_FATAL_EVENTS`.
    fatal_over_cap_total: u64,
    /// Window-scoped counts since the last summary log; reset by `take_drop_log_at`.
    dropped_by_kind: HashMap<&'static str, u64>,
    pending_drop_log: u64,
    pending_fatal_over_cap: u64,
    last_drop_log_ms: Option<u64>,
}

impl EventQueueState {
    fn record_drop(&mut self, event: &EngineEvent, fatal: bool) {
        if fatal {
            self.dropped_fatal = self.dropped_fatal.saturating_add(1);
        } else {
            self.dropped_normal = self.dropped_normal.saturating_add(1);
        }
        let counter = self
            .dropped_by_kind
            .entry(event_kind_name(event))
            .or_insert(0);
        *counter = counter.saturating_add(1);
        self.pending_drop_log = self.pending_drop_log.saturating_add(1);
    }

    fn push(&mut self, event: EngineEvent, normal_limit: usize) {
        if is_fatal_event(&event) {
            let mut coalesced = false;
            if let Some(slot) = fatal_coalesce_key(&event) {
                if let Some(position) = self
                    .fatal
                    .iter()
                    .position(|existing| fatal_coalesce_key(existing) == Some(slot))
                {
                    self.fatal.remove(position);
                    coalesced = true;
                }
            }
            if !coalesced && self.fatal.len() >= MAX_QUEUED_FATAL_EVENTS {
                // Fatal events are never dropped; keep every distinct fatal and record the
                // overflow so the throttled summary log reports it.
                self.fatal_over_cap_total = self.fatal_over_cap_total.saturating_add(1);
                self.pending_fatal_over_cap = self.pending_fatal_over_cap.saturating_add(1);
            }
            self.fatal.push_back(event);
            return;
        }
        if normal_limit == 0 {
            return;
        }
        let key = owned_coalesce_key(&event);
        let mut coalesced = false;
        if let Some(key) = &key {
            if let Some(old_seq) = self.normal_coalesce.remove(key) {
                self.normal.remove(&old_seq);
                coalesced = true;
            }
        }
        if !coalesced && self.normal.len() >= normal_limit {
            if let Some((seq, dropped)) = self.normal.pop_first() {
                if let Some(dropped_key) = owned_coalesce_key(&dropped) {
                    if self.normal_coalesce.get(&dropped_key) == Some(&seq) {
                        self.normal_coalesce.remove(&dropped_key);
                    }
                }
                self.record_drop(&dropped, false);
            }
        }
        let mut seq = self.next_normal_seq;
        while self.normal.contains_key(&seq) {
            seq = seq.wrapping_add(1);
        }
        self.next_normal_seq = seq.wrapping_add(1);
        if let Some(key) = key {
            self.normal_coalesce.insert(key, seq);
        }
        self.normal.insert(seq, event);
    }

    /// Returns a summary log line at most once per `EVENT_DROP_LOG_INTERVAL_MS` (the first
    /// pending report is emitted immediately). Drops and fatal over-cap events accumulating
    /// inside the window are aggregated and reported together, so a state storm can never
    /// trigger a synchronous stderr log flood. `by_kind` counts cover the current window only;
    /// the `*_total` counters are cumulative for the lifetime of the queue.
    fn take_drop_log_at(&mut self, now_ms: u64) -> Option<String> {
        if self.pending_drop_log == 0 && self.pending_fatal_over_cap == 0 {
            return None;
        }
        if let Some(last) = self.last_drop_log_ms {
            if now_ms.saturating_sub(last) < EVENT_DROP_LOG_INTERVAL_MS {
                return None;
            }
        }
        let message = if self.pending_drop_log > 0 {
            let mut kinds: Vec<String> = self
                .dropped_by_kind
                .iter()
                .map(|(kind, count)| format!("{kind}={count}"))
                .collect();
            kinds.sort();
            format!(
                "witcode: browser event queue dropped {} event(s) since last report (normal_dropped_total={}, fatal_dropped_total={}, fatal_over_cap_total={}, by_kind=[{}])",
                self.pending_drop_log,
                self.dropped_normal,
                self.dropped_fatal,
                self.fatal_over_cap_total,
                kinds.join(",")
            )
        } else {
            format!(
                "witcode: browser fatal event queue exceeded soft threshold {MAX_QUEUED_FATAL_EVENTS} (fatal_over_cap_total={})",
                self.fatal_over_cap_total
            )
        };
        self.pending_drop_log = 0;
        self.pending_fatal_over_cap = 0;
        self.dropped_by_kind.clear();
        self.last_drop_log_ms = Some(now_ms);
        Some(message)
    }

    fn take_drop_log(&mut self) -> Option<String> {
        self.take_drop_log_at(monotonic_ms())
    }

    /// Drains fatal events first (so fail-closed remediation is applied before ordinary state
    /// updates), followed by ordinary events in insertion order.
    fn drain(&mut self) -> Vec<EngineEvent> {
        let mut drained = Vec::with_capacity(self.fatal.len() + self.normal.len());
        drained.extend(self.fatal.drain(..));
        drained.extend(std::mem::take(&mut self.normal).into_values());
        self.normal_coalesce.clear();
        self.next_normal_seq = 0;
        drained
    }
}

fn new_event_queue() -> EventQueue {
    Arc::new(Mutex::new(EventQueueState::default()))
}

/// Event destination: raw queue (`EventQueue`, engine-level notifications/tests) or a
/// guest-scoped sink that tags every event with the guest instance token assigned before its
/// handlers were installed.
trait EventSink {
    fn sink(&self, event: EngineEvent);
}

impl EventSink for EventQueue {
    fn sink(&self, event: EngineEvent) {
        push_raw_event(self, event);
    }
}

#[derive(Clone)]
struct GuestEvents {
    queue: EventQueue,
    generation: u64,
}

impl EventSink for GuestEvents {
    fn sink(&self, event: EngineEvent) {
        let key = event.key().to_owned();
        push_raw_event(
            &self.queue,
            EngineEvent::Tagged {
                key,
                generation: self.generation,
                event: Box::new(event),
            },
        );
    }
}

fn push_raw_event(events: &EventQueue, event: EngineEvent) {
    let log = {
        let mut queue = events
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        queue.push(event, MAX_QUEUED_EVENTS);
        queue.take_drop_log()
    };
    if let Some(message) = log {
        eprintln!("{message}");
    }
}

fn push_event<E: EventSink + ?Sized>(events: &E, event: EngineEvent) {
    events.sink(event);
}

fn drain_queue(events: &EventQueue) -> Vec<EngineEvent> {
    let mut queue = events
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    queue.drain()
}

/// Wrapper that lets apartment-bound WebView2 COM interfaces live in shared state. Every call on
/// the wrapped interface must still happen on the UI thread (inside `Webview::with_webview` or a
/// WebView2 event callback); only ownership/transfer goes through this wrapper.
struct UiCom<T> {
    inner: T,
}

// SAFETY: see the type-level contract above; COM calls are marshaled through `with_webview`.
unsafe impl<T> Send for UiCom<T> {}

impl<T> UiCom<T> {
    fn new(inner: T) -> Self {
        Self { inner }
    }

    fn get(&self) -> &T {
        &self.inner
    }

    fn into_inner(self) -> T {
        self.inner
    }
}

/// Completes a deferral exactly once. `fallback` runs only when the guard is dropped without an
/// explicit completion (cancellation/denial/failed dispatch) so a held deferral never leaks and
/// the fail-closed decision is applied first.
trait DeferralHandle {
    fn complete_once(&self) -> Result<(), String>;
}

struct WebView2Deferral(UiCom<ICoreWebView2Deferral>);

impl DeferralHandle for WebView2Deferral {
    fn complete_once(&self) -> Result<(), String> {
        unsafe { self.0.get().Complete() }
            .map_err(|error| format!("deferral Complete failed: {error}"))
    }
}

struct DeferralGuard<D: DeferralHandle> {
    deferral: Option<D>,
    fallback: Option<Box<dyn FnOnce() + Send>>,
}

impl<D: DeferralHandle> DeferralGuard<D> {
    fn new(deferral: D, fallback: Option<Box<dyn FnOnce() + Send>>) -> Self {
        Self {
            deferral: Some(deferral),
            fallback,
        }
    }

    fn disarm_fallback(&mut self) {
        self.fallback = None;
    }

    fn complete(&mut self) -> Result<(), String> {
        let Some(deferral) = self.deferral.take() else {
            return Ok(());
        };
        deferral.complete_once()
    }
}

impl<D: DeferralHandle> Drop for DeferralGuard<D> {
    fn drop(&mut self) {
        if let Some(deferral) = self.deferral.take() {
            if let Some(fallback) = self.fallback.take() {
                fallback();
            }
            let _ = deferral.complete_once();
        }
    }
}

struct PendingDownload {
    key: String,
    webview: Arc<Webview>,
    deferral: DeferralGuard<WebView2Deferral>,
    args: UiCom<ICoreWebView2DownloadStartingEventArgs>,
    operation: Option<UiCom<ICoreWebView2DownloadOperation>>,
}

#[derive(Default)]
struct ActiveDownloadRuntime {
    last_emit_ms: Option<u64>,
    last_state: Option<i32>,
    terminal_emitted: bool,
    cancel_requested: bool,
}

struct ActiveDownload {
    key: String,
    webview: Arc<Webview>,
    operation: UiCom<ICoreWebView2DownloadOperation>,
    bytes_token: i64,
    state_token: i64,
    runtime: Arc<Mutex<ActiveDownloadRuntime>>,
}

#[derive(Default)]
struct DownloadRegistry {
    next_id: u64,
    pending: HashMap<u64, PendingDownload>,
    active: HashMap<u64, ActiveDownload>,
}

struct PendingPermission {
    key: String,
    webview: Arc<Webview>,
    deferral: DeferralGuard<WebView2Deferral>,
    args: UiCom<ICoreWebView2PermissionRequestedEventArgs>,
}

#[derive(Default)]
struct PermissionRegistry {
    next_id: u64,
    pending: HashMap<u64, PendingPermission>,
}

pub struct TauriEngine {
    app: AppHandle,
    events: EventQueue,
    pending: Arc<Mutex<PendingRequests>>,
    state: Arc<Mutex<EngineState>>,
    downloads: Arc<Mutex<DownloadRegistry>>,
    permissions: Arc<Mutex<PermissionRegistry>>,
    managed_root: Mutex<Option<PathBuf>>,
    /// When enabled, every guest is created with `--ignore-certificate-errors` so WebView2 skips
    /// TLS certificate validation. Off by default; the platform layer sets it only from the
    /// explicit `embeddedBrowserAllowInsecureCertificates` setting.
    allow_insecure_certificates: bool,
    /// Last profile permission states requested by the platform (used to apply decisions made
    /// before any guest existed and to re-apply them on new guests).
    profile_permissions: Mutex<HashMap<(String, String), ProfilePermissionState>>,
}

impl TauriEngine {
    pub fn new(app: AppHandle) -> Self {
        Self {
            app,
            events: new_event_queue(),
            pending: Arc::new(Mutex::new(PendingRequests::new())),
            state: Arc::new(Mutex::new(EngineState::default())),
            downloads: Arc::new(Mutex::new(DownloadRegistry::default())),
            permissions: Arc::new(Mutex::new(PermissionRegistry::default())),
            managed_root: Mutex::new(None),
            allow_insecure_certificates: false,
            profile_permissions: Mutex::new(HashMap::new()),
        }
    }

    /// Configures whether newly created guests ignore TLS certificate errors (default: `false`).
    pub fn with_allow_insecure_certificates(mut self, allow: bool) -> Self {
        self.allow_insecure_certificates = allow;
        self
    }

    /// Overrides the browser data root scanned by [`Engine::clear_browsing_data`]. Without an
    /// explicit root the engine infers it from active guest data directories and finally falls
    /// back to `{app_data_dir}/browser` (the production `BrowserConfig` root).
    pub fn with_data_root(self, root: PathBuf) -> Self {
        self.set_data_root(root);
        self
    }

    pub fn set_data_root(&self, root: PathBuf) {
        *self
            .managed_root
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(root);
    }

    fn lock_downloads(&self) -> std::sync::MutexGuard<'_, DownloadRegistry> {
        self.downloads
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn lock_permissions(&self) -> std::sync::MutexGuard<'_, PermissionRegistry> {
        self.permissions
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn lock_state(&self) -> std::sync::MutexGuard<'_, EngineState> {
        self.state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// Applies every recorded site-permission override to a freshly created guest before its
    /// first navigation so WebView2 never acts on a stale cached decision.
    fn apply_profile_permissions_to_webview(&self, webview: &Webview) -> Result<(), String> {
        let entries: Vec<((String, String), ProfilePermissionState)> = self
            .profile_permissions
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .iter()
            .map(|(key, state)| (key.clone(), *state))
            .collect();
        for ((origin, permission), state) in entries {
            for kind in profile_permission_kinds(&permission) {
                apply_profile_permission_state(webview, &origin, kind, state)?;
            }
        }
        Ok(())
    }

    fn guest(&self, key: &str) -> Result<(Arc<Webview>, u64), String> {
        let state = self.lock_state();
        match state.guests.get(key) {
            Some(handle) => Ok((Arc::clone(&handle.webview), handle.generation)),
            None => Err(format!("guest not found: {key}")),
        }
    }

    fn with_core<T, F>(&self, key: &str, what: &str, f: F) -> Result<T, String>
    where
        T: Send + 'static,
        F: FnOnce(ICoreWebView2) -> Result<T, String> + Send + 'static,
    {
        let (webview, _) = self.guest(key)?;
        let what_owned = what.to_owned();
        let key_owned = key.to_owned();
        with_controller(&webview, what, CONTROL_TIMEOUT, move |controller| {
            let core = unsafe { controller.CoreWebView2() }.map_err(|error| {
                format!("{what_owned}({key_owned}) CoreWebView2 failed: {error}")
            })?;
            f(core)
        })
    }

    fn unique_webview_label(&self, key: &str) -> String {
        let mut cleaned = String::new();
        for ch in key.chars() {
            if cleaned.len() >= 24 {
                break;
            }
            if ch.is_ascii_alphanumeric() || ch == '-' || ch == '_' {
                cleaned.push(ch);
            } else {
                cleaned.push('-');
            }
        }
        if cleaned.is_empty() {
            cleaned.push_str("guest");
        }
        let mut state = self.lock_state();
        loop {
            state.next_seq = state.next_seq.wrapping_add(1);
            let label = format!("browser-guest-{cleaned}-{}", state.next_seq);
            if self.app.get_webview(&label).is_none() {
                return label;
            }
        }
    }

    fn cdp_call_on(
        &self,
        webview: &Webview,
        generation: u64,
        method: &str,
        params: &str,
        timeout: Duration,
    ) -> Result<String, EngineCallError> {
        let (tx, rx) = mpsc::channel::<Result<String, EngineCallError>>();
        let tx_invoke = tx.clone();
        let pending = Arc::clone(&self.pending);
        let id = {
            let mut guard = self
                .pending
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            guard.register(generation, Instant::now(), timeout)
        };
        let method_label = method.to_owned();
        let method_wide = wide(method);
        let params_wide = wide(params);
        let pending_cb = Arc::clone(&pending);
        let dispatch = webview.with_webview(move |platform_webview| {
            let controller = platform_webview.controller();
            let core = match unsafe { controller.CoreWebView2() } {
                Ok(core) => core,
                Err(error) => {
                    let _ = pending_cb
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner())
                        .take(id, generation, Instant::now());
                    let _ = tx_invoke.send(Err(EngineCallError::failed(
                        format!("cdp {method_label}"),
                        format!("CoreWebView2() failed: {error}"),
                    )));
                    return;
                }
            };
            let pending_handler = Arc::clone(&pending_cb);
            let method_for_handler = method_label.clone();
            let handler = CallDevToolsProtocolMethodCompletedHandler::create(Box::new(
                move |result: windows_core::Result<()>, json: String| {
                    let now = Instant::now();
                    let outcome = pending_handler
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner())
                        .take(id, generation, now);
                    if let TakeOutcome::Delivered(_) = outcome {
                        let outcome = match result {
                            Ok(()) => Ok(json),
                            Err(error) => Err(EngineCallError::failed(
                                format!("cdp {method_for_handler}"),
                                format!("completed with HRESULT error: {error}"),
                            )),
                        };
                        let _ = tx.send(outcome);
                    }
                    // Expired or unknown: the caller already timed out or was dropped; discard.
                    Ok(())
                },
            ));
            let result = unsafe {
                core.CallDevToolsProtocolMethod(
                    PCWSTR::from_raw(method_wide.as_ptr()),
                    PCWSTR::from_raw(params_wide.as_ptr()),
                    &handler,
                )
            };
            if let Err(error) = result {
                let _ = pending_cb
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .take(id, generation, Instant::now());
                let _ = tx_invoke.send(Err(EngineCallError::failed(
                    format!("cdp {method_label}"),
                    format!("CallDevToolsProtocolMethod invocation failed: {error}"),
                )));
            }
        });
        if let Err(error) = dispatch {
            let _ = self
                .pending
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .take(id, generation, Instant::now());
            return Err(EngineCallError::failed(
                format!("cdp {method}"),
                format!("with_webview failed: {error}"),
            ));
        }
        match rx.recv_timeout(timeout) {
            Ok(result) => result,
            Err(RecvTimeoutError::Timeout) => {
                self.pending
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .expire(Instant::now());
                Err(EngineCallError::timeout(format!(
                    "cdp {method} timed out after {} ms",
                    timeout.as_millis()
                )))
            }
            Err(RecvTimeoutError::Disconnected) => Err(EngineCallError::failed(
                format!("cdp {method}"),
                "completion channel disconnected",
            )),
        }
    }

    fn cleanup_guest_pending(&self, webview: &Arc<Webview>, key: &str) -> Result<(), String> {
        let pending_permissions: Vec<PendingPermission> = {
            let mut registry = self.lock_permissions();
            let ids: Vec<u64> = registry
                .pending
                .iter()
                .filter(|(_, entry)| entry.key == key)
                .map(|(id, _)| *id)
                .collect();
            ids.into_iter()
                .filter_map(|id| registry.pending.remove(&id))
                .collect()
        };
        let (pending_downloads, active_downloads) = {
            let mut registry = self.lock_downloads();
            let pending_ids: Vec<u64> = registry
                .pending
                .iter()
                .filter(|(_, entry)| entry.key == key)
                .map(|(id, _)| *id)
                .collect();
            let pending: Vec<PendingDownload> = pending_ids
                .into_iter()
                .filter_map(|id| registry.pending.remove(&id))
                .collect();
            let active_ids: Vec<u64> = registry
                .active
                .iter()
                .filter(|(_, entry)| entry.key == key)
                .map(|(id, _)| *id)
                .collect();
            let mut active = Vec::with_capacity(active_ids.len());
            for id in active_ids {
                if let Some(entry) = registry.active.remove(&id) {
                    {
                        let mut runtime = entry
                            .runtime
                            .lock()
                            .unwrap_or_else(|poisoned| poisoned.into_inner());
                        runtime.cancel_requested = true;
                    }
                    active.push(entry);
                }
            }
            (pending, active)
        };
        if pending_permissions.is_empty()
            && pending_downloads.is_empty()
            && active_downloads.is_empty()
        {
            return Ok(());
        }
        run_on_ui_webview(
            webview,
            "cleanup_guest_pending",
            GUEST_CLEANUP_TIMEOUT,
            move || {
                let mut errors = Vec::new();
                for permission in pending_permissions {
                    let args = permission.args.into_inner();
                    if let Err(error) = deny_permission_args(&args) {
                        errors.push(format!("permission {}: {error}", permission.key));
                    }
                    let mut deferral = permission.deferral;
                    if let Err(error) = deferral.complete() {
                        errors.push(format!("permission deferral: {error}"));
                    }
                }
                for download in pending_downloads {
                    let args = download.args.into_inner();
                    if let Err(error) = cancel_download_args(&args) {
                        errors.push(format!("download {}: {error}", download.key));
                    }
                    let mut deferral = download.deferral;
                    if let Err(error) = deferral.complete() {
                        errors.push(format!("download deferral: {error}"));
                    }
                }
                for active in active_downloads {
                    if let Err(error) = unsafe { active.operation.get().Cancel() } {
                        errors.push(format!("download {} cancel failed: {error}", active.key));
                    }
                    let _ = unsafe {
                        active
                            .operation
                            .get()
                            .remove_BytesReceivedChanged(active.bytes_token)
                    };
                    let _ = unsafe {
                        active
                            .operation
                            .get()
                            .remove_StateChanged(active.state_token)
                    };
                }
                if errors.is_empty() {
                    Ok(())
                } else {
                    Err(errors.join("; "))
                }
            },
        )
    }
}

impl Drop for TauriEngine {
    fn drop(&mut self) {
        // Best-effort teardown: draining the pending tables drops every `DeferralGuard`, whose
        // Drop applies the fail-closed cancel/deny fallback and completes the deferral once.
        let pending_permissions: Vec<PendingPermission> = self
            .permissions
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .pending
            .drain()
            .map(|(_, entry)| entry)
            .collect();
        let (pending_downloads, active_downloads): (Vec<PendingDownload>, Vec<ActiveDownload>) = {
            let mut registry = self
                .downloads
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            (
                registry.pending.drain().map(|(_, entry)| entry).collect(),
                registry.active.drain().map(|(_, entry)| entry).collect(),
            )
        };
        drop(pending_permissions);
        drop(pending_downloads);
        for active in active_downloads {
            let _ = unsafe { active.operation.get().Cancel() };
            let _ = unsafe {
                active
                    .operation
                    .get()
                    .remove_BytesReceivedChanged(active.bytes_token)
            };
            let _ = unsafe {
                active
                    .operation
                    .get()
                    .remove_StateChanged(active.state_token)
            };
        }
    }
}

impl Engine for TauriEngine {
    fn create_guest(&self, spec: GuestSpec) -> Result<(), String> {
        let initial_url = validate_web_url(&spec.initial_url)?;
        let about_blank = validate_web_url("about:blank")?;
        let window = self
            .app
            .get_window(&spec.window_label)
            .ok_or_else(|| format!("host window not found: {}", spec.window_label))?;
        std::fs::create_dir_all(&spec.data_directory)
            .map_err(|error| format!("create data directory failed: {error}"))?;
        let label = self.unique_webview_label(&spec.key);
        let bounds = spec.bounds.clamped();
        let key = spec.key.clone();
        let generation = {
            let mut state = self.lock_state();
            state.next_generation = state.next_generation.wrapping_add(1);
            let generation = state.next_generation;
            state.creating.insert(key.clone(), generation);
            generation
        };
        let outcome = (|| -> Result<(), String> {
            // Always bootstrap the child webview with about:blank: the initial URL must not start
            // loading before the fail-closed NavigationStarting/FrameNavigationStarting handlers
            // and safe settings are installed.
            let mut builder =
                tauri::WebviewBuilder::new(label.clone(), WebviewUrl::External(about_blank))
                    .data_directory(spec.data_directory.clone());
            if self.allow_insecure_certificates {
                // Explicit opt-in only (`embeddedBrowserAllowInsecureCertificates`): WebView2
                // accepts invalid TLS certificates for this guest. Default false keeps normal
                // certificate validation.
                builder = builder.additional_browser_args("--ignore-certificate-errors");
            }
            let webview = Arc::new(
                window
                    .add_child(
                        builder,
                        LogicalPosition::new(bounds.x, bounds.y),
                        LogicalSize::new(bounds.width, bounds.height),
                    )
                    .map_err(|error| format!("add_child({label}) failed: {error}"))?,
            );

            if !spec.visible {
                if let Err(error) = webview.hide() {
                    let _ = webview.close();
                    return Err(format!("hide({label}) failed: {error}"));
                }
            }
            if (spec.zoom - 1.0).abs() > f64::EPSILON {
                if let Err(error) = webview.set_zoom(spec.zoom) {
                    let _ = webview.close();
                    return Err(format!("set_zoom({label}) failed: {error}"));
                }
            }

            let (tx, rx) = mpsc::channel::<Result<(), String>>();
            let events = GuestEvents {
                queue: Arc::clone(&self.events),
                generation,
            };
            let downloads = Arc::clone(&self.downloads);
            let permissions = Arc::clone(&self.permissions);
            let webview_for_handlers = Arc::clone(&webview);
            let state_for_handlers = Arc::clone(&self.state);
            let key_for_install = key.clone();
            let policy = spec.url_policy.clone();
            if let Err(error) = webview.with_webview(move |platform_webview| {
                let result = install_handlers(
                    platform_webview.controller(),
                    &key_for_install,
                    events,
                    downloads,
                    permissions,
                    webview_for_handlers,
                    state_for_handlers,
                    policy,
                );
                let _ = tx.send(result);
            }) {
                let _ = webview.close();
                return Err(format!(
                    "with_webview(install handlers {label}) failed: {error}"
                ));
            }
            let installed = match rx.recv_timeout(INSTALL_TIMEOUT) {
                Ok(result) => result,
                Err(_) => Err(format!(
                    "installing WebView2 handlers timed out after {} ms",
                    INSTALL_TIMEOUT.as_millis()
                )),
            };
            if let Err(error) = installed {
                let _ = webview.close();
                return Err(error);
            }
            // Re-apply site-permission decisions made while no guest was alive before any initial
            // navigation can hit WebView2's own cached permission state.
            if let Err(error) = self.apply_profile_permissions_to_webview(&webview) {
                let _ = webview.close();
                return Err(error);
            }
            if initial_url.as_str() != "about:blank" {
                if !main_frame_navigation_allowed(
                    &spec.url_policy,
                    initial_url.as_str(),
                    now_unix_secs(),
                ) {
                    let _ = webview.close();
                    return Err("initial URL refused by browser URL policy".to_owned());
                }
                if let Err(error) = webview.navigate(initial_url) {
                    let _ = webview.close();
                    return Err(format!("navigate initial URL ({label}) failed: {error}"));
                }
            }

            let mut state = self.lock_state();
            state.loading.remove(&key);
            state.guests.insert(
                key.clone(),
                GuestHandle {
                    webview,
                    visible: spec.visible,
                    generation,
                    label: label.clone(),
                    data_directory: spec.data_directory.clone(),
                    preview: None,
                },
            );
            state.creating.remove(&key);
            Ok(())
        })();
        if outcome.is_err() {
            let mut state = self.lock_state();
            if state.creating.get(&key) == Some(&generation) {
                state.creating.remove(&key);
            }
        }
        outcome
    }

    fn destroy_guest(&self, key: &str) -> Result<bool, String> {
        // Close first and only remove the bookkeeping entry once the close succeeded so a failed
        // close keeps the handle retryable.
        let (webview, generation, label) = {
            let state = self.lock_state();
            match state.guests.get(key) {
                Some(handle) => (
                    Arc::clone(&handle.webview),
                    handle.generation,
                    handle.label.clone(),
                ),
                None => return Ok(false),
            }
        };
        // Cancel/deny every deferral and active download owned by this guest before closing so
        // WebView2 is never left holding an incomplete deferral.
        if let Err(error) = self.cleanup_guest_pending(&webview, key) {
            push_interception_failure(&self.events, key, "destroy_guest", error, false);
        }
        webview
            .close()
            .map_err(|error| format!("close({label}) failed: {error}"))?;
        let mut state = self.lock_state();
        if state.guests.get(key).map(|handle| handle.generation) == Some(generation) {
            state.guests.remove(key);
            state.loading.remove(key);
        }
        Ok(true)
    }

    fn navigate(&self, key: &str, url: &str) -> Result<(), String> {
        let (webview, _) = self.guest(key)?;
        let parsed = validate_web_url(url)?;
        webview
            .navigate(parsed)
            .map_err(|error| format!("navigate({key}) failed: {error}"))
    }

    fn go_back(&self, key: &str) -> Result<(), String> {
        let context = key.to_owned();
        self.with_core(key, "go_back", move |core| {
            unsafe { core.GoBack() }.map_err(|error| format!("go_back({context}) failed: {error}"))
        })
    }

    fn go_forward(&self, key: &str) -> Result<(), String> {
        let context = key.to_owned();
        self.with_core(key, "go_forward", move |core| {
            unsafe { core.GoForward() }
                .map_err(|error| format!("go_forward({context}) failed: {error}"))
        })
    }

    fn reload(&self, key: &str) -> Result<(), String> {
        let context = key.to_owned();
        self.with_core(key, "reload", move |core| {
            unsafe { core.Reload() }.map_err(|error| format!("reload({context}) failed: {error}"))
        })
    }

    fn stop(&self, key: &str) -> Result<(), String> {
        let context = key.to_owned();
        self.with_core(key, "stop", move |core| {
            unsafe { core.Stop() }.map_err(|error| format!("stop({context}) failed: {error}"))
        })
    }

    fn view_state(&self, key: &str) -> Result<EngineViewState, String> {
        // WebView2 exposes no `IsLoading` property; the engine tracks the documented
        // NavigationStarting/NavigationCompleted lifecycle instead of fabricating a value.
        let loading = self.lock_state().loading.contains(key);
        let context = key.to_owned();
        self.with_core(key, "view_state", move |core| {
            let mut source = PWSTR::null();
            let source_result = unsafe { core.Source(&mut source) };
            let url = take_pwstr(source);
            source_result
                .map_err(|error| format!("view_state({context}) read Source failed: {error}"))?;
            let mut title = PWSTR::null();
            let title_result = unsafe { core.DocumentTitle(&mut title) };
            let title = take_pwstr(title);
            title_result.map_err(|error| {
                format!("view_state({context}) read DocumentTitle failed: {error}")
            })?;
            let mut can_go_back = BOOL::default();
            unsafe { core.CanGoBack(&mut can_go_back) }
                .map_err(|error| format!("view_state({context}) read CanGoBack failed: {error}"))?;
            let mut can_go_forward = BOOL::default();
            unsafe { core.CanGoForward(&mut can_go_forward) }.map_err(|error| {
                format!("view_state({context}) read CanGoForward failed: {error}")
            })?;
            Ok(EngineViewState {
                url: (!url.is_empty()).then_some(url),
                title: (!title.is_empty()).then_some(title),
                can_go_back: can_go_back.as_bool(),
                can_go_forward: can_go_forward.as_bool(),
                loading,
            })
        })
    }

    fn set_bounds(&self, key: &str, bounds: Bounds) -> Result<(), String> {
        let (webview, _) = self.guest(key)?;
        let bounds = bounds.clamped();
        webview
            .set_bounds(Rect {
                position: Position::Logical(LogicalPosition::new(bounds.x, bounds.y)),
                size: Size::Logical(LogicalSize::new(bounds.width, bounds.height)),
            })
            .map_err(|error| format!("set_bounds({key}) failed: {error}"))
    }

    fn set_visible(&self, key: &str, visible: bool) -> Result<(), String> {
        let (webview, _) = self.guest(key)?;
        let result = if visible {
            webview.show()
        } else {
            webview.hide()
        };
        result.map_err(|error| format!("set_visible({key}, {visible}) failed: {error}"))?;
        if let Some(handle) = self.lock_state().guests.get_mut(key) {
            handle.visible = visible;
        }
        Ok(())
    }

    fn set_zoom(&self, key: &str, zoom: f64) -> Result<(), String> {
        let (webview, _) = self.guest(key)?;
        webview
            .set_zoom(zoom)
            .map_err(|error| format!("set_zoom({key}, {zoom}) failed: {error}"))
    }

    fn focus(&self, key: &str) -> Result<(), String> {
        let (webview, _) = self.guest(key)?;
        with_controller(&webview, "focus", CONTROL_TIMEOUT, |controller| unsafe {
            controller
                .MoveFocus(COREWEBVIEW2_MOVE_FOCUS_REASON_PROGRAMMATIC)
                .map_err(|error| format!("MoveFocus failed: {error}"))
        })
    }

    fn cdp_call(
        &self,
        key: &str,
        method: &str,
        params: &str,
        timeout: Duration,
    ) -> Result<String, EngineCallError> {
        let (webview, generation) = match self.guest(key) {
            Ok(guest) => guest,
            Err(_) => return Err(EngineCallError::not_found(format!("guest {key}"))),
        };
        self.cdp_call_on(&webview, generation, method, params, timeout)
    }

    fn capture_png(
        &self,
        key: &str,
        clip: Option<CaptureClip>,
        timeout: Duration,
    ) -> Result<Vec<u8>, EngineCallError> {
        let (webview, generation) = match self.guest(key) {
            Ok(guest) => guest,
            Err(_) => return Err(EngineCallError::not_found(format!("guest {key}"))),
        };
        let params = screenshot_cdp_params(clip);
        let cdp_error = match self.cdp_call_on(
            &webview,
            generation,
            "Page.captureScreenshot",
            &params,
            timeout,
        ) {
            Ok(raw) => match decode_screenshot_response(&raw) {
                Ok(bytes) if !bytes.is_empty() => return Ok(bytes),
                Ok(_) => "Page.captureScreenshot returned empty data".to_owned(),
                Err(error) => error,
            },
            Err(EngineCallError::Timeout(message)) => {
                return Err(EngineCallError::timeout(message))
            }
            Err(EngineCallError::NotFound(message)) => {
                return Err(EngineCallError::not_found(message))
            }
            Err(EngineCallError::Failed(message)) => message,
        };
        if clip.is_some() {
            // CapturePreview cannot crop, so a clipped capture has no fallback path.
            return Err(EngineCallError::failed(
                "capture_png",
                format!("CDP screenshot with clip failed: {cdp_error}"),
            ));
        }
        let window = webview.window();
        let visibility = preview_fallback_visibility(
            window.is_visible().map_err(|error| error.to_string()),
            window.is_minimized().map_err(|error| error.to_string()),
        );
        if let Err(reason) = visibility {
            return Err(EngineCallError::failed(
                "capture_png",
                format!("CDP failed ({cdp_error}); CapturePreview fallback refused: {reason}"),
            ));
        }
        match capture_preview_png(&webview, timeout) {
            Ok(bytes) => Ok(bytes),
            Err(PreviewError::Timeout) => Err(EngineCallError::timeout("capture_preview")),
            Err(PreviewError::Failed(message)) => Err(EngineCallError::failed(
                "capture_png",
                format!("CDP failed ({cdp_error}); CapturePreview failed ({message})"),
            )),
        }
    }

    fn drain_events(&self) -> Vec<EngineEvent> {
        drain_queue(&self.events)
    }

    fn has_guest(&self, key: &str) -> bool {
        self.lock_state().guests.contains_key(key)
    }

    fn resolve_download(
        &self,
        key: &str,
        download_id: u64,
        resolve: DownloadResolve,
    ) -> Result<(), String> {
        let allow_to_path = matches!(&resolve, DownloadResolve::AllowToPath(_));
        let pending = {
            let mut registry = self.lock_downloads();
            match registry.pending.get(&download_id) {
                Some(entry) if entry.key != key => {
                    return Err(format!(
                        "download {download_id} does not belong to guest {key}"
                    ))
                }
                Some(_) => registry.pending.remove(&download_id),
                None => None,
            }
        };
        if let Some(pending) = pending {
            let result = resolve_pending_download(
                pending,
                download_id,
                resolve,
                &self.downloads,
                &self.events,
            );
            return report_download_resolve_result(&self.events, key, result);
        }
        let active = {
            let registry = self.lock_downloads();
            match registry.active.get(&download_id) {
                Some(entry) if entry.key != key => {
                    return Err(format!(
                        "download {download_id} does not belong to guest {key}"
                    ))
                }
                Some(entry) => match resolve {
                    DownloadResolve::Cancel => {
                        Some((Arc::clone(&entry.webview), Arc::clone(&entry.runtime)))
                    }
                    DownloadResolve::AllowToPath(_) => {
                        return Err(format!("download {download_id} has already started"))
                    }
                },
                None => None,
            }
        };
        let Some((webview, runtime)) = active else {
            // Unknown id: Cancel is an idempotent success (already completed/canceled), but
            // AllowToPath must fail so the platform layer can roll back its pending record/path
            // reservation instead of reporting a started download that never existed.
            if allow_to_path {
                return Err(format!("download {download_id} not found"));
            }
            return Ok(());
        };
        {
            let mut state = runtime
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if state.terminal_emitted {
                return Ok(());
            }
            state.cancel_requested = true;
        }
        let downloads = Arc::clone(&self.downloads);
        let key_for_cancel = key.to_owned();
        let result = run_on_ui_webview(&webview, "cancel_download", CONTROL_TIMEOUT, move || {
            // Clone the apartment-bound operation on the UI thread only.
            let operation = {
                let registry = downloads
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                match registry.active.get(&download_id) {
                    Some(entry) if entry.key == key_for_cancel => {
                        Some(entry.operation.get().clone())
                    }
                    _ => None,
                }
            };
            match operation {
                Some(operation) => unsafe { operation.Cancel() }
                    .map_err(|error| format!("DownloadOperation.Cancel failed: {error}")),
                None => Ok(()),
            }
        });
        if let Err(error) = &result {
            {
                let mut state = runtime
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                state.cancel_requested = false;
            }
            push_interception_failure(
                &self.events,
                key,
                "DownloadOperation",
                format!("cancel active download failed: {error}"),
                true,
            );
        }
        result
    }

    fn resolve_permission(&self, key: &str, request_id: u64, allow: bool) -> Result<(), String> {
        let pending = {
            let mut registry = self.lock_permissions();
            match registry.pending.get(&request_id) {
                Some(entry) if entry.key != key => {
                    return Err(format!(
                        "permission request {request_id} does not belong to guest {key}"
                    ))
                }
                Some(_) => registry.pending.remove(&request_id),
                None => None,
            }
        };
        let Some(pending) = pending else {
            // Unknown id (already resolved / denied synchronously): idempotent success.
            return Ok(());
        };
        let result = resolve_pending_permission(pending, allow);
        if let Err(error) = &result {
            push_interception_failure(
                &self.events,
                key,
                "PermissionRequested",
                format!("resolve permission failed: {error}"),
                true,
            );
        }
        result
    }

    fn guest_generation(&self, key: &str) -> Option<u64> {
        let state = self.lock_state();
        state
            .guests
            .get(key)
            .map(|handle| handle.generation)
            .or_else(|| state.creating.get(key).copied())
    }

    fn set_profile_permission_state(
        &self,
        origin: &str,
        permission: &str,
        state: ProfilePermissionState,
    ) -> Result<(), String> {
        let kinds = profile_permission_kinds(permission);
        if kinds.is_empty() {
            return Ok(());
        }
        let guests: Vec<Arc<Webview>> = {
            let state = self.lock_state();
            state
                .guests
                .values()
                .map(|handle| Arc::clone(&handle.webview))
                .collect()
        };
        if guests.is_empty() {
            // No live guest: record the decision so the next created guest applies it before its
            // first navigation. Nothing is silently dropped.
            let mut overrides = self
                .profile_permissions
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let key = (origin.to_owned(), permission.to_owned());
            if state == ProfilePermissionState::Default {
                overrides.remove(&key);
            } else {
                overrides.insert(key, state);
            }
            return Ok(());
        }
        for webview in &guests {
            for kind in &kinds {
                apply_profile_permission_state(webview, origin, *kind, state)?;
            }
        }
        let mut overrides = self
            .profile_permissions
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let key = (origin.to_owned(), permission.to_owned());
        if state == ProfilePermissionState::Default {
            overrides.remove(&key);
        } else {
            overrides.insert(key, state);
        }
        Ok(())
    }

    fn profile_permission_settings(&self) -> Result<Vec<ProfilePermissionRecord>, String> {
        let webview = {
            let state = self.lock_state();
            state
                .guests
                .values()
                .next()
                .map(|handle| Arc::clone(&handle.webview))
                .ok_or_else(|| "no active guest profile".to_owned())?
        };
        read_profile_permission_settings(&webview)
    }

    fn navigate_preview(
        &self,
        key: &str,
        file_url: &str,
        source_path: &std::path::Path,
        expires_at: u64,
    ) -> Result<(), String> {
        if expires_at <= now_unix_secs() {
            return Err("preview grant expired".to_owned());
        }
        let parsed_url = validate_preview_file_url(file_url, source_path)?;
        let (webview, previous) = {
            let mut state = self.lock_state();
            let handle = state
                .guests
                .get_mut(key)
                .ok_or_else(|| format!("guest not found: {key}"))?;
            let previous = handle.preview.take();
            handle.preview = Some(PreviewGrantState {
                source_path: std::fs::canonicalize(source_path)
                    .map_err(|error| format!("preview source unavailable: {error}"))?,
                expires_at,
            });
            (Arc::clone(&handle.webview), previous)
        };
        if let Err(error) = webview.navigate(parsed_url) {
            if let Ok(mut state) = self.state.lock() {
                if let Some(handle) = state.guests.get_mut(key) {
                    handle.preview = previous;
                }
            }
            return Err(format!("navigate_preview({key}) failed: {error}"));
        }
        Ok(())
    }

    fn clear_browsing_data(&self, kind: DataClearKind) -> Result<(), String> {
        let (guests, active_dirs) = {
            let state = self.lock_state();
            let mut guests = Vec::new();
            let mut active_dirs = Vec::new();
            for (key, handle) in &state.guests {
                guests.push((key.clone(), Arc::clone(&handle.webview)));
                active_dirs.push(handle.data_directory.clone());
            }
            (guests, active_dirs)
        };
        let explicit_root = self
            .managed_root
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone();
        let default_root = self
            .app
            .path()
            .app_data_dir()
            .ok()
            .map(|dir| dir.join("browser"));
        let roots = resolve_data_roots(explicit_root, &active_dirs, default_root)?;

        let mut errors = Vec::new();
        for (key, webview) in guests {
            if let Err(error) = clear_profile_on(&webview, kind) {
                errors.push(format!("guest {key}: {error}"));
            }
        }
        for root in roots {
            if let Err(error) = clear_context_data(&root, kind, &active_dirs) {
                errors.push(format!("data root {}: {error}", root.display()));
            }
        }
        if errors.is_empty() {
            Ok(())
        } else {
            Err(errors.join("; "))
        }
    }
}

enum PreviewError {
    Timeout,
    Failed(String),
}

fn now_unix_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs())
        .unwrap_or(0)
}

fn wide(value: &str) -> Vec<u16> {
    value.encode_utf16().chain(std::iter::once(0)).collect()
}

fn take_pwstr(ptr: PWSTR) -> String {
    if ptr.is_null() {
        return String::new();
    }
    let text = unsafe { ptr.to_string() }.unwrap_or_default();
    unsafe {
        CoTaskMemFree(Some(ptr.0 as _));
    }
    text
}

/// Reads a COM out-parameter string. The `PWSTR` is released with [`take_pwstr`] on both the
/// `Ok` and `Err` paths so a partially written allocation never leaks; read failures are returned
/// to the caller for non-fatal reporting.
fn read_pwstr_checked<E, F>(read: F) -> Result<String, String>
where
    E: std::fmt::Display,
    F: FnOnce(*mut PWSTR) -> Result<(), E>,
{
    let mut ptr = PWSTR::null();
    let result = read(&mut ptr);
    let value = take_pwstr(ptr);
    result.map(|_| value).map_err(|error| error.to_string())
}

fn read_pwstr_or_report<S: EventSink + ?Sized, E, F>(
    events: &S,
    key: &str,
    handler: &'static str,
    what: &str,
    read: F,
) -> String
where
    E: std::fmt::Display,
    F: FnOnce(*mut PWSTR) -> Result<(), E>,
{
    match read_pwstr_checked(read) {
        Ok(value) => value,
        Err(error) => {
            push_interception_failure(
                events,
                key,
                handler,
                format!("read {what} failed: {error}"),
                false,
            );
            String::new()
        }
    }
}

fn validate_web_url(input: &str) -> Result<Url, String> {
    let trimmed = input.trim();
    if trimmed.is_empty()
        || trimmed
            .chars()
            .any(|ch| ch.is_control() || ch.is_whitespace())
    {
        return Err("invalid URL: empty or contains whitespace/control characters".to_owned());
    }
    let url = Url::parse(trimmed).map_err(|error| format!("invalid URL: {error}"))?;
    if url.as_str() == "about:blank" {
        return Ok(url);
    }
    match url.scheme() {
        "http" | "https" => {
            if !url.username().is_empty() || url.password().is_some() {
                return Err("refused URL with embedded credentials".to_owned());
            }
            if url.host_str().is_none_or(str::is_empty) {
                return Err("refused URL without a host".to_owned());
            }
            Ok(url)
        }
        scheme => Err(format!(
            "refused URL scheme `{scheme}`: only http, https and about:blank are allowed"
        )),
    }
}

/// Refuses the `CapturePreview` fallback unless the host window is confirmed visible and not
/// minimized: on hidden/minimized windows WebView2 can silently return an all-dark PNG.
fn preview_fallback_visibility(
    visible: Result<bool, String>,
    minimized: Result<bool, String>,
) -> Result<(), String> {
    match visible {
        Ok(true) => {}
        Ok(false) => return Err("host window is hidden".to_owned()),
        Err(error) => return Err(format!("cannot determine host window visibility: {error}")),
    }
    match minimized {
        Ok(false) => Ok(()),
        Ok(true) => Err("host window is minimized".to_owned()),
        Err(error) => Err(format!(
            "cannot determine host window minimized state: {error}"
        )),
    }
}

fn screenshot_cdp_params(clip: Option<CaptureClip>) -> String {
    match clip {
        Some(clip) => json!({
            "format": "png",
            "clip": {
                "x": clip.x,
                "y": clip.y,
                "width": clip.width,
                "height": clip.height,
                "scale": clip.scale,
            },
            "captureBeyondViewport": clip.capture_beyond_viewport,
            "fromSurface": true,
        })
        .to_string(),
        None => r#"{"format":"png"}"#.to_owned(),
    }
}

fn decode_screenshot_response(raw: &str) -> Result<Vec<u8>, String> {
    let value: Value = serde_json::from_str(raw)
        .map_err(|error| format!("Page.captureScreenshot returned invalid JSON: {error}"))?;
    if let Some(error) = value.get("error") {
        return Err(format!("Page.captureScreenshot CDP error: {error}"));
    }
    let data = value
        .pointer("/result/data")
        .or_else(|| value.pointer("/data"))
        .and_then(Value::as_str)
        .ok_or_else(|| "Page.captureScreenshot response has no data field".to_owned())?;
    base64::engine::general_purpose::STANDARD
        .decode(data)
        .map_err(|error| format!("Page.captureScreenshot base64 decode failed: {error}"))
}

fn with_controller<T, F>(
    webview: &Webview,
    what: &str,
    timeout: Duration,
    f: F,
) -> Result<T, String>
where
    T: Send + 'static,
    F: FnOnce(ICoreWebView2Controller) -> Result<T, String> + Send + 'static,
{
    let (tx, rx) = mpsc::channel::<Result<T, String>>();
    webview
        .with_webview(move |platform_webview| {
            let _ = tx.send(f(platform_webview.controller()));
        })
        .map_err(|error| format!("with_webview({what}) failed: {error}"))?;
    match rx.recv_timeout(timeout) {
        Ok(result) => result,
        Err(RecvTimeoutError::Timeout) => {
            Err(format!("{what} timed out after {} ms", timeout.as_millis()))
        }
        Err(RecvTimeoutError::Disconnected) => {
            Err(format!("{what} completion channel disconnected"))
        }
    }
}

unsafe fn read_com_stream(stream: &IStream) -> Result<Vec<u8>, String> {
    unsafe {
        stream
            .Seek(0, STREAM_SEEK_SET, None)
            .map_err(|error| format!("IStream::Seek failed: {error}"))?;
    }
    let mut bytes = Vec::new();
    let mut buffer = vec![0u8; 64 * 1024];
    loop {
        let mut read = 0u32;
        let hr = unsafe {
            stream.Read(
                buffer.as_mut_ptr().cast(),
                buffer.len() as u32,
                Some(&mut read),
            )
        };
        if hr.is_err() {
            return Err(format!(
                "IStream::Read failed: {}",
                windows_core::Error::from(hr)
            ));
        }
        if read == 0 {
            break;
        }
        bytes.extend_from_slice(&buffer[..read as usize]);
    }
    Ok(bytes)
}

fn capture_preview_png(webview: &Webview, timeout: Duration) -> Result<Vec<u8>, PreviewError> {
    let (tx, rx) = mpsc::channel::<Result<Vec<u8>, String>>();
    let tx_invoke = tx.clone();
    webview
        .with_webview(move |platform_webview| {
            let controller = platform_webview.controller();
            let core = match unsafe { controller.CoreWebView2() } {
                Ok(core) => core,
                Err(error) => {
                    let _ = tx.send(Err(format!("CoreWebView2() failed: {error}")));
                    return;
                }
            };
            let stream = match unsafe { CreateStreamOnHGlobal(HGLOBAL(std::ptr::null_mut()), true) }
            {
                Ok(stream) => stream,
                Err(error) => {
                    let _ = tx.send(Err(format!("CreateStreamOnHGlobal failed: {error}")));
                    return;
                }
            };
            let stream_for_handler = stream.clone();
            let handler = CapturePreviewCompletedHandler::create(Box::new(
                move |result: windows_core::Result<()>| {
                    let outcome = match result {
                        Ok(()) => unsafe { read_com_stream(&stream_for_handler) },
                        Err(error) => Err(format!(
                            "CapturePreview completed with HRESULT error: {error}"
                        )),
                    };
                    let _ = tx.send(outcome);
                    Ok(())
                },
            ));
            let result = unsafe {
                core.CapturePreview(
                    COREWEBVIEW2_CAPTURE_PREVIEW_IMAGE_FORMAT_PNG,
                    &stream,
                    &handler,
                )
            };
            if let Err(error) = result {
                let _ = tx_invoke.send(Err(format!("CapturePreview invocation failed: {error}")));
            }
        })
        .map_err(|error| PreviewError::Failed(format!("with_webview failed: {error}")))?;
    match rx.recv_timeout(timeout) {
        Ok(Ok(bytes)) => Ok(bytes),
        Ok(Err(error)) => Err(PreviewError::Failed(error)),
        Err(RecvTimeoutError::Timeout) => Err(PreviewError::Timeout),
        Err(RecvTimeoutError::Disconnected) => Err(PreviewError::Failed(
            "completion channel disconnected".to_owned(),
        )),
    }
}

/// Abstraction over the WebView2 settings COM setters so fail-closed enforcement can be unit
/// tested without a live WebView2 runtime.
trait SafeSettingsApplier {
    fn set_default_context_menus_enabled(&self, enabled: bool) -> Result<(), String>;
    fn set_devtools_enabled(&self, enabled: bool) -> Result<(), String>;
    fn set_default_script_dialogs_enabled(&self, enabled: bool) -> Result<(), String>;
    fn set_status_bar_enabled(&self, enabled: bool) -> Result<(), String>;
    fn set_zoom_control_enabled(&self, enabled: bool) -> Result<(), String>;
    fn set_host_objects_allowed(&self, allowed: bool) -> Result<(), String>;
    fn set_browser_accelerator_keys_enabled(&self, enabled: bool) -> Result<(), String>;
    fn set_password_autosave_enabled(&self, enabled: bool) -> Result<(), String>;
    fn set_general_autofill_enabled(&self, enabled: bool) -> Result<(), String>;
}

fn apply_safe_settings<S: SafeSettingsApplier>(applier: &S) -> Result<(), String> {
    apply_safe_settings_with_devtools(applier, cfg!(debug_assertions))
}

fn apply_safe_settings_with_devtools<S: SafeSettingsApplier>(
    applier: &S,
    devtools_enabled: bool,
) -> Result<(), String> {
    macro_rules! enforce {
        ($name:literal, $call:expr) => {
            $call.map_err(|error| {
                format!("failed to enforce safe WebView2 setting {}: {error}", $name)
            })?
        };
    }
    enforce!(
        "AreDefaultContextMenusEnabled",
        applier.set_default_context_menus_enabled(false)
    );
    enforce!(
        "AreDevToolsEnabled",
        applier.set_devtools_enabled(devtools_enabled)
    );
    enforce!(
        "AreDefaultScriptDialogsEnabled",
        applier.set_default_script_dialogs_enabled(false)
    );
    enforce!("IsStatusBarEnabled", applier.set_status_bar_enabled(false));
    enforce!(
        "IsZoomControlEnabled",
        applier.set_zoom_control_enabled(false)
    );
    enforce!(
        "AreHostObjectsAllowed",
        applier.set_host_objects_allowed(false)
    );
    enforce!(
        "AreBrowserAcceleratorKeysEnabled",
        applier.set_browser_accelerator_keys_enabled(false)
    );
    enforce!(
        "IsPasswordAutosaveEnabled",
        applier.set_password_autosave_enabled(false)
    );
    enforce!(
        "IsGeneralAutofillEnabled",
        applier.set_general_autofill_enabled(false)
    );
    Ok(())
}

/// Injectable loader for the settings interfaces so `Settings()` / `Settings3` / `Settings4`
/// acquisition/cast failures can be unit tested without a live WebView2 runtime.
trait SafeSettingsLoader {
    type Applier: SafeSettingsApplier;
    fn load(&self) -> Result<Self::Applier, String>;
}

fn enforce_safe_settings<L: SafeSettingsLoader>(loader: &L) -> Result<(), String> {
    let applier = loader.load()?;
    apply_safe_settings(&applier)
}

struct ComSafeSettingsLoader<'a> {
    core: &'a ICoreWebView2,
}

impl SafeSettingsLoader for ComSafeSettingsLoader<'_> {
    type Applier = ComSafeSettings;

    fn load(&self) -> Result<Self::Applier, String> {
        let settings = unsafe { self.core.Settings() }
            .map_err(|error| format!("CoreWebView2.Settings() failed: {error}"))?;
        let settings3 = settings
            .cast::<ICoreWebView2Settings3>()
            .map_err(|error| format!("QueryInterface(ICoreWebView2Settings3) failed: {error}"))?;
        let settings4 = settings
            .cast::<ICoreWebView2Settings4>()
            .map_err(|error| format!("QueryInterface(ICoreWebView2Settings4) failed: {error}"))?;
        Ok(ComSafeSettings {
            settings,
            settings3,
            settings4,
        })
    }
}

struct ComSafeSettings {
    settings: ICoreWebView2Settings,
    settings3: ICoreWebView2Settings3,
    settings4: ICoreWebView2Settings4,
}

impl SafeSettingsApplier for ComSafeSettings {
    fn set_default_context_menus_enabled(&self, enabled: bool) -> Result<(), String> {
        unsafe { self.settings.SetAreDefaultContextMenusEnabled(enabled) }
            .map_err(|error| error.to_string())
    }
    fn set_devtools_enabled(&self, enabled: bool) -> Result<(), String> {
        unsafe { self.settings.SetAreDevToolsEnabled(enabled) }.map_err(|error| error.to_string())
    }
    fn set_default_script_dialogs_enabled(&self, enabled: bool) -> Result<(), String> {
        unsafe { self.settings.SetAreDefaultScriptDialogsEnabled(enabled) }
            .map_err(|error| error.to_string())
    }
    fn set_status_bar_enabled(&self, enabled: bool) -> Result<(), String> {
        unsafe { self.settings.SetIsStatusBarEnabled(enabled) }.map_err(|error| error.to_string())
    }
    fn set_zoom_control_enabled(&self, enabled: bool) -> Result<(), String> {
        unsafe { self.settings.SetIsZoomControlEnabled(enabled) }.map_err(|error| error.to_string())
    }
    fn set_host_objects_allowed(&self, allowed: bool) -> Result<(), String> {
        unsafe { self.settings.SetAreHostObjectsAllowed(allowed) }
            .map_err(|error| error.to_string())
    }
    fn set_browser_accelerator_keys_enabled(&self, enabled: bool) -> Result<(), String> {
        unsafe { self.settings3.SetAreBrowserAcceleratorKeysEnabled(enabled) }
            .map_err(|error| error.to_string())
    }
    fn set_password_autosave_enabled(&self, enabled: bool) -> Result<(), String> {
        unsafe { self.settings4.SetIsPasswordAutosaveEnabled(enabled) }
            .map_err(|error| error.to_string())
    }
    fn set_general_autofill_enabled(&self, enabled: bool) -> Result<(), String> {
        unsafe { self.settings4.SetIsGeneralAutofillEnabled(enabled) }
            .map_err(|error| error.to_string())
    }
}

fn push_interception_failure<S: EventSink + ?Sized>(
    events: &S,
    key: &str,
    handler: &'static str,
    message: String,
    fatal: bool,
) {
    push_event(
        events,
        EngineEvent::InterceptionFailed {
            key: key.to_owned(),
            handler,
            message,
            fatal,
        },
    );
}

fn append_failure(slot: &mut Option<String>, message: String) {
    match slot {
        Some(existing) => {
            existing.push_str("; ");
            existing.push_str(&message);
        }
        None => *slot = Some(message),
    }
}

fn combine_results(
    primary: Result<(), String>,
    secondary: Result<(), String>,
) -> Result<(), String> {
    match (primary, secondary) {
        (Ok(()), Ok(())) => Ok(()),
        (Err(a), Ok(())) => Err(a),
        (Ok(()), Err(b)) => Err(b),
        (Err(a), Err(b)) => Err(format!("{a}; {b}")),
    }
}

fn monotonic_ms() -> u64 {
    static ORIGIN: std::sync::OnceLock<Instant> = std::sync::OnceLock::new();
    let origin = ORIGIN.get_or_init(Instant::now);
    origin.elapsed().as_millis().min(u128::from(u64::MAX)) as u64
}

/// Runs `f` on the UI thread through `Webview::with_webview` and waits (bounded) for its result.
/// The caller must not invoke this from the UI thread.
fn run_on_ui_webview<T, F>(
    webview: &Webview,
    what: &str,
    timeout: Duration,
    f: F,
) -> Result<T, String>
where
    T: Send + 'static,
    F: FnOnce() -> Result<T, String> + Send + 'static,
{
    let (tx, rx) = mpsc::channel::<Result<T, String>>();
    webview
        .with_webview(move |_platform| {
            let _ = tx.send(f());
        })
        .map_err(|error| format!("with_webview({what}) failed: {error}"))?;
    match rx.recv_timeout(timeout) {
        Ok(result) => result,
        Err(RecvTimeoutError::Timeout) => {
            Err(format!("{what} timed out after {} ms", timeout.as_millis()))
        }
        Err(RecvTimeoutError::Disconnected) => {
            Err(format!("{what} completion channel disconnected"))
        }
    }
}

/// Injectable abstraction over the permission deny setters so failure classification is unit
/// testable without a live WebView2 runtime.
trait PermissionDenyOps {
    fn set_state_deny(&self) -> Result<(), String>;
    fn set_handled_true(&self) -> Result<(), String>;
}

fn deny_permission_with<O: PermissionDenyOps>(ops: &O) -> Result<(), String> {
    let mut failure = None;
    if let Err(error) = ops.set_state_deny() {
        append_failure(&mut failure, error);
    }
    if let Err(error) = ops.set_handled_true() {
        append_failure(&mut failure, error);
    }
    match failure {
        Some(error) => Err(error),
        None => Ok(()),
    }
}

struct ComPermissionDenyOps<'a> {
    args: &'a ICoreWebView2PermissionRequestedEventArgs,
}

impl PermissionDenyOps for ComPermissionDenyOps<'_> {
    fn set_state_deny(&self) -> Result<(), String> {
        unsafe { self.args.SetState(COREWEBVIEW2_PERMISSION_STATE_DENY) }
            .map_err(|error| format!("SetState(DENY) failed: {error}"))
    }

    fn set_handled_true(&self) -> Result<(), String> {
        let args2 = self
            .args
            .cast::<ICoreWebView2PermissionRequestedEventArgs2>()
            .map_err(|error| {
                format!(
                    "QueryInterface(ICoreWebView2PermissionRequestedEventArgs2) failed: {error}"
                )
            })?;
        unsafe { args2.SetHandled(true) }
            .map_err(|error| format!("SetHandled(true) failed: {error}"))
    }
}

fn deny_permission_args(args: &ICoreWebView2PermissionRequestedEventArgs) -> Result<(), String> {
    deny_permission_with(&ComPermissionDenyOps { args })
}

/// Applies the fail-closed permission denial and reports any setter failure as fatal so the
/// platform layer destroys the guest instead of risking a default-allow prompt.
fn deny_permission_and_report<O: PermissionDenyOps, S: EventSink + ?Sized>(
    events: &S,
    key: &str,
    ops: &O,
) -> Result<(), String> {
    let result = deny_permission_with(ops);
    if let Err(error) = &result {
        push_interception_failure(
            events,
            key,
            "PermissionRequested",
            format!("deny failed: {error}"),
            true,
        );
    }
    result
}

/// Injectable abstraction over the download cancel setters (see [`PermissionDenyOps`]).
trait DownloadCancelOps {
    fn set_cancel_true(&self) -> Result<(), String>;
    fn set_handled_true(&self) -> Result<(), String>;
}

fn cancel_download_with<O: DownloadCancelOps>(ops: &O) -> Result<(), String> {
    let mut failure = None;
    if let Err(error) = ops.set_cancel_true() {
        append_failure(&mut failure, error);
    }
    if let Err(error) = ops.set_handled_true() {
        append_failure(&mut failure, error);
    }
    match failure {
        Some(error) => Err(error),
        None => Ok(()),
    }
}

struct ComDownloadCancelOps<'a> {
    args: &'a ICoreWebView2DownloadStartingEventArgs,
}

impl DownloadCancelOps for ComDownloadCancelOps<'_> {
    fn set_cancel_true(&self) -> Result<(), String> {
        unsafe { self.args.SetCancel(true) }
            .map_err(|error| format!("SetCancel(true) failed: {error}"))
    }

    fn set_handled_true(&self) -> Result<(), String> {
        unsafe { self.args.SetHandled(true) }
            .map_err(|error| format!("SetHandled(true) failed: {error}"))
    }
}

fn cancel_download_args(args: &ICoreWebView2DownloadStartingEventArgs) -> Result<(), String> {
    cancel_download_with(&ComDownloadCancelOps { args })
}

/// Applies the fail-closed download cancellation and reports any setter failure as fatal so the
/// platform layer destroys the guest instead of risking a download continuing by default.
fn cancel_download_and_report<O: DownloadCancelOps, S: EventSink + ?Sized>(
    events: &S,
    key: &str,
    ops: &O,
) -> Result<(), String> {
    let result = cancel_download_with(ops);
    if let Err(error) = &result {
        push_interception_failure(
            events,
            key,
            "DownloadStarting",
            format!("cancel failed: {error}"),
            true,
        );
    }
    result
}

/// Completes a download deferral after the decision has been applied. Design §4.1 requires every
/// deferral to be completed exactly once; a failed `Complete()` leaves the WebView2 download
/// decision un-applied, so it is reported as fatal (`fatal = true`), matching the permission
/// resolution path and causing the platform layer to destroy the guest.
fn complete_deferral_and_report<D: DeferralHandle, S: EventSink + ?Sized>(
    events: &S,
    key: &str,
    deferral: &mut DeferralGuard<D>,
) -> Result<(), String> {
    match deferral.complete() {
        Ok(()) => Ok(()),
        Err(error) => {
            push_interception_failure(
                events,
                key,
                "DownloadStarting",
                format!("deferral Complete failed: {error}"),
                true,
            );
            Err(error)
        }
    }
}

/// Cancel path of `resolve_pending_download`: applies `SetCancel(true)` + `SetHandled(true)` and
/// then completes the deferral, reporting either failure as fatal.
fn cancel_pending_download_with<O: DownloadCancelOps, D: DeferralHandle, S: EventSink + ?Sized>(
    events: &S,
    key: &str,
    ops: &O,
    deferral: &mut DeferralGuard<D>,
) -> Result<(), String> {
    let cancel = cancel_download_and_report(events, key, ops);
    let complete = complete_deferral_and_report(events, key, deferral);
    combine_results(cancel, complete)
}

/// Mirrors `resolve_permission`: any failure while resolving a pending download — setter failure,
/// `Complete()` failure, or UI-thread dispatch failure/timeout — is reported as fatal so the
/// platform layer destroys the guest (fail-closed).
fn report_download_resolve_result<S: EventSink + ?Sized>(
    events: &S,
    key: &str,
    result: Result<(), String>,
) -> Result<(), String> {
    if let Err(error) = &result {
        push_interception_failure(
            events,
            key,
            "DownloadStarting",
            format!("resolve download failed: {error}"),
            true,
        );
    }
    result
}

fn resolve_pending_permission(pending: PendingPermission, allow: bool) -> Result<(), String> {
    let webview = Arc::clone(&pending.webview);
    run_on_ui_webview(&webview, "resolve_permission", CONTROL_TIMEOUT, move || {
        let PendingPermission {
            key: _key,
            webview: _webview,
            mut deferral,
            args,
        } = pending;
        let args = args.into_inner();
        let mut failure: Option<String> = None;
        let target = if allow {
            COREWEBVIEW2_PERMISSION_STATE_ALLOW
        } else {
            COREWEBVIEW2_PERMISSION_STATE_DENY
        };
        if let Err(error) = unsafe { args.SetState(target) } {
            append_failure(&mut failure, format!("SetState failed: {error}"));
            if allow {
                if let Err(deny_error) =
                    unsafe { args.SetState(COREWEBVIEW2_PERMISSION_STATE_DENY) }
                {
                    append_failure(
                        &mut failure,
                        format!("fallback SetState(DENY) failed: {deny_error}"),
                    );
                }
            }
        }
        match args.cast::<ICoreWebView2PermissionRequestedEventArgs2>() {
            Ok(args2) => {
                if let Err(error) = unsafe { args2.SetHandled(true) } {
                    append_failure(&mut failure, format!("SetHandled(true) failed: {error}"));
                }
            }
            Err(error) => append_failure(
                &mut failure,
                format!(
                    "QueryInterface(ICoreWebView2PermissionRequestedEventArgs2) failed: {error}"
                ),
            ),
        }
        // Fail closed: if anything after an allow decision failed, deny before completing the
        // deferral rather than leaving an allow state in place.
        if allow && failure.is_some() {
            if let Err(error) = unsafe { args.SetState(COREWEBVIEW2_PERMISSION_STATE_DENY) } {
                append_failure(
                    &mut failure,
                    format!("rollback SetState(DENY) failed: {error}"),
                );
            }
        }
        deferral.disarm_fallback();
        let complete = deferral.complete();
        let primary = match failure {
            Some(error) => Err(error),
            None => Ok(()),
        };
        combine_results(primary, complete)
    })
}

fn handle_download_operation_event<S: EventSink + ?Sized>(
    operation: &ICoreWebView2DownloadOperation,
    key: &str,
    download_id: u64,
    downloads: &Arc<Mutex<DownloadRegistry>>,
    events: &S,
    runtime: &Arc<Mutex<ActiveDownloadRuntime>>,
    force_emit: bool,
) {
    let mut state =
        webview2_com::Microsoft::Web::WebView2::Win32::COREWEBVIEW2_DOWNLOAD_STATE::default();
    if let Err(error) = unsafe { operation.State(&mut state) } {
        push_interception_failure(
            events,
            key,
            "DownloadOperation",
            format!("read State failed: {error}"),
            false,
        );
        return;
    }
    let mut bytes_received: i64 = 0;
    if let Err(error) = unsafe { operation.BytesReceived(&mut bytes_received) } {
        push_interception_failure(
            events,
            key,
            "DownloadOperation",
            format!("read BytesReceived failed: {error}"),
            false,
        );
    }
    let mut total: i64 = 0;
    if let Err(error) = unsafe { operation.TotalBytesToReceive(&mut total) } {
        push_interception_failure(
            events,
            key,
            "DownloadOperation",
            format!("read TotalBytesToReceive failed: {error}"),
            false,
        );
    }
    let mut interrupt = COREWEBVIEW2_DOWNLOAD_INTERRUPT_REASON::default();
    if let Err(error) = unsafe { operation.InterruptReason(&mut interrupt) } {
        push_interception_failure(
            events,
            key,
            "DownloadOperation",
            format!("read InterruptReason failed: {error}"),
            false,
        );
    }
    let bytes_received = u64::try_from(bytes_received).unwrap_or(0);
    let total_bytes = if total > 0 {
        u64::try_from(total).ok()
    } else {
        None
    };
    let cancel_requested = runtime
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .cancel_requested;
    let status = download_progress_status(state.0, interrupt.0, cancel_requested);
    let terminal = status.is_terminal();
    let emit = {
        let mut state_guard = runtime
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if state_guard.terminal_emitted {
            return;
        }
        let now_ms = monotonic_ms();
        let emit = force_emit
            || state_guard.last_state != Some(state.0)
            || should_emit_download_progress(state_guard.last_emit_ms, now_ms, terminal);
        if emit {
            state_guard.last_emit_ms = Some(now_ms);
            state_guard.last_state = Some(state.0);
            if terminal {
                state_guard.terminal_emitted = true;
            }
        }
        emit
    };
    if emit {
        push_event(
            events,
            EngineEvent::DownloadProgress {
                key: key.to_owned(),
                download_id,
                bytes_received,
                total_bytes,
                complete: status.complete,
                canceled: status.canceled,
                interrupted: status.interrupted.clone(),
            },
        );
    }
    if terminal {
        let active = {
            let mut registry = downloads
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            match registry.active.get(&download_id) {
                Some(entry) if entry.key == key => registry.active.remove(&download_id),
                _ => None,
            }
        };
        if let Some(active) = active {
            let _ = unsafe {
                active
                    .operation
                    .get()
                    .remove_BytesReceivedChanged(active.bytes_token)
            };
            let _ = unsafe {
                active
                    .operation
                    .get()
                    .remove_StateChanged(active.state_token)
            };
        }
    }
}

fn resolve_pending_download<S: EventSink + Clone + Send + Sync + 'static>(
    pending: PendingDownload,
    download_id: u64,
    resolve: DownloadResolve,
    downloads: &Arc<Mutex<DownloadRegistry>>,
    events: &S,
) -> Result<(), String> {
    let webview = Arc::clone(&pending.webview);
    let downloads = Arc::clone(downloads);
    let events = events.clone();
    run_on_ui_webview(&webview, "resolve_download", CONTROL_TIMEOUT, move || {
        let PendingDownload {
            key,
            webview: pending_webview,
            mut deferral,
            args,
            operation,
        } = pending;
        let args = args.into_inner();
        let cancel_and_report =
            |deferral: &mut DeferralGuard<WebView2Deferral>| -> Result<(), String> {
                cancel_pending_download_with(
                    &events,
                    &key,
                    &ComDownloadCancelOps { args: &args },
                    deferral,
                )
            };
        match resolve {
            DownloadResolve::Cancel => cancel_and_report(&mut deferral),
            DownloadResolve::AllowToPath(path) => {
                if path.as_os_str().is_empty() {
                    push_interception_failure(
                        &events,
                        &key,
                        "DownloadStarting",
                        "AllowToPath requires a non-empty path".to_owned(),
                        false,
                    );
                    let cancel = cancel_and_report(&mut deferral);
                    return combine_results(
                        Err("AllowToPath requires a non-empty path".to_owned()),
                        cancel,
                    );
                }
                let mut wide_path: Vec<u16> = path.as_os_str().encode_wide().collect();
                wide_path.push(0);
                let mut failure: Option<String> = None;
                if let Err(error) =
                    unsafe { args.SetResultFilePath(PCWSTR::from_raw(wide_path.as_ptr())) }
                {
                    append_failure(&mut failure, format!("SetResultFilePath failed: {error}"));
                }
                if let Err(error) = unsafe { args.SetCancel(false) } {
                    append_failure(&mut failure, format!("SetCancel(false) failed: {error}"));
                }
                if let Err(error) = unsafe { args.SetHandled(true) } {
                    append_failure(&mut failure, format!("SetHandled(true) failed: {error}"));
                }
                if let Some(error) = failure {
                    push_interception_failure(
                        &events,
                        &key,
                        "DownloadStarting",
                        format!("AllowToPath setup failed; rolling back to cancel: {error}"),
                        false,
                    );
                    let cancel = cancel_and_report(&mut deferral);
                    return combine_results(Err(error), cancel);
                }
                let Some(operation_ui) = operation else {
                    push_interception_failure(
                        &events,
                        &key,
                        "DownloadStarting",
                        "DownloadOperation unavailable".to_owned(),
                        false,
                    );
                    let cancel = cancel_and_report(&mut deferral);
                    return combine_results(
                        Err("DownloadOperation unavailable".to_owned()),
                        cancel,
                    );
                };
                let operation = operation_ui.into_inner();
                let runtime = Arc::new(Mutex::new(ActiveDownloadRuntime::default()));
                let handler_bytes = BytesReceivedChangedEventHandler::create(Box::new({
                    let events = events.clone();
                    let downloads = Arc::clone(&downloads);
                    let runtime = Arc::clone(&runtime);
                    let key = key.clone();
                    move |sender, _args| {
                        if let Some(operation) = sender {
                            handle_download_operation_event(
                                &operation,
                                &key,
                                download_id,
                                &downloads,
                                &events,
                                &runtime,
                                false,
                            );
                        }
                        Ok(())
                    }
                }));
                let mut bytes_token = 0i64;
                if let Err(error) =
                    unsafe { operation.add_BytesReceivedChanged(&handler_bytes, &mut bytes_token) }
                {
                    push_interception_failure(
                        &events,
                        &key,
                        "DownloadStarting",
                        format!("add_BytesReceivedChanged failed: {error}"),
                        false,
                    );
                    let cancel = cancel_and_report(&mut deferral);
                    return combine_results(
                        Err(format!("add_BytesReceivedChanged failed: {error}")),
                        cancel,
                    );
                }
                let handler_state = StateChangedEventHandler::create(Box::new({
                    let events = events.clone();
                    let downloads = Arc::clone(&downloads);
                    let runtime = Arc::clone(&runtime);
                    let key = key.clone();
                    move |sender, _args| {
                        if let Some(operation) = sender {
                            handle_download_operation_event(
                                &operation,
                                &key,
                                download_id,
                                &downloads,
                                &events,
                                &runtime,
                                true,
                            );
                        }
                        Ok(())
                    }
                }));
                let mut state_token = 0i64;
                if let Err(error) =
                    unsafe { operation.add_StateChanged(&handler_state, &mut state_token) }
                {
                    let _ = unsafe { operation.remove_BytesReceivedChanged(bytes_token) };
                    push_interception_failure(
                        &events,
                        &key,
                        "DownloadStarting",
                        format!("add_StateChanged failed: {error}"),
                        false,
                    );
                    let cancel = cancel_and_report(&mut deferral);
                    return combine_results(
                        Err(format!("add_StateChanged failed: {error}")),
                        cancel,
                    );
                }
                let inserted = {
                    let mut registry = downloads
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner());
                    match registry.active.entry(download_id) {
                        std::collections::hash_map::Entry::Vacant(slot) => {
                            slot.insert(ActiveDownload {
                                key: key.clone(),
                                webview: pending_webview,
                                operation: UiCom::new(operation.clone()),
                                bytes_token,
                                state_token,
                                runtime,
                            });
                            true
                        }
                        std::collections::hash_map::Entry::Occupied(_) => false,
                    }
                };
                if !inserted {
                    let _ = unsafe { operation.remove_BytesReceivedChanged(bytes_token) };
                    let _ = unsafe { operation.remove_StateChanged(state_token) };
                    push_interception_failure(
                        &events,
                        &key,
                        "DownloadStarting",
                        format!("download {download_id} is already tracked"),
                        false,
                    );
                    let cancel = cancel_and_report(&mut deferral);
                    return combine_results(
                        Err(format!("download {download_id} is already tracked")),
                        cancel,
                    );
                }
                deferral.disarm_fallback();
                let complete = complete_deferral_and_report(&events, &key, &mut deferral);
                if complete.is_err() {
                    // Complete() failed after AllowToPath was applied: undo the tracking and
                    // attempt to cancel the already-started operation (the fatal report from
                    // `complete_deferral_and_report` already triggers guest destruction; if the
                    // download has already progressed past cancelable state, destroying the guest
                    // is the fail-closed remediation).
                    let active = {
                        let mut registry = downloads
                            .lock()
                            .unwrap_or_else(|poisoned| poisoned.into_inner());
                        registry.active.remove(&download_id)
                    };
                    if let Some(active) = active {
                        let _ = unsafe {
                            active
                                .operation
                                .get()
                                .remove_BytesReceivedChanged(active.bytes_token)
                        };
                        let _ = unsafe {
                            active
                                .operation
                                .get()
                                .remove_StateChanged(active.state_token)
                        };
                    }
                    if let Err(cancel_error) = unsafe { operation.Cancel() } {
                        push_interception_failure(
                            &events,
                            &key,
                            "DownloadStarting",
                            format!(
                                "DownloadOperation.Cancel after Complete failure failed: {cancel_error}"
                            ),
                            true,
                        );
                    }
                }
                complete
            }
        }
    })
}

fn cache_browsing_data_kinds() -> COREWEBVIEW2_BROWSING_DATA_KINDS {
    COREWEBVIEW2_BROWSING_DATA_KINDS_CACHE_STORAGE
        | COREWEBVIEW2_BROWSING_DATA_KINDS_DISK_CACHE
        | COREWEBVIEW2_BROWSING_DATA_KINDS_SERVICE_WORKERS
}

fn resolve_data_roots(
    explicit: Option<PathBuf>,
    active_dirs: &[PathBuf],
    default_root: Option<PathBuf>,
) -> Result<Vec<PathBuf>, String> {
    if let Some(root) = explicit {
        return Ok(vec![root]);
    }
    let mut roots: Vec<PathBuf> = active_dirs
        .iter()
        .filter_map(|dir| data_root_for_context_directory(dir))
        .collect();
    if roots.is_empty() {
        if let Some(root) = default_root {
            roots.push(root);
        }
    }
    roots.sort();
    roots.dedup();
    if roots.is_empty() {
        Err("managed browser data root is unavailable".to_owned())
    } else {
        Ok(roots)
    }
}

fn profile_permission_kinds(permission: &str) -> Vec<COREWEBVIEW2_PERMISSION_KIND> {
    match permission {
        "media" => vec![
            COREWEBVIEW2_PERMISSION_KIND_MICROPHONE,
            COREWEBVIEW2_PERMISSION_KIND_CAMERA,
        ],
        "geolocation" => vec![COREWEBVIEW2_PERMISSION_KIND_GEOLOCATION],
        "notifications" => vec![COREWEBVIEW2_PERMISSION_KIND_NOTIFICATIONS],
        "clipboard-read" => vec![COREWEBVIEW2_PERMISSION_KIND_CLIPBOARD_READ],
        _ => Vec::new(),
    }
}

fn profile_state_to_com(state: ProfilePermissionState) -> COREWEBVIEW2_PERMISSION_STATE {
    match state {
        ProfilePermissionState::Allow => COREWEBVIEW2_PERMISSION_STATE_ALLOW,
        ProfilePermissionState::Deny => COREWEBVIEW2_PERMISSION_STATE_DENY,
        ProfilePermissionState::Default => COREWEBVIEW2_PERMISSION_STATE_DEFAULT,
    }
}

fn com_state_to_profile(state: COREWEBVIEW2_PERMISSION_STATE) -> ProfilePermissionState {
    if state == COREWEBVIEW2_PERMISSION_STATE_ALLOW {
        ProfilePermissionState::Allow
    } else if state == COREWEBVIEW2_PERMISSION_STATE_DENY {
        ProfilePermissionState::Deny
    } else {
        ProfilePermissionState::Default
    }
}

fn profile4_on_core(controller: &ICoreWebView2Controller) -> Result<ICoreWebView2Profile4, String> {
    let core = unsafe { controller.CoreWebView2() }
        .map_err(|error| format!("CoreWebView2() failed: {error}"))?;
    let core13 = core.cast::<ICoreWebView2_13>().map_err(|error| {
        format!("profile_permission_unavailable: QueryInterface(ICoreWebView2_13) failed: {error}")
    })?;
    let profile = unsafe { core13.Profile() }
        .map_err(|error| format!("profile_permission_unavailable: Profile() failed: {error}"))?;
    profile.cast::<ICoreWebView2Profile4>().map_err(|error| {
        format!(
            "profile_permission_unavailable: QueryInterface(ICoreWebView2Profile4) failed: {error}"
        )
    })
}

fn apply_profile_permission_state(
    webview: &Webview,
    origin: &str,
    kind: COREWEBVIEW2_PERMISSION_KIND,
    state: ProfilePermissionState,
) -> Result<(), String> {
    let (tx, rx) = mpsc::channel::<Result<(), String>>();
    let tx_invoke = tx.clone();
    let origin = origin.to_owned();
    webview
        .with_webview(move |platform_webview| {
            let outcome = (|| -> Result<(), String> {
                let profile4 = profile4_on_core(&platform_webview.controller())?;
                let wide_origin = wide(&origin);
                let handler = SetPermissionStateCompletedHandler::create(Box::new(
                    move |result: windows_core::Result<()>| {
                        let _ = tx.send(
                            result.map_err(|error| format!("SetPermissionState failed: {error}")),
                        );
                        Ok(())
                    },
                ));
                unsafe {
                    profile4.SetPermissionState(
                        kind,
                        PCWSTR::from_raw(wide_origin.as_ptr()),
                        profile_state_to_com(state),
                        &handler,
                    )
                }
                .map_err(|error| format!("SetPermissionState invocation failed: {error}"))
            })();
            if let Err(error) = outcome {
                let _ = tx_invoke.send(Err(error));
            }
        })
        .map_err(|error| format!("with_webview(set_profile_permission_state) failed: {error}"))?;
    match rx.recv_timeout(CONTROL_TIMEOUT) {
        Ok(result) => result,
        Err(RecvTimeoutError::Timeout) => Err(format!(
            "SetPermissionState timed out after {} ms",
            CONTROL_TIMEOUT.as_millis()
        )),
        Err(RecvTimeoutError::Disconnected) => {
            Err("SetPermissionState completion channel disconnected".to_owned())
        }
    }
}

fn read_profile_permission_settings(
    webview: &Webview,
) -> Result<Vec<ProfilePermissionRecord>, String> {
    let (tx, rx) = mpsc::channel::<Result<Vec<ProfilePermissionRecord>, String>>();
    let tx_invoke = tx.clone();
    webview
        .with_webview(move |platform_webview| {
            let outcome =
                (|| -> Result<(), String> {
                    let profile4 = profile4_on_core(&platform_webview.controller())?;
                    let handler =
                        GetNonDefaultPermissionSettingsCompletedHandler::create(Box::new(
                            move |result: windows_core::Result<()>,
                                  collection: Option<
                                ICoreWebView2PermissionSettingCollectionView,
                            >| {
                                let outcome =
                                    (|| -> Result<Vec<ProfilePermissionRecord>, String> {
                                        result.map_err(|error| {
                                            format!(
                                                "GetNonDefaultPermissionSettings failed: {error}"
                                            )
                                        })?;
                                        let collection = collection.ok_or_else(|| {
                                            "GetNonDefaultPermissionSettings returned no collection"
                                                .to_owned()
                                        })?;
                                        let mut count = 0u32;
                                        unsafe { collection.Count(&mut count) }.map_err(
                                            |error| {
                                                format!("PermissionSettings.Count failed: {error}")
                                            },
                                        )?;
                                        let mut records = Vec::new();
                                        for index in 0..count.min(4096) {
                                            let setting = unsafe {
                                                collection.GetValueAtIndex(index)
                                            }
                                            .map_err(|error| {
                                                format!("GetValueAtIndex({index}) failed: {error}")
                                            })?;
                                            let mut kind = COREWEBVIEW2_PERMISSION_KIND::default();
                                            unsafe { setting.PermissionKind(&mut kind) }.map_err(
                                                |error| format!("PermissionKind failed: {error}"),
                                            )?;
                                            let origin = read_pwstr_checked(|ptr| unsafe {
                                                setting.PermissionOrigin(ptr)
                                            })
                                            .map_err(|error| {
                                                format!("PermissionOrigin failed: {error}")
                                            })?;
                                            let mut state =
                                                COREWEBVIEW2_PERMISSION_STATE::default();
                                            unsafe { setting.PermissionState(&mut state) }
                                                .map_err(|error| {
                                                    format!("PermissionState failed: {error}")
                                                })?;
                                            records.push(ProfilePermissionRecord {
                                                kind: kind.0,
                                                origin,
                                                state: com_state_to_profile(state),
                                            });
                                        }
                                        Ok(records)
                                    })();
                                let _ = tx.send(outcome);
                                Ok(())
                            },
                        ));
                    unsafe { profile4.GetNonDefaultPermissionSettings(&handler) }.map_err(|error| {
                        format!("GetNonDefaultPermissionSettings invocation failed: {error}")
                    })
                })();
            if let Err(error) = outcome {
                let _ = tx_invoke.send(Err(error));
            }
        })
        .map_err(|error| format!("with_webview(profile_permission_settings) failed: {error}"))?;
    match rx.recv_timeout(CONTROL_TIMEOUT) {
        Ok(result) => result,
        Err(RecvTimeoutError::Timeout) => Err(format!(
            "GetNonDefaultPermissionSettings timed out after {} ms",
            CONTROL_TIMEOUT.as_millis()
        )),
        Err(RecvTimeoutError::Disconnected) => {
            Err("GetNonDefaultPermissionSettings completion channel disconnected".to_owned())
        }
    }
}

fn normalize_path_for_compare(path: &std::path::Path) -> String {
    let raw = path.to_string_lossy().replace('\\', "/");
    let raw = raw.strip_prefix("//?/").unwrap_or(&raw).to_owned();
    if cfg!(windows) {
        raw.to_ascii_lowercase()
    } else {
        raw
    }
}

fn validate_preview_file_url(file_url: &str, source_path: &std::path::Path) -> Result<Url, String> {
    let trimmed = file_url.trim();
    if trimmed.is_empty()
        || trimmed
            .chars()
            .any(|ch| ch.is_control() || ch.is_whitespace())
    {
        return Err("invalid preview file URL".to_owned());
    }
    let base = trimmed.split(['?', '#']).next().unwrap_or(trimmed);
    let decoded = witcode_browser::url_policy::local_file_path(base)
        .ok_or_else(|| "invalid preview file URL".to_owned())?;
    let url = Url::parse(trimmed).map_err(|error| format!("invalid preview file URL: {error}"))?;
    if url.scheme() != "file" {
        return Err("preview navigation requires a file URL".to_owned());
    }
    let canon_source = std::fs::canonicalize(source_path)
        .map_err(|error| format!("preview source unavailable: {error}"))?;
    let canon_target = std::fs::canonicalize(&decoded)
        .map_err(|error| format!("preview target unavailable: {error}"))?;
    if normalize_path_for_compare(&canon_source) != normalize_path_for_compare(&canon_target) {
        return Err("preview file URL does not match the verified source path".to_owned());
    }
    Ok(url)
}

fn preview_navigation_allowed(
    grant: Option<&PreviewGrantState>,
    uri: &str,
    now_unix_secs: u64,
) -> bool {
    let Some(grant) = grant else {
        return false;
    };
    if now_unix_secs >= grant.expires_at {
        return false;
    }
    let trimmed = uri.trim();
    let base = trimmed.split(['?', '#']).next().unwrap_or(trimmed);
    let Some(decoded) = witcode_browser::url_policy::local_file_path(base) else {
        return false;
    };
    let Ok(canon_uri) = std::fs::canonicalize(&decoded) else {
        return false;
    };
    let Ok(canon_source) = std::fs::canonicalize(&grant.source_path) else {
        return false;
    };
    normalize_path_for_compare(&canon_uri) == normalize_path_for_compare(&canon_source)
}

fn set_guest_loading(state: &Arc<Mutex<EngineState>>, key: &str, loading: bool) {
    let mut state = state
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    if loading {
        state.loading.insert(key.to_owned());
    } else {
        state.loading.remove(key);
    }
}

fn current_preview_grant(state: &Arc<Mutex<EngineState>>, key: &str) -> Option<PreviewGrantState> {
    state
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .guests
        .get(key)
        .and_then(|handle| handle.preview.clone())
}

fn clear_profile_on(webview: &Webview, kind: DataClearKind) -> Result<(), String> {
    let (tx, rx) = mpsc::channel::<Result<(), String>>();
    let tx_invoke = tx.clone();
    webview
        .with_webview(move |platform_webview| {
            let outcome = (|| -> Result<(), String> {
                let controller = platform_webview.controller();
                let core = unsafe { controller.CoreWebView2() }
                    .map_err(|error| format!("CoreWebView2() failed: {error}"))?;
                let core13 = core.cast::<ICoreWebView2_13>().map_err(|error| {
                    format!(
                        "profile_clear_unavailable: QueryInterface(ICoreWebView2_13) failed: {error}"
                    )
                })?;
                let profile = unsafe { core13.Profile() }.map_err(|error| {
                    format!("profile_clear_unavailable: Profile() failed: {error}")
                })?;
                let profile2 = profile.cast::<ICoreWebView2Profile2>().map_err(|error| {
                    format!(
                        "profile_clear_unavailable: QueryInterface(ICoreWebView2Profile2) failed: {error}"
                    )
                })?;
                let handler = ClearBrowsingDataCompletedHandler::create(Box::new(
                    move |result: windows_core::Result<()>| {
                        let outcome =
                            result.map_err(|error| format!("ClearBrowsingData failed: {error}"));
                        let _ = tx.send(outcome);
                        Ok(())
                    },
                ));
                match kind {
                    DataClearKind::Cache => {
                        let kinds = cache_browsing_data_kinds();
                        unsafe { profile2.ClearBrowsingData(kinds, &handler) }
                            .map_err(|error| format!("ClearBrowsingData invocation failed: {error}"))
                    }
                    DataClearKind::All => unsafe { profile2.ClearBrowsingDataAll(&handler) }
                        .map_err(|error| format!("ClearBrowsingDataAll invocation failed: {error}")),
                }
            })();
            if let Err(error) = outcome {
                let _ = tx_invoke.send(Err(error));
            }
        })
        .map_err(|error| format!("with_webview(clear_browsing_data) failed: {error}"))?;
    match rx.recv_timeout(CLEAR_BROWSING_DATA_TIMEOUT) {
        Ok(result) => result,
        Err(RecvTimeoutError::Timeout) => Err(format!(
            "clear_browsing_data timed out after {} ms",
            CLEAR_BROWSING_DATA_TIMEOUT.as_millis()
        )),
        Err(RecvTimeoutError::Disconnected) => {
            Err("clear_browsing_data completion channel disconnected".to_owned())
        }
    }
}

/// Registers all WebView2 event handlers and safe default settings on the controller's core.
/// Runs on the UI thread; handlers must not block. Settings failures are fail-closed: the guest is
/// never created when a security-relevant default could not be enforced.
#[allow(clippy::too_many_arguments)]
fn install_handlers(
    controller: ICoreWebView2Controller,
    key: &str,
    events: GuestEvents,
    downloads: Arc<Mutex<DownloadRegistry>>,
    permissions: Arc<Mutex<PermissionRegistry>>,
    webview: Arc<Webview>,
    state: Arc<Mutex<EngineState>>,
    url_policy: UrlPolicy,
) -> Result<(), String> {
    let core = unsafe { controller.CoreWebView2() }
        .map_err(|error| format!("CoreWebView2() failed: {error}"))?;

    enforce_safe_settings(&ComSafeSettingsLoader { core: &core })?;

    let mut token = 0i64;
    {
        // NavigationStarting (main frame): fail-closed URL policy check. Any read failure cancels
        // the navigation and reports an interception failure.
        let key = key.to_owned();
        let events = events.clone();
        let policy = url_policy.clone();
        let preview_state = Arc::clone(&state);
        let preview_key = key.clone();
        let loading_state = Arc::clone(&state);
        let handler = NavigationStartingEventHandler::create(Box::new(move |_sender, args| {
            let Some(args) = args else {
                return Ok(());
            };
            let uri = unsafe {
                let mut uri = PWSTR::null();
                let result = args.Uri(&mut uri).map_err(|error| error.to_string());
                let value = take_pwstr(uri);
                result.map(|_| value)
            };
            let is_redirect = unsafe {
                let mut redirected = BOOL::default();
                args.IsRedirected(&mut redirected)
                    .map(|_| redirected.as_bool())
                    .map_err(|error| error.to_string())
            };
            let now = now_unix_secs();
            let preview_ok = uri.as_ref().ok().is_some_and(|raw| {
                if is_redirect.is_err() {
                    return false;
                }
                let grant = current_preview_grant(&preview_state, &preview_key);
                preview_navigation_allowed(grant.as_ref(), raw, now)
            });
            let decision = if preview_ok {
                MainFrameNavigationDecision {
                    url: uri.unwrap_or_default(),
                    is_redirect: is_redirect.unwrap_or(false),
                    cancelled: false,
                    error: None,
                }
            } else {
                evaluate_main_frame_navigation(uri, is_redirect, &policy, now)
            };
            if decision.cancelled {
                if let Err(error) = enforce_cancel(true, |value| {
                    unsafe { args.SetCancel(value) }.map_err(|error| error.to_string())
                }) {
                    push_interception_failure(&events, &key, "NavigationStarting", error, true);
                }
            } else {
                // A cancelled navigation never reaches NavigationCompleted, so loading is only
                // marked for policy-approved starts.
                set_guest_loading(&loading_state, &key, true);
            }
            if let Some(error) = &decision.error {
                push_interception_failure(
                    &events,
                    &key,
                    "NavigationStarting",
                    error.clone(),
                    false,
                );
            }
            push_event(
                &events,
                EngineEvent::NavigationStarted {
                    key: key.clone(),
                    url: decision.url,
                    is_redirect: decision.is_redirect,
                    cancelled: decision.cancelled,
                },
            );
            Ok(())
        }));
        unsafe { core.add_NavigationStarting(&handler, &mut token) }
            .map_err(|error| format!("add_NavigationStarting failed: {error}"))?;
    }
    {
        // FrameNavigationStarting: applies `frame_guard(uri, false)` to every subframe.
        let key = key.to_owned();
        let events = events.clone();
        let handler = NavigationStartingEventHandler::create(Box::new(move |_sender, args| {
            let Some(args) = args else {
                return Ok(());
            };
            let uri = unsafe {
                let mut uri = PWSTR::null();
                let result = args.Uri(&mut uri).map_err(|error| error.to_string());
                let value = take_pwstr(uri);
                result.map(|_| value)
            };
            let decision = evaluate_frame_navigation(uri);
            if decision.cancelled {
                if let Err(error) = enforce_cancel(true, |value| {
                    unsafe { args.SetCancel(value) }.map_err(|error| error.to_string())
                }) {
                    push_interception_failure(
                        &events,
                        &key,
                        "FrameNavigationStarting",
                        error,
                        true,
                    );
                }
            }
            if let Some(error) = &decision.error {
                push_interception_failure(
                    &events,
                    &key,
                    "FrameNavigationStarting",
                    error.clone(),
                    false,
                );
            }
            Ok(())
        }));
        unsafe { core.add_FrameNavigationStarting(&handler, &mut token) }
            .map_err(|error| format!("add_FrameNavigationStarting failed: {error}"))?;
    }
    {
        // WebResourceRequested: fail-closed network guard. Enforces `subresource_allowed`
        // (credential-free http/https, data:, valid blob:, about:blank/about:srcdoc, and
        // credential-free ws:/wss: WebSocket handshakes) for sub-resources and the subframe guard
        // for DOCUMENT-context requests (so WebSocket URLs are never loaded as documents). Banned
        // schemes, credentials and unknown schemes are answered with a local 403 instead of being
        // fetched; main-frame navigation itself is enforced fail-closed by `NavigationStarting`.
        let environment = unsafe {
            core.cast::<ICoreWebView2_2>()
                .map_err(|error| format!("QueryInterface(ICoreWebView2_2) failed: {error}"))?
                .Environment()
        }
        .map_err(|error| format!("CoreWebView2.Environment() failed: {error}"))?;
        let reason = wide("Forbidden");
        let headers = wide("Content-Type: text/plain\r\n");
        let blocked_response = unsafe {
            environment.CreateWebResourceResponse(
                None::<&IStream>,
                403,
                PCWSTR::from_raw(reason.as_ptr()),
                PCWSTR::from_raw(headers.as_ptr()),
            )
        }
        .map_err(|error| format!("CreateWebResourceResponse(403) failed: {error}"))?;
        let key = key.to_owned();
        let events = events.clone();
        let policy = url_policy.clone();
        let preview_state = Arc::clone(&state);
        let preview_key = key.clone();
        let handler = WebResourceRequestedEventHandler::create(Box::new(move |_sender, args| {
            let Some(args) = args else {
                return Ok(());
            };
            let uri = match unsafe { args.Request() } {
                Ok(request) => unsafe {
                    let mut uri = PWSTR::null();
                    let result = request.Uri(&mut uri).map_err(|error| error.to_string());
                    let value = take_pwstr(uri);
                    result.map(|_| value)
                },
                Err(error) => Err(error.to_string()),
            };
            let is_document = unsafe {
                let mut context = COREWEBVIEW2_WEB_RESOURCE_CONTEXT::default();
                args.ResourceContext(&mut context)
                    .map(|_| context == COREWEBVIEW2_WEB_RESOURCE_CONTEXT_DOCUMENT)
                    .map_err(|error| error.to_string())
            };
            let preview_ok = is_document.as_ref().ok().copied().unwrap_or(false)
                && uri.as_ref().ok().is_some_and(|raw| {
                    let grant = current_preview_grant(&preview_state, &preview_key);
                    preview_navigation_allowed(grant.as_ref(), raw, now_unix_secs())
                });
            let refusal = if preview_ok {
                None
            } else {
                resource_request_refusal(uri, is_document, &policy, now_unix_secs())
            };
            if let Some(reason) = refusal {
                match unsafe { args.SetResponse(&blocked_response) } {
                    Ok(()) => push_interception_failure(
                        &events,
                        &key,
                        "WebResourceRequested",
                        reason,
                        false,
                    ),
                    Err(error) => push_interception_failure(
                        &events,
                        &key,
                        "WebResourceRequested",
                        format!("{reason}; SetResponse(403) failed: {error}"),
                        true,
                    ),
                }
            }
            Ok(())
        }));
        let pattern = wide("*");
        unsafe {
            core.AddWebResourceRequestedFilter(
                PCWSTR::from_raw(pattern.as_ptr()),
                COREWEBVIEW2_WEB_RESOURCE_CONTEXT_ALL,
            )
            .map_err(|error| format!("AddWebResourceRequestedFilter failed: {error}"))?;
        }
        unsafe { core.add_WebResourceRequested(&handler, &mut token) }
            .map_err(|error| format!("add_WebResourceRequested failed: {error}"))?;
    }
    {
        let key = key.to_owned();
        let events = events.clone();
        let loading_state = Arc::clone(&state);
        let handler = NavigationCompletedEventHandler::create(Box::new(move |_sender, args| {
            set_guest_loading(&loading_state, &key, false);
            let Some(args) = args else {
                return Ok(());
            };
            let is_success = unsafe {
                let mut success = BOOL::default();
                args.IsSuccess(&mut success)
                    .map(|_| success.as_bool())
                    .map_err(|error| error.to_string())
            };
            let web_error = unsafe {
                let mut status = COREWEBVIEW2_WEB_ERROR_STATUS::default();
                args.WebErrorStatus(&mut status)
                    .map(|_| status.0)
                    .map_err(|error| error.to_string())
            };
            let http_status = match args.cast::<ICoreWebView2NavigationCompletedEventArgs2>() {
                Ok(args2) => {
                    let mut status = 0i32;
                    match unsafe { args2.HttpStatusCode(&mut status) } {
                        Ok(()) => Ok(status),
                        Err(error) => Err(error.to_string()),
                    }
                }
                // The v2 interface is optional on older runtimes; HTTP status is simply unknown.
                Err(_) => Ok(0),
            };
            let (outcome, errors) =
                navigation_outcome_from_reads(is_success, web_error, http_status);
            for error in errors {
                push_interception_failure(&events, &key, "NavigationCompleted", error, false);
            }
            if let Some(outcome) = outcome {
                push_event(
                    &events,
                    EngineEvent::NavigationCompleted {
                        key: key.clone(),
                        url: String::new(),
                        success: outcome.success,
                        http_status: outcome.http_status,
                        web_error_status: outcome.web_error_status,
                    },
                );
            }
            Ok(())
        }));
        unsafe { core.add_NavigationCompleted(&handler, &mut token) }
            .map_err(|error| format!("add_NavigationCompleted failed: {error}"))?;
    }
    {
        let key = key.to_owned();
        let events = events.clone();
        let handler = SourceChangedEventHandler::create(Box::new(move |sender, _args| {
            let Some(sender) = sender else {
                return Ok(());
            };
            let mut uri = PWSTR::null();
            let result = unsafe { sender.Source(&mut uri) };
            let url = take_pwstr(uri);
            match result {
                Ok(()) => push_event(
                    &events,
                    EngineEvent::SourceChanged {
                        key: key.clone(),
                        url,
                    },
                ),
                Err(error) => push_interception_failure(
                    &events,
                    &key,
                    "SourceChanged",
                    format!("read Source failed: {error}"),
                    false,
                ),
            }
            Ok(())
        }));
        unsafe { core.add_SourceChanged(&handler, &mut token) }
            .map_err(|error| format!("add_SourceChanged failed: {error}"))?;
    }
    {
        let key = key.to_owned();
        let events = events.clone();
        let handler = DocumentTitleChangedEventHandler::create(Box::new(move |sender, _args| {
            let Some(sender) = sender else {
                return Ok(());
            };
            let mut title = PWSTR::null();
            let result = unsafe { sender.DocumentTitle(&mut title) };
            let title = take_pwstr(title);
            match result {
                Ok(()) => push_event(
                    &events,
                    EngineEvent::TitleChanged {
                        key: key.clone(),
                        title,
                    },
                ),
                Err(error) => push_interception_failure(
                    &events,
                    &key,
                    "DocumentTitleChanged",
                    format!("read DocumentTitle failed: {error}"),
                    false,
                ),
            }
            Ok(())
        }));
        unsafe { core.add_DocumentTitleChanged(&handler, &mut token) }
            .map_err(|error| format!("add_DocumentTitleChanged failed: {error}"))?;
    }
    {
        let key = key.to_owned();
        let events = events.clone();
        let handler = NewWindowRequestedEventHandler::create(Box::new(move |_sender, args| {
            let Some(args) = args else {
                return Ok(());
            };
            let mut uri = PWSTR::null();
            let uri_result = unsafe { args.Uri(&mut uri) };
            let url = take_pwstr(uri);
            if let Err(error) = uri_result {
                push_interception_failure(
                    &events,
                    &key,
                    "NewWindowRequested",
                    format!("read Uri failed: {error}"),
                    false,
                );
            }
            // B1 has no child-window support: block popups instead of opening OS windows. If the
            // COM setter fails the guest is destroyed by the platform layer (fail-closed).
            if let Err(error) = unsafe { args.SetHandled(true) } {
                push_interception_failure(
                    &events,
                    &key,
                    "NewWindowRequested",
                    format!("SetHandled(true) failed: {error}"),
                    true,
                );
            }
            push_event(
                &events,
                EngineEvent::NewWindowRequested {
                    key: key.clone(),
                    url,
                },
            );
            Ok(())
        }));
        unsafe { core.add_NewWindowRequested(&handler, &mut token) }
            .map_err(|error| format!("add_NewWindowRequested failed: {error}"))?;
    }
    {
        let key = key.to_owned();
        let events = events.clone();
        let permissions = Arc::clone(&permissions);
        let webview = Arc::clone(&webview);
        let handler = PermissionRequestedEventHandler::create(Box::new(move |_sender, args| {
            let Some(args) = args else {
                return Ok(());
            };
            let kind_result = {
                let mut kind = webview2_com::Microsoft::Web::WebView2::Win32::COREWEBVIEW2_PERMISSION_KIND::default();
                unsafe { args.PermissionKind(&mut kind) }
                    .map(|_| kind.0)
                    .map_err(|error| error.to_string())
            };
            let uri_result = {
                let mut uri = PWSTR::null();
                let result = unsafe { args.Uri(&mut uri) }.map_err(|error| error.to_string());
                let value = take_pwstr(uri);
                result.map(|_| value)
            };
            let is_user_initiated_result = {
                let mut flag = BOOL::default();
                unsafe { args.IsUserInitiated(&mut flag) }
                    .map(|_| flag.as_bool())
                    .map_err(|error| error.to_string())
            };
            let is_user_initiated_error = is_user_initiated_result.as_ref().err().cloned();
            let plan = plan_permission_request(kind_result, uri_result, is_user_initiated_result);
            let (kind, permission, uri, is_user_initiated, should_defer, plan_failure) = match plan
            {
                PermissionRequestPlan::Deferral {
                    kind,
                    permission,
                    uri,
                    is_user_initiated,
                } => (kind, permission, uri, is_user_initiated, true, None),
                PermissionRequestPlan::DenyImmediate {
                    kind,
                    permission,
                    uri,
                    is_user_initiated,
                    failure,
                } => (kind, permission, uri, is_user_initiated, false, failure),
            };
            if let Some(error) = plan_failure {
                push_interception_failure(&events, &key, "PermissionRequested", error, false);
            }
            if let Some(error) = is_user_initiated_error {
                push_interception_failure(
                    &events,
                    &key,
                    "PermissionRequested",
                    format!("read IsUserInitiated failed: {error}"),
                    false,
                );
            }
            if !should_defer {
                let _ = deny_permission_and_report(
                    &events,
                    &key,
                    &ComPermissionDenyOps { args: &args },
                );
                push_event(
                    &events,
                    EngineEvent::PermissionRequested {
                        key: key.clone(),
                        request_id: 0,
                        kind,
                        permission,
                        uri,
                        is_user_initiated,
                    },
                );
                return Ok(());
            }
            // Fail-closed: deferring requires the v2 interface for SetHandled. Without it the
            // request is denied synchronously and reported.
            let args2 = match args.cast::<ICoreWebView2PermissionRequestedEventArgs2>() {
                Ok(args2) => args2,
                Err(error) => {
                    let _ = deny_permission_and_report(
                        &events,
                        &key,
                        &ComPermissionDenyOps { args: &args },
                    );
                    push_interception_failure(
                        &events,
                        &key,
                        "PermissionRequested",
                        format!(
                            "QueryInterface(ICoreWebView2PermissionRequestedEventArgs2) failed: {error}"
                        ),
                        false,
                    );
                    push_event(
                        &events,
                        EngineEvent::PermissionRequested {
                            key: key.clone(),
                            request_id: 0,
                            kind,
                            permission,
                            uri,
                            is_user_initiated,
                        },
                    );
                    return Ok(());
                }
            };
            if let Err(error) = unsafe { args2.SetHandled(true) } {
                let mut failure = format!("SetHandled(true) failed: {error}");
                if let Err(deny_error) =
                    unsafe { args.SetState(COREWEBVIEW2_PERMISSION_STATE_DENY) }
                {
                    failure.push_str(&format!("; SetState(DENY) failed: {deny_error}"));
                }
                push_interception_failure(&events, &key, "PermissionRequested", failure, true);
                push_event(
                    &events,
                    EngineEvent::PermissionRequested {
                        key: key.clone(),
                        request_id: 0,
                        kind,
                        permission,
                        uri,
                        is_user_initiated,
                    },
                );
                return Ok(());
            }
            let deferral = match unsafe { args.GetDeferral() } {
                Ok(deferral) => deferral,
                Err(error) => {
                    let _ = deny_permission_and_report(
                        &events,
                        &key,
                        &ComPermissionDenyOps { args: &args },
                    );
                    push_interception_failure(
                        &events,
                        &key,
                        "PermissionRequested",
                        format!("GetDeferral failed: {error}"),
                        false,
                    );
                    push_event(
                        &events,
                        EngineEvent::PermissionRequested {
                            key: key.clone(),
                            request_id: 0,
                            kind,
                            permission,
                            uri,
                            is_user_initiated,
                        },
                    );
                    return Ok(());
                }
            };
            let fallback_args = UiCom::new(args.clone());
            let fallback_events = events.clone();
            let fallback_key = key.clone();
            let fallback = Box::new(move || {
                let fallback_args = fallback_args.into_inner();
                if let Err(error) = deny_permission_with(&ComPermissionDenyOps {
                    args: &fallback_args,
                }) {
                    push_interception_failure(
                        &fallback_events,
                        &fallback_key,
                        "PermissionRequested",
                        format!("deferral fallback deny failed: {error}"),
                        true,
                    );
                }
            });
            let guard = DeferralGuard::new(WebView2Deferral(UiCom::new(deferral)), Some(fallback));
            let request_id = {
                let mut registry = permissions
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                if registry.pending.len() >= MAX_PENDING_PERMISSIONS {
                    drop(registry);
                    drop(guard);
                    push_interception_failure(
                        &events,
                        &key,
                        "PermissionRequested",
                        "pending permission request limit reached; request denied".to_owned(),
                        false,
                    );
                    push_event(
                        &events,
                        EngineEvent::PermissionRequested {
                            key: key.clone(),
                            request_id: 0,
                            kind,
                            permission,
                            uri,
                            is_user_initiated,
                        },
                    );
                    return Ok(());
                }
                registry.next_id = registry.next_id.wrapping_add(1);
                if registry.next_id == 0 {
                    registry.next_id = 1;
                }
                let request_id = registry.next_id;
                registry.pending.insert(
                    request_id,
                    PendingPermission {
                        key: key.clone(),
                        webview: Arc::clone(&webview),
                        deferral: guard,
                        args: UiCom::new(args),
                    },
                );
                request_id
            };
            push_event(
                &events,
                EngineEvent::PermissionRequested {
                    key: key.clone(),
                    request_id,
                    kind,
                    permission,
                    uri,
                    is_user_initiated,
                },
            );
            Ok(())
        }));
        unsafe { core.add_PermissionRequested(&handler, &mut token) }
            .map_err(|error| format!("add_PermissionRequested failed: {error}"))?;
    }
    {
        let key = key.to_owned();
        let events = events.clone();
        let downloads = Arc::clone(&downloads);
        let webview = Arc::clone(&webview);
        let handler = DownloadStartingEventHandler::create(Box::new(move |_sender, args| {
            let Some(args) = args else {
                return Ok(());
            };
            let operation = match unsafe { args.DownloadOperation() } {
                Ok(operation) => operation,
                Err(error) => {
                    let _ = cancel_download_and_report(
                        &events,
                        &key,
                        &ComDownloadCancelOps { args: &args },
                    );
                    push_interception_failure(
                        &events,
                        &key,
                        "DownloadStarting",
                        format!("DownloadOperation failed: {error}"),
                        false,
                    );
                    return Ok(());
                }
            };
            let url = read_pwstr_or_report(
                &events,
                &key,
                "DownloadStarting",
                "DownloadOperation Uri",
                |ptr| unsafe { operation.Uri(ptr) },
            );
            let mime = read_pwstr_or_report(
                &events,
                &key,
                "DownloadStarting",
                "DownloadOperation MimeType",
                |ptr| unsafe { operation.MimeType(ptr) },
            );
            let content_disposition = read_pwstr_or_report(
                &events,
                &key,
                "DownloadStarting",
                "DownloadOperation ContentDisposition",
                |ptr| unsafe { operation.ContentDisposition(ptr) },
            );
            let mut result_path = read_pwstr_or_report(
                &events,
                &key,
                "DownloadStarting",
                "DownloadStartingEventArgs ResultFilePath",
                |ptr| unsafe { args.ResultFilePath(ptr) },
            );
            if result_path.is_empty() {
                result_path = read_pwstr_or_report(
                    &events,
                    &key,
                    "DownloadStarting",
                    "DownloadOperation ResultFilePath",
                    |ptr| unsafe { operation.ResultFilePath(ptr) },
                );
            }
            let mut total: i64 = 0;
            if let Err(error) = unsafe { operation.TotalBytesToReceive(&mut total) } {
                push_interception_failure(
                    &events,
                    &key,
                    "DownloadStarting",
                    format!("read DownloadOperation TotalBytesToReceive failed: {error}"),
                    false,
                );
            }
            let total_bytes = if total > 0 {
                u64::try_from(total).ok()
            } else {
                None
            };
            let suggested_name = suggested_download_name(&result_path, &content_disposition);

            {
                let registry = downloads
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                if registry.pending.len() >= MAX_PENDING_DOWNLOADS {
                    drop(registry);
                    let _ = cancel_download_and_report(
                        &events,
                        &key,
                        &ComDownloadCancelOps { args: &args },
                    );
                    push_interception_failure(
                        &events,
                        &key,
                        "DownloadStarting",
                        "pending download limit reached; download cancelled".to_owned(),
                        false,
                    );
                    return Ok(());
                }
            }
            let deferral = match unsafe { args.GetDeferral() } {
                Ok(deferral) => deferral,
                Err(error) => {
                    let _ = cancel_download_and_report(
                        &events,
                        &key,
                        &ComDownloadCancelOps { args: &args },
                    );
                    push_interception_failure(
                        &events,
                        &key,
                        "DownloadStarting",
                        format!("GetDeferral failed: {error}"),
                        false,
                    );
                    return Ok(());
                }
            };
            let fallback_args = UiCom::new(args.clone());
            let fallback_events = events.clone();
            let fallback_key = key.clone();
            let fallback = Box::new(move || {
                let fallback_args = fallback_args.into_inner();
                if let Err(error) = cancel_download_with(&ComDownloadCancelOps {
                    args: &fallback_args,
                }) {
                    push_interception_failure(
                        &fallback_events,
                        &fallback_key,
                        "DownloadStarting",
                        format!("deferral fallback cancel failed: {error}"),
                        true,
                    );
                }
            });
            let guard = DeferralGuard::new(WebView2Deferral(UiCom::new(deferral)), Some(fallback));
            let download_id = {
                let mut registry = downloads
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                registry.next_id = registry.next_id.wrapping_add(1);
                if registry.next_id == 0 {
                    registry.next_id = 1;
                }
                let download_id = registry.next_id;
                registry.pending.insert(
                    download_id,
                    PendingDownload {
                        key: key.clone(),
                        webview: Arc::clone(&webview),
                        deferral: guard,
                        args: UiCom::new(args),
                        operation: Some(UiCom::new(operation)),
                    },
                );
                download_id
            };
            push_event(
                &events,
                EngineEvent::DownloadStarting {
                    key: key.clone(),
                    download_id,
                    url,
                    suggested_name,
                    mime,
                    total_bytes,
                },
            );
            Ok(())
        }));
        let mut download_token = 0i64;
        unsafe {
            core.cast::<ICoreWebView2_4>()
                .map_err(|error| format!("QueryInterface(ICoreWebView2_4) failed: {error}"))?
                .add_DownloadStarting(&handler, &mut download_token)
        }
        .map_err(|error| format!("add_DownloadStarting failed: {error}"))?;
    }
    {
        let key = key.to_owned();
        let events = events.clone();
        let handler = ProcessFailedEventHandler::create(Box::new(move |_sender, args| {
            let Some(args) = args else {
                return Ok(());
            };
            let mut kind = webview2_com::Microsoft::Web::WebView2::Win32::COREWEBVIEW2_PROCESS_FAILED_KIND::default();
            if let Err(error) = unsafe { args.ProcessFailedKind(&mut kind) } {
                push_interception_failure(
                    &events,
                    &key,
                    "ProcessFailed",
                    format!("read ProcessFailedKind failed: {error}"),
                    false,
                );
            }
            push_event(
                &events,
                EngineEvent::ProcessFailed {
                    key: key.clone(),
                    kind: kind.0,
                    kind_name: process_failed_kind_name(kind.0),
                },
            );
            Ok(())
        }));
        let mut process_token = 0i64;
        unsafe { core.add_ProcessFailed(&handler, &mut process_token) }
            .map_err(|error| format!("add_ProcessFailed failed: {error}"))?;
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    #[test]
    fn validate_web_url_allows_only_credential_free_http_https_and_blank() {
        assert!(validate_web_url("https://example.com/a").is_ok());
        assert!(validate_web_url("http://127.0.0.1:8080/").is_ok());
        assert!(validate_web_url("about:blank").is_ok());
        assert!(validate_web_url("file:///C:/Windows/win.ini").is_err());
        assert!(validate_web_url("javascript:alert(1)").is_err());
        assert!(validate_web_url("witcode-html://x/y").is_err());
        assert!(validate_web_url("not a url").is_err());
        assert!(validate_web_url("https://user:pass@example.com/").is_err());
        assert!(validate_web_url("https://user@example.com/").is_err());
        assert!(validate_web_url("https://").is_err());
        assert!(validate_web_url("https://example.com/a\nb").is_err());
    }

    #[test]
    fn screenshot_cdp_params_emit_full_page_clip_and_scale() {
        let params: serde_json::Value =
            serde_json::from_str(&screenshot_cdp_params(None)).expect("viewport params");
        assert_eq!(params["format"], json!("png"));
        assert!(params.get("clip").is_none());

        let mut clip = CaptureClip::new(0.0, 0.0, 3840.0, 2160.0);
        clip.scale = 0.5;
        clip.capture_beyond_viewport = true;
        let params: serde_json::Value =
            serde_json::from_str(&screenshot_cdp_params(Some(clip))).expect("clip params");
        assert_eq!(params["captureBeyondViewport"], json!(true));
        assert_eq!(params["fromSurface"], json!(true));
        assert_eq!(params["clip"]["width"], json!(3840.0));
        assert_eq!(params["clip"]["height"], json!(2160.0));
        assert_eq!(params["clip"]["scale"], json!(0.5));
    }

    #[test]
    fn decode_screenshot_response_reads_nested_or_flat_data() {
        let payload = base64::engine::general_purpose::STANDARD.encode(b"png-bytes");
        let nested = format!("{{\"id\":1,\"result\":{{\"data\":\"{payload}\"}}}}");
        assert_eq!(decode_screenshot_response(&nested).unwrap(), b"png-bytes");
        let flat = format!("{{\"data\":\"{payload}\"}}");
        assert_eq!(decode_screenshot_response(&flat).unwrap(), b"png-bytes");
        assert!(
            decode_screenshot_response("{\"error\":{\"message\":\"nope\"}}")
                .unwrap_err()
                .contains("nope")
        );
        assert!(decode_screenshot_response("{\"result\":{}}").is_err());
        assert!(decode_screenshot_response("not json").is_err());
    }

    #[test]
    fn preview_fallback_requires_visible_non_minimized_host_window() {
        assert_eq!(preview_fallback_visibility(Ok(true), Ok(false)), Ok(()));
        assert!(preview_fallback_visibility(Ok(false), Ok(false))
            .unwrap_err()
            .contains("hidden"));
        assert!(preview_fallback_visibility(Ok(true), Ok(true))
            .unwrap_err()
            .contains("minimized"));
        assert!(
            preview_fallback_visibility(Err("boom".to_owned()), Ok(false))
                .unwrap_err()
                .contains("visibility")
        );
        assert!(
            preview_fallback_visibility(Ok(true), Err("boom".to_owned()))
                .unwrap_err()
                .contains("minimized")
        );
    }

    #[test]
    fn event_queue_coalesces_per_key_state_and_bounds_normal_events() {
        let mut queue = EventQueueState::default();
        for event in [
            EngineEvent::TitleChanged {
                key: "tab-a".to_owned(),
                title: "title-0".to_owned(),
            },
            EngineEvent::SourceChanged {
                key: "tab-a".to_owned(),
                url: "https://one.example/".to_owned(),
            },
            EngineEvent::TitleChanged {
                key: "tab-a".to_owned(),
                title: "title-1".to_owned(),
            },
        ] {
            queue.push(event, 4);
        }
        let drained = queue.drain();
        assert_eq!(drained.len(), 2);
        assert!(matches!(
            &drained[0],
            EngineEvent::SourceChanged { key, url }
                if key == "tab-a" && url == "https://one.example/"
        ));
        assert!(matches!(
            &drained[1],
            EngineEvent::TitleChanged { key, title }
                if key == "tab-a" && title == "title-1"
        ));

        let mut bounded = EventQueueState::default();
        for index in 0..6usize {
            bounded.push(
                EngineEvent::SourceChanged {
                    key: format!("tab-{index}"),
                    url: format!("https://example.com/{index}"),
                },
                4,
            );
        }
        assert_eq!(bounded.normal.len(), 4);
        assert_eq!(bounded.dropped_normal, 2);
        assert_eq!(bounded.dropped_by_kind.get("SourceChanged"), Some(&2));
        let log = bounded.take_drop_log().expect("first drop is reported");
        assert!(log.contains("SourceChanged=2"), "{log}");
        assert!(bounded.take_drop_log().is_none());
        let keys: Vec<String> = bounded
            .drain()
            .into_iter()
            .map(|event| event.key().to_owned())
            .collect();
        assert_eq!(keys, vec!["tab-2", "tab-3", "tab-4", "tab-5"]);

        let mut disabled = EventQueueState::default();
        disabled.push(
            EngineEvent::TitleChanged {
                key: "tab-a".to_owned(),
                title: "nope".to_owned(),
            },
            0,
        );
        assert!(disabled.normal.is_empty());
    }

    #[test]
    fn fatal_events_are_isolated_from_normal_event_storms_and_drained_first() {
        let events = new_event_queue();
        push_interception_failure(
            &events,
            "tab-a",
            "WebResourceRequested",
            "SetResponse(403) failed: E_FAIL".to_owned(),
            true,
        );
        for index in 0..(MAX_QUEUED_EVENTS * 2) {
            push_event(
                &events,
                EngineEvent::TitleChanged {
                    key: format!("tab-{index}"),
                    title: format!("title-{index}"),
                },
            );
        }
        push_interception_failure(
            &events,
            "tab-b",
            "NavigationStarting",
            "non-fatal read failure".to_owned(),
            false,
        );

        let drained = drain_queue(&events);
        assert!(
            matches!(
                drained.first(),
                Some(EngineEvent::InterceptionFailed {
                    key,
                    handler: "WebResourceRequested",
                    fatal: true,
                    ..
                }) if key == "tab-a"
            ),
            "fatal event must be drained first: {drained:?}"
        );
        let fatal_count = drained
            .iter()
            .filter(|event| matches!(event, EngineEvent::InterceptionFailed { fatal: true, .. }))
            .count();
        assert_eq!(fatal_count, 1);
        let normal_count = drained.len() - 1;
        assert!(
            normal_count <= MAX_QUEUED_EVENTS,
            "normal queue must stay bounded, got {normal_count}"
        );
        assert!(drained.iter().any(|event| matches!(
            event,
            EngineEvent::TitleChanged { key, title }
                if key == "tab-2047" && title == "title-2047"
        )));
        assert!(drained.iter().any(|event| matches!(
            event,
            EngineEvent::InterceptionFailed { key, handler: "NavigationStarting", fatal: false, .. }
                if key == "tab-b"
        )));

        // Duplicate fatal failures for the same key/handler coalesce.
        push_interception_failure(
            &events,
            "tab-c",
            "NewWindowRequested",
            "first".to_owned(),
            true,
        );
        push_interception_failure(
            &events,
            "tab-c",
            "NewWindowRequested",
            "second".to_owned(),
            true,
        );
        let drained = drain_queue(&events);
        assert_eq!(drained.len(), 1);
        match &drained[0] {
            EngineEvent::InterceptionFailed { message, fatal, .. } => {
                assert_eq!(message, "second");
                assert!(*fatal);
            }
            other => panic!("unexpected event: {other:?}"),
        }
    }

    #[test]
    fn fatal_events_are_never_evicted_when_queue_exceeds_soft_cap() {
        let mut queue = EventQueueState::default();
        let total = MAX_QUEUED_FATAL_EVENTS + 5;
        for index in 0..total {
            queue.push(
                EngineEvent::InterceptionFailed {
                    key: format!("tab-{index}"),
                    handler: "WebResourceRequested",
                    message: format!("fatal-{index}"),
                    fatal: true,
                },
                MAX_QUEUED_EVENTS,
            );
        }
        assert_eq!(queue.fatal.len(), total, "no fatal event may be evicted");
        assert_eq!(queue.dropped_fatal, 0);
        assert_eq!(queue.fatal_over_cap_total, 5);
        assert_eq!(queue.pending_fatal_over_cap, 5);

        // Replacing an existing fatal (same key/handler) while over the soft cap coalesces
        // without adding an entry or incrementing the overflow counter.
        queue.push(
            EngineEvent::InterceptionFailed {
                key: format!("tab-{}", total - 1),
                handler: "WebResourceRequested",
                message: "replaced".to_owned(),
                fatal: true,
            },
            MAX_QUEUED_EVENTS,
        );
        assert_eq!(queue.fatal.len(), total);
        assert_eq!(queue.fatal_over_cap_total, 5);
        assert_eq!(queue.pending_fatal_over_cap, 5);

        let log = queue
            .take_drop_log_at(0)
            .expect("fatal overflow must be observable");
        assert!(log.contains("fatal_over_cap_total=5"), "{log}");
        assert!(queue.take_drop_log_at(1_000).is_none());

        let drained = queue.drain();
        assert_eq!(drained.len(), total);
        assert!(drained
            .iter()
            .all(|event| matches!(event, EngineEvent::InterceptionFailed { fatal: true, .. })));
        assert!(
            matches!(&drained[0], EngineEvent::InterceptionFailed { key, .. } if key == "tab-0")
        );
        assert!(matches!(
            drained.last(),
            Some(EngineEvent::InterceptionFailed { key, message, .. })
                if key == &format!("tab-{}", total - 1) && message == "replaced"
        ));

        // Same-key/handler fatal duplicates still coalesce (and never count as overflow).
        let mut coalesced = EventQueueState::default();
        for round in 0..2 {
            coalesced.push(
                EngineEvent::InterceptionFailed {
                    key: "tab-a".to_owned(),
                    handler: "NavigationStarting",
                    message: format!("round-{round}"),
                    fatal: true,
                },
                MAX_QUEUED_EVENTS,
            );
        }
        assert_eq!(coalesced.fatal.len(), 1);
        assert_eq!(coalesced.fatal_over_cap_total, 0);
    }

    #[test]
    fn drop_summary_log_is_time_throttled_and_windowed() {
        let mut queue = EventQueueState::default();
        let push_source = |queue: &mut EventQueueState, index: usize, limit: usize| {
            queue.push(
                EngineEvent::SourceChanged {
                    key: format!("tab-{index}"),
                    url: format!("https://example.com/{index}"),
                },
                limit,
            );
        };
        for index in 0..5 {
            push_source(&mut queue, index, 4);
        }
        let first = queue
            .take_drop_log_at(1_000)
            .expect("the first drop reports immediately");
        assert!(
            first.contains("dropped 1 event(s) since last report"),
            "{first}"
        );
        assert!(first.contains("SourceChanged=1"), "{first}");
        assert!(first.contains("normal_dropped_total=1"), "{first}");
        assert!(queue.dropped_by_kind.is_empty());

        // A burst of 200 more drops inside the same 5 s window must not emit any log line, even
        // though it far exceeds the old 64-drop batch trigger.
        for index in 5..205 {
            push_source(&mut queue, index, 4);
        }
        assert_eq!(queue.pending_drop_log, 200);
        assert_eq!(queue.dropped_normal, 201);
        assert!(queue.take_drop_log_at(1_001).is_none());
        assert!(queue.take_drop_log_at(5_999).is_none());

        let second = queue
            .take_drop_log_at(6_000)
            .expect("summary is due after the 5 s interval");
        assert!(
            second.contains("dropped 200 event(s) since last report"),
            "{second}"
        );
        assert!(second.contains("SourceChanged=200"), "{second}");
        assert!(second.contains("normal_dropped_total=201"), "{second}");
        assert!(second.contains("fatal_over_cap_total=0"), "{second}");
        assert!(queue.dropped_by_kind.is_empty());
        assert!(queue.take_drop_log_at(6_001).is_none());

        // Mixed event kinds in one window are aggregated in the next summary.
        for index in 0..3 {
            queue.push(
                EngineEvent::TitleChanged {
                    key: format!("title-{index}"),
                    title: "x".to_owned(),
                },
                4,
            );
        }
        for index in 0..2 {
            queue.push(
                EngineEvent::ProcessFailed {
                    key: format!("proc-{index}"),
                    kind: 1,
                    kind_name: "render-process-exited",
                },
                4,
            );
        }
        let third = queue
            .take_drop_log_at(11_000)
            .expect("second window summary is due");
        assert!(third.contains("SourceChanged=4"), "{third}");
        assert!(third.contains("TitleChanged=1"), "{third}");
        assert!(
            third.contains("dropped 5 event(s) since last report"),
            "{third}"
        );
        assert!(third.contains("normal_dropped_total=206"), "{third}");
    }

    struct MockPermissionDenyOps {
        fail_state: bool,
        fail_handled: bool,
    }

    impl PermissionDenyOps for MockPermissionDenyOps {
        fn set_state_deny(&self) -> Result<(), String> {
            if self.fail_state {
                Err("SetState(DENY) failed: E_FAIL".to_owned())
            } else {
                Ok(())
            }
        }
        fn set_handled_true(&self) -> Result<(), String> {
            if self.fail_handled {
                Err("SetHandled(true) failed: E_FAIL".to_owned())
            } else {
                Ok(())
            }
        }
    }

    #[test]
    fn permission_deny_setter_failures_are_reported_as_fatal() {
        let events = new_event_queue();
        let ok_ops = MockPermissionDenyOps {
            fail_state: false,
            fail_handled: false,
        };
        assert_eq!(
            deny_permission_and_report(&events, "tab-a", &ok_ops),
            Ok(())
        );
        assert!(drain_queue(&events).is_empty());

        for (ops, needle) in [
            (
                MockPermissionDenyOps {
                    fail_state: true,
                    fail_handled: false,
                },
                "SetState(DENY)",
            ),
            (
                MockPermissionDenyOps {
                    fail_state: false,
                    fail_handled: true,
                },
                "SetHandled(true)",
            ),
        ] {
            assert!(deny_permission_and_report(&events, "tab-a", &ops).is_err());
            let drained = drain_queue(&events);
            assert_eq!(drained.len(), 1);
            match &drained[0] {
                EngineEvent::InterceptionFailed {
                    key,
                    handler,
                    message,
                    fatal,
                } => {
                    assert_eq!(key, "tab-a");
                    assert_eq!(*handler, "PermissionRequested");
                    assert!(message.contains(needle), "{message}");
                    assert!(*fatal, "setter failures must be fatal");
                }
                other => panic!("unexpected event: {other:?}"),
            }
        }
    }

    struct MockDownloadCancelOps {
        fail_cancel: bool,
        fail_handled: bool,
    }

    impl DownloadCancelOps for MockDownloadCancelOps {
        fn set_cancel_true(&self) -> Result<(), String> {
            if self.fail_cancel {
                Err("SetCancel(true) failed: E_FAIL".to_owned())
            } else {
                Ok(())
            }
        }
        fn set_handled_true(&self) -> Result<(), String> {
            if self.fail_handled {
                Err("SetHandled(true) failed: E_FAIL".to_owned())
            } else {
                Ok(())
            }
        }
    }

    #[test]
    fn download_cancel_setter_failures_are_reported_as_fatal() {
        let events = new_event_queue();
        let ok_ops = MockDownloadCancelOps {
            fail_cancel: false,
            fail_handled: false,
        };
        assert_eq!(
            cancel_download_and_report(&events, "tab-a", &ok_ops),
            Ok(())
        );
        assert!(drain_queue(&events).is_empty());

        for (ops, needle) in [
            (
                MockDownloadCancelOps {
                    fail_cancel: true,
                    fail_handled: false,
                },
                "SetCancel(true)",
            ),
            (
                MockDownloadCancelOps {
                    fail_cancel: false,
                    fail_handled: true,
                },
                "SetHandled(true)",
            ),
        ] {
            assert!(cancel_download_and_report(&events, "tab-a", &ops).is_err());
            let drained = drain_queue(&events);
            assert_eq!(drained.len(), 1);
            match &drained[0] {
                EngineEvent::InterceptionFailed {
                    key,
                    handler,
                    message,
                    fatal,
                } => {
                    assert_eq!(key, "tab-a");
                    assert_eq!(*handler, "DownloadStarting");
                    assert!(message.contains(needle), "{message}");
                    assert!(*fatal, "setter failures must be fatal");
                }
                other => panic!("unexpected event: {other:?}"),
            }
        }
    }

    #[test]
    fn download_deferral_complete_failure_is_reported_as_fatal() {
        let events = new_event_queue();
        let ok_log = Arc::new(Mutex::new(Vec::new()));
        let mut ok_guard = mock_guard(&ok_log, Ok(()), false);
        ok_guard.disarm_fallback();
        assert_eq!(
            complete_deferral_and_report(&events, "tab-a", &mut ok_guard),
            Ok(())
        );
        assert!(drain_queue(&events).is_empty());
        assert_eq!(*ok_log.lock().unwrap(), vec!["complete"]);

        let fail_log = Arc::new(Mutex::new(Vec::new()));
        let mut fail_guard = mock_guard(&fail_log, Err("E_FAIL".to_owned()), false);
        fail_guard.disarm_fallback();
        let error = complete_deferral_and_report(&events, "tab-a", &mut fail_guard).unwrap_err();
        assert!(error.contains("E_FAIL"), "{error}");
        let drained = drain_queue(&events);
        assert_eq!(drained.len(), 1);
        match &drained[0] {
            EngineEvent::InterceptionFailed {
                key,
                handler,
                message,
                fatal,
            } => {
                assert_eq!(key, "tab-a");
                assert_eq!(*handler, "DownloadStarting");
                assert!(message.contains("deferral Complete failed"), "{message}");
                assert!(message.contains("E_FAIL"), "{message}");
                assert!(*fatal, "deferral Complete failures must be fatal");
            }
            other => panic!("unexpected event: {other:?}"),
        }
        // Complete() is attempted exactly once; a repeated call is a no-op.
        assert_eq!(
            complete_deferral_and_report(&events, "tab-a", &mut fail_guard),
            Ok(())
        );
        assert!(drain_queue(&events).is_empty());
        assert_eq!(*fail_log.lock().unwrap(), vec!["complete"]);
    }

    #[test]
    fn download_cancel_path_reports_complete_failure_as_fatal() {
        let ok_ops = MockDownloadCancelOps {
            fail_cancel: false,
            fail_handled: false,
        };
        let fail_cancel_ops = MockDownloadCancelOps {
            fail_cancel: true,
            fail_handled: false,
        };

        let events = new_event_queue();
        let ok_log = Arc::new(Mutex::new(Vec::new()));
        let mut ok_guard = mock_guard(&ok_log, Ok(()), false);
        ok_guard.disarm_fallback();
        assert_eq!(
            cancel_pending_download_with(&events, "tab-a", &ok_ops, &mut ok_guard),
            Ok(())
        );
        assert!(drain_queue(&events).is_empty());

        // Cancel setter succeeds but Complete fails: fatal event, Err returned.
        let complete_fail_log = Arc::new(Mutex::new(Vec::new()));
        let mut complete_fail_guard =
            mock_guard(&complete_fail_log, Err("E_FAIL".to_owned()), false);
        complete_fail_guard.disarm_fallback();
        assert!(
            cancel_pending_download_with(&events, "tab-a", &ok_ops, &mut complete_fail_guard)
                .is_err()
        );
        let drained = drain_queue(&events);
        assert_eq!(drained.len(), 1);
        match &drained[0] {
            EngineEvent::InterceptionFailed {
                key,
                handler,
                message,
                fatal,
            } => {
                assert_eq!(key, "tab-a");
                assert_eq!(*handler, "DownloadStarting");
                assert!(message.contains("deferral Complete failed"), "{message}");
                assert!(*fatal, "Complete failure on cancel path must be fatal");
            }
            other => panic!("unexpected event: {other:?}"),
        }

        // Cancel setter fails and Complete succeeds: setter failure is fatal.
        let cancel_fail_log = Arc::new(Mutex::new(Vec::new()));
        let mut cancel_fail_guard = mock_guard(&cancel_fail_log, Ok(()), false);
        cancel_fail_guard.disarm_fallback();
        assert!(cancel_pending_download_with(
            &events,
            "tab-b",
            &fail_cancel_ops,
            &mut cancel_fail_guard
        )
        .is_err());
        let drained = drain_queue(&events);
        assert_eq!(drained.len(), 1);
        assert!(matches!(
            &drained[0],
            EngineEvent::InterceptionFailed {
                key,
                handler: "DownloadStarting",
                message,
                fatal: true,
            } if key == "tab-b" && message.contains("SetCancel(true)")
        ));

        // Both paths fail: both reports are fatal and coalesce per (key, handler).
        let both_fail_log = Arc::new(Mutex::new(Vec::new()));
        let mut both_fail_guard = mock_guard(&both_fail_log, Err("E_COMPLETE".to_owned()), false);
        both_fail_guard.disarm_fallback();
        assert!(cancel_pending_download_with(
            &events,
            "tab-c",
            &fail_cancel_ops,
            &mut both_fail_guard
        )
        .is_err());
        let drained = drain_queue(&events);
        assert_eq!(drained.len(), 1);
        assert!(matches!(
            &drained[0],
            EngineEvent::InterceptionFailed {
                key,
                handler: "DownloadStarting",
                fatal: true,
                ..
            } if key == "tab-c"
        ));
    }

    #[test]
    fn download_resolve_errors_are_reported_as_fatal_like_permissions() {
        let events = new_event_queue();
        assert_eq!(
            report_download_resolve_result(&events, "tab-a", Ok(())),
            Ok(())
        );
        assert!(drain_queue(&events).is_empty());

        let error = report_download_resolve_result(
            &events,
            "tab-a",
            Err("resolve_download timed out after 10000 ms".to_owned()),
        )
        .unwrap_err();
        assert!(error.contains("timed out"), "{error}");
        let drained = drain_queue(&events);
        assert_eq!(drained.len(), 1);
        match &drained[0] {
            EngineEvent::InterceptionFailed {
                key,
                handler,
                message,
                fatal,
            } => {
                assert_eq!(key, "tab-a");
                assert_eq!(*handler, "DownloadStarting");
                assert!(message.contains("resolve download failed"), "{message}");
                assert!(message.contains("timed out"), "{message}");
                assert!(*fatal, "resolve timeouts/dispatch failures must be fatal");
            }
            other => panic!("unexpected event: {other:?}"),
        }
    }

    #[test]
    fn pwstr_read_failures_are_reported_as_non_fatal() {
        let events = new_event_queue();
        let value = read_pwstr_or_report(
            &events,
            "tab-a",
            "SourceChanged",
            "Source",
            |ptr| -> Result<(), String> {
                unsafe { *ptr = PWSTR::null() };
                Err("E_FAIL".to_owned())
            },
        );
        assert_eq!(value, "");
        let drained = drain_queue(&events);
        assert_eq!(drained.len(), 1);
        match &drained[0] {
            EngineEvent::InterceptionFailed {
                key,
                handler,
                message,
                fatal,
            } => {
                assert_eq!(key, "tab-a");
                assert_eq!(*handler, "SourceChanged");
                assert!(message.contains("read Source failed"), "{message}");
                assert!(message.contains("E_FAIL"), "{message}");
                assert!(!*fatal, "read failures must stay non-fatal");
            }
            other => panic!("unexpected event: {other:?}"),
        }

        let ok_value = read_pwstr_or_report(
            &events,
            "tab-a",
            "SourceChanged",
            "Source",
            |ptr| -> Result<(), String> {
                unsafe { *ptr = PWSTR::null() };
                Ok(())
            },
        );
        assert_eq!(ok_value, "");
        assert!(drain_queue(&events).is_empty());
    }

    #[derive(Clone)]
    struct MockSettings {
        calls: Arc<Mutex<Vec<String>>>,
        fail_on: Option<&'static str>,
    }

    impl MockSettings {
        fn new(fail_on: Option<&'static str>) -> Self {
            Self {
                calls: Arc::new(Mutex::new(Vec::new())),
                fail_on,
            }
        }
        fn record(&self, name: &'static str, value: bool) -> Result<(), String> {
            self.calls.lock().unwrap().push(format!("{name}={value}"));
            if self.fail_on == Some(name) {
                Err("E_FAIL".to_owned())
            } else {
                Ok(())
            }
        }
    }

    struct MockSettingsLoader {
        load_result: Result<MockSettings, String>,
    }

    impl SafeSettingsLoader for MockSettingsLoader {
        type Applier = MockSettings;
        fn load(&self) -> Result<Self::Applier, String> {
            self.load_result.clone()
        }
    }

    impl SafeSettingsApplier for MockSettings {
        fn set_default_context_menus_enabled(&self, enabled: bool) -> Result<(), String> {
            self.record("AreDefaultContextMenusEnabled", enabled)
        }
        fn set_devtools_enabled(&self, enabled: bool) -> Result<(), String> {
            self.record("AreDevToolsEnabled", enabled)
        }
        fn set_default_script_dialogs_enabled(&self, enabled: bool) -> Result<(), String> {
            self.record("AreDefaultScriptDialogsEnabled", enabled)
        }
        fn set_status_bar_enabled(&self, enabled: bool) -> Result<(), String> {
            self.record("IsStatusBarEnabled", enabled)
        }
        fn set_zoom_control_enabled(&self, enabled: bool) -> Result<(), String> {
            self.record("IsZoomControlEnabled", enabled)
        }
        fn set_host_objects_allowed(&self, allowed: bool) -> Result<(), String> {
            self.record("AreHostObjectsAllowed", allowed)
        }
        fn set_browser_accelerator_keys_enabled(&self, enabled: bool) -> Result<(), String> {
            self.record("AreBrowserAcceleratorKeysEnabled", enabled)
        }
        fn set_password_autosave_enabled(&self, enabled: bool) -> Result<(), String> {
            self.record("IsPasswordAutosaveEnabled", enabled)
        }
        fn set_general_autofill_enabled(&self, enabled: bool) -> Result<(), String> {
            self.record("IsGeneralAutofillEnabled", enabled)
        }
    }

    fn expected_safe_setting_calls(devtools_enabled: &str) -> Vec<String> {
        vec![
            "AreDefaultContextMenusEnabled=false".to_owned(),
            format!("AreDevToolsEnabled={devtools_enabled}"),
            "AreDefaultScriptDialogsEnabled=false".to_owned(),
            "IsStatusBarEnabled=false".to_owned(),
            "IsZoomControlEnabled=false".to_owned(),
            "AreHostObjectsAllowed=false".to_owned(),
            "AreBrowserAcceleratorKeysEnabled=false".to_owned(),
            "IsPasswordAutosaveEnabled=false".to_owned(),
            "IsGeneralAutofillEnabled=false".to_owned(),
        ]
    }

    #[test]
    fn safe_settings_enforce_every_default_and_fail_closed() {
        // DevTools policy is explicit for both debug (true) and release (false) configurations.
        for (devtools_enabled, expected_devtools) in [(false, "false"), (true, "true")] {
            let mock = MockSettings::new(None);
            apply_safe_settings_with_devtools(&mock, devtools_enabled).unwrap();
            assert_eq!(
                *mock.calls.lock().unwrap(),
                expected_safe_setting_calls(expected_devtools)
            );
        }

        let ok = MockSettings::new(None);
        apply_safe_settings(&ok).unwrap();
        let calls = ok.calls.lock().unwrap().clone();
        assert_eq!(
            calls,
            expected_safe_setting_calls(if cfg!(debug_assertions) {
                "true"
            } else {
                "false"
            })
        );

        for name in [
            "AreDefaultContextMenusEnabled",
            "AreDevToolsEnabled",
            "AreDefaultScriptDialogsEnabled",
            "IsStatusBarEnabled",
            "IsZoomControlEnabled",
            "AreHostObjectsAllowed",
            "AreBrowserAcceleratorKeysEnabled",
            "IsPasswordAutosaveEnabled",
            "IsGeneralAutofillEnabled",
        ] {
            let failing = MockSettings::new(Some(name));
            let error = apply_safe_settings_with_devtools(&failing, false).unwrap_err();
            assert!(error.contains(name), "{error}");
            assert!(error.contains("E_FAIL"), "{error}");
            let expected = expected_safe_setting_calls("false");
            let failing_index = expected
                .iter()
                .position(|call| call.starts_with(&format!("{name}=")))
                .unwrap();
            let calls = failing.calls.lock().unwrap().clone();
            assert_eq!(
                calls.len(),
                failing_index + 1,
                "settings after {name} must not be applied"
            );
            assert_eq!(calls.last(), expected.get(failing_index));
        }

        // Settings()/Settings3/Settings4 acquisition failures propagate before applying anything.
        let loader_failures = [
            "CoreWebView2.Settings() failed: E_FAIL",
            "QueryInterface(ICoreWebView2Settings3) failed: E_NOINTERFACE",
            "QueryInterface(ICoreWebView2Settings4) failed: E_NOINTERFACE",
        ];
        for message in loader_failures {
            let loader = MockSettingsLoader {
                load_result: Err(message.to_owned()),
            };
            let error = enforce_safe_settings(&loader).unwrap_err();
            assert!(error.contains(message), "{error}");
        }
        let loaded = MockSettings::new(None);
        let loader = MockSettingsLoader {
            load_result: Ok(loaded.clone()),
        };
        enforce_safe_settings(&loader).unwrap();
        assert_eq!(
            loaded.calls.lock().unwrap().len(),
            expected_safe_setting_calls("true").len()
        );
    }

    struct MockDeferral {
        log: Arc<Mutex<Vec<String>>>,
        complete_result: Result<(), String>,
    }

    impl DeferralHandle for MockDeferral {
        fn complete_once(&self) -> Result<(), String> {
            self.log.lock().unwrap().push("complete".to_owned());
            self.complete_result.clone()
        }
    }

    fn mock_guard(
        log: &Arc<Mutex<Vec<String>>>,
        complete_result: Result<(), String>,
        with_fallback: bool,
    ) -> DeferralGuard<MockDeferral> {
        let fallback = with_fallback.then(|| {
            let log = Arc::clone(log);
            Box::new(move || log.lock().unwrap().push("fallback".to_owned()))
                as Box<dyn FnOnce() + Send>
        });
        DeferralGuard::new(
            MockDeferral {
                log: Arc::clone(log),
                complete_result,
            },
            fallback,
        )
    }

    #[test]
    fn deferral_guard_completes_exactly_once_without_fallback() {
        let log = Arc::new(Mutex::new(Vec::new()));
        let mut guard = mock_guard(&log, Ok(()), true);
        guard.disarm_fallback();
        assert_eq!(guard.complete(), Ok(()));
        assert_eq!(guard.complete(), Ok(()));
        drop(guard);
        assert_eq!(*log.lock().unwrap(), vec!["complete"]);
    }

    #[test]
    fn deferral_guard_drop_applies_fallback_then_completes_once() {
        let log = Arc::new(Mutex::new(Vec::new()));
        drop(mock_guard(&log, Ok(()), true));
        assert_eq!(*log.lock().unwrap(), vec!["fallback", "complete"]);

        let failing_log = Arc::new(Mutex::new(Vec::new()));
        drop(mock_guard(&failing_log, Err("E_FAIL".to_owned()), true));
        assert_eq!(*failing_log.lock().unwrap(), vec!["fallback", "complete"]);

        let bare_log = Arc::new(Mutex::new(Vec::new()));
        drop(mock_guard(&bare_log, Ok(()), false));
        assert_eq!(*bare_log.lock().unwrap(), vec!["complete"]);
    }

    #[test]
    fn deferral_guard_propagates_complete_error_once() {
        let log = Arc::new(Mutex::new(Vec::new()));
        let mut guard = mock_guard(&log, Err("E_FAIL".to_owned()), true);
        guard.disarm_fallback();
        assert_eq!(guard.complete(), Err("E_FAIL".to_owned()));
        assert_eq!(guard.complete(), Ok(()));
        drop(guard);
        assert_eq!(*log.lock().unwrap(), vec!["complete"]);
    }

    #[test]
    fn cache_browsing_data_kinds_clears_only_cache_flags() {
        use webview2_com::Microsoft::Web::WebView2::Win32::{
            COREWEBVIEW2_BROWSING_DATA_KINDS_ALL_PROFILE, COREWEBVIEW2_BROWSING_DATA_KINDS_COOKIES,
            COREWEBVIEW2_BROWSING_DATA_KINDS_LOCAL_STORAGE,
        };
        let kinds = cache_browsing_data_kinds();
        let none = COREWEBVIEW2_BROWSING_DATA_KINDS::default();
        assert_ne!(kinds & COREWEBVIEW2_BROWSING_DATA_KINDS_CACHE_STORAGE, none);
        assert_ne!(kinds & COREWEBVIEW2_BROWSING_DATA_KINDS_DISK_CACHE, none);
        assert_ne!(
            kinds & COREWEBVIEW2_BROWSING_DATA_KINDS_SERVICE_WORKERS,
            none
        );
        assert_eq!(kinds & COREWEBVIEW2_BROWSING_DATA_KINDS_COOKIES, none);
        assert_eq!(kinds & COREWEBVIEW2_BROWSING_DATA_KINDS_LOCAL_STORAGE, none);
        assert_eq!(kinds & COREWEBVIEW2_BROWSING_DATA_KINDS_ALL_PROFILE, none);
    }

    #[test]
    fn resolve_data_roots_prefers_explicit_then_infers_and_dedupes() {
        let explicit = PathBuf::from(r"C:\explicit-root");
        assert_eq!(
            resolve_data_roots(
                Some(explicit.clone()),
                &[PathBuf::from(r"C:\other\default")],
                Some(PathBuf::from(r"C:\fallback")),
            )
            .unwrap(),
            vec![explicit]
        );

        let active = vec![
            PathBuf::from(r"C:\data\browser\default"),
            PathBuf::from(r"C:\data\browser\private\scope-a"),
            PathBuf::from(r"C:\data\browser\preview\scope-b"),
            PathBuf::from(r"C:\data\browser\default"),
        ];
        assert_eq!(
            resolve_data_roots(None, &active, Some(PathBuf::from(r"C:\fallback"))).unwrap(),
            vec![PathBuf::from(r"C:\data\browser")]
        );

        assert_eq!(
            resolve_data_roots(None, &[], Some(PathBuf::from(r"C:\fallback"))).unwrap(),
            vec![PathBuf::from(r"C:\fallback")]
        );
        assert!(resolve_data_roots(None, &[PathBuf::from(r"C:\unrelated")], None).is_err());
    }
}
