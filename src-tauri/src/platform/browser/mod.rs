//! G8 embedded-browser platform bridge (B1 core loop + B2 residency/download + B3
//! permissions/preview wiring).
//!
//! [`BrowserManager`] owns the pure-logic [`BrowserHost`] (tabs, owner scope, URL policy, residency
//! state machine, persistence, downloads, site permissions) plus an [`EngineSession`] that drives
//! the real WebView2 child webviews through the [`Engine`] trait (`TauriEngine` on Windows). It
//! implements the B1 core loop (`browserViewRestoreTabs`, `browserViewReportResidency`,
//! `browserViewUpdateViewport`, `browserViewAttachGuest`, `browserViewDetachGuest`,
//! `browserViewLoadUrl`, `browserViewCloseTab`, `captureBrowserGuestPage`), the B2 residency
//! methods (`browserViewPromoteDraftTabs`, `browserViewSuspendReady`, `browserViewEnsureResident`),
//! residency timers, the tab-limit budget (durable close), download decisions
//! (`onBrowserViewDownloadStarted`, progress limits, human save dialogs), the B3 permission prompt
//! flow (`onEmbeddedBrowserPermissionPrompt`, `resolveEmbeddedBrowserPermissionPrompt`), the
//! site-permission CRUD methods (`get/set/reset/clearEmbeddedBrowserSitePermissions`), and the
//! signed-preview source resolver (`resolveBrowserPreviewSource`).
//!
//! Renderer placeholders report their CSS-pixel rectangle through an extra `rect` field on
//! `browserViewUpdateViewport`; that geometry drives the native child webview bounds and (when a
//! free-size viewport is active) its zoom factor. Because the first placeholder report can race
//! ahead of tab adoption, a geometry report for an unknown tab id is cached (bounded) and reused
//! when the tab is adopted and its guest is attached.
//!
//! Blocking engine calls (WebView2 creation/navigation/capture/destroy/download resolution) are
//! executed without holding the `inner` manager lock; the lock only guards fast host/bookkeeping
//! transitions.

pub mod action;
mod agent_port;
mod chrome_crypto;
mod chrome_import;
mod clipboard;
mod downloads;
mod permission;

pub use agent_port::{
    attach_browser_agent_port, browser_tool_port, AgentPortTimeouts, TauriBrowserToolPort,
};

use std::collections::{BTreeSet, HashMap, HashSet};
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use base64::Engine as _;
use serde::Serialize;
use serde_json::{json, Map as JsonMap, Value};
use tauri::{AppHandle, Manager};
use tauri_plugin_dialog::DialogExt;
use witcode_browser::downloads::{
    validate_user_save_path, DownloadDecision, DownloadFailure, DownloadProgressAction,
    DownloadRequest, DownloadState, SaveAnswer, MAX_FILE_BYTES,
};
use witcode_browser::host::{
    sanitize_view_state_title, sanitize_view_state_url, AttachGuestParams, BrowserHistoryStep,
    BrowserHost, BrowserViewHistory, BrowserViewStatePayload, CloseTabNotification,
    GuestAttachResult, HostAction, HostEvent, NewTab, ResidencyReport, RestoreTabsRequest,
};
use witcode_browser::operation::{operation_resets_resize_baseline, resolve_operation_tab_id};
use witcode_browser::permissions::{
    validate_site_permission_origin, PermissionDecision, PermissionEvaluation, PermissionKey,
    PermissionRequest, PermissionState, PermissionStore, SitePermissionInput, VisitPermissions,
};
use witcode_browser::persistence::{SharedTabStore, SqliteTabStore};
use witcode_browser::preview_grant::PreviewGrantSigner;
use witcode_browser::residency::ResidencyState;
use witcode_browser::residency_policy::{
    select_limit_victim, CandidateRank, ResidencyCandidate, BROWSER_TAB_LIMIT,
};
use witcode_browser::tabs::{
    BrowserTab, OwnerScope, TabId, TabOrigin, ViewportSize, DRAFT_SESSION_ID,
};
use witcode_browser::url_policy::NavigationVerdict;
use witcode_browser_webview2::{
    context_data_directory, contract_permission_for_kind, Bounds, CaptureClip, ContextKind,
    CoordinatorAction, DataClearKind, DownloadResolve, Engine, EngineEvent, EngineSession,
    GuestSpec, PrepareOutcome, ProfilePermissionState, ReadyOutcome, ReleaseOutcome, SessionConfig,
    SurfaceCoordinator, SurfaceReady, SurfaceRequest, SurfaceScaleMode, SurfaceScope, ViewportMode,
};

use super::{emit_platform_event, PlatformManager};

pub use action::{
    parse_browser_action, AttachGuestArgs, BrowserAction, ClearEmbeddedDataArgs, ClipArgs,
    EmbeddedDataClearMode, EnsureResidentArgs, ExtensionBrowser, ImportChromeDataArgs,
    OpenBrowserExtensionsPageArgs, PermissionPromptAction, PermissionPromptResolveArgs,
    PlaceholderRect, PromoteDraftTabsArgs, ResidencyArgs, ResolvePermissionPromptArgs,
    RestoreTabsArgs, ScreenshotSurfaceReadyArgs, SignPreviewUrlArgs, SitePermissionResetArgs,
    SitePermissionSetArgs, SuspendReadyArgs, UpdateViewportArgs, BROWSER_METHODS,
};
use downloads::{
    ensure_agent_download_dirs, ensure_real_directory_chain, reserved_download_path_key,
    unique_download_path_reserved, PendingDownload, PendingDownloadKind,
};
use permission::{
    canonical_origin_from_uri, decision_for_prompt_action, is_site_permission_capability,
    permission_prompt_payload, permission_scope_for_owner, prompt_action_name,
    PendingPermissionEntry, PendingPermissionPrompt, PermissionResolveJob,
    MAX_PENDING_PERMISSION_REQUESTS,
};

const DEFAULT_GUEST_WIDTH: f64 = 640.0;
const DEFAULT_GUEST_HEIGHT: f64 = 480.0;
const CLIP_TOLERANCE: f64 = 0.5;
/// Upper bound on cached placeholder geometries for tab ids that have not been adopted yet.
const MAX_PENDING_SURFACES: usize = 256;
/// Default logical tab budget per window.
pub const DEFAULT_TAB_LIMIT: usize = BROWSER_TAB_LIMIT;
/// Default grace period for `browserViewSuspendReady` before main force-destroys the guest.
pub const SUSPEND_ACK_TIMEOUT_MS: u64 = 3_000;
/// Default timeout for the renderer to re-attach a restoring guest.
pub const RESTORE_ATTACH_TIMEOUT_MS: u64 = 10_000;
/// Default timeout for a pending human save dialog before the download is canceled.
pub const HUMAN_SAVE_TIMEOUT_MS: u64 = 120_000;
/// Default timeout for an embedded-browser permission prompt before it is dismissed/denied.
pub const PERMISSION_PROMPT_TIMEOUT_MS: u64 = 20_000;
/// Size in bytes of the persisted `witcode-html://` preview signing key.
pub const PREVIEW_SIGNING_KEY_BYTES: usize = 32;
/// Maximum attempts to delete a terminal/canceled agent download file that is still locked.
const MAX_DELETE_RETRIES: u8 = 10;
/// Default lifetime of a signed preview URL produced by browserViewLoadUrl (1 hour).
pub const PREVIEW_URL_TTL_SECS: u64 = 3_600;
/// Upper bound accepted by BrowserManager::sign_browser_preview_url (24 hours).
pub const MAX_PREVIEW_URL_TTL_SECS: u64 = 86_400;
/// Upper bound on a screenshot-surface prepare timeout accepted from callers (60 seconds).
const MAX_SCREENSHOT_SURFACE_TIMEOUT_MS: u64 = 60_000;

type EventEmitter = Box<dyn Fn(&str, Value) + Send + Sync>;
type SharedEngine = Arc<dyn Engine>;
type SharedSession = Arc<EngineSession<SharedEngine>>;

/// Native WebView2 history commands exposed through the platform bridge.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum NativeHistoryAction {
    Back,
    Forward,
    Reload,
    Stop,
}

/// Completion callback handed to the save-dialog hook (`Some(path)` = chosen, `None` = canceled).
pub type SaveDialogResponder = Box<dyn FnOnce(Option<PathBuf>) + Send + Sync>;
/// Save-dialog hook: `(suggested_name, respond)`; production opens the native dialog, tests inject
/// a seam without showing any UI.
pub type SaveDialog = Box<dyn Fn(String, SaveDialogResponder) + Send + Sync>;

/// Configuration for [`BrowserManager`].
#[derive(Clone)]
pub struct BrowserConfig {
    /// Root directory for WebView2 user data directories (`default/`, `private/<scope>/`,
    /// `preview/<scope>/`), `tabs.sqlite3`, and agent downloads under `downloads/`.
    pub data_root: PathBuf,
    /// Overrides the trusted window label (tests that do not create the production `main` window).
    pub window_label: Option<String>,
    /// Tab shell persistence store; `None` runs memory-only.
    pub tab_store: Option<SharedTabStore>,
    pub session_config: SessionConfig,
    /// Logical tab budget per window (`residency_policy::BROWSER_TAB_LIMIT` in production).
    pub tab_limit: usize,
    /// Grace period (ms) for the renderer to acknowledge `onBrowserViewSuspend`.
    pub suspend_ack_timeout_ms: u64,
    /// Timeout (ms) for the renderer to attach the restarted guest after `onBrowserViewRestore`.
    pub restore_attach_timeout_ms: u64,
    /// Timeout (ms) for a pending human save dialog before the download is canceled.
    pub human_save_timeout_ms: u64,
    /// JSON-backed site permission store path (`{data_root}/site-permissions.json` in production);
    /// `None` keeps site permissions memory-only.
    pub permission_store_path: Option<PathBuf>,
    /// Preview grant HMAC key file path (`{data_root}/preview-signing.key` in production); `None`
    /// disables preview verification (`resolveBrowserPreviewSource` returns `null`).
    pub preview_signing_key_path: Option<PathBuf>,
    /// Timeout (ms) for a pending permission prompt before it is denied and dismissed (no record).
    pub permission_prompt_timeout_ms: u64,
    /// Mirrors `embeddedBrowserAllowInsecureCertificates` (default `false`). When enabled the
    /// WebView2 guests are created with `--ignore-certificate-errors`, which disables TLS
    /// certificate validation for every embedded-browser guest; production reads the bootstrap
    /// setting once at startup.
    pub allow_insecure_certificates: bool,
}

impl BrowserConfig {
    /// Production configuration: `{app_data_dir}/browser` plus SQLite tab persistence. If the
    /// SQLite store cannot be opened the bridge degrades to memory-only persistence and logs it.
    pub fn production(app: &AppHandle) -> Self {
        let data_root = app
            .path()
            .app_data_dir()
            .map(|dir| dir.join("browser"))
            .unwrap_or_else(|_| std::env::temp_dir().join("witcode-browser-data"));
        if let Err(error) = std::fs::create_dir_all(&data_root) {
            eprintln!("witcode: failed to create browser data directory: {error}");
        }
        let tab_store: Option<SharedTabStore> = match SqliteTabStore::open(
            data_root.join("tabs.sqlite3"),
        ) {
            Ok(store) => Some(Arc::new(store)),
            Err(error) => {
                eprintln!(
                        "witcode: browser tab persistence unavailable (open tabs.sqlite3 failed: {error}); tabs will not survive restart"
                    );
                None
            }
        };
        let permission_store_path = Some(data_root.join("site-permissions.json"));
        let preview_signing_key_path = Some(data_root.join("preview-signing.key"));
        Self {
            data_root,
            window_label: None,
            tab_store,
            session_config: SessionConfig::default(),
            tab_limit: DEFAULT_TAB_LIMIT,
            suspend_ack_timeout_ms: SUSPEND_ACK_TIMEOUT_MS,
            restore_attach_timeout_ms: RESTORE_ATTACH_TIMEOUT_MS,
            human_save_timeout_ms: HUMAN_SAVE_TIMEOUT_MS,
            permission_store_path,
            preview_signing_key_path,
            permission_prompt_timeout_ms: PERMISSION_PROMPT_TIMEOUT_MS,
            allow_insecure_certificates: bootstrap_allow_insecure_certificates(),
        }
    }
}

/// Picks the trusted window label for owner scopes: the production `main` window when present,
/// otherwise the first existing window label (sorted), falling back to `main`.
pub fn trusted_window_label(app: &AppHandle) -> String {
    if app.get_window("main").is_some() {
        return "main".to_owned();
    }
    let mut labels: Vec<String> = app.windows().keys().cloned().collect();
    labels.sort();
    labels
        .into_iter()
        .next()
        .unwrap_or_else(|| "main".to_owned())
}

/// Residency handshake timer keyed by tab id.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ResidencyTimer {
    /// Waiting for `browserViewSuspendReady { generation }` after `onBrowserViewSuspend`; expires
    /// into `suspend_timed_out` (force destroy).
    SuspendReady { generation: u64, deadline_ms: u64 },
    /// Waiting for `browserViewAttachGuest { residencyGeneration }` after `onBrowserViewRestore`;
    /// expires into `restore_timed_out` (back to suspended shell).
    Attach { generation: u64, deadline_ms: u64 },
}

impl ResidencyTimer {
    fn deadline_ms(self) -> u64 {
        match self {
            Self::SuspendReady { deadline_ms, .. } | Self::Attach { deadline_ms, .. } => {
                deadline_ms
            }
        }
    }
}

struct BrowserInner {
    host: BrowserHost,
    session: SharedSession,
    /// Last placeholder geometry reported for each tab (including tabs not adopted yet).
    surfaces: HashMap<String, PlaceholderRect>,
    /// webContents id currently backed by a native WebView2 child webview per tab.
    native_guests: HashMap<String, i64>,
    /// Tabs with a native guest create/attach currently in flight off-lock. `ResidencyTimer::Attach`
    /// expiry is deferred for these keys so a slow native create cannot time out the restore it is
    /// completing.
    attaching: HashSet<String>,
    /// Destroy attempts that failed; retried by the event pump without clobbering newer guests.
    pending_destroys: HashMap<String, u64>,
    /// Suspend-ack / restore-attach deadlines per tab.
    residency_timers: HashMap<String, ResidencyTimer>,
    /// Engine downloads currently awaiting progress/terminal events or a human save decision.
    pending_downloads: HashMap<u64, PendingDownload>,
    /// Reserved agent download target paths (case-folded on Windows) for in-flight downloads.
    reserved_download_paths: HashSet<String>,
    /// Agent download files that must be deleted but were still held open; retried by `poll`.
    deferred_deletes: HashMap<String, (PathBuf, u8)>,
    /// Pending permission prompts keyed by renderer-facing `requestId` (UUID v4).
    pending_permissions: HashMap<String, PendingPermissionPrompt>,
    /// Per-tab in-memory visit permissions (`allow-session`), dropped on navigation/close/detach.
    visit_permissions: HashMap<TabId, VisitPermissions>,
    /// Last activity timestamp (wall-clock ms) per tab, used by the tab budget victim ordering.
    last_activity: HashMap<String, u64>,
    /// Advisory screenshot-surface leases/queue (prepare/ready/release handshake).
    screenshot_surface: SurfaceCoordinator,
    /// Agent-created tabs whose `onBrowserViewReady` was emitted before the renderer attached;
    /// the attach-time ready candidate for these tabs is suppressed so it is emitted once.
    pre_ready_tabs: HashSet<String>,
    /// Engine navigation start/completion counters per tab for agent tool waits.
    nav_progress: HashMap<String, agent_port::NavigationProgress>,
    /// Per-tab locks serializing concurrent agent tool operations on the same tab.
    agent_locks: HashMap<String, Arc<Mutex<()>>>,
    /// Last emitted `onBrowserViewState` content per tab (dedupe metadata bursts).
    last_view_state: HashMap<String, EmittedViewState>,
}

/// Content snapshot of the last emitted `onBrowserViewState` for one tab. `activate` only forces
/// a new emission when a later command explicitly requests activation for unchanged content.
#[derive(Clone, Debug, PartialEq, Eq)]
struct EmittedViewState {
    url: Option<String>,
    title: Option<String>,
    loading: bool,
    can_go_back: bool,
    can_go_forward: bool,
    activate: bool,
}

/// Clears a tab's in-flight native attach marker on every exit path of `attach_guest`
/// (success, create/destroy failure, final host rejection) without holding the manager lock
/// while the native guest is created.
struct AttachingGuard<'a> {
    manager: &'a BrowserManager,
    key: String,
}

impl Drop for AttachingGuard<'_> {
    fn drop(&mut self) {
        let mut inner = self.manager.lock_inner();
        inner.attaching.remove(&self.key);
    }
}

/// Snapshot of a guest surface sync captured under the manager lock and applied outside it.
struct SurfaceTarget {
    session: SharedSession,
    key: String,
    bounds: Bounds,
    zoom: f64,
    visible: bool,
}

struct DrainJob {
    session: SharedSession,
    key: String,
    generation: u64,
}

struct DownloadCancelJob {
    session: SharedSession,
    key: String,
    download_id: u64,
    /// Agent target path to delete after cancellation (partial/terminal leftovers).
    cleanup_path: Option<PathBuf>,
}

/// Serializes emission of renderer events with the order in which the host state transitions
/// that produced them were committed. `collect_drain` acquires a ticket while still holding the
/// manager lock (the host-mutation order); `finish_drain` waits for its turn before emitting
/// close/transition events outside the lock. Tickets dropped without finishing advance the queue
/// so an early return can never deadlock later emitters.
#[derive(Default)]
struct EventOrder {
    state: Mutex<EventOrderState>,
    ready: Condvar,
}

#[derive(Default)]
struct EventOrderState {
    next_ticket: u64,
    now_serving: u64,
    completed: BTreeSet<u64>,
}

impl EventOrder {
    fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }

    fn acquire(self: &Arc<Self>) -> DrainTicket {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let ticket = state.next_ticket;
        state.next_ticket = state.next_ticket.saturating_add(1);
        DrainTicket {
            order: Arc::clone(self),
            ticket,
            finished: false,
        }
    }

    fn wait_turn(&self, ticket: u64) {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        loop {
            let serving = state.now_serving;
            if serving == ticket {
                break;
            }
            state = self
                .ready
                .wait(state)
                .unwrap_or_else(|poisoned| poisoned.into_inner());
        }
    }

    fn complete(&self, ticket: u64) {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        state.completed.insert(ticket);
        loop {
            let serving = state.now_serving;
            if !state.completed.remove(&serving) {
                break;
            }
            state.now_serving = serving.saturating_add(1);
        }
        self.ready.notify_all();
    }
}

struct DrainTicket {
    order: Arc<EventOrder>,
    ticket: u64,
    finished: bool,
}

impl DrainTicket {
    fn wait_turn(&self) {
        self.order.wait_turn(self.ticket);
    }

    fn finish(mut self) {
        self.order.complete(self.ticket);
        self.finished = true;
    }
}

impl Drop for DrainTicket {
    fn drop(&mut self) {
        if !self.finished {
            self.order.complete(self.ticket);
        }
    }
}

#[derive(Default)]
struct PendingDrain {
    destroys: Vec<DrainJob>,
    close_notifications: Vec<CloseTabNotification>,
    events: Vec<(String, Value)>,
    download_cancels: Vec<DownloadCancelJob>,
    permission_denies: Vec<PermissionResolveJob>,
    surface_actions: Vec<CoordinatorAction>,
    /// Assigned under the manager lock once this drain has events/close notifications to emit.
    ticket: Option<DrainTicket>,
}

/// Optional owner-scope fields accepted while auto-adopting an unknown logical tab.
struct AdoptScope<'a> {
    workspace_key: Option<&'a str>,
    remote_session_id: Option<&'a str>,
    session_id: Option<&'a str>,
    /// Initial display facts seeded into the freshly adopted logical tab so the first
    /// `browserViewReportResidency` does not fabricate a background→visible transition event.
    selected: bool,
    visible: bool,
    current_task: bool,
}

/// Result of evaluating one `EngineEvent::DownloadStarting` against `DownloadManager`.
enum DownloadStartOutcome {
    Cancel {
        reason: String,
    },
    /// Agent download accepted by `DownloadManager`; the target path still has to be prepared
    /// and reserved outside the manager lock.
    AgentNeedsPath {
        tab_id: TabId,
        record_id: u64,
        name: String,
        web_contents_id: i64,
    },
    HumanSave {
        request_id: u64,
        name: String,
        web_contents_id: i64,
    },
}

/// How browserViewLoadUrl should drive the engine after the policy accepted the target.
enum PreviewNavigation {
    Navigate(String),
    Preview {
        file_url: String,
        source_path: PathBuf,
        expires_at: u64,
    },
}

/// Outcome of evaluating one `EngineEvent::PermissionRequested`.
enum PermissionFlow {
    /// Answer the engine immediately (allow/deny) without a prompt.
    Resolve {
        job: PermissionResolveJob,
        allow: bool,
        source: &'static str,
    },
    /// Emit `onEmbeddedBrowserPermissionPrompt` and wait for the renderer/timeout.
    Emit(Value),
    /// The request was merged into an existing pending prompt with unchanged prompt fields.
    Nothing,
}

/// `onBrowserViewOperation` payload (`platform.ts` `BrowserViewOperationPayload`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct BrowserViewOperationPayload {
    pub workspace_key: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub remote_session_id: Option<String>,
    pub session_id: String,
    pub tab_id: String,
    pub browser_id: String,
    pub browser_generation: u64,
    pub resets_resize_baseline: bool,
}

/// `onBrowserViewVisibility` payload (`platform.ts:1214-1224`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct BrowserViewVisibilityPayload {
    pub visible: bool,
    pub workspace_key: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub remote_session_id: Option<String>,
    pub session_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tab_id: Option<String>,
    pub browser_id: String,
    pub browser_generation: u64,
}

/// Managed Tauri state implementing the embedded-browser bridge methods.
pub struct BrowserManager {
    inner: Arc<Mutex<BrowserInner>>,
    event_order: Arc<EventOrder>,
    /// Serializes site-permission CRUD + engine profile-permission synchronization so a failed
    /// engine update can roll the store back without a concurrent mutation interleaving.
    permission_sync: Mutex<()>,
    capturing: Mutex<HashSet<i64>>,
    /// Per-tab locks serializing guest lifecycle operations (attach/detach/close/load) without
    /// blocking operations on other tabs.
    guest_locks: Mutex<HashMap<String, Arc<Mutex<()>>>>,
    emit: EventEmitter,
    trusted_window: String,
    data_root: PathBuf,
    tab_limit: usize,
    suspend_ack_timeout_ms: u64,
    restore_attach_timeout_ms: u64,
    human_save_timeout_ms: u64,
    permission_prompt_timeout_ms: u64,
    save_dialog: SaveDialog,
}

impl BrowserManager {
    /// Production constructor: real [`witcode_browser_webview2::TauriEngine`] + platform event
    /// emission through `PlatformManager` + native save dialog.
    pub fn new(app: AppHandle, config: BrowserConfig) -> Self {
        let trusted_window = config
            .window_label
            .clone()
            .unwrap_or_else(|| trusted_window_label(&app));
        let emit_app = app.clone();
        let emit: EventEmitter = Box::new(move |event, payload| {
            let manager = emit_app.state::<PlatformManager>();
            emit_platform_event(&emit_app, &manager, event, payload);
        });
        let engine: SharedEngine = Arc::new(
            witcode_browser_webview2::TauriEngine::new(app.clone())
                .with_data_root(config.data_root.clone())
                .with_allow_insecure_certificates(config.allow_insecure_certificates),
        );
        let dialog_app = app.clone();
        let dialog_window = trusted_window.clone();
        let save_dialog = move |name: String, respond: SaveDialogResponder| {
            let app = dialog_app.clone();
            let mut builder = app.dialog().file().set_file_name(&name);
            if let Some(window) = app.get_webview_window(&dialog_window) {
                builder = builder.set_parent(&window);
            }
            builder.save_file(move |path| {
                let chosen = path.and_then(|path| path.into_path().ok());
                respond(chosen);
            });
        };
        Self::with_engine(engine, config, trusted_window, emit).with_save_dialog(save_dialog)
    }

    /// Constructor injecting an arbitrary engine and event sink (unit tests / integration tests).
    ///
    /// The default save-dialog hook cancels every human download (no UI seam exists); tests inject
    /// one with [`Self::with_save_dialog`].
    pub fn with_engine(
        engine: Arc<dyn Engine>,
        config: BrowserConfig,
        trusted_window: String,
        emit: impl Fn(&str, Value) + Send + Sync + 'static,
    ) -> Self {
        let mut host = BrowserHost::new();
        if let Some(store) = config.tab_store.clone() {
            host = host.with_tab_store(store);
        }
        if let Some(path) = config.permission_store_path.as_ref() {
            match PermissionStore::open(path) {
                Ok(store) => host = host.with_permissions(store),
                Err(error) => {
                    // Fail closed: an unreadable/corrupt file falls back to an empty in-memory
                    // store (every request asks again) and the bad file is never overwritten.
                    eprintln!(
                        "witcode: browser site permissions unavailable (open failed: {}); using in-memory store",
                        sanitize_log_text(&error.to_string())
                    );
                }
            }
        }
        if let Some(path) = config.preview_signing_key_path.as_ref() {
            match load_or_create_preview_signer(path) {
                Ok(signer) => host = host.with_preview_signer(signer),
                Err(error) => {
                    // Fail closed: no signer means every preview verification returns `null`.
                    eprintln!(
                        "witcode: browser preview signing unavailable: {}",
                        sanitize_log_text(&error)
                    );
                }
            }
        }
        let session = Arc::new(EngineSession::new(engine, config.session_config));
        Self {
            inner: Arc::new(Mutex::new(BrowserInner {
                host,
                session,
                surfaces: HashMap::new(),
                native_guests: HashMap::new(),
                attaching: HashSet::new(),
                pending_destroys: HashMap::new(),
                residency_timers: HashMap::new(),
                pending_downloads: HashMap::new(),
                reserved_download_paths: HashSet::new(),
                deferred_deletes: HashMap::new(),
                pending_permissions: HashMap::new(),
                visit_permissions: HashMap::new(),
                last_activity: HashMap::new(),
                screenshot_surface: SurfaceCoordinator::new(),
                pre_ready_tabs: HashSet::new(),
                nav_progress: HashMap::new(),
                agent_locks: HashMap::new(),
                last_view_state: HashMap::new(),
            })),
            event_order: EventOrder::new(),
            permission_sync: Mutex::new(()),
            capturing: Mutex::new(HashSet::new()),
            guest_locks: Mutex::new(HashMap::new()),
            emit: Box::new(emit),
            trusted_window,
            data_root: config.data_root,
            tab_limit: config.tab_limit,
            suspend_ack_timeout_ms: config.suspend_ack_timeout_ms,
            restore_attach_timeout_ms: config.restore_attach_timeout_ms,
            human_save_timeout_ms: config.human_save_timeout_ms,
            permission_prompt_timeout_ms: config.permission_prompt_timeout_ms,
            save_dialog: Box::new(|_name: String, respond: SaveDialogResponder| respond(None)),
        }
    }

    /// Replaces the human download save-dialog hook (tests inject a seam; production keeps the
    /// native dialog from [`Self::new`]).
    pub fn with_save_dialog(
        mut self,
        dialog: impl Fn(String, SaveDialogResponder) + Send + Sync + 'static,
    ) -> Self {
        self.save_dialog = Box::new(dialog);
        self
    }

    pub fn trusted_window(&self) -> &str {
        &self.trusted_window
    }

    fn lock_inner(&self) -> MutexGuard<'_, BrowserInner> {
        self.inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn guest_op_lock(&self, key: &str) -> Arc<Mutex<()>> {
        let mut locks = self
            .guest_locks
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        Arc::clone(
            locks
                .entry(key.to_owned())
                .or_insert_with(|| Arc::new(Mutex::new(()))),
        )
    }

    fn emit_event(&self, event: &str, payload: Value) {
        (self.emit)(event, payload);
    }

    fn owner_scope(
        &self,
        workspace_key: &str,
        remote_session_id: Option<&str>,
        session_id: &str,
    ) -> Result<OwnerScope, String> {
        OwnerScope::new(
            self.trusted_window.clone(),
            workspace_key,
            remote_session_id.map(str::to_owned),
            session_id,
        )
        .map_err(|error| format!("invalid owner scope: {error}"))
    }

    /// Executes one parsed browser action synchronously (callers on async workers must use
    /// `spawn_blocking`, because WebView2 calls wait on the UI thread).
    pub fn execute(&self, action: BrowserAction) -> Result<Value, String> {
        match action {
            BrowserAction::RestoreTabs(args) => self.restore_tabs(args),
            BrowserAction::ReportResidency(args) => self.report_residency(args),
            BrowserAction::UpdateViewport(args) => self.update_viewport(args),
            BrowserAction::AttachGuest(args) => self.attach_guest(args),
            BrowserAction::DetachGuest {
                key,
                web_contents_id,
            } => self.detach_guest(&key, web_contents_id),
            BrowserAction::LoadUrl {
                web_contents_id,
                url,
            } => self.load_url(web_contents_id, &url),
            BrowserAction::GoBack { web_contents_id } => self.go_back(web_contents_id),
            BrowserAction::GoForward { web_contents_id } => self.go_forward(web_contents_id),
            BrowserAction::Reload { web_contents_id } => self.reload(web_contents_id),
            BrowserAction::Stop { web_contents_id } => self.stop(web_contents_id),
            BrowserAction::GetViewState { web_contents_id } => self.get_view_state(web_contents_id),
            BrowserAction::CloseTab {
                tab_id,
                workspace_key,
                remote_session_id,
                session_id,
            } => self.close_tab(
                &tab_id,
                &workspace_key,
                remote_session_id.as_deref(),
                &session_id,
            ),
            BrowserAction::CaptureGuestPage {
                web_contents_id,
                clip,
            } => Ok(self.capture_guest_page(web_contents_id, clip)),
            BrowserAction::PromoteDraftTabs(args) => self.promote_draft_tabs(args),
            BrowserAction::SuspendReady(args) => self.suspend_ready(args),
            BrowserAction::EnsureResident(args) => self.ensure_resident(args),
            BrowserAction::ResolvePermissionPrompt(args) => self.resolve_permission_prompt(args),
            BrowserAction::GetSitePermissions => self.get_site_permissions(),
            BrowserAction::SetSitePermission(args) => self.site_permission_set(args),
            BrowserAction::ResetSitePermission(args) => self.site_permission_reset(args),
            BrowserAction::ClearSitePermissions => self.site_permissions_clear(),
            BrowserAction::ResolvePreviewSource { url } => self.resolve_preview_source(&url),
            BrowserAction::SignPreviewUrl(args) => self.sign_preview_url(args),
            BrowserAction::ScreenshotSurfaceReady(args) => self.screenshot_surface_ready(args),
            BrowserAction::ClearEmbeddedData(args) => self.clear_embedded_browser_data(args),
            BrowserAction::ImportChromeData(args) => self.import_chrome_browser_data(args),
            BrowserAction::OpenBrowserExtensionsPage(args) => {
                self.open_browser_extensions_page(args)
            }
            BrowserAction::OpenChromeExtensionDirectory => self.open_chrome_extension_directory(),
        }
    }

    // ---- host action / notification plumbing -------------------------------------------------

    /// Removes and returns pending engine downloads for `tab_id` as cancellation jobs.
    fn take_tab_download_cancels(
        inner: &mut BrowserInner,
        tab_id: &TabId,
    ) -> Vec<DownloadCancelJob> {
        let key = tab_id.as_str().to_owned();
        let ids: Vec<u64> = inner
            .pending_downloads
            .iter()
            .filter(|(_, pending)| pending.key == key)
            .map(|(download_id, _)| *download_id)
            .collect();
        if ids.is_empty() {
            return Vec::new();
        }
        let session = Arc::clone(&inner.session);
        ids.into_iter()
            .filter_map(|download_id| Self::release_pending_download(inner, download_id))
            .map(|pending| DownloadCancelJob {
                session: Arc::clone(&session),
                key: pending.key,
                download_id: pending.download_id,
                cleanup_path: pending.path,
            })
            .collect()
    }

    /// Removes a pending download entry and releases its reserved target path.
    fn release_pending_download(
        inner: &mut BrowserInner,
        download_id: u64,
    ) -> Option<PendingDownload> {
        let pending = inner.pending_downloads.remove(&download_id)?;
        if let Some(path) = &pending.path {
            inner
                .reserved_download_paths
                .remove(&reserved_download_path_key(path));
        }
        Some(pending)
    }

    /// Removes every pending permission prompt entry belonging to `tab_id` (fail-closed deny) and
    /// drops the tab's visit permissions. Prompts shared with other tabs stay alive without this
    /// tab's entries.
    fn take_tab_permission_denials(
        inner: &mut BrowserInner,
        tab_id: &TabId,
    ) -> Vec<PermissionResolveJob> {
        let key = tab_id.as_str();
        let session = Arc::clone(&inner.session);
        let mut jobs = Vec::new();
        let mut empty_prompts = Vec::new();
        for (request_id, pending) in inner.pending_permissions.iter_mut() {
            let mut retained = Vec::with_capacity(pending.entries.len());
            for entry in pending.entries.drain(..) {
                if entry.tab_id == *tab_id || entry.key == key {
                    jobs.push(PermissionResolveJob {
                        session: Arc::clone(&session),
                        key: entry.key,
                        engine_request_id: entry.engine_request_id,
                        allow: false,
                    });
                } else {
                    retained.push(entry);
                }
            }
            pending.entries = retained;
            if pending.entries.is_empty() {
                empty_prompts.push(request_id.clone());
            }
        }
        for request_id in empty_prompts {
            inner.pending_permissions.remove(&request_id);
        }
        inner.visit_permissions.remove(tab_id);
        jobs
    }

    /// Collects host actions/events under the manager lock. Engine destruction, download
    /// resolution and event emission are deferred to [`Self::finish_drain`] so they run without
    /// holding the lock.
    fn collect_drain(&self, inner: &mut BrowserInner) -> PendingDrain {
        let actions = inner.host.drain_actions();
        let events = inner.host.drain_events();
        let now_ms = unix_millis();
        let mut pending = PendingDrain::default();
        for action in actions {
            match action {
                HostAction::DestroyGuest { tab_id, .. } => {
                    let key = tab_id.as_str().to_owned();
                    // Destroying a guest cancels its timers, pending downloads and pending
                    // permission prompts (fail-closed deny) for the tab, and drops the
                    // agent-port bookkeeping (ready suppression, navigation counters, tab
                    // lock and activity) just like the explicit close path.
                    inner.residency_timers.remove(&key);
                    inner.last_activity.remove(&key);
                    inner.pre_ready_tabs.remove(&key);
                    inner.nav_progress.remove(&key);
                    inner.agent_locks.remove(&key);
                    inner.last_view_state.remove(&key);
                    pending
                        .download_cancels
                        .extend(Self::cancel_tab_downloads(inner, &tab_id));
                    pending
                        .permission_denies
                        .extend(Self::take_tab_permission_denials(inner, &tab_id));
                    pending
                        .surface_actions
                        .extend(inner.screenshot_surface.cancel_for_tab(key.as_str()));
                    match inner.session.guest_generation(&key) {
                        Some(generation) => pending.destroys.push(DrainJob {
                            session: Arc::clone(&inner.session),
                            key,
                            generation,
                        }),
                        None => {
                            inner.native_guests.remove(&key);
                            inner.surfaces.remove(&key);
                        }
                    }
                }
                HostAction::AwaitSuspendReady { tab_id, generation } => {
                    inner.residency_timers.insert(
                        tab_id.as_str().to_owned(),
                        ResidencyTimer::SuspendReady {
                            generation,
                            deadline_ms: now_ms.saturating_add(self.suspend_ack_timeout_ms),
                        },
                    );
                }
                HostAction::AwaitAttach { tab_id, generation } => {
                    inner.residency_timers.insert(
                        tab_id.as_str().to_owned(),
                        ResidencyTimer::Attach {
                            generation,
                            deadline_ms: now_ms.saturating_add(self.restore_attach_timeout_ms),
                        },
                    );
                }
                HostAction::CancelRestoreTimer { tab_id } => {
                    if matches!(
                        inner.residency_timers.get(tab_id.as_str()),
                        Some(ResidencyTimer::Attach { .. })
                    ) {
                        inner.residency_timers.remove(tab_id.as_str());
                    }
                }
            }
        }
        for event in events {
            match event {
                HostEvent::BrowserViewCloseTab(notification) => {
                    pending.close_notifications.push(notification);
                }
                HostEvent::BrowserViewSuspend(payload) => {
                    Self::queue_serialized_event(
                        &mut pending,
                        "onBrowserViewSuspend",
                        serde_json::to_value(&payload),
                    );
                }
                HostEvent::BrowserViewRestore(payload) => {
                    Self::queue_serialized_event(
                        &mut pending,
                        "onBrowserViewRestore",
                        serde_json::to_value(&payload),
                    );
                }
            }
        }
        if !pending.close_notifications.is_empty()
            || !pending.events.is_empty()
            || !pending.surface_actions.is_empty()
        {
            pending.ticket = Some(self.event_order.acquire());
        }
        pending
    }

    fn queue_serialized_event(
        pending: &mut PendingDrain,
        event: &str,
        payload: Result<Value, serde_json::Error>,
    ) {
        match payload {
            Ok(value) => pending.events.push((event.to_owned(), value)),
            Err(error) => eprintln!("witcode: failed to serialize {event} payload: {error}"),
        }
    }

    fn finish_drain(&self, pending: PendingDrain) {
        let PendingDrain {
            destroys,
            close_notifications,
            events,
            download_cancels,
            permission_denies,
            surface_actions,
            ticket,
        } = pending;
        for job in permission_denies {
            self.resolve_permission_job(job);
        }
        for job in download_cancels {
            if let Err(error) =
                job.session
                    .resolve_download(&job.key, job.download_id, DownloadResolve::Cancel)
            {
                eprintln!(
                    "witcode: browser download cancel failed for tab {}: {}",
                    job.key,
                    sanitize_log_text(&error.to_string())
                );
            }
            if let Some(path) = job.cleanup_path.as_deref() {
                self.cleanup_agent_download_file(path);
            }
        }
        for job in destroys {
            self.complete_destroy(job);
        }
        match ticket {
            Some(ticket) => {
                // Emit in host-mutation order: state transitions from an earlier lock holder
                // always reach the renderer before later same-generation transitions.
                ticket.wait_turn();
                for notification in close_notifications {
                    self.emit_close_tab(notification);
                }
                for (event, payload) in events {
                    self.emit_event(&event, payload);
                }
                self.emit_surface_actions(surface_actions);
                ticket.finish();
            }
            None => {
                debug_assert!(close_notifications.is_empty() && events.is_empty());
                self.emit_surface_actions(surface_actions);
            }
        }
    }

    /// Emits queued `onBrowserViewReady` candidates (only after a native guest was created).
    /// Candidates for tabs whose ready event was already emitted before attach (agent open) are
    /// dropped so each tab receives `onBrowserViewReady` exactly once. Each emitted ready
    /// notification is followed by the authoritative `onBrowserViewState` snapshot.
    fn emit_ready_notifications(&self) {
        let payloads = {
            let mut inner = self.lock_inner();
            let mut payloads = inner.host.drain_ready_notifications();
            let pre_ready = &mut inner.pre_ready_tabs;
            payloads.retain(|payload| !pre_ready.remove(payload.tab_id.as_str()));
            payloads
        };
        for payload in payloads {
            let tab_id = payload.tab_id.clone();
            let activate = payload.activate;
            match serde_json::to_value(&payload) {
                Ok(value) => self.emit_event("onBrowserViewReady", value),
                Err(error) => {
                    eprintln!("witcode: failed to serialize browser-view-ready payload: {error}")
                }
            }
            // Ready is followed by the live view state so the renderer address bar/title/loading
            // are seeded from one authoritative event stream instead of renderer placeholders.
            self.emit_browser_view_state(&tab_id, activate);
        }
    }

    /// Emits `onBrowserViewState` for `tab_id` when the authoritative view state changed since
    /// the last emission (or when a command explicitly requests activation for unchanged
    /// content). Owner scope/tab identity come from the host tab; non-destroyed tabs owned by
    /// this trusted window only. `activate: false` never asks the renderer to steal focus.
    fn emit_browser_view_state(
        &self,
        tab_id: &TabId,
        activate: bool,
    ) -> Option<BrowserViewStatePayload> {
        let payload = {
            let mut inner = self.lock_inner();
            let tab = inner.host.tab(tab_id)?;
            if tab.destroyed || tab.owner.window_label != self.trusted_window {
                return None;
            }
            let history = inner.host.view_history(tab_id);
            let payload = BrowserViewStatePayload::from_tab(tab, activate, history);
            let key = EmittedViewState {
                url: payload.url.clone(),
                title: payload.title.clone(),
                loading: payload.loading,
                can_go_back: payload.can_go_back,
                can_go_forward: payload.can_go_forward,
                activate: payload.activate,
            };
            let should_emit = inner
                .last_view_state
                .get(tab_id.as_str())
                .is_none_or(|last| {
                    last.url != key.url
                        || last.title != key.title
                        || last.loading != key.loading
                        || last.can_go_back != key.can_go_back
                        || last.can_go_forward != key.can_go_forward
                        || (key.activate && !last.activate)
                });
            if !should_emit {
                return None;
            }
            inner
                .last_view_state
                .insert(tab_id.as_str().to_owned(), key);
            payload
        };
        match serde_json::to_value(&payload) {
            Ok(value) => self.emit_event("onBrowserViewState", value),
            Err(error) => {
                eprintln!("witcode: failed to serialize browser-view-state payload: {error}")
            }
        }
        Some(payload)
    }

    fn complete_destroy(&self, job: DrainJob) {
        match job
            .session
            .destroy_guest_if_generation(&job.key, job.generation)
        {
            Ok(_) => {
                let cleanup = {
                    let mut inner = self.lock_inner();
                    if inner.pending_destroys.get(&job.key) == Some(&job.generation) {
                        inner.pending_destroys.remove(&job.key);
                    }
                    let mut drain = PendingDrain::default();
                    if !inner.session.has_guest(&job.key) {
                        inner.native_guests.remove(&job.key);
                        inner.surfaces.remove(&job.key);
                        if let Some(tab_id) = TabId::new(job.key.clone()) {
                            drain.download_cancels =
                                Self::cancel_tab_downloads(&mut inner, &tab_id);
                            drain.permission_denies =
                                Self::take_tab_permission_denials(&mut inner, &tab_id);
                        }
                        drain
                            .surface_actions
                            .extend(inner.screenshot_surface.cancel_for_tab(&job.key));
                    }
                    drain
                };
                self.finish_drain(cleanup);
            }
            Err(error) => {
                eprintln!(
                    "witcode: browser destroy_guest({}) failed: {error}",
                    job.key
                );
                let mut inner = self.lock_inner();
                inner.pending_destroys.insert(job.key, job.generation);
            }
        }
    }

    /// Destroys a specific guest generation outside the manager lock, updating bookkeeping only
    /// when the guest is gone. Missing/replaced generations are ignored.
    fn destroy_native_guest(
        &self,
        key: &str,
        generation: u64,
        remove_surfaces: bool,
    ) -> Result<bool, String> {
        let session = {
            let inner = self.lock_inner();
            Arc::clone(&inner.session)
        };
        match session.destroy_guest_if_generation(key, generation) {
            Ok(destroyed) => {
                let cleanup = {
                    let mut inner = self.lock_inner();
                    if inner.pending_destroys.get(key) == Some(&generation) {
                        inner.pending_destroys.remove(key);
                    }
                    let mut drain = PendingDrain::default();
                    if !inner.session.has_guest(key) {
                        inner.native_guests.remove(key);
                        if remove_surfaces {
                            inner.surfaces.remove(key);
                        }
                        if let Some(tab_id) = TabId::new(key.to_owned()) {
                            drain.download_cancels =
                                Self::cancel_tab_downloads(&mut inner, &tab_id);
                            drain.permission_denies =
                                Self::take_tab_permission_denials(&mut inner, &tab_id);
                        }
                        drain
                            .surface_actions
                            .extend(inner.screenshot_surface.cancel_for_tab(key));
                    }
                    drain
                };
                // Only execute side-effect jobs (no events, thus no ordering ticket).
                let PendingDrain {
                    destroys,
                    close_notifications,
                    events,
                    download_cancels,
                    permission_denies,
                    surface_actions,
                    ticket,
                } = cleanup;
                debug_assert!(
                    destroys.is_empty()
                        && close_notifications.is_empty()
                        && events.is_empty()
                        && ticket.is_none()
                );
                self.finish_drain(PendingDrain {
                    download_cancels,
                    permission_denies,
                    surface_actions,
                    ..PendingDrain::default()
                });
                Ok(destroyed)
            }
            Err(error) => {
                let mut inner = self.lock_inner();
                inner.pending_destroys.insert(key.to_owned(), generation);
                eprintln!("witcode: browser destroy_guest({key}) failed: {error}");
                Err(error)
            }
        }
    }

    fn retry_pending_destroys(&self) {
        let jobs: Vec<DrainJob> = {
            let inner = self.lock_inner();
            inner
                .pending_destroys
                .iter()
                .map(|(key, generation)| DrainJob {
                    session: Arc::clone(&inner.session),
                    key: key.clone(),
                    generation: *generation,
                })
                .collect()
        };
        for job in jobs {
            self.complete_destroy(job);
        }
    }

    fn emit_close_tab(&self, notification: CloseTabNotification) {
        match serde_json::to_value(&notification) {
            Ok(payload) => self.emit_event("onBrowserViewCloseTab", payload),
            Err(error) => eprintln!("witcode: failed to serialize close-tab notification: {error}"),
        }
    }

    fn adopt_tab_if_missing(
        &self,
        inner: &mut BrowserInner,
        tab_id: &TabId,
        scope: AdoptScope<'_>,
        now_ms: u64,
        now_unix: u64,
    ) {
        let AdoptScope {
            workspace_key,
            remote_session_id,
            session_id,
            selected,
            visible,
            current_task,
        } = scope;
        if inner.host.tab(tab_id).is_some() || inner.host.is_closed(tab_id) {
            return;
        }
        // The 34-method contract has no explicit "create tab" call: the first residency report or
        // guest attach for an unknown tab id creates the logical shell as a draft/user tab owned
        // by the trusted window. Owner validation still runs in the host afterwards, so a tab id
        // owned by another workspace/session is rejected with a scope-mismatch error.
        let Some(workspace_key) = workspace_key.map(str::trim).filter(|key| !key.is_empty()) else {
            return;
        };
        let session_id = session_id
            .map(str::trim)
            .filter(|session| !session.is_empty())
            .unwrap_or(DRAFT_SESSION_ID);
        let Ok(owner) = OwnerScope::new(
            self.trusted_window.clone(),
            workspace_key,
            remote_session_id.map(str::to_owned),
            session_id,
        ) else {
            return;
        };
        let new_tab = NewTab::user(owner)
            .with_id(tab_id.clone())
            .with_opened_at(now_ms)
            .with_last_selected_at(now_ms)
            .with_selected(selected)
            .with_visible(visible)
            .with_current_task(current_task);
        if let Err(error) = inner.host.create_tab_at(new_tab, now_unix) {
            eprintln!("witcode: browser tab auto-adopt({tab_id}) failed: {error}");
        }
    }

    // ---- guest surface sync ----------------------------------------------------------------

    fn surface_target(inner: &BrowserInner, tab: &BrowserTab) -> (Bounds, f64, bool) {
        let rect = inner.surfaces.get(tab.id.as_str()).copied();
        let bounds = match rect {
            Some(rect) if rect.width > 0.0 && rect.height > 0.0 => {
                Bounds::new(rect.x, rect.y, rect.width, rect.height)
            }
            _ => Bounds::new(0.0, 0.0, DEFAULT_GUEST_WIDTH, DEFAULT_GUEST_HEIGHT),
        };
        let visible = tab.selected
            && tab.visible
            && rect.is_some_and(|rect| rect.visible && rect.width > 0.0 && rect.height > 0.0);
        let zoom = match (rect, tab.viewport) {
            (Some(rect), Some(viewport)) if rect.width > 0.0 && viewport.width > 0 => {
                let factor = rect.width / f64::from(viewport.width);
                if factor.is_finite() {
                    factor.clamp(0.25, 5.0)
                } else {
                    1.0
                }
            }
            _ => 1.0,
        };
        (bounds, zoom, visible)
    }

    fn surface_target_for(inner: &BrowserInner, tab_id: &TabId) -> Option<SurfaceTarget> {
        let tab = inner.host.tab(tab_id)?;
        if !inner.session.has_guest(tab_id.as_str()) {
            return None;
        }
        let (bounds, zoom, visible) = Self::surface_target(inner, tab);
        Some(SurfaceTarget {
            session: Arc::clone(&inner.session),
            key: tab_id.as_str().to_owned(),
            bounds,
            zoom,
            visible,
        })
    }

    fn current_surface_target(&self, tab_id: &TabId) -> Option<SurfaceTarget> {
        let inner = self.lock_inner();
        Self::surface_target_for(&inner, tab_id)
    }

    fn apply_surface_target(target: SurfaceTarget) -> Result<(), String> {
        target
            .session
            .sync_surface(&target.key, target.bounds, target.zoom, target.visible)
            .map(|_| ())
            .map_err(|error| format!("browserView: sync guest surface failed: {error}"))
    }

    fn touch_activity(inner: &mut BrowserInner, key: &str, now_ms: u64) {
        inner.last_activity.insert(key.to_owned(), now_ms);
    }

    /// Builds the logical-tab budget candidates (all five residency ranks, including suspended
    /// shells, matching `residency_policy`).
    fn residency_candidates(
        inner: &BrowserInner,
        capturing: &HashSet<i64>,
    ) -> Vec<ResidencyCandidate> {
        inner
            .host
            .tabs()
            .map(|tab| {
                let last_activity_ms = inner
                    .last_activity
                    .get(tab.id.as_str())
                    .copied()
                    .unwrap_or(tab.opened_at);
                let capture_active = tab
                    .guest
                    .as_ref()
                    .is_some_and(|guest| capturing.contains(&guest.web_contents_id));
                let download_active = inner.host.downloads().records().any(|record| {
                    record.tab_id == tab.id && record.state == DownloadState::Pending
                });
                ResidencyCandidate {
                    tab_id: tab.id.clone(),
                    window_label: tab.owner.window_label.clone(),
                    residency_rank: CandidateRank::from_residency(tab.residency),
                    selected: tab.selected,
                    visible: tab.visible,
                    current_task: tab.current_task,
                    loading: tab.loading,
                    operation_active: false,
                    capture_active,
                    audible: false,
                    media_active: false,
                    download_active,
                    opened_at_ms: tab.opened_at,
                    last_selected_at_ms: tab.last_selected_at,
                    last_activity_ms,
                }
            })
            .collect()
    }

    /// Enforces the per-window logical tab budget with durable closes (upstream
    /// `selectBrowserTabLimitVictim` + `closeTabDurably` loop). Protected tabs are never evicted;
    /// each close emits `onBrowserViewCloseTab` and destroys the native guest via `finish_drain`.
    fn evaluate_residency_budget(&self) {
        loop {
            let capturing = self
                .capturing
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .clone();
            let drain = {
                let mut inner = self.lock_inner();
                let candidates = Self::residency_candidates(&inner, &capturing);
                let Some(victim) =
                    select_limit_victim(&candidates, &self.trusted_window, self.tab_limit)
                else {
                    break;
                };
                let Some(owner) = inner.host.tab(&victim).map(|tab| tab.owner.clone()) else {
                    break;
                };
                if let Err(error) = inner.host.close_tab(&victim, &owner) {
                    eprintln!(
                        "witcode: browser tab limit durable close failed for tab {victim}: {error}"
                    );
                    break;
                }
                inner.last_activity.remove(victim.as_str());
                inner.last_view_state.remove(victim.as_str());
                self.collect_drain(&mut inner)
            };
            self.finish_drain(drain);
        }
    }

    // ---- B1 methods -------------------------------------------------------------------------

    fn restore_tabs(&self, args: RestoreTabsArgs) -> Result<Value, String> {
        let now = unix_secs();
        let (shells, drain) = {
            let mut inner = self.lock_inner();
            let shells = inner
                .host
                .restore_tabs(
                    RestoreTabsRequest {
                        window_label: self.trusted_window.clone(),
                        workspace_key: args.workspace_key,
                        remote_session_id: args.remote_session_id,
                        session_id: args.session_id,
                    },
                    now,
                )
                .map_err(|error| format!("browserViewRestoreTabs failed: {error}"))?;
            let drain = self.collect_drain(&mut inner);
            (shells, drain)
        };
        self.finish_drain(drain);
        self.evaluate_residency_budget();
        serde_json::to_value(&shells)
            .map_err(|error| format!("failed to serialize restored browser tabs: {error}"))
    }

    fn report_residency(&self, args: ResidencyArgs) -> Result<Value, String> {
        let Some(tab_id) = TabId::new(args.tab_id.clone()) else {
            return Err("browserViewReportResidency: invalid tabId".to_owned());
        };
        let owner = self.owner_scope(
            &args.workspace_key,
            args.remote_session_id.as_deref(),
            &args.session_id,
        )?;
        let now_ms = unix_millis();
        let now_unix = unix_secs();
        let mut restore_url = args.restore_url.into_host_update();
        let title = args.title.into_host_update();
        let favicon_url = args.favicon_url.into_host_update();
        let drain = {
            let mut inner = self.lock_inner();
            self.adopt_tab_if_missing(
                &mut inner,
                &tab_id,
                AdoptScope {
                    workspace_key: Some(&args.workspace_key),
                    remote_session_id: args.remote_session_id.as_deref(),
                    session_id: Some(&args.session_id),
                    selected: args.selected,
                    visible: args.visible,
                    current_task: args.current_task,
                },
                now_ms,
                now_unix,
            );
            // Agent tabs are seeded with a validated target URL by the host/agent port. The
            // renderer's empty shell has no URL sync event (M-7) and initially reports
            // `restoreUrl: null`, so a clear from the renderer is not authoritative for Agent
            // tabs: honouring it would wipe the target URL before `attach_guest` derives the
            // guest `initial_url` from `restore_url` (attaching `about:blank` and timing out).
            // Non-empty URL updates still apply normally.
            if restore_url
                .as_deref()
                .is_some_and(|url| url.trim().is_empty())
                && inner
                    .host
                    .tab(&tab_id)
                    .is_some_and(|tab| tab.origin == TabOrigin::Agent)
            {
                restore_url = None;
            }
            let report = ResidencyReport {
                owner,
                tab_id: tab_id.clone(),
                selected: args.selected,
                visible: args.visible,
                current_task: args.current_task,
                loading: args.loading,
                restore_url,
                title,
                favicon_url,
            };
            inner
                .host
                .report_residency(report, now_ms, now_unix)
                .map_err(|error| format!("browserViewReportResidency failed: {error}"))?;
            Self::touch_activity(&mut inner, tab_id.as_str(), now_ms);
            self.collect_drain(&mut inner)
        };
        self.finish_drain(drain);
        if let Some(target) = self.current_surface_target(&tab_id) {
            Self::apply_surface_target(target)?;
        }
        self.evaluate_residency_budget();
        Ok(Value::Null)
    }

    fn update_viewport(&self, args: UpdateViewportArgs) -> Result<Value, String> {
        let Some(tab_id) = TabId::new(args.tab_id.clone()) else {
            return Err("browserViewUpdateViewport: invalid tabId".to_owned());
        };
        let key = tab_id.as_str().to_owned();
        let drain = {
            let mut inner = self.lock_inner();
            let Some(owner) = inner.host.tab(&tab_id).map(|tab| tab.owner.clone()) else {
                // First placeholder report can arrive before tab adoption (residency/attach).
                // Cache the geometry so the guest is created with the real rect instead of the
                // 640x480@(0,0) fallback; it is consumed once the tab is adopted.
                if let Some(rect) = args.rect {
                    if !inner.surfaces.contains_key(&key)
                        && inner.surfaces.len() >= MAX_PENDING_SURFACES
                    {
                        return Err(
                            "browserViewUpdateViewport failed: too many pending placeholder geometries"
                                .to_owned(),
                        );
                    }
                    inner.surfaces.insert(key.clone(), rect);
                    return Ok(Value::Null);
                }
                return Err(format!(
                    "browserViewUpdateViewport failed: tab not found: {tab_id}"
                ));
            };
            if owner.window_label != self.trusted_window {
                return Err(format!(
                    "browserViewUpdateViewport: tab {tab_id} is not owned by this window"
                ));
            }
            let previous_viewport = inner.host.tab(&tab_id).and_then(|tab| tab.viewport);
            let mut viewport_to_emit = None;
            if let Some(viewport) = args.viewport {
                inner
                    .host
                    .update_viewport(&tab_id, &owner, viewport)
                    .map_err(|error| format!("browserViewUpdateViewport failed: {error}"))?;
                if viewport != previous_viewport {
                    if let Some(new_viewport) = viewport {
                        viewport_to_emit = Some(new_viewport);
                    }
                }
            }
            if let Some(rect) = args.rect {
                inner.surfaces.insert(key.clone(), rect);
            }
            if let Some(new_viewport) = viewport_to_emit {
                self.emit_viewport_changed(&inner, &tab_id, new_viewport);
            }
            self.collect_drain(&mut inner)
        };
        self.finish_drain(drain);
        if let Some(target) = self.current_surface_target(&tab_id) {
            Self::apply_surface_target(target)?;
        }
        Ok(Value::Null)
    }

    fn emit_viewport_changed(&self, inner: &BrowserInner, tab_id: &TabId, viewport: ViewportSize) {
        let Some(tab) = inner.host.tab(tab_id) else {
            return;
        };
        let mut payload = JsonMap::new();
        payload.insert(
            "workspaceKey".to_owned(),
            json!(tab.owner.workspace_key.clone()),
        );
        if let Some(remote_session_id) = &tab.owner.remote_session_id {
            payload.insert("remoteSessionId".to_owned(), json!(remote_session_id));
        }
        payload.insert("sessionId".to_owned(), json!(tab.owner.session_id.clone()));
        payload.insert("tabId".to_owned(), json!(tab.id.as_str()));
        payload.insert("browserId".to_owned(), json!(tab.browser_id.clone()));
        payload.insert(
            "browserGeneration".to_owned(),
            json!(tab.browser_generation),
        );
        payload.insert(
            "viewport".to_owned(),
            json!({ "width": viewport.width, "height": viewport.height }),
        );
        self.emit_event("onBrowserViewViewportChanged", Value::Object(payload));
    }

    fn attach_guest(&self, args: AttachGuestArgs) -> Result<Value, String> {
        let Some(tab_id) = TabId::new(args.key.clone()) else {
            return Ok(serde_json::to_value(GuestAttachResult::rejected(
                witcode_browser::host::GuestAttachRejectReason::NotFound,
                false,
            ))
            .expect("attach rejection serializes"));
        };
        let key = tab_id.as_str().to_owned();
        let op_lock = self.guest_op_lock(&key);
        let _op_guard = op_lock
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let now_ms = unix_millis();
        let now_unix = unix_secs();

        struct PreparedAttach {
            displaced: Vec<(String, Option<u64>)>,
            already_native: bool,
            existing_generation: Option<u64>,
            spec: Option<GuestSpec>,
            params: AttachGuestParams,
        }

        // Phase 1: validate the host transition and prepare the native spec without committing
        // any host state. A create/destroy failure below therefore leaves Restoring tabs
        // restoring (with their attach timer and ready-notified flag intact) and never emits a
        // premature live-visible transition or ready candidate.
        let prepared = {
            let mut inner = self.lock_inner();
            self.adopt_tab_if_missing(
                &mut inner,
                &tab_id,
                AdoptScope {
                    workspace_key: args.workspace_key.as_deref(),
                    remote_session_id: args.remote_session_id.as_deref(),
                    session_id: args.session_id.as_deref(),
                    selected: false,
                    visible: false,
                    current_task: false,
                },
                now_ms,
                now_unix,
            );
            // The host clears `guest` on other tabs bound to the same webContents id without
            // emitting DestroyGuest; remember them now so their native webviews can be destroyed
            // before this attach commits.
            let mut displaced_keys: Vec<String> = inner
                .host
                .tabs()
                .filter(|tab| {
                    tab.id.as_str() != key
                        && tab
                            .guest
                            .as_ref()
                            .is_some_and(|guest| guest.web_contents_id == args.web_contents_id)
                })
                .map(|tab| tab.id.as_str().to_owned())
                .collect();
            for (other_key, other_id) in &inner.native_guests {
                if other_key != &key
                    && *other_id == args.web_contents_id
                    && !displaced_keys.contains(other_key)
                {
                    displaced_keys.push(other_key.clone());
                }
            }
            let displaced: Vec<(String, Option<u64>)> = displaced_keys
                .into_iter()
                .map(|old_key| {
                    let generation = inner.session.guest_generation(&old_key);
                    (old_key, generation)
                })
                .collect();
            let params = AttachGuestParams {
                key: key.clone(),
                web_contents_id: args.web_contents_id,
                active: args.active,
                window_label: self.trusted_window.clone(),
                workspace_key: args.workspace_key.clone(),
                remote_session_id: args.remote_session_id.clone(),
                session_id: args.session_id.clone(),
                residency_generation: args.residency_generation,
            };
            if let Err(rejected) = inner.host.validate_attach_guest(&params) {
                let drain = self.collect_drain(&mut inner);
                let value = serde_json::to_value(&rejected)
                    .map_err(|error| format!("failed to serialize attach result: {error}"))?;
                drop(inner);
                self.finish_drain(drain);
                return Ok(value);
            }
            // A guest with a pending failed destroy must never be reused as already-native;
            // otherwise the next poll retry would tear down the freshly attached guest (B2).
            let already_native = !inner.pending_destroys.contains_key(&key)
                && inner.session.has_guest(&key)
                && inner.native_guests.get(&key) == Some(&args.web_contents_id);
            let existing_generation = if already_native {
                None
            } else {
                inner.session.guest_generation(&key)
            };
            let spec = if already_native {
                None
            } else {
                let Some(tab) = inner.host.tab(&tab_id).cloned() else {
                    return Err("browserViewAttachGuest: attached tab disappeared".to_owned());
                };
                let (bounds, zoom, visible) = Self::surface_target(&inner, &tab);
                let restore_url = tab.restore_url.as_deref();
                let initial_url = safe_initial_url(restore_url);
                let kind = ContextKind::from_url(restore_url.unwrap_or("about:blank"));
                Some(GuestSpec {
                    key: key.clone(),
                    window_label: self.trusted_window.clone(),
                    data_directory: context_data_directory(&self.data_root, kind, &key),
                    initial_url,
                    bounds,
                    zoom,
                    visible,
                    url_policy: inner.host.url_policy().clone(),
                })
            };
            let drain = self.collect_drain(&mut inner);
            // Validation passed and this call is about to create/attach the native guest outside
            // the lock: mark the tab as attaching so the restore timer cannot expire underneath
            // a slow native create (the `already_native` fast path does not create anything).
            if !already_native {
                inner.attaching.insert(key.clone());
            }
            drop(inner);
            self.finish_drain(drain);
            PreparedAttach {
                displaced,
                already_native,
                existing_generation,
                spec,
                params,
            }
        };
        // Removes the attaching marker inserted under the phase-1 lock on every normal return
        // path (success, create failure, displaced/previous destroy failure, final host
        // rejection). `already_native` never inserted a marker, so the guard is `None` there.
        let _attaching_guard = (!prepared.already_native).then(|| AttachingGuard {
            manager: self,
            key: key.clone(),
        });

        let result = if prepared.already_native {
            let (result, drain) = {
                let mut inner = self.lock_inner();
                let result = inner.host.attach_guest(prepared.params, now_ms);
                if result.is_ok() {
                    Self::touch_activity(&mut inner, &key, now_ms);
                }
                let drain = self.collect_drain(&mut inner);
                (result, drain)
            };
            self.finish_drain(drain);
            if !result.is_ok() {
                return serde_json::to_value(&result)
                    .map_err(|error| format!("failed to serialize attach result: {error}"));
            }
            result
        } else {
            // Destroy displaced native guests before creating the new one. A destroy failure
            // aborts the attach before the host state changes (B5).
            for (old_key, old_generation) in prepared.displaced {
                match old_generation {
                    Some(generation) => {
                        self.destroy_native_guest(&old_key, generation, true).map_err(|error| {
                            format!(
                                "browserViewAttachGuest: failed to destroy displaced native browser guest: {error}"
                            )
                        })?;
                        let cleanup = self.cleanup_destroyed_guest_bookkeeping(
                            &old_key,
                            Some(generation),
                            true,
                        );
                        self.finish_drain(cleanup);
                    }
                    None => {
                        let mut inner = self.lock_inner();
                        if !inner.session.has_guest(&old_key) {
                            inner.native_guests.remove(&old_key);
                            inner.surfaces.remove(&old_key);
                        }
                    }
                }
            }
            if let Some(generation) = prepared.existing_generation {
                self.destroy_native_guest(&key, generation, false).map_err(|error| {
                    format!(
                        "browserViewAttachGuest: failed to destroy previous native browser guest: {error}"
                    )
                })?;
                let cleanup =
                    self.cleanup_destroyed_guest_bookkeeping(&key, Some(generation), false);
                self.finish_drain(cleanup);
            }
            let session = {
                let inner = self.lock_inner();
                Arc::clone(&inner.session)
            };
            let Some(spec) = prepared.spec else {
                return Err("browserViewAttachGuest: missing native guest spec".to_owned());
            };
            if let Err(error) = session.create_guest(spec) {
                // The host was not touched: residency, attach timer and ready_notified remain as
                // they were, so the renderer (or the attach timeout) can retry cleanly. A stale
                // logical binding to a just-destroyed previous native guest is cleared so a retry
                // does not observe a dead binding.
                let drain = {
                    let mut inner = self.lock_inner();
                    let stale_binding = inner
                        .host
                        .tab(&tab_id)
                        .and_then(|tab| {
                            tab.guest
                                .as_ref()
                                .map(|guest| (guest.web_contents_id, tab.owner.clone()))
                        })
                        .filter(|(web_contents_id, _)| *web_contents_id != args.web_contents_id);
                    if let Some((web_contents_id, owner)) = stale_binding {
                        let _ = inner.host.detach_guest(&tab_id, web_contents_id, &owner);
                    }
                    if !inner.session.has_guest(&key) {
                        inner.native_guests.remove(&key);
                    }
                    self.collect_drain(&mut inner)
                };
                self.finish_drain(drain);
                return Err(format!(
                    "browserViewAttachGuest: failed to create native browser guest: {error}"
                ));
            }
            let (result, drain) = {
                let mut inner = self.lock_inner();
                inner
                    .native_guests
                    .insert(key.clone(), args.web_contents_id);
                let result = inner.host.attach_guest(prepared.params, now_ms);
                if result.is_ok() {
                    Self::touch_activity(&mut inner, &key, now_ms);
                }
                let drain = self.collect_drain(&mut inner);
                (result, drain)
            };
            self.finish_drain(drain);
            if !result.is_ok() {
                // The host rejected after the native guest was created: tear the new guest down
                // so host/session/native bookkeeping stays consistent, then report rejection.
                if let Some(generation) = session.guest_generation(&key) {
                    let _ = self.destroy_native_guest(&key, generation, true);
                    let cleanup =
                        self.cleanup_destroyed_guest_bookkeeping(&key, Some(generation), true);
                    self.finish_drain(cleanup);
                }
                return serde_json::to_value(&result)
                    .map_err(|error| format!("failed to serialize attach result: {error}"));
            }
            result
        };

        // Emit ready/budget before propagating a surface-sync error so a failed set_bounds/zoom
        // never suppresses the ready notification or budget enforcement (S3-08).
        let surface_result = self
            .current_surface_target(&tab_id)
            .map(Self::apply_surface_target)
            .transpose();
        self.emit_ready_notifications();
        self.evaluate_residency_budget();
        surface_result?;
        serde_json::to_value(&result)
            .map_err(|error| format!("failed to serialize attach result: {error}"))
    }

    /// Cancels every pending engine download and host download record for `tab_id` (used on
    /// guest destroy/replace/detach so pending quota entries never leak across generations).
    fn cancel_tab_downloads(inner: &mut BrowserInner, tab_id: &TabId) -> Vec<DownloadCancelJob> {
        let cancels = Self::take_tab_download_cancels(inner, tab_id);
        inner.host.downloads_mut().cancel_tab(tab_id);
        cancels
    }

    /// Clears bridge bookkeeping for a guest that is no longer natively present (and cancels its
    /// downloads / denies its pending permission prompts). Returns the drain jobs to run outside
    /// the lock.
    fn cleanup_destroyed_guest_bookkeeping(
        &self,
        key: &str,
        generation: Option<u64>,
        remove_surfaces: bool,
    ) -> PendingDrain {
        let mut inner = self.lock_inner();
        if let Some(generation) = generation {
            if inner.pending_destroys.get(key) == Some(&generation) {
                inner.pending_destroys.remove(key);
            }
        }
        let mut drain = PendingDrain::default();
        if !inner.session.has_guest(key) {
            inner.native_guests.remove(key);
            if remove_surfaces {
                inner.surfaces.remove(key);
            }
            if let Some(tab_id) = TabId::new(key.to_owned()) {
                drain.download_cancels = Self::cancel_tab_downloads(&mut inner, &tab_id);
                drain.permission_denies = Self::take_tab_permission_denials(&mut inner, &tab_id);
            }
            drain
                .surface_actions
                .extend(inner.screenshot_surface.cancel_for_tab(key));
        }
        drain
    }

    fn detach_guest(&self, key: &str, web_contents_id: i64) -> Result<Value, String> {
        let Some(tab_id) = TabId::new(key.to_owned()) else {
            return Ok(Value::Bool(false));
        };
        let key = tab_id.as_str().to_owned();
        let op_lock = self.guest_op_lock(&key);
        let _op_guard = op_lock
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let (owner, session_generation) = {
            let inner = self.lock_inner();
            let Some(tab) = inner.host.tab(&tab_id) else {
                return Ok(Value::Bool(false));
            };
            if tab.owner.window_label != self.trusted_window {
                return Err(format!(
                    "browserViewDetachGuest: tab {tab_id} is not owned by this window"
                ));
            }
            let matching = tab
                .guest
                .as_ref()
                .is_some_and(|guest| guest.web_contents_id == web_contents_id);
            if !matching {
                return Ok(Value::Bool(false));
            }
            (tab.owner.clone(), inner.session.guest_generation(&key))
        };
        // Destroy the native guest first so an engine failure leaves the host binding intact and
        // the detach retryable.
        if let Some(generation) = session_generation {
            let session = {
                let inner = self.lock_inner();
                Arc::clone(&inner.session)
            };
            session
                .destroy_guest_if_generation(&key, generation)
                .map_err(|error| {
                    format!("browserViewDetachGuest: failed to destroy native guest: {error}")
                })?;
        }
        let (detached, drain) = {
            let mut inner = self.lock_inner();
            let detached = inner
                .host
                .detach_guest(&tab_id, web_contents_id, &owner)
                .map_err(|error| format!("browserViewDetachGuest failed: {error}"))?;
            if detached && !inner.session.has_guest(&key) {
                inner.native_guests.remove(&key);
                inner.surfaces.remove(&key);
                if let Some(generation) = session_generation {
                    if inner.pending_destroys.get(&key) == Some(&generation) {
                        inner.pending_destroys.remove(&key);
                    }
                }
            }
            let mut drain = self.collect_drain(&mut inner);
            // S3-04: the engine cancelled any in-flight downloads when the guest was destroyed,
            // without emitting terminal progress; drop the matching pending table entries and
            // host records here so quota/eviction protection never leaks.
            drain
                .download_cancels
                .extend(Self::cancel_tab_downloads(&mut inner, &tab_id));
            if detached {
                // A detached guest is a new visit: deny pending prompts and drop visit grants.
                drain
                    .permission_denies
                    .extend(Self::take_tab_permission_denials(&mut inner, &tab_id));
            }
            if detached || !inner.session.has_guest(&key) {
                drain
                    .surface_actions
                    .extend(inner.screenshot_surface.cancel_for_tab(&key));
            }
            (detached, drain)
        };
        self.finish_drain(drain);
        Ok(Value::Bool(detached))
    }

    /// Phase-1 guest lookup shared by the native history/view-state methods: resolves the tab
    /// bound to `web_contents_id` and rejects guests owned by another trusted window. The caller
    /// revalidates after taking the per-tab operation lock.
    fn bound_guest_tab(&self, method: &str, web_contents_id: i64) -> Result<TabId, String> {
        let inner = self.lock_inner();
        let binding = inner.host.tabs().find_map(|tab| {
            tab.guest
                .as_ref()
                .filter(|guest| guest.web_contents_id == web_contents_id)
                .map(|_| (tab.id.clone(), tab.owner.clone()))
        });
        let Some((tab_id, owner)) = binding else {
            return Err(format!("{method}: guest not found: {web_contents_id}"));
        };
        if owner.window_label != self.trusted_window {
            return Err(format!(
                "{method}: guest not owned by this window: {web_contents_id}"
            ));
        }
        Ok(tab_id)
    }

    /// Phase-2 revalidation after the per-tab operation lock is held: the binding must still map
    /// to `key`, belong to this window, and be the attached native guest.
    fn attached_guest_session(
        &self,
        method: &str,
        key: &str,
        web_contents_id: i64,
    ) -> Result<SharedSession, String> {
        let inner = self.lock_inner();
        let binding = inner.host.tabs().find_map(|tab| {
            tab.guest
                .as_ref()
                .filter(|guest| guest.web_contents_id == web_contents_id)
                .map(|_| (tab.id.clone(), tab.owner.clone()))
        });
        let Some((tab_id, owner)) = binding else {
            return Err(format!("{method}: guest not found: {web_contents_id}"));
        };
        if tab_id.as_str() != key {
            return Err(format!(
                "{method}: guest was rebound during navigation: {web_contents_id}"
            ));
        }
        if owner.window_label != self.trusted_window {
            return Err(format!(
                "{method}: guest not owned by this window: {web_contents_id}"
            ));
        }
        if !inner.session.has_guest(key) || inner.native_guests.get(key) != Some(&web_contents_id) {
            return Err(format!(
                "{method}: guest is not attached: {web_contents_id}"
            ));
        }
        Ok(Arc::clone(&inner.session))
    }

    fn native_history_action(
        &self,
        method: &str,
        web_contents_id: i64,
        action: NativeHistoryAction,
    ) -> Result<Value, String> {
        let tab_id = self.bound_guest_tab(method, web_contents_id)?;
        let key = tab_id.as_str().to_owned();
        let op_lock = self.guest_op_lock(&key);
        let _op_guard = op_lock
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let session = self.attached_guest_session(method, &key, web_contents_id)?;
        match action {
            NativeHistoryAction::Back => session.go_back(&key),
            NativeHistoryAction::Forward => session.go_forward(&key),
            NativeHistoryAction::Reload => session.reload(&key),
            NativeHistoryAction::Stop => session.stop(&key),
        }
        .map_err(|error| format!("{method}: engine navigation failed: {error}"))?;
        // Logical history advances only after the engine accepted the command. Reload is a
        // logical no-op; Stop never changes history.
        let step = match action {
            NativeHistoryAction::Back => Some(BrowserHistoryStep::Back),
            NativeHistoryAction::Forward => Some(BrowserHistoryStep::Forward),
            NativeHistoryAction::Reload => Some(BrowserHistoryStep::Reload),
            NativeHistoryAction::Stop => None,
        };
        if let Some(step) = step {
            let mut inner = self.lock_inner();
            inner
                .host
                .record_history_step(&tab_id, step)
                .map_err(|error| format!("{method}: failed to record history: {error}"))?;
        }
        if matches!(
            action,
            NativeHistoryAction::Reload | NativeHistoryAction::Stop
        ) {
            // The renderer treats an explicit reload/stop as a state publication request; drop
            // the dedupe snapshot so one authoritative event is emitted even if it is unchanged.
            self.lock_inner().last_view_state.remove(&key);
        }
        self.emit_browser_view_state(&tab_id, false);
        Ok(Value::Null)
    }

    fn go_back(&self, web_contents_id: i64) -> Result<Value, String> {
        self.native_history_action(
            "browserViewGoBack",
            web_contents_id,
            NativeHistoryAction::Back,
        )
    }

    fn go_forward(&self, web_contents_id: i64) -> Result<Value, String> {
        self.native_history_action(
            "browserViewGoForward",
            web_contents_id,
            NativeHistoryAction::Forward,
        )
    }

    fn reload(&self, web_contents_id: i64) -> Result<Value, String> {
        self.native_history_action(
            "browserViewReload",
            web_contents_id,
            NativeHistoryAction::Reload,
        )
    }

    fn stop(&self, web_contents_id: i64) -> Result<Value, String> {
        self.native_history_action(
            "browserViewStop",
            web_contents_id,
            NativeHistoryAction::Stop,
        )
    }

    fn get_view_state(&self, web_contents_id: i64) -> Result<Value, String> {
        const METHOD: &str = "browserViewGetViewState";
        let tab_id = self.bound_guest_tab(METHOD, web_contents_id)?;
        let key = tab_id.as_str().to_owned();
        let op_lock = self.guest_op_lock(&key);
        let _op_guard = op_lock
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let session = self.attached_guest_session(METHOD, &key, web_contents_id)?;
        let state = session
            .view_state(&key)
            .map_err(|error| format!("{METHOD}: engine view state failed: {error}"))?;
        let mut payload = {
            let mut inner = self.lock_inner();
            inner
                .host
                .set_view_history(
                    &tab_id,
                    BrowserViewHistory {
                        can_go_back: state.can_go_back,
                        can_go_forward: state.can_go_forward,
                    },
                )
                .map_err(|error| format!("{METHOD}: failed to record view history: {error}"))?;
            inner
                .host
                .view_state_payload(&tab_id, false)
                .ok_or_else(|| format!("{METHOD}: view state unavailable"))?
        };
        // The engine is authoritative for the live URL/title; both are sanitized before they can
        // reach the renderer (userinfo stripped, non-web schemes dropped, controls removed).
        if let Some(url) = state.url.as_deref() {
            payload.url = sanitize_view_state_url(Some(url));
        }
        if let Some(title) = state.title.as_deref() {
            payload.title = sanitize_view_state_title(Some(title));
        }
        payload.loading = state.loading;
        // No extra `onBrowserViewState` here: the caller consumes this authoritative snapshot.
        serde_json::to_value(&payload)
            .map_err(|error| format!("{METHOD}: failed to serialize view state: {error}"))
    }

    fn load_url(&self, web_contents_id: i64, url: &str) -> Result<Value, String> {
        let now_unix = unix_secs();
        let tab_id = {
            let inner = self.lock_inner();
            let binding = inner.host.tabs().find_map(|tab| {
                tab.guest
                    .as_ref()
                    .filter(|guest| guest.web_contents_id == web_contents_id)
                    .map(|_| (tab.id.clone(), tab.owner.clone()))
            });
            let Some((tab_id, owner)) = binding else {
                return Err(format!(
                    "browserViewLoadUrl: guest not found: {web_contents_id}"
                ));
            };
            if owner.window_label != self.trusted_window {
                return Err(format!(
                    "browserViewLoadUrl: guest not owned by this window: {web_contents_id}"
                ));
            }
            tab_id
        };
        let key = tab_id.as_str().to_owned();
        let op_lock = self.guest_op_lock(&key);
        let _op_guard = op_lock
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let (session, effective_url, navigation, drain) = {
            let mut inner = self.lock_inner();
            let binding = inner.host.tabs().find_map(|tab| {
                tab.guest
                    .as_ref()
                    .filter(|guest| guest.web_contents_id == web_contents_id)
                    .map(|_| (tab.id.clone(), tab.owner.clone()))
            });
            let Some((tab_id, owner)) = binding else {
                return Err(format!(
                    "browserViewLoadUrl: guest not found: {web_contents_id}"
                ));
            };
            if tab_id.as_str() != key {
                return Err(format!(
                    "browserViewLoadUrl: guest was rebound during navigation: {web_contents_id}"
                ));
            }
            if owner.window_label != self.trusted_window {
                return Err(format!(
                    "browserViewLoadUrl: guest not owned by this window: {web_contents_id}"
                ));
            }
            if !inner.session.has_guest(&key)
                || inner.native_guests.get(&key) != Some(&web_contents_id)
            {
                return Err(format!(
                    "browserViewLoadUrl: guest is not attached: {web_contents_id}"
                ));
            }
            let trimmed = url.trim().to_owned();
            // FR-2: a local workspace file:// preview is converted into a signed witcode-html://
            // URL bound to the tab owner's workspace root before the policy checks it. Non-local,
            // out-of-workspace, remote-session or unconfigured-signer file URLs fall through to
            // the normal policy refusal (file: stays fail-closed). Local tabs carry the absolute
            // local workspace path as workspaceKey; remote tabs use a remote identity and must
            // never sign a local file even if the two strings could coincide.
            let (effective_url, verdict) = if witcode_browser::url_policy::is_file_scheme(&trimmed)
            {
                let signed = if owner.remote_session_id.is_none() {
                    inner.host.url_policy().preview_signer().and_then(|signer| {
                        sign_preview_url_for_file(
                            signer,
                            &owner.workspace_key,
                            &trimmed,
                            now_unix,
                            PREVIEW_URL_TTL_SECS,
                        )
                        .ok()
                    })
                } else {
                    None
                };
                match signed {
                    Some(signed) => {
                        let verdict = inner
                            .host
                            .url_policy()
                            .check_navigation(&signed, now_unix)
                            .map_err(|refusal| {
                                format!(
                                    "browserViewLoadUrl: navigation refused ({}): {}",
                                    refusal.code(),
                                    refusal.agent_message(false)
                                )
                            })?;
                        (signed, verdict)
                    }
                    None => {
                        let verdict = inner
                            .host
                            .url_policy()
                            .check_navigation(&trimmed, now_unix)
                            .map_err(|refusal| {
                                format!(
                                    "browserViewLoadUrl: navigation refused ({}): {}",
                                    refusal.code(),
                                    refusal.agent_message(false)
                                )
                            })?;
                        (trimmed, verdict)
                    }
                }
            } else {
                let verdict = inner
                    .host
                    .url_policy()
                    .check_navigation(&trimmed, now_unix)
                    .map_err(|refusal| {
                        format!(
                            "browserViewLoadUrl: navigation refused ({}): {}",
                            refusal.code(),
                            refusal.agent_message(false)
                        )
                    })?;
                (trimmed, verdict)
            };
            inner
                .host
                .load_url(&tab_id, &owner, &effective_url, now_unix)
                .map_err(|error| format!("browserViewLoadUrl failed: {error}"))?;
            Self::touch_activity(&mut inner, tab_id.as_str(), unix_millis());
            let drain = self.collect_drain(&mut inner);
            let navigation = match verdict {
                NavigationVerdict::Preview {
                    source_file_url,
                    source_path,
                    expires_at,
                } => PreviewNavigation::Preview {
                    file_url: source_file_url,
                    source_path,
                    expires_at,
                },
                _ => PreviewNavigation::Navigate(effective_url.clone()),
            };
            (Arc::clone(&inner.session), effective_url, navigation, drain)
        };
        self.finish_drain(drain);
        match navigation {
            PreviewNavigation::Navigate(target) => {
                session.navigate(&key, &target).map_err(|error| {
                    format!("browserViewLoadUrl: engine navigation failed: {error}")
                })?;
                self.emit_browser_view_state(&tab_id, false);
                Ok(Value::Null)
            }
            PreviewNavigation::Preview {
                file_url,
                source_path,
                expires_at,
            } => {
                session
                    .navigate_preview(&key, &file_url, &source_path, expires_at)
                    .map_err(|error| {
                        format!("browserViewLoadUrl: engine preview navigation failed: {error}")
                    })?;
                self.emit_browser_view_state(&tab_id, false);
                // UI contract: preview navigations return the signed URL so the renderer can
                // record it as the active address; plain web/about:blank loads keep null.
                Ok(Value::String(effective_url))
            }
        }
    }

    /// Signs a workspace-local HTML file as a `witcode-html://` preview URL (FR-2 entry point).
    ///
    /// `workspace_root` must be a safe local workspace root and `file_path` an existing
    /// `.html`/`.htm` regular file inside it (a local filesystem path or a `file://` URL).
    /// `ttl_secs` is clamped to `1..=MAX_PREVIEW_URL_TTL_SECS` (default UI preview TTL is
    /// `PREVIEW_URL_TTL_SECS`). Errors are fixed-text and never echo the path or root.
    pub fn sign_browser_preview_url(
        &self,
        workspace_root: &str,
        file_path: &str,
        ttl_secs: u64,
    ) -> Result<String, String> {
        if ttl_secs == 0 {
            return Err("sign_browser_preview_url: ttl must be at least 1 second".to_owned());
        }
        let signer = {
            let inner = self.lock_inner();
            inner.host.url_policy().preview_signer().cloned()
        };
        let Some(signer) = signer else {
            return Err("sign_browser_preview_url: preview signing is not configured".to_owned());
        };
        let ttl = ttl_secs.min(MAX_PREVIEW_URL_TTL_SECS);
        let input = if witcode_browser::url_policy::is_file_scheme(file_path) {
            file_path.to_owned()
        } else {
            file_path.trim().to_owned()
        };
        sign_preview_url_for_file_detailed(&signer, workspace_root, &input, unix_secs(), ttl)
            .map_err(|error| format!("sign_browser_preview_url failed: {}", error.message()))
    }

    /// FR-2 bridge for local-HTML cards / file-tree opens: signs a workspace-local HTML file into
    /// a short-lived `witcode-html://` preview URL bound to the caller's workspace root.
    ///
    /// Security stays fail-closed: the root must be a safe local workspace root, the target must
    /// be an existing HTML regular file physically inside it, and the returned URL is verified
    /// before being handed back. Failures return a stable code only (never echoes path/root), and
    /// the renderer must show a clear message instead of loading raw `file://` in the embedded
    /// browser.
    fn sign_preview_url(&self, args: SignPreviewUrlArgs) -> Result<Value, String> {
        let signer = {
            let inner = self.lock_inner();
            inner.host.url_policy().preview_signer().cloned()
        };
        let Some(signer) = signer else {
            return Ok(json!({ "success": false, "code": "signing_unavailable" }));
        };
        let input = if witcode_browser::url_policy::is_file_scheme(&args.file_path) {
            args.file_path
        } else {
            args.file_path.trim().to_owned()
        };
        match sign_preview_url_for_file_detailed(
            &signer,
            &args.workspace_root,
            &input,
            unix_secs(),
            PREVIEW_URL_TTL_SECS,
        ) {
            Ok(url) => Ok(json!({ "success": true, "url": url })),
            Err(error) => Ok(json!({ "success": false, "code": error.code() })),
        }
    }

    fn close_tab(
        &self,
        tab_id: &str,
        workspace_key: &str,
        remote_session_id: Option<&str>,
        session_id: &str,
    ) -> Result<Value, String> {
        let Some(tab_id) = TabId::new(tab_id.to_owned()) else {
            return Err("browserViewCloseTab: invalid tabId".to_owned());
        };
        let owner = self.owner_scope(workspace_key, remote_session_id, session_id)?;
        let key = tab_id.as_str().to_owned();
        let op_lock = self.guest_op_lock(&key);
        let _op_guard = op_lock
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let drain = {
            let mut inner = self.lock_inner();
            inner
                .host
                .close_tab(&tab_id, &owner)
                .map_err(|error| format!("browserViewCloseTab failed: {error}"))?;
            inner.last_activity.remove(tab_id.as_str());
            inner.pre_ready_tabs.remove(tab_id.as_str());
            inner.nav_progress.remove(tab_id.as_str());
            inner.agent_locks.remove(tab_id.as_str());
            inner.last_view_state.remove(tab_id.as_str());
            self.collect_drain(&mut inner)
        };
        self.finish_drain(drain);
        Ok(Value::Null)
    }

    fn capture_guest_page(&self, web_contents_id: i64, clip: Option<ClipArgs>) -> Value {
        let clip = match clip {
            Some(clip) => match validate_clip(&clip) {
                Some(clip) => Some(clip),
                None => return capture_error("clip_out_of_view"),
            },
            None => None,
        };
        self.capture_guest_page_with_clip(web_contents_id, clip)
    }

    /// Full-page/scale-aware capture entry used by the agent port. The clip is already validated
    /// against the page content size, and carries the proportional downsample scale chosen to fit
    /// the PNG dimension/byte/base64 budgets.
    fn capture_guest_page_with_clip(
        &self,
        web_contents_id: i64,
        clip: Option<CaptureClip>,
    ) -> Value {
        let (session, key, generation) = {
            let inner = self.lock_inner();
            let Some(tab) = inner.host.tabs().find(|tab| {
                tab.guest
                    .as_ref()
                    .is_some_and(|guest| guest.web_contents_id == web_contents_id)
            }) else {
                return capture_error("guest_not_found");
            };
            if tab.owner.window_label != self.trusted_window {
                return capture_error("guest_not_owned");
            }
            let key = tab.id.as_str().to_owned();
            if !inner.session.has_guest(&key)
                || inner.native_guests.get(&key) != Some(&web_contents_id)
            {
                return capture_error("guest_not_found");
            }
            let Some(generation) = inner.session.guest_generation(&key) else {
                return capture_error("guest_not_found");
            };
            (Arc::clone(&inner.session), key, generation)
        };
        let _guard = match self.try_begin_capture(web_contents_id) {
            Some(guard) => guard,
            None => return capture_error("capture_in_progress"),
        };
        {
            let mut inner = self.lock_inner();
            let now_ms = unix_millis();
            Self::touch_activity(&mut inner, &key, now_ms);
        }
        let bytes = match session.capture_png_for_generation(&key, clip, generation) {
            Ok(bytes) => bytes,
            Err(witcode_browser_webview2::CaptureError::NotFound) => {
                return capture_error("guest_not_found")
            }
            Err(witcode_browser_webview2::CaptureError::Busy) => {
                return capture_error("capture_in_progress")
            }
            Err(witcode_browser_webview2::CaptureError::Timeout) => {
                return capture_error("capture_timeout")
            }
            Err(witcode_browser_webview2::CaptureError::InvalidClip) => {
                return capture_error("clip_out_of_view")
            }
            Err(witcode_browser_webview2::CaptureError::Stale)
            | Err(witcode_browser_webview2::CaptureError::Failed(_)) => {
                return capture_error("capture_failed")
            }
        };
        // Drop the result if the tab/guest binding or guest generation changed while capturing.
        {
            let inner = self.lock_inner();
            let still_bound = inner.host.tabs().any(|tab| {
                tab.id.as_str() == key
                    && tab
                        .guest
                        .as_ref()
                        .is_some_and(|guest| guest.web_contents_id == web_contents_id)
            });
            if !still_bound || inner.native_guests.get(&key).copied() != Some(web_contents_id) {
                return capture_error("guest_not_found");
            }
            if inner.session.guest_generation(&key) != Some(generation) {
                return capture_error("capture_failed");
            }
        }
        let size = bytes.len();
        let data = base64::engine::general_purpose::STANDARD.encode(&bytes);
        json!({
            "success": true,
            "dataBase64": data,
            "mimeType": "image/png",
            "size": size,
        })
    }

    fn try_begin_capture(&self, web_contents_id: i64) -> Option<CaptureGuard<'_>> {
        let mut capturing = self
            .capturing
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if !capturing.insert(web_contents_id) {
            return None;
        }
        Some(CaptureGuard {
            capturing: &self.capturing,
            web_contents_id,
        })
    }

    // ---- B2 residency methods / events ------------------------------------------------------

    fn promote_draft_tabs(&self, args: PromoteDraftTabsArgs) -> Result<Value, String> {
        let mut ids = Vec::with_capacity(args.tab_ids.len());
        for raw in &args.tab_ids {
            let Some(tab_id) = TabId::new(raw.clone()) else {
                return Err(format!("browserViewPromoteDraftTabs: invalid tabId: {raw}"));
            };
            if !ids.contains(&tab_id) {
                ids.push(tab_id);
            }
        }
        if ids.is_empty() {
            return Err("browserViewPromoteDraftTabs: tabIds must not be empty".to_owned());
        }
        let promoted = {
            let mut inner = self.lock_inner();
            inner
                .host
                .promote_draft_tabs(
                    &ids,
                    &self.trusted_window,
                    &args.workspace_key,
                    args.remote_session_id.as_deref(),
                    &args.session_id,
                )
                .map_err(|error| format!("browserViewPromoteDraftTabs failed: {error}"))?
        };
        serde_json::to_value(&promoted)
            .map_err(|error| format!("failed to serialize promoted draft tabs: {error}"))
    }

    fn suspend_ready(&self, args: SuspendReadyArgs) -> Result<Value, String> {
        let Some(tab_id) = TabId::new(args.tab_id.clone()) else {
            return Err("browserViewSuspendReady: invalid tabId".to_owned());
        };
        let key = tab_id.as_str().to_owned();
        let now_ms = unix_millis();
        let drain = {
            let mut inner = self.lock_inner();
            inner
                .host
                .suspend_ready(&tab_id, args.generation, now_ms)
                .map_err(|error| format!("browserViewSuspendReady failed: {error}"))?;
            if matches!(
                inner.residency_timers.get(&key),
                Some(ResidencyTimer::SuspendReady { generation, .. })
                    if *generation == args.generation
            ) {
                inner.residency_timers.remove(&key);
            }
            self.collect_drain(&mut inner)
        };
        self.finish_drain(drain);
        Ok(Value::Null)
    }

    fn ensure_resident(&self, args: EnsureResidentArgs) -> Result<Value, String> {
        let Some(tab_id) = TabId::new(args.tab_id.clone()) else {
            return Err("browserViewEnsureResident: invalid tabId".to_owned());
        };
        let owner = self.owner_scope(
            &args.workspace_key,
            args.remote_session_id.as_deref(),
            &args.session_id,
        )?;
        let now_ms = unix_millis();
        let drain = {
            let mut inner = self.lock_inner();
            let Some(tab) = inner.host.tab(&tab_id).cloned() else {
                return Err(format!(
                    "browserViewEnsureResident: tab not found: {tab_id}"
                ));
            };
            if tab.owner.window_label != self.trusted_window {
                return Err(format!(
                    "browserViewEnsureResident: tab {tab_id} is not owned by this window"
                ));
            }
            if tab.destroyed {
                return Err(format!(
                    "browserViewEnsureResident: tab {tab_id} is destroyed"
                ));
            }
            if !tab.residency.is_suspended() {
                return Err(format!(
                    "browserViewEnsureResident: tab {tab_id} is not suspended (residency: {})",
                    tab.residency.as_str()
                ));
            }
            let generation = tab.residency.generation().saturating_add(1);
            inner
                .host
                .ensure_resident(&tab_id, &owner, generation, now_ms)
                .map_err(|error| format!("browserViewEnsureResident failed: {error}"))?;
            Self::touch_activity(&mut inner, tab_id.as_str(), now_ms);
            self.collect_drain(&mut inner)
        };
        self.finish_drain(drain);
        Ok(Value::Null)
    }

    /// Main-initiated suspend entry point: moves a live-background tab into `suspend-pending`,
    /// emits `onBrowserViewSuspend { residency: "suspended", generation }` and arms the
    /// suspend-ack timer. (The renderer contract has no suspend method; budget eviction uses
    /// durable close, so this hook is used by tests/future park callers.)
    pub fn request_suspend(&self, tab_id: &str) -> Result<(), String> {
        let Some(tab_id) = TabId::new(tab_id.to_owned()) else {
            return Err("request_suspend: invalid tabId".to_owned());
        };
        let now_ms = unix_millis();
        let drain = {
            let mut inner = self.lock_inner();
            let Some(tab) = inner.host.tab(&tab_id).cloned() else {
                return Err(format!("request_suspend: tab not found: {tab_id}"));
            };
            if tab.owner.window_label != self.trusted_window {
                return Err(format!(
                    "request_suspend: tab {tab_id} is not owned by this window"
                ));
            }
            if !tab.residency.is_live_background() {
                return Err(format!(
                    "request_suspend: tab {tab_id} is not live-background (residency: {})",
                    tab.residency.as_str()
                ));
            }
            let generation = tab.residency.generation().saturating_add(1);
            inner
                .host
                .begin_suspend(&tab_id, generation, now_ms)
                .map_err(|error| format!("request_suspend failed: {error}"))?;
            self.collect_drain(&mut inner)
        };
        self.finish_drain(drain);
        Ok(())
    }

    /// Emits `onBrowserViewOperation` with the given contract payload (Q5 agent layer caller).
    pub fn emit_browser_operation(&self, payload: BrowserViewOperationPayload) {
        match serde_json::to_value(&payload) {
            Ok(value) => self.emit_event("onBrowserViewOperation", value),
            Err(error) => {
                eprintln!("witcode: failed to serialize browser operation payload: {error}")
            }
        }
    }

    /// Resolves tab id (`resolve_operation_tab_id`) and `resetsResizeBaseline`
    /// (`operation_resets_resize_baseline`) from an agent browser command + result, emits
    /// `onBrowserViewOperation`, and returns `true`; returns `false` when no owned tab resolves.
    pub fn emit_browser_operation_for_command(
        &self,
        command: &Value,
        result: Option<&Value>,
    ) -> bool {
        let method = command.get("method").and_then(Value::as_str).unwrap_or("");
        let visible = command.get("visible").and_then(Value::as_bool);
        let resets_resize_baseline = operation_resets_resize_baseline(method, visible);
        let requested = command.get("tabId").and_then(Value::as_str);
        let result_ok = result
            .and_then(|value| value.get("ok"))
            .and_then(Value::as_bool)
            == Some(true);
        let meta_tab_id = result
            .and_then(|value| value.get("meta"))
            .and_then(|meta| meta.get("tabId"))
            .and_then(Value::as_str);
        let tab_tab_id = result
            .and_then(|value| value.get("tab"))
            .and_then(|tab| tab.get("tabId"))
            .and_then(Value::as_str);
        let Some(tab_id) = resolve_operation_tab_id(requested, result_ok, meta_tab_id, tab_tab_id)
        else {
            return false;
        };
        let payload = {
            let inner = self.lock_inner();
            let Some(tab) = TabId::new(tab_id).and_then(|id| inner.host.tab(&id).cloned()) else {
                return false;
            };
            if tab.owner.window_label != self.trusted_window || tab.destroyed {
                return false;
            }
            BrowserViewOperationPayload {
                workspace_key: tab.owner.workspace_key,
                remote_session_id: tab.owner.remote_session_id,
                session_id: tab.owner.session_id,
                tab_id: tab.id.as_str().to_owned(),
                browser_id: tab.browser_id,
                browser_generation: tab.browser_generation,
                resets_resize_baseline,
            }
        };
        self.emit_browser_operation(payload);
        true
    }

    /// Emits `onBrowserViewVisibility` for the given owner scope. `tab_id` is optional; without it
    /// the browser identity is taken from a non-destroyed tab of the same owner scope.
    pub fn emit_browser_visibility(
        &self,
        visible: bool,
        owner: &OwnerScope,
        tab_id: Option<&str>,
    ) -> Result<(), String> {
        owner
            .validate()
            .map_err(|error| format!("emit_browser_visibility: invalid owner scope: {error}"))?;
        let payload = {
            let inner = self.lock_inner();
            let tab = match tab_id {
                Some(raw) => {
                    let Some(id) = TabId::new(raw.to_owned()) else {
                        return Err(format!("emit_browser_visibility: invalid tabId: {raw}"));
                    };
                    let Some(tab) = inner.host.tab(&id) else {
                        return Err(format!("emit_browser_visibility: tab not found: {raw}"));
                    };
                    if tab.owner != *owner || tab.owner.window_label != self.trusted_window {
                        return Err(format!(
                            "emit_browser_visibility: tab {raw} is not owned by this scope"
                        ));
                    }
                    if tab.destroyed {
                        return Err(format!("emit_browser_visibility: tab {raw} is destroyed"));
                    }
                    tab.clone()
                }
                None => {
                    let Some(tab) = inner.host.tabs().find(|tab| {
                        tab.owner == *owner
                            && tab.owner.window_label == self.trusted_window
                            && !tab.destroyed
                    }) else {
                        return Err(
                            "emit_browser_visibility: no browser tab for owner scope".to_owned()
                        );
                    };
                    tab.clone()
                }
            };
            BrowserViewVisibilityPayload {
                visible,
                workspace_key: owner.workspace_key.clone(),
                remote_session_id: owner.remote_session_id.clone(),
                session_id: owner.session_id.clone(),
                tab_id: tab_id.map(str::to_owned),
                browser_id: tab.browser_id,
                browser_generation: tab.browser_generation,
            }
        };
        match serde_json::to_value(&payload) {
            Ok(value) => {
                self.emit_event("onBrowserViewVisibility", value);
                Ok(())
            }
            Err(error) => Err(format!("failed to serialize visibility payload: {error}")),
        }
    }

    // ---- B3 permissions ---------------------------------------------------------------------

    fn resolve_permission_job(&self, job: PermissionResolveJob) {
        if let Err(error) =
            job.session
                .resolve_permission(&job.key, job.engine_request_id, job.allow)
        {
            eprintln!(
                "witcode: browser permission resolve failed for tab {}: {}",
                job.key,
                sanitize_log_text(&error.to_string())
            );
        }
    }

    fn resolve_permission_jobs(&self, jobs: Vec<PermissionResolveJob>) {
        for job in jobs {
            self.resolve_permission_job(job);
        }
    }

    fn handle_permission_requested(
        &self,
        key: &str,
        engine_request_id: u64,
        kind: i32,
        kind_name: &'static str,
        uri: &str,
    ) {
        let deny_job = || {
            let session = { Arc::clone(&self.lock_inner().session) };
            PermissionResolveJob {
                session,
                key: key.to_owned(),
                engine_request_id,
                allow: false,
            }
        };
        let Some(contract) = contract_permission_for_kind(kind) else {
            eprintln!(
                "witcode: browser permission decision=denied permission={kind_name} kind={kind} source=unsupported-kind tab={key}"
            );
            self.resolve_permission_job(deny_job());
            return;
        };
        if engine_request_id == 0 {
            // No deferral held: the engine already denied the request synchronously.
            eprintln!(
                "witcode: browser permission decision=denied permission={} source=no-deferral tab={key}",
                contract.permission
            );
            self.resolve_permission_job(deny_job());
            return;
        }
        let Some(origin) = canonical_origin_from_uri(uri) else {
            eprintln!(
                "witcode: browser permission decision=denied permission={} origin={} source=invalid-origin tab={key}",
                contract.permission,
                sanitize_url_for_log(uri)
            );
            self.resolve_permission_job(deny_job());
            return;
        };
        let now_ms = unix_millis();
        let flow = {
            let mut inner = self.lock_inner();
            let session = Arc::clone(&inner.session);
            let decide = |allow: bool, source: &'static str| PermissionFlow::Resolve {
                job: PermissionResolveJob {
                    session: Arc::clone(&session),
                    key: key.to_owned(),
                    engine_request_id,
                    allow,
                },
                allow,
                source,
            };
            (|| -> PermissionFlow {
                let Some(tab_id) = TabId::new(key.to_owned()) else {
                    return decide(false, "invalid-tab");
                };
                let Some(tab) = inner.host.tab(&tab_id).cloned() else {
                    return decide(false, "unknown-tab");
                };
                if tab.owner.window_label != self.trusted_window {
                    return decide(false, "untrusted-window");
                }
                if tab.destroyed {
                    return decide(false, "destroyed-tab");
                }
                let Some(web_contents_id) = tab.guest.as_ref().map(|guest| guest.web_contents_id)
                else {
                    return decide(false, "no-guest");
                };
                let Ok(permission_key) = PermissionKey::new(contract.permission) else {
                    return decide(false, "invalid-permission");
                };
                let request = PermissionRequest {
                    origin: origin.clone(),
                    top_origin: origin.clone(),
                    kinds: vec![permission_key],
                    agent_driven: tab.origin == TabOrigin::Agent,
                    preview: false,
                    scope: permission_scope_for_owner(tab.owner.remote_session_id.as_deref()),
                };
                let visit = inner
                    .visit_permissions
                    .get(&tab_id)
                    .cloned()
                    .unwrap_or_default();
                let evaluation = inner.host.permissions().evaluate_request(&request, &visit);
                match evaluation {
                    PermissionEvaluation::Immediate { allow, .. } => decide(allow, "stored"),
                    PermissionEvaluation::Ask => {
                        let total_entries: usize = inner
                            .pending_permissions
                            .values()
                            .map(|pending| pending.entries.len())
                            .sum();
                        if total_entries >= MAX_PENDING_PERMISSION_REQUESTS {
                            return decide(false, "too-many-pending");
                        }
                        let existing = inner
                            .pending_permissions
                            .iter()
                            .find(|(_, pending)| {
                                pending.tab_id == tab_id
                                    && pending.origin == origin
                                    && pending.permission == contract.permission
                            })
                            .map(|(request_id, _)| request_id.clone());
                        if let Some(prompt_id) = existing {
                            let mut reemit = None;
                            if let Some(pending) = inner.pending_permissions.get_mut(&prompt_id) {
                                pending.entries.push(PendingPermissionEntry {
                                    key: key.to_owned(),
                                    engine_request_id,
                                    tab_id: tab_id.clone(),
                                    request,
                                });
                                if let Some(media_type) = contract.media_type {
                                    if !pending.media_types.contains(&media_type) {
                                        pending.media_types.push(media_type);
                                        reemit = Some(permission_prompt_payload(
                                            &pending.request_id,
                                            &pending.origin,
                                            pending.permission,
                                            &pending.media_types,
                                            pending.web_contents_id,
                                        ));
                                    }
                                }
                            }
                            return match reemit {
                                Some(payload) => PermissionFlow::Emit(payload),
                                None => PermissionFlow::Nothing,
                            };
                        }
                        let request_id = uuid::Uuid::new_v4().to_string();
                        let media_types: Vec<&'static str> =
                            contract.media_type.into_iter().collect();
                        let payload = permission_prompt_payload(
                            &request_id,
                            &origin,
                            contract.permission,
                            &media_types,
                            Some(web_contents_id),
                        );
                        inner.pending_permissions.insert(
                            request_id.clone(),
                            PendingPermissionPrompt {
                                request_id,
                                tab_id: tab_id.clone(),
                                origin: origin.clone(),
                                permission: contract.permission,
                                media_types,
                                web_contents_id: Some(web_contents_id),
                                deadline_ms: now_ms
                                    .saturating_add(self.permission_prompt_timeout_ms),
                                entries: vec![PendingPermissionEntry {
                                    key: key.to_owned(),
                                    engine_request_id,
                                    tab_id,
                                    request,
                                }],
                            },
                        );
                        PermissionFlow::Emit(payload)
                    }
                }
            })()
        };
        match flow {
            PermissionFlow::Resolve { job, allow, source } => {
                eprintln!(
                    "witcode: browser permission decision={} permission={} origin={} source={source}",
                    if allow { "granted" } else { "denied" },
                    contract.permission,
                    origin
                );
                self.resolve_permission_job(job);
            }
            PermissionFlow::Emit(payload) => {
                eprintln!(
                    "witcode: browser permission decision=prompt permission={} origin={}",
                    contract.permission, origin
                );
                self.emit_event("onEmbeddedBrowserPermissionPrompt", payload);
            }
            PermissionFlow::Nothing => {}
        }
    }

    fn resolve_permission_prompt(
        &self,
        args: PermissionPromptResolveArgs,
    ) -> Result<Value, String> {
        let ResolvePermissionPromptArgs { request_id, action } = match args {
            PermissionPromptResolveArgs::Resolved(args) => args,
            PermissionPromptResolveArgs::Ignored { reason } => {
                eprintln!("witcode: ignored embedded browser permission resolve payload: {reason}");
                return Ok(Value::Null);
            }
        };
        let decision = decision_for_prompt_action(&action);
        let (jobs, origin, permission) = {
            let mut inner = self.lock_inner();
            let Some(pending) = inner.pending_permissions.remove(&request_id) else {
                eprintln!(
                    "witcode: ignored resolve for unknown embedded browser permission prompt"
                );
                return Ok(Value::Null);
            };
            let PendingPermissionPrompt {
                origin,
                permission,
                entries,
                ..
            } = pending;
            let session = Arc::clone(&inner.session);
            let mut jobs = Vec::with_capacity(entries.len());
            for entry in entries {
                let mut visit = inner
                    .visit_permissions
                    .remove(&entry.tab_id)
                    .unwrap_or_default();
                let reply = inner.host.permissions_mut().answer_permission(
                    &entry.request,
                    decision.clone(),
                    &mut visit,
                );
                if !visit.is_empty() {
                    inner.visit_permissions.insert(entry.tab_id.clone(), visit);
                }
                let allow = match reply {
                    Ok(reply) => reply.allow,
                    Err(error) => {
                        // Fail closed: a persistence/recording error must deny the engine.
                        eprintln!(
                            "witcode: browser permission answer failed for tab {} permission={permission} origin={origin}: {}; denying",
                            entry.tab_id,
                            sanitize_log_text(&error.to_string())
                        );
                        false
                    }
                };
                jobs.push(PermissionResolveJob {
                    session: Arc::clone(&session),
                    key: entry.key,
                    engine_request_id: entry.engine_request_id,
                    allow,
                });
            }
            (jobs, origin, permission)
        };
        let granted = jobs.iter().any(|job| job.allow);
        eprintln!(
            "witcode: browser permission decision={} permission={permission} origin={origin} action={}",
            if granted { "granted" } else { "denied" },
            prompt_action_name(&action)
        );
        self.resolve_permission_jobs(jobs);
        Ok(Value::Null)
    }

    fn expire_permission_prompts(&self) {
        let now_ms = unix_millis();
        let expired: Vec<(PendingPermissionPrompt, SharedSession)> = {
            let mut inner = self.lock_inner();
            let mut ids = Vec::new();
            for (request_id, pending) in &inner.pending_permissions {
                if pending.deadline_ms <= now_ms {
                    ids.push(request_id.clone());
                }
            }
            if ids.is_empty() {
                return;
            }
            let session = Arc::clone(&inner.session);
            let mut expired = Vec::with_capacity(ids.len());
            for request_id in ids {
                let Some(pending) = inner.pending_permissions.remove(&request_id) else {
                    continue;
                };
                // Timeout settles as `dismiss`: deny the engine, record nothing.
                for entry in &pending.entries {
                    let mut visit = inner
                        .visit_permissions
                        .remove(&entry.tab_id)
                        .unwrap_or_default();
                    let _ = inner.host.permissions_mut().answer_permission(
                        &entry.request,
                        PermissionDecision::Dismiss,
                        &mut visit,
                    );
                    if !visit.is_empty() {
                        inner.visit_permissions.insert(entry.tab_id.clone(), visit);
                    }
                }
                expired.push((pending, Arc::clone(&session)));
            }
            expired
        };
        for (pending, session) in expired {
            eprintln!(
                "witcode: browser permission prompt timed out permission={} origin={}",
                pending.permission, pending.origin
            );
            let jobs = pending
                .entries
                .into_iter()
                .map(|entry| PermissionResolveJob {
                    session: Arc::clone(&session),
                    key: entry.key,
                    engine_request_id: entry.engine_request_id,
                    allow: false,
                })
                .collect();
            self.resolve_permission_jobs(jobs);
        }
    }

    fn get_site_permissions(&self) -> Result<Value, String> {
        let snapshot = {
            let inner = self.lock_inner();
            inner.host.permissions().snapshot()
        };
        serde_json::to_value(snapshot)
            .map_err(|error| format!("failed to serialize site permissions: {error}"))
    }

    fn site_permission_set(&self, args: SitePermissionSetArgs) -> Result<Value, String> {
        if !is_site_permission_capability(&args.permission) {
            return Err("setEmbeddedBrowserSitePermission: unsupported permission".to_owned());
        }
        let origin = validate_site_permission_origin(&args.origin)
            .map_err(|error| format!("setEmbeddedBrowserSitePermission failed: {error}"))?;
        let permission = PermissionKey::new(&args.permission)
            .map_err(|_| "setEmbeddedBrowserSitePermission: unsupported permission".to_owned())?;
        let target_state = match &args.state {
            SitePermissionInput::Allow => ProfilePermissionState::Allow,
            SitePermissionInput::Deny => ProfilePermissionState::Deny,
            SitePermissionInput::Ask => ProfilePermissionState::Default,
        };
        let _sync = self
            .permission_sync
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let (session, previous, snapshot) = {
            let mut inner = self.lock_inner();
            let previous = inner.host.permissions().get(&origin, &permission);
            let snapshot = inner
                .host
                .permissions_mut()
                .set_site_permission(&origin, &args.permission, args.state)
                .map_err(|error| format!("setEmbeddedBrowserSitePermission failed: {error}"))?;
            (Arc::clone(&inner.session), previous, snapshot)
        };
        // Mirror the saved decision into the WebView2 shared profile permission cache so a
        // deny/reset takes effect against already-cached engine grants. A failure rolls the store
        // back (the engine keeps its previous cache) and fails closed with a redacted message.
        if let Err(error) =
            session.set_profile_permission_state(&origin, &args.permission, target_state)
        {
            eprintln!(
                "witcode: browser site permission profile sync failed for {}: {}",
                sanitize_log_text(&origin),
                sanitize_log_text(&error)
            );
            let restore = SitePermissionInput::from_state(previous);
            let mut inner = self.lock_inner();
            if let Err(rollback_error) = inner.host.permissions_mut().set_site_permission(
                &origin,
                permission.as_str(),
                restore,
            ) {
                eprintln!(
                    "witcode: browser site permission store rollback failed: {}",
                    sanitize_log_text(&rollback_error.to_string())
                );
            }
            return Err(
                "setEmbeddedBrowserSitePermission failed: profile permission update failed"
                    .to_owned(),
            );
        }
        serde_json::to_value(snapshot)
            .map_err(|error| format!("failed to serialize site permissions: {error}"))
    }

    fn site_permission_reset(&self, args: SitePermissionResetArgs) -> Result<Value, String> {
        let origin = validate_site_permission_origin(&args.origin)
            .map_err(|error| format!("resetEmbeddedBrowserSitePermission failed: {error}"))?;
        let _sync = self
            .permission_sync
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let (session, previous, snapshot) = {
            let mut inner = self.lock_inner();
            let previous: Vec<(String, PermissionKey, PermissionState)> = inner
                .host
                .permissions()
                .list()
                .iter()
                .filter(|decision| decision.origin == origin)
                .map(|decision| {
                    (
                        decision.origin.clone(),
                        decision.permission.clone(),
                        decision.setting,
                    )
                })
                .collect();
            let snapshot = inner
                .host
                .permissions_mut()
                .reset_site_permissions_for_origin(&origin)
                .map_err(|error| format!("resetEmbeddedBrowserSitePermission failed: {error}"))?;
            (Arc::clone(&inner.session), previous, snapshot)
        };
        if let Err(error) = self.sync_profile_permission_resets(&session, &previous) {
            eprintln!(
                "witcode: browser profile permission reset failed for {}: {}",
                sanitize_log_text(&origin),
                sanitize_log_text(&error)
            );
            self.restore_site_permissions(&session, &previous);
            return Err(
                "resetEmbeddedBrowserSitePermission failed: profile permission update failed"
                    .to_owned(),
            );
        }
        serde_json::to_value(snapshot)
            .map_err(|error| format!("failed to serialize site permissions: {error}"))
    }

    fn site_permissions_clear(&self) -> Result<Value, String> {
        let _sync = self
            .permission_sync
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let (session, previous, snapshot) = {
            let mut inner = self.lock_inner();
            let previous: Vec<(String, PermissionKey, PermissionState)> = inner
                .host
                .permissions()
                .list()
                .iter()
                .map(|decision| {
                    (
                        decision.origin.clone(),
                        decision.permission.clone(),
                        decision.setting,
                    )
                })
                .collect();
            let snapshot = inner
                .host
                .permissions_mut()
                .clear_site_permissions()
                .map_err(|error| format!("clearEmbeddedBrowserSitePermissions failed: {error}"))?;
            (Arc::clone(&inner.session), previous, snapshot)
        };
        if let Err(error) = self.sync_profile_permission_resets(&session, &previous) {
            eprintln!(
                "witcode: browser profile permission clear failed: {}",
                sanitize_log_text(&error)
            );
            self.restore_site_permissions(&session, &previous);
            return Err(
                "clearEmbeddedBrowserSitePermissions failed: profile permission update failed"
                    .to_owned(),
            );
        }
        serde_json::to_value(snapshot)
            .map_err(|error| format!("failed to serialize site permissions: {error}"))
    }

    /// Resets engine profile permission cache entries for the given previously-saved decisions.
    /// On an engine failure, already-reset entries are re-applied to their previous states and an
    /// error is returned so the caller can roll the JSON store back.
    fn sync_profile_permission_resets(
        &self,
        session: &SharedSession,
        previous: &[(String, PermissionKey, PermissionState)],
    ) -> Result<(), String> {
        let mut applied: Vec<&(String, PermissionKey, PermissionState)> = Vec::new();
        for entry in previous {
            let (origin, permission, _) = entry;
            if let Err(error) = session.set_profile_permission_state(
                origin,
                permission.as_str(),
                ProfilePermissionState::Default,
            ) {
                for (done_origin, done_permission, done_state) in applied.iter().rev().copied() {
                    let state = match done_state {
                        PermissionState::Allow => ProfilePermissionState::Allow,
                        PermissionState::Deny => ProfilePermissionState::Deny,
                    };
                    let _ = session.set_profile_permission_state(
                        done_origin,
                        done_permission.as_str(),
                        state,
                    );
                }
                return Err(format!("profile permission update failed: {error}"));
            }
            applied.push(entry);
        }
        Ok(())
    }

    /// Restores the store (and engine cache for decisions that were reset but rolled back) after
    /// a failed profile-permission reset/clear. Errors are logged only; the original failure is
    /// what callers surface.
    fn restore_site_permissions(
        &self,
        session: &SharedSession,
        previous: &[(String, PermissionKey, PermissionState)],
    ) {
        {
            let mut inner = self.lock_inner();
            for (origin, permission, setting) in previous {
                let input = SitePermissionInput::from_state(Some(*setting));
                if let Err(error) = inner.host.permissions_mut().set_site_permission(
                    origin,
                    permission.as_str(),
                    input,
                ) {
                    eprintln!(
                        "witcode: browser site permission rollback failed: {}",
                        sanitize_log_text(&error.to_string())
                    );
                }
            }
        }
        for (origin, permission, setting) in previous {
            let state = match setting {
                PermissionState::Allow => ProfilePermissionState::Allow,
                PermissionState::Deny => ProfilePermissionState::Deny,
            };
            let _ = session.set_profile_permission_state(origin, permission.as_str(), state);
        }
    }

    // ---- B3 preview source ------------------------------------------------------------------

    fn resolve_preview_source(&self, url: &str) -> Result<Value, String> {
        let now_unix = unix_secs();
        let resolved = {
            let inner = self.lock_inner();
            inner
                .host
                .url_policy()
                .resolve_preview_source(url, now_unix)
        };
        Ok(match resolved {
            Some(file_url) => Value::String(file_url),
            None => Value::Null,
        })
    }

    // ---- B4 screenshot surface / data clear / extensions / chrome import ---------------------

    fn screenshot_surface_ready(&self, args: ScreenshotSurfaceReadyArgs) -> Result<Value, String> {
        let ready = SurfaceReady {
            request_id: args.request_id,
            scope: SurfaceScope {
                workspace_key: args.workspace_key,
                remote_session_id: args.remote_session_id,
                session_id: args.session_id,
                tab_id: args.tab_id,
                browser_id: args.browser_id,
                browser_generation: args.browser_generation,
            },
            web_contents_id: args.web_contents_id,
            viewport: (args.viewport.width, args.viewport.height),
            surface_scale: args.surface_scale,
        };
        let outcome = {
            let mut inner = self.lock_inner();
            inner
                .screenshot_surface
                .acknowledge_ready(&ready, unix_millis())
        };
        match outcome {
            ReadyOutcome::Matched { .. } => {}
            ReadyOutcome::Ignored { reason } => {
                eprintln!("witcode: browser screenshot surface ready ignored: {reason}");
            }
        }
        Ok(Value::Null)
    }

    /// Requests an advisory screenshot-surface prepare handshake for `tab_id`.
    ///
    /// The renderer receives `onBrowserViewScreenshotSurfacePrepare` (or a queued/reused
    /// outcome); it answers with `browserViewScreenshotSurfaceReady`, after which the lease is
    /// released through [`Self::release_screenshot_surface`] or when it times out in `poll`.
    /// `captureBrowserGuestPage` deliberately does not block on this handshake (B2-D10).
    pub fn prepare_screenshot_surface(
        &self,
        tab_id: &str,
        viewport_mode: Option<ViewportMode>,
        surface_scale_mode: Option<SurfaceScaleMode>,
        timeout_ms: Option<u64>,
    ) -> Value {
        let Some(tab_id) = TabId::new(tab_id.to_owned()) else {
            return json!({ "outcome": "rejected", "reason": "invalid_tab_id" });
        };
        let key = tab_id.as_str().to_owned();
        let outcome = {
            let mut inner = self.lock_inner();
            let Some(tab) = inner.host.tab(&tab_id).cloned() else {
                return json!({ "outcome": "rejected", "reason": "tab_not_found" });
            };
            if tab.owner.window_label != self.trusted_window {
                return json!({ "outcome": "rejected", "reason": "tab_not_owned" });
            }
            let Some(web_contents_id) = tab.guest.as_ref().map(|guest| guest.web_contents_id)
            else {
                return json!({ "outcome": "rejected", "reason": "guest_not_attached" });
            };
            if !inner.session.has_guest(&key)
                || inner.native_guests.get(&key) != Some(&web_contents_id)
            {
                return json!({ "outcome": "rejected", "reason": "guest_not_attached" });
            }
            let viewport = Self::screenshot_surface_viewport(&inner, &key, &tab);
            let timeout = timeout_ms
                .unwrap_or(witcode_browser_webview2::DEFAULT_PREPARE_TIMEOUT_MS)
                .clamp(1, MAX_SCREENSHOT_SURFACE_TIMEOUT_MS);
            let request = SurfaceRequest {
                request_id: uuid::Uuid::new_v4().to_string(),
                scope: SurfaceScope {
                    workspace_key: tab.owner.workspace_key.clone(),
                    remote_session_id: tab.owner.remote_session_id.clone(),
                    session_id: tab.owner.session_id.clone(),
                    tab_id: key.clone(),
                    browser_id: tab.browser_id.clone(),
                    browser_generation: tab.browser_generation,
                },
                web_contents_id,
                viewport,
                viewport_mode,
                surface_scale_mode,
                timeout_ms: Some(timeout),
            };
            inner
                .screenshot_surface
                .request_prepare(request, unix_millis())
        };
        match outcome {
            PrepareOutcome::Emit {
                request,
                deadline_ms,
            } => {
                let request_id = request.request_id.clone();
                self.emit_surface_actions(vec![CoordinatorAction::Emit {
                    request,
                    deadline_ms,
                }]);
                json!({ "outcome": "emit", "requestId": request_id, "deadlineMs": deadline_ms })
            }
            PrepareOutcome::Reuse { request_id } => {
                json!({ "outcome": "reuse", "requestId": request_id })
            }
            PrepareOutcome::Queued => json!({ "outcome": "queued" }),
            PrepareOutcome::Rejected { reason } => {
                json!({ "outcome": "rejected", "reason": reason })
            }
        }
    }

    /// Releases an acknowledged screenshot-surface lease, emitting
    /// `onBrowserViewScreenshotSurfaceRelease` when the lease was ready. Ready leases only.
    pub fn release_screenshot_surface(&self, request_id: &str) -> Value {
        let outcome = {
            let mut inner = self.lock_inner();
            inner.screenshot_surface.release(request_id)
        };
        match outcome {
            ReleaseOutcome::Release {
                request_id,
                payload,
            } => {
                self.emit_surface_actions(vec![CoordinatorAction::Release {
                    request_id: request_id.clone(),
                    payload,
                }]);
                json!({ "outcome": "released", "requestId": request_id })
            }
            ReleaseOutcome::Ignored => json!({ "outcome": "ignored" }),
        }
    }

    fn tick_screenshot_surface(&self) {
        let actions = {
            let mut inner = self.lock_inner();
            inner.screenshot_surface.tick(unix_millis())
        };
        if !actions.is_empty() {
            self.emit_surface_actions(actions);
        }
    }

    fn emit_surface_actions(&self, actions: Vec<CoordinatorAction>) {
        for action in actions {
            match action {
                CoordinatorAction::Emit {
                    request,
                    deadline_ms: _,
                } => {
                    let SurfaceRequest {
                        request_id,
                        scope,
                        web_contents_id,
                        viewport,
                        viewport_mode,
                        surface_scale_mode,
                        timeout_ms,
                    } = request;
                    let mut payload = Self::surface_scope_json(&scope);
                    payload.insert("requestId".to_owned(), json!(request_id));
                    payload.insert("webContentsId".to_owned(), json!(web_contents_id));
                    payload.insert(
                        "viewport".to_owned(),
                        json!({ "width": viewport.0, "height": viewport.1 }),
                    );
                    if let Some(mode) = viewport_mode {
                        payload.insert("viewportMode".to_owned(), json!(mode.as_str()));
                    }
                    if let Some(mode) = surface_scale_mode {
                        payload.insert("surfaceScaleMode".to_owned(), json!(mode.as_str()));
                    }
                    payload.insert(
                        "timeoutMs".to_owned(),
                        json!(timeout_ms
                            .unwrap_or(witcode_browser_webview2::DEFAULT_PREPARE_TIMEOUT_MS)),
                    );
                    self.emit_event(
                        "onBrowserViewScreenshotSurfacePrepare",
                        Value::Object(payload),
                    );
                }
                CoordinatorAction::Release {
                    request_id: _,
                    payload,
                } => {
                    self.emit_event("onBrowserViewScreenshotSurfaceRelease", payload.to_json());
                }
            }
        }
    }

    fn surface_scope_json(scope: &SurfaceScope) -> JsonMap<String, Value> {
        let mut map = JsonMap::new();
        map.insert(
            "workspaceKey".to_owned(),
            json!(scope.workspace_key.clone()),
        );
        if let Some(remote_session_id) = &scope.remote_session_id {
            map.insert(
                "remoteSessionId".to_owned(),
                json!(remote_session_id.clone()),
            );
        }
        map.insert("sessionId".to_owned(), json!(scope.session_id.clone()));
        map.insert("tabId".to_owned(), json!(scope.tab_id.clone()));
        map.insert("browserId".to_owned(), json!(scope.browser_id.clone()));
        map.insert(
            "browserGeneration".to_owned(),
            json!(scope.browser_generation),
        );
        map
    }

    fn screenshot_surface_viewport(
        inner: &BrowserInner,
        key: &str,
        tab: &BrowserTab,
    ) -> (u32, u32) {
        if let Some(viewport) = tab.viewport.as_ref() {
            if viewport.width > 0 && viewport.height > 0 {
                return (viewport.width, viewport.height);
            }
        }
        if let Some(rect) = inner.surfaces.get(key) {
            if rect.width.is_finite() && rect.height.is_finite() {
                let width = rect.width.round();
                let height = rect.height.round();
                if width >= 1.0 && height >= 1.0 {
                    return (width as u32, height as u32);
                }
            }
        }
        (DEFAULT_GUEST_WIDTH as u32, DEFAULT_GUEST_HEIGHT as u32)
    }

    fn clear_embedded_browser_data(&self, args: ClearEmbeddedDataArgs) -> Result<Value, String> {
        // Serialize with site-permission CRUD so a concurrent set/reset cannot race the
        // "all" clear's store/engine cache synchronization (M-2).
        let _sync = self
            .permission_sync
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let kind = match args.mode {
            EmbeddedDataClearMode::Cache => DataClearKind::Cache,
            EmbeddedDataClearMode::All => DataClearKind::All,
        };
        let session = {
            let inner = self.lock_inner();
            Arc::clone(&inner.session)
        };
        if let Err(error) = session.clear_browsing_data(kind) {
            eprintln!(
                "witcode: browser clearEmbeddedBrowserData engine failed: {}",
                sanitize_log_text(&error.to_string())
            );
            return Ok(json!({ "success": false, "error": "embedded_browser_clear_failed" }));
        }
        if args.mode == EmbeddedDataClearMode::Cache {
            return Ok(json!({ "success": true }));
        }
        let (previous, permission_cleared, drain) = {
            let mut inner = self.lock_inner();
            let previous: Vec<(String, PermissionKey, PermissionState)> = inner
                .host
                .permissions()
                .list()
                .iter()
                .map(|decision| {
                    (
                        decision.origin.clone(),
                        decision.permission.clone(),
                        decision.setting,
                    )
                })
                .collect();
            let mut permission_cleared = true;
            if let Err(error) = inner.host.permissions_mut().clear_site_permissions() {
                eprintln!(
                    "witcode: browser clearEmbeddedBrowserData site permission clear failed: {}",
                    sanitize_log_text(&error.to_string())
                );
                permission_cleared = false;
            }
            inner.visit_permissions.clear();
            let mut drain = PendingDrain::default();
            // Pending permission prompts fail closed: deny every entry and drop the prompt.
            let request_ids: Vec<String> = inner.pending_permissions.keys().cloned().collect();
            for request_id in request_ids {
                if let Some(prompt) = inner.pending_permissions.remove(&request_id) {
                    for entry in prompt.entries {
                        drain.permission_denies.push(PermissionResolveJob {
                            session: Arc::clone(&inner.session),
                            key: entry.key,
                            engine_request_id: entry.engine_request_id,
                            allow: false,
                        });
                    }
                }
            }
            // Pending human save dialogs are canceled (S3/§4.1 cleanup boundary).
            let human_save_ids: Vec<u64> = inner
                .pending_downloads
                .iter()
                .filter(|(_, pending)| {
                    matches!(pending.kind, PendingDownloadKind::HumanSave { .. })
                })
                .map(|(download_id, _)| *download_id)
                .collect();
            for download_id in human_save_ids {
                if let Some(pending) = Self::release_pending_download(&mut inner, download_id) {
                    if let PendingDownloadKind::HumanSave { request_id } = pending.kind {
                        let _ = inner.host.downloads_mut().answer_save(request_id, None);
                    }
                    drain.download_cancels.push(DownloadCancelJob {
                        session: Arc::clone(&inner.session),
                        key: pending.key,
                        download_id,
                        cleanup_path: pending.path,
                    });
                }
            }
            // Screenshot surface leases: release every active/queued lease.
            let mut tab_ids: Vec<String> = inner
                .host
                .tabs()
                .map(|tab| tab.id.as_str().to_owned())
                .collect();
            if let Some(active) = inner.screenshot_surface.active_request() {
                if !tab_ids.contains(&active.scope.tab_id) {
                    tab_ids.push(active.scope.tab_id.clone());
                }
            }
            for tab_id in tab_ids {
                drain
                    .surface_actions
                    .extend(inner.screenshot_surface.cancel_for_tab(&tab_id));
            }
            (previous, permission_cleared, drain)
        };
        self.finish_drain(drain);
        if !permission_cleared {
            return Ok(json!({ "success": false, "error": "embedded_browser_clear_failed" }));
        }
        if !previous.is_empty() {
            // Reset the shared WebView2 profile permission cache to match the cleared store.
            if let Err(error) = self.sync_profile_permission_resets(&session, &previous) {
                eprintln!(
                    "witcode: browser clearEmbeddedBrowserData profile permission reset failed: {}",
                    sanitize_log_text(&error)
                );
                self.restore_site_permissions(&session, &previous);
                return Ok(json!({ "success": false, "error": "embedded_browser_clear_failed" }));
            }
        }
        Ok(json!({ "success": true }))
    }

    fn import_chrome_browser_data(&self, args: ImportChromeDataArgs) -> Result<Value, String> {
        let (session, active_guest) = {
            let inner = self.lock_inner();
            let mut best: Option<((bool, bool, bool), String)> = None;
            for tab in inner.host.tabs() {
                if tab.owner.window_label != self.trusted_window {
                    continue;
                }
                let key = tab.id.as_str().to_owned();
                let Some(web_contents_id) = tab.guest.as_ref().map(|guest| guest.web_contents_id)
                else {
                    continue;
                };
                if !inner.session.has_guest(&key)
                    || inner.native_guests.get(&key) != Some(&web_contents_id)
                {
                    continue;
                }
                let score = (tab.selected, tab.visible, tab.current_task);
                if best.as_ref().is_none_or(|(current, _)| score > *current) {
                    best = Some((score, key));
                }
            }
            (Arc::clone(&inner.session), best.map(|(_, key)| key))
        };
        Ok(chrome_import::import_chrome_browser_data(
            &session,
            active_guest.as_deref(),
            args.allow_elevated_chrome_decryption,
        ))
    }

    fn open_browser_extensions_page(
        &self,
        args: OpenBrowserExtensionsPageArgs,
    ) -> Result<Value, String> {
        let url = match args.browser {
            ExtensionBrowser::Chrome => "chrome://extensions",
            ExtensionBrowser::Edge => "edge://extensions",
        };
        if let Err(error) = clipboard::set_clipboard_text(url) {
            eprintln!(
                "witcode: browser openBrowserExtensionsPage clipboard write failed: {}",
                sanitize_log_text(&error)
            );
        }
        Ok(json!({ "result": "copied", "url": url }))
    }

    fn open_chrome_extension_directory(&self) -> Result<Value, String> {
        let dir = match ensure_chrome_extension_directory(&self.data_root) {
            Ok(dir) => dir,
            Err(error) => {
                eprintln!(
                    "witcode: browser openChromeExtensionDirectory preparation failed: {}",
                    sanitize_log_text(&error)
                );
                return Ok(
                    json!({ "success": false, "error": "chrome_extension_directory_unavailable" }),
                );
            }
        };
        let directory = dir.to_string_lossy().into_owned();
        let opened = crate::platform::open::open_in_file_manager(&directory);
        let success = opened
            .get("success")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        if success {
            Ok(json!({ "success": true, "directory": directory }))
        } else {
            eprintln!(
                "witcode: browser openChromeExtensionDirectory open failed: {}",
                sanitize_log_text(
                    opened
                        .get("error")
                        .and_then(Value::as_str)
                        .unwrap_or("open_failed")
                )
            );
            Ok(json!({ "success": false, "error": "chrome_extension_directory_open_failed" }))
        }
    }

    // ---- B2 downloads -----------------------------------------------------------------------

    fn emit_download_started(&self, web_contents_id: i64, url: &str) {
        self.emit_event(
            "onBrowserViewDownloadStarted",
            json!({
                "webContentsId": web_contents_id,
                "urls": [url],
            }),
        );
    }

    /// Checks that the engine download still belongs to a live guest of this window.
    fn download_guest_alive(
        inner: &BrowserInner,
        key: &str,
        web_contents_id: i64,
        trusted_window: &str,
    ) -> bool {
        let Some(tab_id) = TabId::new(key.to_owned()) else {
            return false;
        };
        let Some(tab) = inner.host.tab(&tab_id) else {
            return false;
        };
        !tab.destroyed
            && tab.owner.window_label == trusted_window
            && tab
                .guest
                .as_ref()
                .is_some_and(|guest| guest.web_contents_id == web_contents_id)
            && inner.native_guests.get(key) == Some(&web_contents_id)
    }

    /// Removes a pending agent download and cancels its DownloadManager record (idempotent).
    fn rollback_agent_pending_locked(inner: &mut BrowserInner, download_id: u64, record_id: u64) {
        let _ = Self::release_pending_download(inner, download_id);
        let _ = inner.host.downloads_mut().cancel_download(record_id);
    }

    fn rollback_agent_download_start(&self, download_id: u64, record_id: u64) {
        let mut inner = self.lock_inner();
        Self::rollback_agent_pending_locked(&mut inner, download_id, record_id);
    }

    /// Deletes a terminal/canceled agent download file under {data_root}/downloads, deferring
    /// the removal (bounded retries in poll) when the engine still holds the file handle.
    fn cleanup_agent_download_file(&self, path: &Path) {
        match remove_agent_download_file_checked(&self.data_root, path) {
            RemoveFileOutcome::Removed | RemoveFileOutcome::Missing => {
                let key = reserved_download_path_key(path);
                self.lock_inner().deferred_deletes.remove(&key);
            }
            RemoveFileOutcome::Retry => {
                let key = reserved_download_path_key(path);
                let mut inner = self.lock_inner();
                let attempts = inner
                    .deferred_deletes
                    .get(&key)
                    .map(|(_, attempts)| *attempts)
                    .unwrap_or(0);
                if attempts < MAX_DELETE_RETRIES {
                    inner
                        .deferred_deletes
                        .insert(key, (path.to_path_buf(), attempts + 1));
                    eprintln!(
                        "witcode: browser download cleanup deferred (attempt {})",
                        attempts + 1
                    );
                } else {
                    inner.deferred_deletes.remove(&key);
                    eprintln!(
                        "witcode: browser download cleanup gave up after {MAX_DELETE_RETRIES} attempts"
                    );
                }
            }
        }
    }

    /// Retries deferred agent download file deletions (bounded by MAX_DELETE_RETRIES).
    fn retry_deferred_deletes(&self) {
        let entries: Vec<(String, PathBuf, u8)> = {
            let inner = self.lock_inner();
            inner
                .deferred_deletes
                .iter()
                .map(|(key, (path, attempts))| (key.clone(), path.clone(), *attempts))
                .collect()
        };
        for (key, path, attempts) in entries {
            match remove_agent_download_file_checked(&self.data_root, &path) {
                RemoveFileOutcome::Removed | RemoveFileOutcome::Missing => {
                    self.lock_inner().deferred_deletes.remove(&key);
                }
                RemoveFileOutcome::Retry => {
                    let mut inner = self.lock_inner();
                    if let Some(entry) = inner.deferred_deletes.get_mut(&key) {
                        if attempts >= MAX_DELETE_RETRIES {
                            inner.deferred_deletes.remove(&key);
                            eprintln!(
                                "witcode: browser download cleanup gave up after {MAX_DELETE_RETRIES} attempts"
                            );
                        } else {
                            entry.1 = attempts + 1;
                            eprintln!(
                                "witcode: browser download cleanup still blocked (attempt {})",
                                attempts + 1
                            );
                        }
                    }
                }
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn finish_agent_download_start(
        &self,
        key: &str,
        download_id: u64,
        url: &str,
        tab_id: &TabId,
        record_id: u64,
        name: &str,
        web_contents_id: i64,
        session: &SharedSession,
    ) {
        // Directory preparation and unique-name probing are filesystem I/O; run them outside
        // the manager lock (S3-07).
        let tab_dir = match ensure_agent_download_dirs(&self.data_root, tab_id) {
            Ok(dir) => dir,
            Err(error) => {
                self.rollback_agent_download_start(download_id, record_id);
                eprintln!(
                    "witcode: browser agent download directory unavailable for tab {key}: {}",
                    sanitize_log_text(&error)
                );
                if let Err(error) =
                    session.resolve_download(key, download_id, DownloadResolve::Cancel)
                {
                    eprintln!(
                        "witcode: browser download cancel failed for tab {key}: {}",
                        sanitize_log_text(&error.to_string())
                    );
                }
                return;
            }
        };
        const MAX_RESERVE_ATTEMPTS: usize = 16;
        let mut reserved = {
            let inner = self.lock_inner();
            inner.reserved_download_paths.clone()
        };
        let mut chosen: Option<PathBuf> = None;
        let mut aborted = false;
        for _ in 0..MAX_RESERVE_ATTEMPTS {
            let candidate = unique_download_path_reserved(&tab_dir, name, &reserved);
            let candidate_key = reserved_download_path_key(&candidate);
            let mut inner = self.lock_inner();
            let pending_ok = inner
                .pending_downloads
                .get(&download_id)
                .is_some_and(|pending| {
                    pending.key == key
                        && matches!(
                            pending.kind,
                            PendingDownloadKind::Agent { record_id: pending_record }
                                if pending_record == record_id
                        )
                });
            if !pending_ok
                || !Self::download_guest_alive(&inner, key, web_contents_id, &self.trusted_window)
            {
                Self::rollback_agent_pending_locked(&mut inner, download_id, record_id);
                aborted = true;
                break;
            }
            if !inner.reserved_download_paths.contains(&candidate_key)
                && std::fs::symlink_metadata(&candidate).is_err()
            {
                inner.reserved_download_paths.insert(candidate_key);
                if let Some(pending) = inner.pending_downloads.get_mut(&download_id) {
                    pending.path = Some(candidate.clone());
                }
                chosen = Some(candidate);
                break;
            }
            reserved = inner.reserved_download_paths.clone();
        }
        if aborted {
            eprintln!("witcode: browser agent download aborted before resolve for tab {key}");
            if let Err(error) = session.resolve_download(key, download_id, DownloadResolve::Cancel)
            {
                eprintln!(
                    "witcode: browser download cancel failed for tab {key}: {}",
                    sanitize_log_text(&error.to_string())
                );
            }
            return;
        }
        let Some(path) = chosen else {
            self.rollback_agent_download_start(download_id, record_id);
            eprintln!("witcode: browser agent download path reservation exhausted for tab {key}");
            if let Err(error) = session.resolve_download(key, download_id, DownloadResolve::Cancel)
            {
                eprintln!(
                    "witcode: browser download cancel failed for tab {key}: {}",
                    sanitize_log_text(&error.to_string())
                );
            }
            return;
        };
        if let Err(error) =
            session.resolve_download(key, download_id, DownloadResolve::AllowToPath(path))
        {
            eprintln!(
                "witcode: browser download allow failed for tab {key}: {}",
                sanitize_log_text(&error.to_string())
            );
            self.rollback_agent_download_start(download_id, record_id);
            return;
        }
        // Re-validate under the lock before emitting (S3-09): a concurrent close/detach must not
        // produce a ghost onBrowserViewDownloadStarted for a dead guest.
        let still_alive = {
            let inner = self.lock_inner();
            inner
                .pending_downloads
                .get(&download_id)
                .is_some_and(|pending| {
                    pending.key == key
                        && matches!(
                            pending.kind,
                            PendingDownloadKind::Agent { record_id: pending_record }
                                if pending_record == record_id
                        )
                })
                && Self::download_guest_alive(&inner, key, web_contents_id, &self.trusted_window)
        };
        if still_alive {
            self.emit_download_started(web_contents_id, url);
        } else {
            self.rollback_agent_download_start(download_id, record_id);
            if let Err(error) = session.resolve_download(key, download_id, DownloadResolve::Cancel)
            {
                eprintln!(
                    "witcode: browser download cancel failed for tab {key}: {}",
                    sanitize_log_text(&error.to_string())
                );
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn decide_download_start(
        &self,
        inner: &mut BrowserInner,
        key: &str,
        download_id: u64,
        url: &str,
        suggested_name: &str,
        mime: &str,
        total_bytes: Option<u64>,
        now_ms: u64,
    ) -> DownloadStartOutcome {
        let Some(tab_id) = TabId::new(key.to_owned()) else {
            return DownloadStartOutcome::Cancel {
                reason: "invalid tab id".to_owned(),
            };
        };
        let Some(tab) = inner.host.tab(&tab_id).cloned() else {
            return DownloadStartOutcome::Cancel {
                reason: "tab not found".to_owned(),
            };
        };
        if tab.owner.window_label != self.trusted_window {
            return DownloadStartOutcome::Cancel {
                reason: "tab is not owned by this window".to_owned(),
            };
        }
        if tab.destroyed {
            return DownloadStartOutcome::Cancel {
                reason: "tab destroyed".to_owned(),
            };
        }
        let Some(guest) = tab.guest.as_ref() else {
            return DownloadStartOutcome::Cancel {
                reason: "guest not attached".to_owned(),
            };
        };
        let web_contents_id = guest.web_contents_id;
        let request = DownloadRequest {
            tab_id: tab_id.clone(),
            url: url.to_owned(),
            original_url: None,
            suggested_name: suggested_name.to_owned(),
            mime: mime.to_owned(),
            total_bytes,
            agent_driven: tab.origin == TabOrigin::Agent,
            is_save_image: false,
            blocked_context: false,
        };
        let decision = inner.host.downloads_mut().begin_download(request);
        match decision {
            DownloadDecision::Rejected { reason, .. } => DownloadStartOutcome::Cancel {
                reason: format!("rejected: {reason:?}"),
            },
            DownloadDecision::AgentStarted(record) => {
                Self::touch_activity(inner, key, now_ms);
                inner.pending_downloads.insert(
                    download_id,
                    PendingDownload {
                        tab_id: tab_id.clone(),
                        key: key.to_owned(),
                        download_id,
                        kind: PendingDownloadKind::Agent {
                            record_id: record.id,
                        },
                        deadline_ms: None,
                        path: None,
                    },
                );
                DownloadStartOutcome::AgentNeedsPath {
                    tab_id,
                    record_id: record.id,
                    name: record.name,
                    web_contents_id,
                }
            }
            DownloadDecision::HumanSaveRequired {
                request_id, name, ..
            } => {
                Self::touch_activity(inner, key, now_ms);
                inner.pending_downloads.insert(
                    download_id,
                    PendingDownload {
                        tab_id,
                        key: key.to_owned(),
                        download_id,
                        kind: PendingDownloadKind::HumanSave { request_id },
                        deadline_ms: Some(now_ms.saturating_add(self.human_save_timeout_ms)),
                        path: None,
                    },
                );
                DownloadStartOutcome::HumanSave {
                    request_id,
                    name,
                    web_contents_id,
                }
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn handle_download_starting(
        &self,
        key: &str,
        download_id: u64,
        url: &str,
        suggested_name: &str,
        mime: &str,
        total_bytes: Option<u64>,
    ) {
        let now_ms = unix_millis();
        let (outcome, session) = {
            let mut inner = self.lock_inner();
            let session = Arc::clone(&inner.session);
            let outcome = self.decide_download_start(
                &mut inner,
                key,
                download_id,
                url,
                suggested_name,
                mime,
                total_bytes,
                now_ms,
            );
            (outcome, session)
        };
        match outcome {
            DownloadStartOutcome::Cancel { reason } => {
                eprintln!(
                    "witcode: browser download cancelled for tab {key}: {reason} url={}",
                    sanitize_url_for_log(url)
                );
                if let Err(error) =
                    session.resolve_download(key, download_id, DownloadResolve::Cancel)
                {
                    eprintln!(
                        "witcode: browser download cancel failed for tab {key}: {}",
                        sanitize_log_text(&error.to_string())
                    );
                }
            }
            DownloadStartOutcome::AgentNeedsPath {
                tab_id,
                record_id,
                name,
                web_contents_id,
            } => {
                self.finish_agent_download_start(
                    key,
                    download_id,
                    url,
                    &tab_id,
                    record_id,
                    &name,
                    web_contents_id,
                    &session,
                );
            }
            DownloadStartOutcome::HumanSave {
                request_id,
                name,
                web_contents_id,
            } => {
                // Re-validate under the lock before emitting/downloading the dialog (S3-09).
                let still_valid = {
                    let mut inner = self.lock_inner();
                    let pending_matches = inner.pending_downloads.get(&download_id).is_some_and(
                        |pending| {
                            pending.key == key
                                && matches!(
                                    pending.kind,
                                    PendingDownloadKind::HumanSave { request_id: pending_request }
                                        if pending_request == request_id
                                )
                        },
                    );
                    let valid = pending_matches
                        && Self::download_guest_alive(
                            &inner,
                            key,
                            web_contents_id,
                            &self.trusted_window,
                        );
                    if !valid {
                        if let Some(pending) =
                            Self::release_pending_download(&mut inner, download_id)
                        {
                            if let PendingDownloadKind::HumanSave { request_id } = pending.kind {
                                let _ = inner.host.downloads_mut().answer_save(request_id, None);
                            }
                        }
                    }
                    valid
                };
                if !still_valid {
                    return;
                }
                self.emit_download_started(web_contents_id, url);
                let inner = Arc::clone(&self.inner);
                let forbidden_roots = vec![self.data_root.clone()];
                let responder: SaveDialogResponder = Box::new(move |path| {
                    complete_human_save(&inner, &forbidden_roots, download_id, request_id, path);
                });
                (self.save_dialog)(name, responder);
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn handle_download_progress(
        &self,
        key: &str,
        download_id: u64,
        bytes_received: u64,
        total_bytes: Option<u64>,
        complete: bool,
        canceled: bool,
        interrupted: Option<String>,
    ) {
        let terminal = complete || canceled || interrupted.is_some();
        let mut cancel_requested = false;
        let mut cleanup_paths: Vec<PathBuf> = Vec::new();
        let mut verify_completed: Option<(u64, Option<PathBuf>)> = None;
        let session = {
            let mut inner = self.lock_inner();
            let session = Arc::clone(&inner.session);
            let Some(pending) = inner.pending_downloads.get(&download_id).cloned() else {
                return;
            };
            if pending.key != key {
                eprintln!(
                    "witcode: browser download progress key mismatch for download {download_id}"
                );
                return;
            }
            match pending.kind {
                PendingDownloadKind::Agent { record_id } => {
                    let update = inner.host.downloads_mut().on_progress(
                        record_id,
                        bytes_received,
                        total_bytes,
                        complete,
                        canceled,
                        interrupted.as_deref(),
                    );
                    match update {
                        Some(update) => {
                            Self::touch_activity(&mut inner, key, unix_millis());
                            if update.action == DownloadProgressAction::Cancel {
                                cancel_requested = true;
                                if let Some(released) =
                                    Self::release_pending_download(&mut inner, download_id)
                                {
                                    if let Some(path) = released.path {
                                        cleanup_paths.push(path);
                                    }
                                }
                            } else if update.record.state == DownloadState::Completed {
                                let released =
                                    Self::release_pending_download(&mut inner, download_id);
                                verify_completed =
                                    Some((record_id, released.and_then(|pending| pending.path)));
                            } else if update.record.state != DownloadState::Pending {
                                if let Some(released) =
                                    Self::release_pending_download(&mut inner, download_id)
                                {
                                    if let Some(path) = released.path {
                                        cleanup_paths.push(path);
                                    }
                                }
                            }
                        }
                        None => {
                            if terminal {
                                let record_state = inner
                                    .host
                                    .downloads()
                                    .record(record_id)
                                    .map(|record| record.state);
                                let released =
                                    Self::release_pending_download(&mut inner, download_id);
                                let path = released.and_then(|pending| pending.path);
                                if record_state == Some(DownloadState::Completed) {
                                    verify_completed = Some((record_id, path));
                                } else if let Some(path) = path {
                                    cleanup_paths.push(path);
                                }
                            }
                        }
                    }
                }
                PendingDownloadKind::HumanSave { request_id } => {
                    if terminal {
                        // S3-10: a terminal progress event for an unanswered human save must
                        // release the host pending_saves quota entry as well.
                        let _ = Self::release_pending_download(&mut inner, download_id);
                        let _ = inner.host.downloads_mut().answer_save(request_id, None);
                    }
                }
            }
            session
        };
        if cancel_requested {
            if let Err(error) = session.resolve_download(key, download_id, DownloadResolve::Cancel)
            {
                eprintln!(
                    "witcode: browser download over-limit cancel failed for tab {key}: {}",
                    sanitize_log_text(&error.to_string())
                );
            }
        }
        if let Some((record_id, path)) = verify_completed {
            // S3-05: enforce the 5 MiB cap and target invariants on disk at terminal state.
            let verdict = match path.as_deref() {
                Some(path) => verify_completed_agent_file(&self.data_root, path),
                None => TerminalFileVerdict::Missing,
            };
            match verdict {
                TerminalFileVerdict::Valid => {}
                TerminalFileVerdict::TooLarge => {
                    let mut inner = self.lock_inner();
                    let _ = inner
                        .host
                        .downloads_mut()
                        .mark_failed(record_id, DownloadFailure::TooLarge);
                    drop(inner);
                    if let Some(path) = path {
                        cleanup_paths.push(path);
                    }
                }
                TerminalFileVerdict::Missing | TerminalFileVerdict::Invalid => {
                    let mut inner = self.lock_inner();
                    let _ = inner
                        .host
                        .downloads_mut()
                        .mark_failed(record_id, DownloadFailure::FileFailed);
                }
            }
        }
        for path in cleanup_paths {
            self.cleanup_agent_download_file(&path);
        }
    }

    fn expire_human_saves(&self) {
        let now_ms = unix_millis();
        let jobs: Vec<DownloadCancelJob> = {
            let mut inner = self.lock_inner();
            let expired: Vec<u64> = inner
                .pending_downloads
                .iter()
                .filter(|(_, pending)| {
                    matches!(pending.kind, PendingDownloadKind::HumanSave { .. })
                        && pending
                            .deadline_ms
                            .is_some_and(|deadline| deadline <= now_ms)
                })
                .map(|(download_id, _)| *download_id)
                .collect();
            let session = Arc::clone(&inner.session);
            let mut jobs = Vec::with_capacity(expired.len());
            for download_id in expired {
                let Some(pending) = Self::release_pending_download(&mut inner, download_id) else {
                    continue;
                };
                if let PendingDownloadKind::HumanSave { request_id } = pending.kind {
                    let _ = inner.host.downloads_mut().answer_save(request_id, None);
                }
                jobs.push(DownloadCancelJob {
                    session: Arc::clone(&session),
                    key: pending.key,
                    download_id,
                    cleanup_path: pending.path,
                });
            }
            jobs
        };
        for job in jobs {
            eprintln!(
                "witcode: browser human save timed out for tab {} download {}",
                job.key, job.download_id
            );
            if let Err(error) =
                job.session
                    .resolve_download(&job.key, job.download_id, DownloadResolve::Cancel)
            {
                eprintln!(
                    "witcode: browser human save timeout cancel failed: {}",
                    sanitize_log_text(&error.to_string())
                );
            }
        }
    }

    fn expire_residency_timers(&self) {
        let drain = {
            let mut inner = self.lock_inner();
            let now_ms = unix_millis();
            let expired: Vec<(String, ResidencyTimer)> = inner
                .residency_timers
                .iter()
                .filter(|(_, timer)| timer.deadline_ms() <= now_ms)
                .map(|(key, timer)| (key.clone(), *timer))
                .collect();
            if expired.is_empty() {
                None
            } else {
                let mut acted = false;
                for (key, timer) in expired {
                    if matches!(timer, ResidencyTimer::Attach { .. })
                        && inner.attaching.contains(&key)
                    {
                        // The native guest is being created off-lock right now. Keep this timer
                        // (and its original deadline) so the attach can finish; on the next poll
                        // after the attach exits, a still-restoring tab with a passed deadline
                        // will time out normally, and a successful attach cancels the timer.
                        continue;
                    }
                    inner.residency_timers.remove(&key);
                    let Some(tab_id) = TabId::new(key.clone()) else {
                        continue;
                    };
                    match timer {
                        ResidencyTimer::SuspendReady { generation, .. } => {
                            let matches_pending = matches!(
                                inner.host.tab(&tab_id).map(|tab| tab.residency),
                                Some(ResidencyState::SuspendPending {
                                    generation: pending,
                                    ..
                                }) if pending == generation
                            );
                            if matches_pending {
                                match inner.host.suspend_timed_out(&tab_id, generation, now_ms) {
                                    Ok(_) => acted = true,
                                    Err(error) => eprintln!(
                                        "witcode: browser suspend timeout failed for tab {tab_id}: {error}"
                                    ),
                                }
                            }
                        }
                        ResidencyTimer::Attach { generation, .. } => {
                            let matches_restoring = matches!(
                                inner.host.tab(&tab_id).map(|tab| tab.residency),
                                Some(ResidencyState::Restoring {
                                    generation: restoring,
                                    ..
                                }) if restoring == generation
                            );
                            if matches_restoring {
                                match inner.host.restore_timed_out(&tab_id, generation, now_ms) {
                                    Ok(_) => acted = true,
                                    Err(error) => eprintln!(
                                        "witcode: browser restore timeout failed for tab {tab_id}: {error}"
                                    ),
                                }
                            }
                        }
                    }
                }
                if acted {
                    Some(self.collect_drain(&mut inner))
                } else {
                    None
                }
            }
        };
        if let Some(drain) = drain {
            self.finish_drain(drain);
        }
    }

    // ---- engine event pump ------------------------------------------------------------------

    /// Drains WebView2 events, reflects navigation metadata into the host, enforces download save
    /// deadlines and residency timers. The production shell calls this periodically from a
    /// background thread.
    pub fn poll(&self) {
        self.retry_pending_destroys();
        self.retry_deferred_deletes();
        let session = {
            let inner = self.lock_inner();
            Arc::clone(&inner.session)
        };
        let events = session.drain_events();
        for event in events {
            self.apply_engine_event(event);
        }
        self.expire_permission_prompts();
        self.expire_human_saves();
        self.expire_residency_timers();
        self.tick_screenshot_surface();
    }

    fn apply_engine_event(&self, event: EngineEvent) {
        if let EngineEvent::Tagged {
            key,
            generation,
            event,
        } = event
        {
            let live = self.lock_inner().session.engine_guest_generation(&key) == Some(generation);
            if !live {
                eprintln!(
                    "witcode: dropped stale browser engine event for guest {key} (generation {generation})"
                );
                return;
            }
            return self.apply_engine_event(*event);
        }
        match event {
            EngineEvent::DownloadStarting {
                key,
                download_id,
                url,
                suggested_name,
                mime,
                total_bytes,
            } => {
                self.handle_download_starting(
                    &key,
                    download_id,
                    &url,
                    &suggested_name,
                    &mime,
                    total_bytes,
                );
            }
            EngineEvent::DownloadProgress {
                key,
                download_id,
                bytes_received,
                total_bytes,
                complete,
                canceled,
                interrupted,
            } => {
                self.handle_download_progress(
                    &key,
                    download_id,
                    bytes_received,
                    total_bytes,
                    complete,
                    canceled,
                    interrupted,
                );
            }
            EngineEvent::PermissionRequested {
                key,
                request_id,
                kind,
                permission,
                uri,
                ..
            } => {
                self.handle_permission_requested(&key, request_id, kind, permission, &uri);
            }
            other => {
                let Some(tab_id) = TabId::new(other.key().to_owned()) else {
                    return;
                };
                self.apply_other_engine_event(&tab_id, other);
            }
        }
    }

    fn apply_other_engine_event(&self, tab_id: &TabId, event: EngineEvent) {
        let now_ms = unix_millis();
        let now_unix = unix_secs();
        match event {
            EngineEvent::SourceChanged { url, .. } => {
                self.apply_residency_update(tab_id, Some(url), None, None, now_ms, now_unix);
            }
            EngineEvent::TitleChanged { title, .. } => {
                self.apply_residency_update(tab_id, None, Some(title), None, now_ms, now_unix);
            }
            EngineEvent::NavigationStarted {
                url,
                cancelled,
                is_redirect,
                ..
            } => {
                {
                    let mut inner = self.lock_inner();
                    let progress = inner
                        .nav_progress
                        .entry(tab_id.as_str().to_owned())
                        .or_default();
                    if !is_redirect {
                        progress.started = progress.started.saturating_add(1);
                    }
                    if cancelled {
                        progress.completed = progress.completed.saturating_add(1);
                        progress.last_success = Some(false);
                        progress.cancelled = progress.cancelled.saturating_add(1);
                    }
                }
                if cancelled {
                    eprintln!(
                        "witcode: browser navigation refused by URL policy for tab {tab_id}: {}",
                        sanitize_url_for_log(&url)
                    );
                } else {
                    // Navigating away ends the previous visit: pending prompts fail closed and
                    // visit-permission grants are dropped.
                    let jobs = {
                        let mut inner = self.lock_inner();
                        Self::take_tab_permission_denials(&mut inner, tab_id)
                    };
                    self.resolve_permission_jobs(jobs);
                    self.apply_residency_update(tab_id, None, None, Some(true), now_ms, now_unix);
                }
            }
            EngineEvent::NavigationCompleted {
                success,
                http_status,
                web_error_status,
                ..
            } => {
                {
                    let mut inner = self.lock_inner();
                    let progress = inner
                        .nav_progress
                        .entry(tab_id.as_str().to_owned())
                        .or_default();
                    progress.completed = progress.completed.saturating_add(1);
                    progress.last_success = Some(success);
                }
                self.apply_residency_update(tab_id, None, None, Some(false), now_ms, now_unix);
                if !success {
                    eprintln!(
                        "witcode: browser navigation failed for tab {tab_id}: http_status={http_status:?} web_error_status={web_error_status}"
                    );
                }
            }
            EngineEvent::NewWindowRequested { url, .. } => {
                eprintln!(
                    "witcode: browser popup blocked for tab {tab_id}: {}",
                    sanitize_url_for_log(&url)
                );
            }
            EngineEvent::ProcessFailed { kind_name, .. } => {
                eprintln!("witcode: browser guest process failed ({kind_name}) for tab {tab_id}");
            }
            EngineEvent::InterceptionFailed {
                handler,
                message,
                fatal,
                ..
            } => {
                eprintln!(
                    "witcode: browser interception failed ({handler}) for tab {tab_id}: {}",
                    sanitize_log_text(&message)
                );
                if fatal {
                    self.fail_closed_destroy_guest(tab_id);
                }
            }
            EngineEvent::DownloadStarting { .. }
            | EngineEvent::DownloadProgress { .. }
            | EngineEvent::PermissionRequested { .. }
            | EngineEvent::Tagged { .. } => {}
        }
    }

    /// Removes a guest whose WebView2 interception could not be enforced (fail-closed).
    fn fail_closed_destroy_guest(&self, tab_id: &TabId) {
        let key = tab_id.as_str().to_owned();
        let (job, cancels, permission_denies, surface_actions) = {
            let mut inner = self.lock_inner();
            let Some(generation) = inner.session.guest_generation(&key) else {
                return;
            };
            inner.residency_timers.remove(&key);
            inner.last_activity.remove(&key);
            inner.pre_ready_tabs.remove(&key);
            inner.nav_progress.remove(&key);
            inner.agent_locks.remove(&key);
            inner.last_view_state.remove(&key);
            let cancels = Self::cancel_tab_downloads(&mut inner, tab_id);
            let permission_denies = Self::take_tab_permission_denials(&mut inner, tab_id);
            let surface_actions = inner.screenshot_surface.cancel_for_tab(&key);
            let binding = inner.host.tab(tab_id).and_then(|tab| {
                tab.guest
                    .as_ref()
                    .map(|guest| (guest.web_contents_id, tab.owner.clone()))
            });
            if let Some((web_contents_id, owner)) = binding {
                let _ = inner.host.detach_guest(tab_id, web_contents_id, &owner);
            }
            (
                DrainJob {
                    session: Arc::clone(&inner.session),
                    key,
                    generation,
                },
                cancels,
                permission_denies,
                surface_actions,
            )
        };
        self.finish_drain(PendingDrain {
            destroys: vec![job],
            download_cancels: cancels,
            permission_denies,
            surface_actions,
            ..PendingDrain::default()
        });
    }

    fn apply_residency_update(
        &self,
        tab_id: &TabId,
        restore_url: Option<String>,
        title: Option<String>,
        loading: Option<bool>,
        now_ms: u64,
        now_unix: u64,
    ) {
        let drain = {
            let mut inner = self.lock_inner();
            let Some(tab) = inner.host.tab(tab_id).cloned() else {
                return;
            };
            let report = ResidencyReport {
                owner: tab.owner.clone(),
                tab_id: tab_id.clone(),
                selected: tab.selected,
                visible: tab.visible,
                current_task: tab.current_task,
                loading: loading.unwrap_or(tab.loading),
                restore_url,
                title,
                favicon_url: None,
            };
            if let Err(error) = inner.host.report_residency(report, now_ms, now_unix) {
                eprintln!("witcode: browser metadata update failed for tab {tab_id}: {error}");
                return;
            }
            Self::touch_activity(&mut inner, tab_id.as_str(), now_ms);
            self.collect_drain(&mut inner)
        };
        self.finish_drain(drain);
        // Navigation/title/loading updates from the engine are authoritative: publish them to the
        // renderer without requesting focus (activate: false).
        self.emit_browser_view_state(tab_id, false);
    }
}

/// Resolves a pending human save dialog outside the manager lock. The chosen path is validated
/// against `forbidden_roots` (the browser `data_root`) before `DownloadManager::answer_save`
/// removes the pending save; invalid/missing paths revoke the pending save and cancel the engine
/// download.
fn complete_human_save(
    inner: &Arc<Mutex<BrowserInner>>,
    forbidden_roots: &[PathBuf],
    download_id: u64,
    request_id: u64,
    path: Option<PathBuf>,
) {
    // Path validation canonicalizes the parent directory; keep that filesystem I/O outside the
    // manager lock (S3-07).
    let mut validated: Option<PathBuf> = None;
    if let Some(raw) = path {
        match raw.to_str() {
            Some(raw_str) => match validate_user_save_path(raw_str, forbidden_roots) {
                Ok(clean) => validated = Some(clean),
                Err(reason) => {
                    eprintln!("witcode: browser human download path rejected: {reason:?}")
                }
            },
            None => eprintln!("witcode: browser human download path is not valid UTF-8"),
        }
    }
    let (session, key, resolve) = {
        let mut guard = inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let Some(pending) = guard.pending_downloads.get(&download_id) else {
            return;
        };
        if !matches!(
            pending.kind,
            PendingDownloadKind::HumanSave {
                request_id: pending_request
            } if pending_request == request_id
        ) {
            return;
        }
        let key = pending.key.clone();
        let session = Arc::clone(&guard.session);
        let answer = guard
            .host
            .downloads_mut()
            .answer_save(request_id, validated.as_deref());
        let _ = BrowserManager::release_pending_download(&mut guard, download_id);
        let resolve = match answer {
            Some(SaveAnswer::Accepted { path, .. }) => DownloadResolve::AllowToPath(path),
            Some(SaveAnswer::Rejected { reason, .. }) => {
                eprintln!("witcode: browser human download save rejected: {reason:?}");
                DownloadResolve::Cancel
            }
            Some(SaveAnswer::Canceled { .. }) => DownloadResolve::Cancel,
            None => {
                eprintln!(
                    "witcode: browser human download save was already resolved (download {download_id})"
                );
                DownloadResolve::Cancel
            }
        };
        (session, key, resolve)
    };
    if let Err(error) = session.resolve_download(&key, download_id, resolve) {
        eprintln!(
            "witcode: browser human download resolve failed for tab {key}: {}",
            sanitize_log_text(&error.to_string())
        );
    }
}

struct CaptureGuard<'a> {
    capturing: &'a Mutex<HashSet<i64>>,
    web_contents_id: i64,
}

impl Drop for CaptureGuard<'_> {
    fn drop(&mut self) {
        self.capturing
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .remove(&self.web_contents_id);
    }
}

fn capture_error(code: &str) -> Value {
    json!({ "success": false, "error": code })
}

/// Validates a renderer clip against its reported viewport and converts it to a CSS-pixel capture
/// clip. Any out-of-bounds or non-positive rectangle is rejected (`clip_out_of_view`).
pub fn validate_clip(clip: &ClipArgs) -> Option<CaptureClip> {
    let values = [
        clip.x,
        clip.y,
        clip.width,
        clip.height,
        clip.viewport_width,
        clip.viewport_height,
    ];
    if values.iter().any(|value| !value.is_finite()) {
        return None;
    }
    if clip.x < 0.0
        || clip.y < 0.0
        || clip.width <= 0.0
        || clip.height <= 0.0
        || clip.viewport_width <= 0.0
        || clip.viewport_height <= 0.0
    {
        return None;
    }
    if clip.x + clip.width > clip.viewport_width + CLIP_TOLERANCE
        || clip.y + clip.height > clip.viewport_height + CLIP_TOLERANCE
    {
        return None;
    }
    Some(CaptureClip::new(clip.x, clip.y, clip.width, clip.height))
}

/// Second-layer check for persisted restore URLs before they seed a new WebView2 guest: only
/// credential-free `http(s)` URLs and `about:blank` are admitted.
fn safe_initial_url(restore_url: Option<&str>) -> String {
    let Some(url) = restore_url.map(str::trim).filter(|url| !url.is_empty()) else {
        return "about:blank".to_owned();
    };
    if url.eq_ignore_ascii_case("about:blank") {
        return "about:blank".to_owned();
    }
    if url.chars().any(|ch| ch.is_control() || ch.is_whitespace()) {
        return "about:blank".to_owned();
    }
    let Ok(parsed) = tauri::Url::parse(url) else {
        return "about:blank".to_owned();
    };
    if !matches!(parsed.scheme(), "http" | "https") {
        return "about:blank".to_owned();
    }
    if !parsed.username().is_empty() || parsed.password().is_some() {
        return "about:blank".to_owned();
    }
    if parsed.host_str().is_none_or(str::is_empty) {
        return "about:blank".to_owned();
    }
    url.to_owned()
}

/// Log-safe rendering of a URL: keeps only scheme and host (plus port), dropping userinfo, path,
/// query, fragment and any control characters.
fn sanitize_url_for_log(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return "<empty>".to_owned();
    }
    if trimmed.chars().any(char::is_control) {
        return "[redacted-url]".to_owned();
    }
    match tauri::Url::parse(trimmed) {
        Ok(url) if matches!(url.scheme(), "http" | "https") => match url.host_str() {
            Some(host) if !host.is_empty() => match url.port() {
                Some(port) => format!("{}://{host}:{port}", url.scheme()),
                None => format!("{}://{host}", url.scheme()),
            },
            _ => "[redacted-url]".to_owned(),
        },
        Ok(url) => format!("{}:[redacted]", url.scheme()),
        Err(_) => "[redacted-url]".to_owned(),
    }
}

/// Log-safe free-form message: strips control characters, bounds length, and redacts
/// URL-like tokens (kept as scheme+host only) and path-like tokens (Windows drive/UNC and
/// POSIX absolute paths). This is a best-effort guard for diagnostic logs; new call sites
/// that can include engine errors should prefer static categories over raw messages.
fn sanitize_log_text(raw: &str) -> String {
    let cleaned: String = raw
        .chars()
        .map(|ch| if ch.is_control() { ' ' } else { ch })
        .take(256)
        .collect();
    let paths_redacted = redact_log_paths(&cleaned);
    let redacted: String = paths_redacted
        .split(' ')
        .map(redact_log_token)
        .collect::<Vec<_>>()
        .join(" ");
    if redacted.trim().is_empty() {
        "<empty>".to_owned()
    } else {
        redacted
    }
}

/// Redacts absolute path-like spans, including segments separated by spaces (for example
/// `C:\Program Files\App\secret.txt`). The token-level redactor below cannot see past the first
/// space, so paths are consumed first across whitespace runs that still contain a separator.
fn redact_log_paths(raw: &str) -> String {
    let chars: Vec<char> = raw.chars().collect();
    let mut out = String::with_capacity(raw.len());
    let mut index = 0usize;
    while index < chars.len() {
        if chars[index].is_whitespace() {
            out.push(chars[index]);
            index += 1;
            continue;
        }
        let mut token_end = index;
        while token_end < chars.len() && !chars[token_end].is_whitespace() {
            token_end += 1;
        }
        let mut core = index;
        while core < token_end
            && matches!(chars[core], '"' | '\'' | '(' | '[' | '{' | '<' | '=' | '`')
        {
            core += 1;
        }
        let is_drive_path = chars.get(core).is_some_and(|ch| ch.is_ascii_alphabetic())
            && chars.get(core + 1) == Some(&':')
            && matches!(chars.get(core + 2), Some('\\' | '/'));
        let is_unc = chars.get(core) == Some(&'\\') && chars.get(core + 1) == Some(&'\\');
        let is_posix = chars.get(core) == Some(&'/')
            && core + 1 < token_end
            && !chars[core + 1].is_whitespace();
        if !is_drive_path && !is_unc && !is_posix {
            out.extend(&chars[index..token_end]);
            index = token_end;
            continue;
        }
        out.extend(&chars[index..core]);
        out.push_str("[path]");
        index = token_end;
        // A path may contain spaces (`C:\Program Files\App\secret.txt`). Consume the
        // following whitespace-delimited runs only while they still look like path segments.
        loop {
            let mut lookahead = index;
            while lookahead < chars.len() && chars[lookahead].is_whitespace() {
                lookahead += 1;
            }
            if lookahead == chars.len() {
                break;
            }
            let mut next_end = lookahead;
            while next_end < chars.len() && !chars[next_end].is_whitespace() {
                next_end += 1;
            }
            let looks_like_segment = chars[lookahead..next_end]
                .iter()
                .any(|ch| matches!(ch, '\\' | '/'));
            if !looks_like_segment {
                break;
            }
            let has_trailing_punctuation = matches!(
                chars.get(next_end - 1),
                Some(',' | '.' | ';' | ':' | ')' | ']' | '}' | '"' | '\'' | '>' | '`')
            );
            if has_trailing_punctuation {
                out.push(chars[next_end - 1]);
            }
            index = next_end;
        }
    }
    out
}

/// Redacts a single whitespace-delimited token: URLs become scheme+host (or scheme:[redacted]),
/// path-like tokens become `[path]`. Surrounding punctuation is preserved.
fn redact_log_token(token: &str) -> String {
    let trimmed_end = token.trim_end_matches(|ch: char| {
        matches!(
            ch,
            ',' | '.' | ';' | ':' | ')' | ']' | '}' | '"' | '\'' | '>' | '`'
        )
    });
    let suffix = &token[trimmed_end.len()..];
    let core = trimmed_end.trim_start_matches(|ch: char| {
        matches!(ch, '"' | '\'' | '(' | '[' | '{' | '<' | '=' | '`')
    });
    let prefix = &trimmed_end[..trimmed_end.len() - core.len()];
    if core.is_empty() {
        return token.to_owned();
    }
    if let Some(scheme_sep) = core.find("://") {
        let prefix_end = core[..scheme_sep]
            .rfind(|ch: char| !(ch.is_ascii_alphanumeric() || matches!(ch, '+' | '-' | '.')))
            .map_or(0, |index| index + 1);
        let redacted = sanitize_url_for_log(&core[prefix_end..]);
        return format!("{prefix}{}{redacted}{suffix}", &core[..prefix_end]);
    }
    let lower = core.to_ascii_lowercase();
    let has_other_scheme = ["file:", "data:", "javascript:", "blob:", "ws:", "wss:"]
        .iter()
        .any(|scheme| lower.starts_with(scheme));
    if has_other_scheme {
        return format!("{prefix}[redacted-url]{suffix}");
    }
    let bytes = core.as_bytes();
    let is_windows_path = bytes.len() >= 3
        && bytes[0].is_ascii_alphabetic()
        && bytes[1] == b':'
        && matches!(bytes[2], b'\\' | b'/');
    let is_unc_or_posix_path =
        core.starts_with("\\\\") || (core.starts_with('/') && core.len() > 1);
    if is_windows_path || is_unc_or_posix_path {
        return format!("{prefix}[path]{suffix}");
    }
    token.to_owned()
}

fn strip_verbatim_prefix_local(path: &Path) -> Option<PathBuf> {
    let text = path.to_str()?;
    #[cfg(windows)]
    {
        if text.starts_with(r"\\?\UNC\") || text.starts_with(r"\\?\unc\") {
            return None;
        }
        if let Some(rest) = text.strip_prefix(r"\\?\") {
            return Some(PathBuf::from(rest));
        }
    }
    Some(path.to_path_buf())
}

/// Why [`sign_preview_url_for_file_detailed`] refused to sign a local HTML preview.
/// Messages are fixed text (never echo the root, target or signing failure details); codes are
/// stable strings the renderer maps to localized guidance.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PreviewSignError {
    InvalidTarget,
    InvalidFileUrl,
    RelativeTarget,
    WorkspaceRootUnsafe,
    WorkspaceRootNotFound,
    InvalidWorkspaceRoot,
    TargetNotFound,
    OutsideWorkspace,
    NotRegularFile,
    InvalidPreviewPath,
    NotHtml,
    SigningFailed,
    VerificationFailed,
}

impl PreviewSignError {
    fn message(self) -> &'static str {
        match self {
            Self::InvalidTarget => "invalid preview target",
            Self::InvalidFileUrl => "invalid preview file URL",
            Self::RelativeTarget => "preview target must be absolute",
            Self::WorkspaceRootUnsafe => "workspace root is not eligible for previews",
            Self::WorkspaceRootNotFound => "workspace root not found",
            Self::InvalidWorkspaceRoot => "invalid workspace root",
            Self::TargetNotFound => "preview target not found",
            Self::OutsideWorkspace => "preview target is outside the workspace root",
            Self::NotRegularFile => "preview target must be a regular file",
            Self::InvalidPreviewPath => "invalid preview path",
            Self::NotHtml => "preview target must be an HTML file",
            Self::SigningFailed => "preview signing failed",
            Self::VerificationFailed => "signed preview verification failed",
        }
    }

    fn code(self) -> &'static str {
        match self {
            Self::InvalidTarget => "invalid_target",
            Self::InvalidFileUrl => "invalid_file_url",
            Self::RelativeTarget => "target_not_absolute",
            Self::WorkspaceRootUnsafe => "workspace_root_unsafe",
            Self::WorkspaceRootNotFound => "workspace_root_not_found",
            Self::InvalidWorkspaceRoot => "invalid_workspace_root",
            Self::TargetNotFound => "target_not_found",
            Self::OutsideWorkspace => "outside_workspace",
            Self::NotRegularFile => "not_regular_file",
            Self::InvalidPreviewPath => "invalid_preview_path",
            Self::NotHtml => "not_html",
            Self::SigningFailed => "signing_failed",
            Self::VerificationFailed => "verification_failed",
        }
    }
}

/// Validates that the target is an existing HTML regular file physically inside the workspace
/// root, signs a witcode-html:// preview URL for it and verifies the result before returning.
/// Fixed error text only (never echoes the root, target or signing failure details).
fn sign_preview_url_for_file(
    signer: &PreviewGrantSigner,
    workspace_root: &str,
    file_url_or_path: &str,
    now_unix: u64,
    ttl_secs: u64,
) -> Result<String, &'static str> {
    sign_preview_url_for_file_detailed(signer, workspace_root, file_url_or_path, now_unix, ttl_secs)
        .map_err(PreviewSignError::message)
}

fn sign_preview_url_for_file_detailed(
    signer: &PreviewGrantSigner,
    workspace_root: &str,
    file_url_or_path: &str,
    now_unix: u64,
    ttl_secs: u64,
) -> Result<String, PreviewSignError> {
    let root_raw = workspace_root.trim();
    if root_raw.is_empty()
        || root_raw.chars().any(char::is_control)
        || file_url_or_path.chars().any(char::is_control)
    {
        return Err(PreviewSignError::InvalidTarget);
    }
    let target_str = if witcode_browser::url_policy::is_file_scheme(file_url_or_path.trim()) {
        witcode_browser::url_policy::local_file_path(file_url_or_path.trim())
            .ok_or(PreviewSignError::InvalidFileUrl)?
    } else {
        let trimmed = file_url_or_path.trim();
        if !Path::new(trimmed).is_absolute() {
            return Err(PreviewSignError::RelativeTarget);
        }
        trimmed.to_owned()
    };
    if !witcode_browser::url_policy::is_safe_local_workspace_root(root_raw, None) {
        return Err(PreviewSignError::WorkspaceRootUnsafe);
    }
    let root_canon_raw =
        std::fs::canonicalize(root_raw).map_err(|_| PreviewSignError::WorkspaceRootNotFound)?;
    let root_canon = strip_verbatim_prefix_local(&root_canon_raw)
        .ok_or(PreviewSignError::InvalidWorkspaceRoot)?;
    let target_canon_raw =
        std::fs::canonicalize(&target_str).map_err(|_| PreviewSignError::TargetNotFound)?;
    let target_canon =
        strip_verbatim_prefix_local(&target_canon_raw).ok_or(PreviewSignError::InvalidTarget)?;
    if !witcode_browser::url_policy::path_within_os(&target_canon, &root_canon)
        || target_canon == root_canon
    {
        return Err(PreviewSignError::OutsideWorkspace);
    }
    let meta = std::fs::metadata(&target_canon).map_err(|_| PreviewSignError::TargetNotFound)?;
    if !meta.is_file() {
        return Err(PreviewSignError::NotRegularFile);
    }
    let rel = target_canon
        .strip_prefix(&root_canon)
        .map_err(|_| PreviewSignError::OutsideWorkspace)?;
    let rel_text = rel
        .to_str()
        .ok_or(PreviewSignError::InvalidPreviewPath)?
        .replace('\\', "/");
    if rel_text.is_empty()
        || rel_text
            .split('/')
            .any(|part| part.is_empty() || part == "." || part == "..")
        || !witcode_browser::url_policy::is_html_path(&rel_text)
    {
        return Err(PreviewSignError::NotHtml);
    }
    let signed = signer
        .sign_with_ttl(&root_canon, &rel_text, now_unix, ttl_secs)
        .map_err(|_| PreviewSignError::SigningFailed)?;
    signer
        .verify(&signed, now_unix)
        .map_err(|_| PreviewSignError::VerificationFailed)?;
    Ok(signed)
}

/// Parses the bootstrap setting embeddedBrowserAllowInsecureCertificates (only a JSON boolean
/// true enables it; a missing key, malformed JSON or any other type keeps certificates enforced).
fn parse_allow_insecure_certificates(bytes: &[u8]) -> bool {
    serde_json::from_slice::<Value>(bytes)
        .ok()
        .and_then(|value| {
            value
                .get("embeddedBrowserAllowInsecureCertificates")
                .and_then(Value::as_bool)
        })
        .unwrap_or(false)
}

/// Reads embeddedBrowserAllowInsecureCertificates from the bootstrap settings file
/// (WitcodePaths::bootstrap_setting_file()). Failures/missing file keep the secure default
/// (false) and never print the path.
fn bootstrap_allow_insecure_certificates() -> bool {
    let Ok(paths) = witcode_host::WitcodePaths::from_env() else {
        eprintln!(
            "witcode: browser insecure-certificate setting unavailable (path resolution failed); certificates remain enforced"
        );
        return false;
    };
    let path = paths.bootstrap_setting_file();
    match std::fs::read(&path) {
        Ok(bytes) => parse_allow_insecure_certificates(&bytes),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => false,
        Err(_) => {
            eprintln!(
                "witcode: browser insecure-certificate setting unreadable; certificates remain enforced"
            );
            false
        }
    }
}

fn unix_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs())
        .unwrap_or(0)
}

fn unix_millis() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_millis() as u64)
        .unwrap_or(0)
}

fn is_reparse_point(meta: &std::fs::Metadata) -> bool {
    if meta.file_type().is_symlink() {
        return true;
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt as _;
        if (meta.file_attributes() & 0x0400) != 0 {
            return true;
        }
    }
    false
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum TerminalFileVerdict {
    Valid,
    Missing,
    TooLarge,
    Invalid,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum RemoveFileOutcome {
    Removed,
    Missing,
    Retry,
}

/// Lexical containment check: the path must live under {data_root}/downloads with no parent
/// traversal components.
fn is_path_under_downloads_root(data_root: &Path, path: &Path) -> bool {
    use std::path::Component;
    let downloads = data_root.join("downloads");
    let Ok(relative) = path.strip_prefix(&downloads) else {
        return false;
    };
    if relative.as_os_str().is_empty() {
        return false;
    }
    relative
        .components()
        .all(|component| matches!(component, Component::Normal(_)))
}

/// Canonical downloads root, rejecting a symlinked/reparse root or one outside data_root.
fn canonical_downloads_root(data_root: &Path) -> Option<PathBuf> {
    let root_meta = std::fs::symlink_metadata(data_root).ok()?;
    if !root_meta.is_dir() || is_reparse_point(&root_meta) {
        return None;
    }
    let downloads = data_root.join("downloads");
    let meta = std::fs::symlink_metadata(&downloads).ok()?;
    if !meta.is_dir() || is_reparse_point(&meta) {
        return None;
    }
    let canon_root = std::fs::canonicalize(data_root).ok()?;
    let canon_downloads = std::fs::canonicalize(&downloads).ok()?;
    if !witcode_browser::url_policy::path_within_os(&canon_downloads, &canon_root) {
        return None;
    }
    Some(canon_downloads)
}

/// Terminal-state verification for an agent download completed under {data_root}/downloads.
/// The file must be a regular non-reparse file inside the canonical downloads root and within
/// MAX_FILE_BYTES.
fn verify_completed_agent_file(data_root: &Path, path: &Path) -> TerminalFileVerdict {
    if !is_path_under_downloads_root(data_root, path) {
        return TerminalFileVerdict::Invalid;
    }
    let Some(canon_downloads) = canonical_downloads_root(data_root) else {
        return TerminalFileVerdict::Invalid;
    };
    let Some(parent) = path.parent() else {
        return TerminalFileVerdict::Invalid;
    };
    let Ok(canon_parent) = std::fs::canonicalize(parent) else {
        return match std::fs::symlink_metadata(path) {
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                TerminalFileVerdict::Missing
            }
            _ => TerminalFileVerdict::Invalid,
        };
    };
    if !witcode_browser::url_policy::path_within_os(&canon_parent, &canon_downloads)
        || canon_parent == canon_downloads
    {
        return TerminalFileVerdict::Invalid;
    }
    let Ok(parent_meta) = std::fs::symlink_metadata(parent) else {
        return TerminalFileVerdict::Invalid;
    };
    if !parent_meta.is_dir() || is_reparse_point(&parent_meta) {
        return TerminalFileVerdict::Invalid;
    }
    let meta = match std::fs::symlink_metadata(path) {
        Ok(meta) => meta,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return TerminalFileVerdict::Missing
        }
        Err(_) => return TerminalFileVerdict::Invalid,
    };
    if is_reparse_point(&meta) || !meta.is_file() {
        return TerminalFileVerdict::Invalid;
    }
    if meta.len() > MAX_FILE_BYTES {
        return TerminalFileVerdict::TooLarge;
    }
    TerminalFileVerdict::Valid
}

/// Safely removes an agent download file inside {data_root}/downloads. Never follows links or
/// removes directories; a still-locked file reports Retry so poll can retry with a bound.
fn remove_agent_download_file_checked(data_root: &Path, path: &Path) -> RemoveFileOutcome {
    if !is_path_under_downloads_root(data_root, path) {
        return RemoveFileOutcome::Missing;
    }
    let Some(canon_downloads) = canonical_downloads_root(data_root) else {
        return RemoveFileOutcome::Missing;
    };
    let Some(parent) = path.parent() else {
        return RemoveFileOutcome::Missing;
    };
    let Ok(canon_parent) = std::fs::canonicalize(parent) else {
        return match std::fs::symlink_metadata(path) {
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                RemoveFileOutcome::Missing
            }
            _ => RemoveFileOutcome::Retry,
        };
    };
    if !witcode_browser::url_policy::path_within_os(&canon_parent, &canon_downloads)
        || canon_parent == canon_downloads
    {
        return RemoveFileOutcome::Missing;
    }
    let meta = match std::fs::symlink_metadata(path) {
        Ok(meta) => meta,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return RemoveFileOutcome::Missing
        }
        Err(_) => return RemoveFileOutcome::Retry,
    };
    if meta.is_dir() || is_reparse_point(&meta) {
        return RemoveFileOutcome::Missing;
    }
    match std::fs::remove_file(path) {
        Ok(()) => RemoveFileOutcome::Removed,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => RemoveFileOutcome::Missing,
        Err(_) => RemoveFileOutcome::Retry,
    }
}

/// Minimal MV3 manifest/service worker written into the stable Chrome extension directory when
/// those files are absent. Existing regular files are never overwritten; reparse points and
/// non-regular files fail closed.
const CHROME_EXTENSION_MANIFEST: &str = r#"{
  "manifest_version": 3,
  "name": "WitCode Browser Bridge",
  "version": "1.0.0",
  "description": "WitCode embedded browser extension bridge (local unpacked extension).",
  "background": { "service_worker": "background.js" }
}
"#;
const CHROME_EXTENSION_BACKGROUND: &str =
    "// WitCode browser bridge service worker.\nchrome.runtime.onInstalled.addListener(() => {});\n";

fn ensure_chrome_extension_directory(data_root: &Path) -> Result<PathBuf, String> {
    let directory = data_root.join("chrome-extension");
    ensure_real_directory_chain(&directory)?;
    let metadata = std::fs::symlink_metadata(&directory)
        .map_err(|_| "failed to inspect chrome extension directory".to_owned())?;
    if !metadata.is_dir() || is_reparse_point(&metadata) {
        return Err("chrome extension directory is not a real directory".to_owned());
    }
    for (name, contents) in [
        ("manifest.json", CHROME_EXTENSION_MANIFEST),
        ("background.js", CHROME_EXTENSION_BACKGROUND),
    ] {
        let path = directory.join(name);
        match std::fs::symlink_metadata(&path) {
            Ok(existing) => {
                if !existing.is_file() || is_reparse_point(&existing) {
                    return Err("chrome extension file is not a regular file".to_owned());
                }
                // Existing regular file: leave it untouched.
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                let mut file = std::fs::OpenOptions::new()
                    .write(true)
                    .create_new(true)
                    .open(&path)
                    .map_err(|_| "failed to create chrome extension file".to_owned())?;
                file.write_all(contents.as_bytes())
                    .map_err(|_| "failed to write chrome extension file".to_owned())?;
            }
            Err(_) => return Err("failed to inspect chrome extension file".to_owned()),
        }
    }
    Ok(directory)
}

fn read_preview_signing_key(path: &Path) -> Result<[u8; PREVIEW_SIGNING_KEY_BYTES], String> {
    let bytes = std::fs::read(path)
        .map_err(|error| format!("failed to read preview signing key: {error}"))?;
    if bytes.len() != PREVIEW_SIGNING_KEY_BYTES {
        return Err(format!(
            "preview signing key must be exactly {PREVIEW_SIGNING_KEY_BYTES} bytes (found {})",
            bytes.len()
        ));
    }
    let mut key = [0u8; PREVIEW_SIGNING_KEY_BYTES];
    key.copy_from_slice(&bytes);
    Ok(key)
}

/// Loads the 32-byte preview signing key from `path`, generating a fresh OS-random key on first
/// run. Existing files are never overwritten; non-regular paths (symlinks/reparse points),
/// unreadable files and wrong lengths fail closed so a weak key is never substituted.
pub fn load_or_create_preview_signing_key(
    path: &Path,
) -> Result<[u8; PREVIEW_SIGNING_KEY_BYTES], String> {
    match std::fs::symlink_metadata(path) {
        Ok(meta) => {
            if !meta.is_file() || is_reparse_point(&meta) {
                return Err("preview signing key path is not a regular file".to_owned());
            }
            return read_preview_signing_key(path);
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(format!("failed to inspect preview signing key: {error}")),
    }
    let key = witcode_web_remote::token::random_bytes::<PREVIEW_SIGNING_KEY_BYTES>()
        .map_err(|_| "OS random generator unavailable".to_owned())?;
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            std::fs::create_dir_all(parent)
                .map_err(|error| format!("failed to create preview key directory: {error}"))?;
        }
    }
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        options.mode(0o600);
    }
    match options.open(path) {
        Ok(mut file) => {
            let write_result = file.write_all(&key).and_then(|_| file.sync_all());
            if let Err(error) = write_result {
                drop(file);
                let _ = std::fs::remove_file(path);
                return Err(format!("failed to write preview signing key: {error}"));
            }
            Ok(key)
        }
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
            read_preview_signing_key(path)
        }
        Err(error) => Err(format!("failed to create preview signing key: {error}")),
    }
}

fn load_or_create_preview_signer(path: &Path) -> Result<PreviewGrantSigner, String> {
    let key = load_or_create_preview_signing_key(path)?;
    PreviewGrantSigner::new(key).map_err(|error| format!("invalid preview signing key: {error}"))
}

/// Executes a parsed browser action on the managed [`BrowserManager`] off the async worker
/// threads (WebView2 calls block waiting for the Tauri UI thread).
pub async fn execute(app: &AppHandle, action: BrowserAction) -> Result<Value, String> {
    let app = app.clone();
    tauri::async_runtime::spawn_blocking(move || {
        let Some(manager) = app.try_state::<BrowserManager>() else {
            return Err("browser manager is not initialized".to_owned());
        };
        manager.execute(action)
    })
    .await
    .map_err(|error| format!("browser action task failed: {error}"))?
}

/// Starts the background engine-event pump (200 ms cadence) for the production shell.
pub fn start_event_pump(app: &AppHandle) {
    let handle = app.clone();
    let spawn_result = std::thread::Builder::new()
        .name("witcode-browser-events".to_owned())
        .spawn(move || loop {
            std::thread::sleep(Duration::from_millis(200));
            if let Some(manager) = handle.try_state::<BrowserManager>() {
                manager.poll();
            } else {
                break;
            }
        });
    if let Err(error) = spawn_result {
        eprintln!("witcode: failed to start browser event pump: {error}");
    }
}

#[cfg(test)]
mod tests;
