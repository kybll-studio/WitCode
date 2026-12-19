//! Native Tauri platform bridge for `witcode_platform_call` / `witcode_platform_subscribe` /
//! `witcode_platform_unsubscribe`.
//!
//! Only capabilities that can be implemented for real in Tauri are handled here. Everything
//! else keeps failing explicitly with `Platform method not implemented: <method>` so the UI
//! never receives a fabricated success.

pub mod action;
pub mod associations;
pub mod browser;
pub mod cua;
pub mod deeplink;
pub mod dialogs;
pub mod editors;
pub mod execute;
pub mod export;
pub mod files;
pub mod icons;
pub mod mcp;
pub mod microphone;
pub mod network_capture;
pub mod notify;
pub mod open;
pub mod png;
pub mod preinstalled;
pub mod print;
pub mod remote;
pub mod remote_env;
pub mod reset;
pub mod resource_manager;
pub mod resource_usage;
pub mod screenshot;
pub mod settings;
pub mod storage;
pub mod system;
pub mod telemetry;
pub mod update;
pub mod util;
pub mod web_remote_control;
#[cfg(target_os = "windows")]
pub mod win_gdi;
pub mod window;

use std::collections::HashMap;
use std::sync::{Arc, Mutex, MutexGuard, OnceLock};
use std::time::Instant;

use serde_json::{json, Value};
use tauri::{AppHandle, Emitter, Manager};
use uuid::Uuid;
use witcode_shared::PreinstalledEnvironment;

use crate::{PlatformEventPayload, PLATFORM_EVENT};

pub use action::parse_action;

static PREINSTALLED_ENVIRONMENT: OnceLock<PreinstalledEnvironment> = OnceLock::new();

/// Shared handle observed by every child-process spawn point. Capturing this handle before
/// installer start is safe: a successful publication updates every clone in place.
pub fn preinstalled_environment() -> PreinstalledEnvironment {
    PREINSTALLED_ENVIRONMENT
        .get_or_init(PreinstalledEnvironment::default)
        .clone()
}

/// Publishes availability only after the installer has actually started.
/// Unavailable snapshots are ignored and never set the child marker.
pub fn publish_preinstalled_environment(bin_dir: std::path::PathBuf) {
    preinstalled_environment().publish_available(bin_dir);
}
pub use execute::execute_action;

use action::parse_subscription_args;

/// Events implemented by this platform bridge. Every other `on*` subscription is rejected.
pub const SUPPORTED_PLATFORM_EVENTS: [&str; 47] = [
    "onWindowFullscreenChanged",
    "onDesktopWindowChromeStateChanged",
    "onWindowControlsOverlayChanged",
    "onDesktopZoomLevelChanged",
    "onTaskNotificationClick",
    "onOpenFeedbackDialog",
    "onApplicationLocaleChanged",
    "onUpdateStateChanged",
    "onUpdateReady",
    "onUpdateCheckResult",
    "onPostUpdateReleaseNotes",
    "onOAuthCallback",
    "onPaymentCallback",
    "onShareImport",
    "onNewTask",
    "onOpenWorkspace",
    "onOpenWorkspacePath",
    "onOpenAttachmentPaths",
    "onFocusTab",
    "onNewTab",
    "onCloseActiveContextRequest",
    "onOpenTicketsPanel",
    "onSettingsChanged",
    "onOpenBrowserUrl",
    "onExtensionNotificationClick",
    "onChromeExtensionBridgeStatusChanged",
    "onRendererActionTraceConfigChanged",
    "onWebRemoteControlStatusChanged",
    "onBrowserViewCloseTab",
    "onBrowserViewViewportChanged",
    "onBrowserViewSuspend",
    "onBrowserViewRestore",
    "onBrowserViewReady",
    "onBrowserViewState",
    "onBrowserViewOperation",
    "onBrowserViewVisibility",
    "onBrowserViewDownloadStarted",
    "onBrowserViewScreenshotSurfacePrepare",
    "onBrowserViewScreenshotSurfaceRelease",
    "onEmbeddedBrowserPermissionPrompt",
    "onRemoteConnectionLog",
    "onRemoteSessionClosed",
    "onRemoteSessionReconnected",
    "onPreinstalledToolsState",
    "onStorageScanProgress",
    "onWebRemoteControlReconnectWorkspace",
    "onWebRemoteControlRendererAction",
];

pub fn not_implemented_error(method: &str) -> String {
    format!("Platform method not implemented: {method}")
}

fn unsupported_event_error(event: &str) -> String {
    not_implemented_error(event)
}

pub fn is_supported_platform_event(event: &str) -> bool {
    SUPPORTED_PLATFORM_EVENTS.contains(&event)
}

/// Tracks active platform event subscriptions by `subscriptionId` (UUID v4).
/// Subscriptions are stored centrally and events are emitted by dispatching to matching ids,
/// so no per-subscription Tauri listener needs to be registered or torn down.
#[derive(Debug, Default)]
pub struct SubscriptionRegistry {
    subscriptions: HashMap<String, String>,
}

impl SubscriptionRegistry {
    pub fn insert(&mut self, event: &str) -> Result<String, String> {
        if !is_supported_platform_event(event) {
            return Err(unsupported_event_error(event));
        }
        let subscription_id = Uuid::new_v4().to_string();
        self.subscriptions
            .insert(subscription_id.clone(), event.to_owned());
        Ok(subscription_id)
    }

    /// Removes a subscription. Removing an unknown id is a no-op and returns `false`.
    pub fn remove(&mut self, subscription_id: &str) -> bool {
        self.subscriptions.remove(subscription_id).is_some()
    }

    pub fn event_of(&self, subscription_id: &str) -> Option<&str> {
        self.subscriptions.get(subscription_id).map(String::as_str)
    }

    pub fn subscriber_ids(&self, event: &str) -> Vec<String> {
        let mut ids: Vec<String> = self
            .subscriptions
            .iter()
            .filter(|(_, subscribed_event)| subscribed_event.as_str() == event)
            .map(|(subscription_id, _)| subscription_id.clone())
            .collect();
        ids.sort();
        ids
    }
}

/// Mutable window runtime facts shared with the event emitter.
#[derive(Debug, Default)]
pub struct WindowRuntimeState {
    pub(crate) zoom_level: i32,
    pub(crate) has_chrome_baseline: bool,
    pub(crate) last_chrome_state: Option<system::DesktopWindowChromeState>,
    pub(crate) last_fullscreen: bool,
    pub(crate) is_transforming: bool,
    #[cfg(target_os = "linux")]
    pub(crate) transform_generation: u64,
}

impl WindowRuntimeState {
    pub fn zoom_level(&self) -> i32 {
        self.zoom_level
    }
}

/// Managed Tauri state for the platform bridge.
pub struct PlatformManager {
    inner: Mutex<PlatformInner>,
}

pub(crate) struct PlatformInner {
    pub(crate) subscriptions: SubscriptionRegistry,
    pub(crate) current_locale: String,
    pub(crate) device_id: Option<String>,
    pub(crate) notification_action_registered: bool,
    pub(crate) notification_times: HashMap<String, Instant>,
    pub(crate) window: WindowRuntimeState,
    #[allow(dead_code)]
    pub(crate) renderer_ready: bool,
    pub(crate) pending_deep_links: deeplink::PendingDeepLinks,
    pub(crate) oauth_states: HashMap<String, deeplink::OAuthRouteTarget>,
    pub(crate) window_tabs: Vec<String>,
    #[allow(dead_code)]
    pub(crate) active_task_session: Option<String>,
    #[allow(dead_code)]
    pub(crate) shortcut_recording_active: bool,
    pub(crate) update: update::UpdateRuntime,
    pub(crate) trace_config: Value,
    pub(crate) media_preview: files::MediaPathRegistry,
    pub(crate) running_sessions: settings::RunningSessions,
    /// Main-window remote session runtime (G8 R2); lazily constructed with the app handle.
    pub(crate) remote: Option<Arc<remote::RemoteRuntime>>,
    /// Main-window Web remote control runtime + R1 loopback server (single controller).
    pub(crate) web_remote: Arc<web_remote_control::WebRemoteRuntime>,
    /// Preinstalled-tools installer runtime (shared with exit cleanup and subscriptions).
    pub(crate) preinstalled_tools: Arc<preinstalled::PreinstalledToolsRuntime>,
    /// Real Chrome extension directory (`{app_data_dir}/browser/chrome-extension`) resolved
    /// during initialization; empty until `initialize` runs (never fabricated).
    pub(crate) chrome_extension_directory: String,
    /// Live Windows system-tray icon. `TrayIcon` is reference-counted and removes the icon when
    /// dropped, so the managed copy is what keeps it in the notification area. `None` until
    /// `crate::tray::initialize_tray` succeeds (or permanently when creation failed).
    #[cfg(target_os = "windows")]
    pub(crate) tray_icon: Option<tauri::tray::TrayIcon>,
    /// Whether the OS actually accepted the icon into the notification area.
    ///
    /// `TrayIcon::new` succeeds even when `Shell_NotifyIcon` fails (Explorer not ready). The
    /// delayed `TrayIcon::rect()` probe in `crate::tray` writes the confirmed result here; until
    /// then the tray is intentionally treated as unavailable.
    #[cfg(target_os = "windows")]
    pub(crate) tray_registered: bool,
}

impl Default for PlatformInner {
    fn default() -> Self {
        Self {
            subscriptions: SubscriptionRegistry::default(),
            current_locale: "en-US".to_owned(),
            device_id: None,
            notification_action_registered: false,
            notification_times: HashMap::new(),
            window: WindowRuntimeState::default(),
            renderer_ready: false,
            pending_deep_links: deeplink::PendingDeepLinks::default(),
            oauth_states: HashMap::new(),
            window_tabs: Vec::new(),
            active_task_session: None,
            shortcut_recording_active: false,
            update: update::UpdateRuntime::default(),
            trace_config: settings::default_renderer_action_trace_config(),
            media_preview: files::MediaPathRegistry::new(),
            running_sessions: settings::RunningSessions::new(),
            remote: None,
            web_remote: Arc::new(web_remote_control::WebRemoteRuntime::default()),
            preinstalled_tools: Arc::new(preinstalled::PreinstalledToolsRuntime::new()),
            chrome_extension_directory: String::new(),
            #[cfg(target_os = "windows")]
            tray_icon: None,
            #[cfg(target_os = "windows")]
            tray_registered: false,
        }
    }
}

/// Pure availability rule: a live handle is necessary but not sufficient; the delayed
/// registration probe must also have confirmed the icon in the notification area.
pub(crate) fn tray_available_from_registration(
    has_live_handle: bool,
    registration_confirmed: bool,
) -> bool {
    has_live_handle && registration_confirmed
}

impl PlatformInner {
    /// Whether a tray icon was really created, kept alive and confirmed by the OS. The
    /// capability is derived from this live state, so a failed or unconfirmed registration can
    /// never be reported as supported.
    pub(crate) fn tray_available(&self) -> bool {
        #[cfg(target_os = "windows")]
        {
            tray_available_from_registration(self.tray_icon.is_some(), self.tray_registered)
        }
        #[cfg(not(target_os = "windows"))]
        {
            false
        }
    }
}

impl PlatformManager {
    pub fn new() -> Self {
        Self {
            inner: Mutex::new(PlatformInner::default()),
        }
    }

    pub(crate) fn lock(&self) -> MutexGuard<'_, PlatformInner> {
        self.inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// Returns the shared preinstalled-tools installer runtime.
    pub fn preinstalled_runtime(&self) -> Arc<preinstalled::PreinstalledToolsRuntime> {
        Arc::clone(&self.lock().preinstalled_tools)
    }

    /// Resolves the initial application locale from `setting.json` (or the OS language).
    pub fn initialize(&self, app: &AppHandle) {
        let locale = system::load_initial_locale(app);
        let chrome_extension_directory = execute::chrome_extension_directory(app)
            .map(|path| path.to_string_lossy().into_owned())
            .unwrap_or_default();
        let runtime = {
            let mut inner = self.lock();
            inner.current_locale = locale;
            inner.chrome_extension_directory = chrome_extension_directory;
            Arc::clone(&inner.web_remote)
        };
        // Route `onWebRemoteControlStatusChanged` through the platform subscription registry.
        let emit_app = app.clone();
        runtime.set_event_emitter(Arc::new(move |event, payload| {
            let manager = emit_app.state::<PlatformManager>();
            emit_platform_event(&emit_app, &manager, event, payload)
        }));
        self.attach_session_activity_listener(app);
    }

    /// Subscribes to host agent runtime updates so `getDesktopSessionActivity` reports a real
    /// running-turn count. Failures to initialize host services are non-fatal here.
    fn attach_session_activity_listener(&self, app: &AppHandle) {
        let Some(host_state) = app.try_state::<crate::host::HostState>() else {
            return;
        };
        let Ok(services) = host_state.services() else {
            return;
        };
        let listener_app = app.clone();
        services
            .agent
            .subscribe_updates(std::sync::Arc::new(move |update| {
                if let witcode_host::agent::AgentRuntimeUpdate::AgentEvent(event) = update {
                    if let Ok(value) = serde_json::to_value(event) {
                        let manager = listener_app.state::<PlatformManager>();
                        manager.lock().running_sessions.observe_event_json(&value);
                    }
                }
            }));
    }

    pub fn current_locale(&self) -> String {
        self.lock().current_locale.clone()
    }

    pub fn set_locale(&self, locale: &str) -> Result<(), String> {
        if !system::is_supported_locale(locale) {
            return Err(format!("unsupported application locale: {locale}"));
        }
        self.lock().current_locale = locale.to_owned();
        Ok(())
    }
}

impl Default for PlatformManager {
    fn default() -> Self {
        Self::new()
    }
}

/// Serializes subscription registration/replay against live platform event emission so a new
/// subscriber observes the initial snapshot before any subsequent live event, without duplicates
/// or reordering.
static PLATFORM_EVENT_ORDER_LOCK: Mutex<()> = Mutex::new(());

/// Acquires the platform event ordering lock. Event bridges that update their own replay snapshot
/// and emit the corresponding live event must hold this across both operations and deliver through
/// [`emit_platform_event_locked`].
pub(crate) fn lock_platform_event_order() -> MutexGuard<'static, ()> {
    PLATFORM_EVENT_ORDER_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

fn emit_subscription_event(app: &AppHandle, subscription_id: &str, payload: Value) {
    let event_payload = PlatformEventPayload {
        subscription_id: subscription_id.to_owned(),
        payload,
    };
    if let Err(error) = app.emit(PLATFORM_EVENT, event_payload) {
        eprintln!(
            "witcode: failed to emit platform event for subscription {subscription_id}: {error}"
        );
    }
}

/// Delivers `payload` to every active subscriber of `event` and returns the subscriber count.
///
/// The caller MUST already hold the ordering lock returned by [`lock_platform_event_order`].
pub(crate) fn emit_platform_event_locked(
    app: &AppHandle,
    manager: &PlatformManager,
    event: &str,
    payload: Value,
) -> usize {
    dispatch_platform_event_locked(manager, event, payload, |subscription_id, payload| {
        emit_subscription_event(app, subscription_id, payload);
    })
}

/// Emits `payload` to every active subscription of `event` and returns the number of subscribers.
pub fn emit_platform_event(
    app: &AppHandle,
    manager: &PlatformManager,
    event: &str,
    payload: Value,
) -> usize {
    dispatch_platform_event(manager, event, payload, |subscription_id, payload| {
        emit_subscription_event(app, subscription_id, payload);
    })
}

fn dispatch_platform_event(
    manager: &PlatformManager,
    event: &str,
    payload: Value,
    emit: impl FnMut(&str, Value),
) -> usize {
    let _order = lock_platform_event_order();
    dispatch_platform_event_locked(manager, event, payload, emit)
}

fn dispatch_platform_event_locked(
    manager: &PlatformManager,
    event: &str,
    payload: Value,
    mut emit: impl FnMut(&str, Value),
) -> usize {
    let subscriber_ids = manager.lock().subscriptions.subscriber_ids(event);
    let count = subscriber_ids.len();
    for subscription_id in subscriber_ids {
        emit(&subscription_id, payload.clone());
    }
    count
}

/// Returns the payloads replayed when a new subscription is registered for `event`.
///
/// Stateful events deliver their current value; cached deep links/attachments are drained once
/// exactly like `register_platform_subscription`, under the same ordering lock.
///
/// Exposed (hidden from rustdoc) for integration tests that need the replay payload without an
/// `AppHandle`. Like real registration it consumes one-shot replays for
/// `onOpenAttachmentPaths` / `onOAuthCallback` / `onPaymentCallback` / `onOpenWorkspacePath` /
/// `onShareImport`; production code subscribes through `subscribe_platform_event`.
#[doc(hidden)]
pub fn subscription_initial_payloads_for(manager: &PlatformManager, event: &str) -> Vec<Value> {
    let _order = lock_platform_event_order();
    let mut inner = manager.lock();
    collect_subscription_initial_payloads(&mut inner, event)
}

#[cfg(test)]
fn subscription_initial_payloads(manager: &PlatformManager, event: &str) -> Vec<Value> {
    subscription_initial_payloads_for(manager, event)
}

/// Builds the initial/replayed payloads while holding the platform manager lock (and, when
/// called from `subscribe_platform_event`, the platform event ordering lock).
fn collect_subscription_initial_payloads(inner: &mut PlatformInner, event: &str) -> Vec<Value> {
    match event {
        "onWindowControlsOverlayChanged" => vec![json!({})],
        "onDesktopZoomLevelChanged" => vec![json!({ "zoomLevel": inner.window.zoom_level() })],
        "onUpdateStateChanged" => vec![inner.update.state_payload()],
        "onUpdateReady" => inner
            .update
            .latest_ready_version()
            .map(Value::String)
            .into_iter()
            .collect(),
        "onPostUpdateReleaseNotes" => inner.update.pending_release_notes().into_iter().collect(),
        "onRendererActionTraceConfigChanged" => vec![inner.trace_config.clone()],
        // Replay the live controller status (idle serializes to exactly `{"status":"idle"}`).
        "onWebRemoteControlStatusChanged" => vec![inner.web_remote.status_json()],
        // Replay the recent runtime connection log ring buffer once a runtime exists.
        "onRemoteConnectionLog" => inner
            .remote
            .as_ref()
            .map(|runtime| runtime.connection_logs())
            .unwrap_or_default(),
        // Replay the live preinstalled-tools snapshot (unavailable fallback until the
        // runtime starts; available snapshot once initialized).
        "onPreinstalledToolsState" => vec![inner.preinstalled_tools.snapshot()],
        // No Chrome extension bridge is bundled (`listening` stays false), but the extension
        // directory is the real directory `BrowserConfig::production` syncs into.
        "onChromeExtensionBridgeStatusChanged" => {
            vec![execute::chrome_extension_bridge_status_for_dir(
                &inner.chrome_extension_directory,
            )]
        }
        "onOpenAttachmentPaths" => {
            let paths = inner.pending_deep_links.take_attachment_paths();
            if paths.is_empty() {
                Vec::new()
            } else {
                vec![json!(paths)]
            }
        }
        "onOAuthCallback" => inner
            .pending_deep_links
            .take_oauth()
            .map(Value::String)
            .into_iter()
            .collect(),
        "onPaymentCallback" => inner
            .pending_deep_links
            .take_payment()
            .map(Value::String)
            .into_iter()
            .collect(),
        "onOpenWorkspacePath" => inner
            .pending_deep_links
            .take_workspace()
            .map(Value::String)
            .into_iter()
            .collect(),
        "onShareImport" => inner
            .pending_deep_links
            .take_share_codes()
            .into_iter()
            .map(|share_code| json!({ "shareCode": share_code }))
            .collect(),
        // Storage scan progress is stateful: replay the latest snapshot so a subscription that
        // registers after a fast scan finished still receives the terminal state.
        "onStorageScanProgress" => storage::latest_snapshot().into_iter().collect(),
        _ => Vec::new(),
    }
}

/// Registers a subscription and replays its initial snapshot atomically with respect to live
/// event emission.
///
/// Registration, snapshot capture and snapshot emission all happen while holding the platform
/// event ordering lock, so concurrent `emit_platform_event` calls either complete before the
/// subscription exists (their state is reflected in the snapshot) or are delivered after the
/// replay in order.
fn register_platform_subscription(
    manager: &PlatformManager,
    event: &str,
    mut emit: impl FnMut(&str, Value),
) -> Result<String, String> {
    let _order = lock_platform_event_order();
    let (subscription_id, initial_payloads) = {
        let mut inner = manager.lock();
        let subscription_id = inner.subscriptions.insert(event)?;
        let initial_payloads = collect_subscription_initial_payloads(&mut inner, event);
        (subscription_id, initial_payloads)
    };
    for payload in initial_payloads {
        if manager.lock().subscriptions.event_of(&subscription_id) == Some(event) {
            emit(&subscription_id, payload);
        }
    }
    Ok(subscription_id)
}

/// Registers a platform event subscription. Stateful events emit their current value just like
/// the Electron preload does; the Tauri UI bridge buffers early events until the subscription id
/// is installed.
pub fn subscribe_platform_event(
    app: &AppHandle,
    event: &str,
    args: Option<Value>,
) -> Result<String, String> {
    let _args = parse_subscription_args(args)?;
    let manager = app.state::<PlatformManager>();
    register_platform_subscription(&manager, event, |subscription_id, payload| {
        emit_subscription_event(app, subscription_id, payload);
    })
}

/// Removes a platform event subscription. Unknown ids are ignored so late disposers are safe.
pub fn unsubscribe_platform_event(app: &AppHandle, subscription_id: &str) {
    let manager = app.state::<PlatformManager>();
    manager.lock().subscriptions.remove(subscription_id);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tray_availability_requires_confirmed_registration() {
        // A handle alone is not proof: `TrayIcon::new` can succeed while Shell_NotifyIcon fails.
        assert!(!tray_available_from_registration(true, false));
        assert!(!tray_available_from_registration(false, true));
        assert!(!tray_available_from_registration(false, false));
        assert!(tray_available_from_registration(true, true));
    }

    #[test]
    fn subscription_registry_issues_uuid_ids_and_tracks_events() {
        let mut registry = SubscriptionRegistry::default();
        assert!(registry
            .subscriber_ids("onWindowFullscreenChanged")
            .is_empty());

        let fullscreen = registry.insert("onWindowFullscreenChanged").unwrap();
        let fullscreen_2 = registry.insert("onWindowFullscreenChanged").unwrap();
        let zoom = registry.insert("onDesktopZoomLevelChanged").unwrap();

        assert!(Uuid::parse_str(&fullscreen).is_ok());
        assert!(Uuid::parse_str(&zoom).is_ok());
        assert_ne!(fullscreen, fullscreen_2);
        assert_eq!(
            registry.subscriber_ids("onWindowFullscreenChanged").len(),
            2
        );
        assert_eq!(
            registry.event_of(&fullscreen),
            Some("onWindowFullscreenChanged")
        );
        assert_eq!(registry.subscriber_ids("onWindowFullscreenChanged"), {
            let mut expected = vec![fullscreen.clone(), fullscreen_2.clone()];
            expected.sort();
            expected
        });
        assert_eq!(
            registry.subscriber_ids("onDesktopZoomLevelChanged"),
            vec![zoom.clone()]
        );
        assert!(registry.subscriber_ids("onOpenFeedbackDialog").is_empty());
        assert_eq!(registry.event_of("missing"), None);
    }

    #[test]
    fn unsupported_events_use_canonical_not_implemented_error() {
        let mut registry = SubscriptionRegistry::default();
        assert_eq!(
            registry.insert("onAppControlNavigation").unwrap_err(),
            "Platform method not implemented: onAppControlNavigation"
        );
        assert_eq!(
            registry.insert("onWindowFullscreenChanged2").unwrap_err(),
            "Platform method not implemented: onWindowFullscreenChanged2"
        );
        assert!(registry.subscriber_ids("onAppControlNavigation").is_empty());
        assert!(registry
            .subscriber_ids("onWindowFullscreenChanged")
            .is_empty());
    }

    #[test]
    fn unsubscribing_removes_only_the_target_subscription() {
        let mut registry = SubscriptionRegistry::default();
        let first = registry.insert("onTaskNotificationClick").unwrap();
        let second = registry.insert("onTaskNotificationClick").unwrap();

        assert!(registry.remove(&first));
        assert!(!registry.remove(&first));
        assert_eq!(registry.event_of(&first), None);
        assert_eq!(
            registry.subscriber_ids("onTaskNotificationClick"),
            vec![second.clone()]
        );
        assert!(!registry.remove("unknown-id"));
        assert!(registry.remove(&second));
        assert!(registry
            .subscriber_ids("onTaskNotificationClick")
            .is_empty());
    }

    #[test]
    fn all_supported_events_are_registered_in_the_registry() {
        let mut registry = SubscriptionRegistry::default();
        assert_eq!(SUPPORTED_PLATFORM_EVENTS.len(), 47);
        for event in SUPPORTED_PLATFORM_EVENTS {
            assert!(is_supported_platform_event(event));
            let subscription_id = registry.insert(event).unwrap();
            assert_eq!(registry.event_of(&subscription_id), Some(event));
            assert_eq!(registry.subscriber_ids(event), vec![subscription_id]);
        }
        assert!(is_supported_platform_event(
            "onChromeExtensionBridgeStatusChanged"
        ));
        // G8 B1 + B2 + B3 browser events are registered; later batches stay unsupported.
        assert!(is_supported_platform_event("onBrowserViewCloseTab"));
        assert!(is_supported_platform_event("onBrowserViewViewportChanged"));
        for event in [
            "onBrowserViewSuspend",
            "onBrowserViewRestore",
            "onBrowserViewReady",
            "onBrowserViewState",
            "onBrowserViewOperation",
            "onBrowserViewVisibility",
            "onBrowserViewDownloadStarted",
            "onBrowserViewScreenshotSurfacePrepare",
            "onBrowserViewScreenshotSurfaceRelease",
            "onEmbeddedBrowserPermissionPrompt",
        ] {
            assert!(is_supported_platform_event(event), "event {event}");
        }
        assert!(!is_supported_platform_event("onAppControlNavigation"));
    }

    #[test]
    fn subscription_initial_payloads_report_state_and_drain_pending_deep_links() {
        let manager = PlatformManager::new();
        assert_eq!(
            subscription_initial_payloads(&manager, "onUpdateStateChanged"),
            vec![json!({ "kind": "idle", "enabled": false })]
        );
        assert!(subscription_initial_payloads(&manager, "onUpdateReady").is_empty());
        assert!(subscription_initial_payloads(&manager, "onPostUpdateReleaseNotes").is_empty());
        assert_eq!(
            subscription_initial_payloads(&manager, "onRendererActionTraceConfigChanged"),
            vec![settings::default_renderer_action_trace_config()]
        );
        assert_eq!(
            subscription_initial_payloads(&manager, "onDesktopZoomLevelChanged"),
            vec![json!({ "zoomLevel": 0 })]
        );
        assert_eq!(
            subscription_initial_payloads(&manager, "onWindowControlsOverlayChanged"),
            vec![json!({})]
        );
        assert_eq!(
            subscription_initial_payloads(&manager, "onWebRemoteControlStatusChanged"),
            vec![json!({ "status": "idle" })]
        );
        // The Chrome extension bridge status replay matches `getChromeExtensionBridgeStatus`.
        assert_eq!(
            subscription_initial_payloads(&manager, "onChromeExtensionBridgeStatusChanged"),
            vec![json!({
                "listening": false,
                "extensionDirectory": "",
                "browsers": [],
            })]
        );
        assert!(subscription_initial_payloads(&manager, "onSettingsChanged").is_empty());

        {
            let mut inner = manager.lock();
            inner.window.zoom_level = 2;
            inner
                .update
                .apply_state(json!({
                    "kind": "update-downloaded", "enabled": true, "version": "4.3.0",
                    "releaseNotes": { "version": "4.3.0", "title": "t", "markdown": "m" }
                }))
                .unwrap();
            let pending = &mut inner.pending_deep_links;
            pending.oauth_callback_url = Some("witcode://oauth/callback?state=s&code=c".to_owned());
            pending.payment_callback_url = Some("witcode://payment/callback?status=ok".to_owned());
            pending.workspace_path = Some("/tmp/ws".to_owned());
            pending.enqueue_share_code("share-1");
            pending.enqueue_share_code("share-1");
            pending.enqueue_share_code("share-2");
            pending.enqueue_attachment_paths(&["/tmp/a.txt".to_owned()]);
        }
        assert_eq!(
            subscription_initial_payloads(&manager, "onDesktopZoomLevelChanged"),
            vec![json!({ "zoomLevel": 2 })]
        );
        assert_eq!(
            subscription_initial_payloads(&manager, "onUpdateStateChanged")
                .pop()
                .unwrap()["kind"],
            json!("update-downloaded")
        );
        assert_eq!(
            subscription_initial_payloads(&manager, "onUpdateReady"),
            vec![json!("4.3.0")]
        );
        assert_eq!(
            subscription_initial_payloads(&manager, "onPostUpdateReleaseNotes")
                .pop()
                .unwrap()["version"],
            json!("4.3.0")
        );
        assert_eq!(
            subscription_initial_payloads(&manager, "onOAuthCallback"),
            vec![json!("witcode://oauth/callback?state=s&code=c")]
        );
        assert!(subscription_initial_payloads(&manager, "onOAuthCallback").is_empty());
        assert_eq!(
            subscription_initial_payloads(&manager, "onPaymentCallback"),
            vec![json!("witcode://payment/callback?status=ok")]
        );
        assert_eq!(
            subscription_initial_payloads(&manager, "onOpenWorkspacePath"),
            vec![json!("/tmp/ws")]
        );
        assert!(subscription_initial_payloads(&manager, "onOpenWorkspacePath").is_empty());
        assert_eq!(
            subscription_initial_payloads(&manager, "onShareImport"),
            vec![
                json!({"shareCode": "share-1"}),
                json!({"shareCode": "share-2"})
            ]
        );
        assert!(subscription_initial_payloads(&manager, "onShareImport").is_empty());
        assert_eq!(
            subscription_initial_payloads(&manager, "onOpenAttachmentPaths"),
            vec![json!(["/tmp/a.txt"])]
        );
        assert!(subscription_initial_payloads(&manager, "onOpenAttachmentPaths").is_empty());
    }

    /// Temporarily installs a storage snapshot and restores the previous value on drop, so a
    /// failed assertion cannot leak test state into other tests in this process.
    struct StorageSnapshotGuard(Option<Value>);

    impl StorageSnapshotGuard {
        fn set(value: Option<Value>) -> Self {
            let previous = storage::latest_snapshot();
            storage::set_snapshot_for_test(value);
            Self(previous)
        }
    }

    impl Drop for StorageSnapshotGuard {
        fn drop(&mut self) {
            storage::set_snapshot_for_test(self.0.take());
        }
    }

    #[test]
    fn storage_scan_progress_replays_the_latest_snapshot() {
        let manager = PlatformManager::new();
        // No scan has run: the subscription is valid and replays nothing.
        let _empty = StorageSnapshotGuard::set(None);
        assert!(subscription_initial_payloads(&manager, "onStorageScanProgress").is_empty());

        // A terminal snapshot from a scan that finished before the UI subscribed is replayed,
        // which is what keeps a fast scan from leaving the storage tab stuck on "scanning".
        let snapshot = json!({
            "jobId": "job-1",
            "status": "complete",
            "startedAt": 1,
            "finishedAt": 2,
            "roots": [],
            "errors": [],
        });
        let _installed = StorageSnapshotGuard::set(Some(snapshot.clone()));
        assert_eq!(
            subscription_initial_payloads(&manager, "onStorageScanProgress"),
            vec![snapshot]
        );
    }

    #[test]
    fn g9_events_are_supported_and_replay_honest_state() {
        for event in [
            "onRemoteConnectionLog",
            "onRemoteSessionClosed",
            "onRemoteSessionReconnected",
            "onPreinstalledToolsState",
            "onWebRemoteControlReconnectWorkspace",
            "onWebRemoteControlRendererAction",
        ] {
            assert!(is_supported_platform_event(event), "event {event}");
        }
        let manager = PlatformManager::new();
        // The live controller status is idle before any start/auth transition.
        assert_eq!(
            subscription_initial_payloads(&manager, "onWebRemoteControlStatusChanged"),
            vec![json!({ "status": "idle" })]
        );
        // No preinstalled-tools runtime exists: honest empty state is replayed.
        assert_eq!(
            subscription_initial_payloads(&manager, "onPreinstalledToolsState"),
            vec![preinstalled::state_snapshot()]
        );
        // No remote runtime / no logs yet: nothing fabricated.
        assert!(subscription_initial_payloads(&manager, "onRemoteConnectionLog").is_empty());
        assert!(subscription_initial_payloads(&manager, "onRemoteSessionClosed").is_empty());
        assert!(subscription_initial_payloads(&manager, "onRemoteSessionReconnected").is_empty());
        assert!(
            subscription_initial_payloads(&manager, "onWebRemoteControlReconnectWorkspace")
                .is_empty()
        );
        assert!(
            subscription_initial_payloads(&manager, "onWebRemoteControlRendererAction").is_empty()
        );
        assert_eq!(
            manager.lock().web_remote.status_json(),
            json!({ "status": "idle" })
        );
    }

    #[test]
    fn manager_locale_defaults_and_validates_updates() {
        let manager = PlatformManager::new();
        assert_eq!(manager.current_locale(), "en-US");
        assert!(manager.set_locale("zh-CN").is_ok());
        assert_eq!(manager.current_locale(), "zh-CN");
        assert_eq!(
            manager.set_locale("fr-FR").unwrap_err(),
            "unsupported application locale: fr-FR"
        );
        assert_eq!(manager.current_locale(), "zh-CN");
    }

    #[test]
    fn subscription_replay_stays_ordered_with_concurrent_state_updates_and_live_events() {
        use std::sync::{Arc, Barrier};
        use std::thread;
        use std::time::Duration;

        let manager = Arc::new(PlatformManager::new());
        manager.lock().trace_config = json!({ "version": 0 });
        let collected: Arc<Mutex<Vec<(String, Value)>>> = Arc::new(Mutex::new(Vec::new()));
        let barrier = Arc::new(Barrier::new(2));

        let producer_manager = Arc::clone(&manager);
        let producer_collected = Arc::clone(&collected);
        let producer_barrier = Arc::clone(&barrier);
        let producer = thread::spawn(move || {
            producer_barrier.wait();
            for version in 1..=120u64 {
                let payload = {
                    let mut inner = producer_manager.lock();
                    let value = json!({ "version": version });
                    inner.trace_config = value.clone();
                    value
                };
                dispatch_platform_event(
                    &producer_manager,
                    "onRendererActionTraceConfigChanged",
                    payload,
                    |subscription_id, payload| {
                        producer_collected
                            .lock()
                            .unwrap_or_else(|poisoned| poisoned.into_inner())
                            .push((subscription_id.to_owned(), payload));
                    },
                );
                if version % 8 == 0 {
                    thread::sleep(Duration::from_millis(1));
                }
            }
        });

        let subscriber_manager = Arc::clone(&manager);
        let subscriber_collected = Arc::clone(&collected);
        let subscriber_barrier = Arc::clone(&barrier);
        let subscriber = thread::spawn(move || {
            subscriber_barrier.wait();
            let mut ids = Vec::new();
            // Bounded loop with a short pause so the ordering lock cannot starve the producer.
            for _ in 0..40 {
                let collected_replay = Arc::clone(&subscriber_collected);
                let id = register_platform_subscription(
                    &subscriber_manager,
                    "onRendererActionTraceConfigChanged",
                    |subscription_id, payload| {
                        collected_replay
                            .lock()
                            .unwrap_or_else(|poisoned| poisoned.into_inner())
                            .push((subscription_id.to_owned(), payload));
                    },
                )
                .unwrap();
                ids.push(id);
                thread::sleep(Duration::from_millis(1));
            }
            ids
        });

        producer.join().expect("producer thread");
        let ids = subscriber.join().expect("subscriber thread");
        assert!(!ids.is_empty());
        let collected = collected
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone();
        for id in ids {
            let versions: Vec<u64> = collected
                .iter()
                .filter(|(subscription_id, _)| subscription_id == &id)
                .map(|(_, payload)| payload["version"].as_u64().expect("version payload"))
                .collect();
            assert!(!versions.is_empty(), "subscription {id} missing replay");
            // Snapshot replay always precedes live events, and a single producer emits versions
            // monotonically, so a subscriber must never see a decreasing sequence.
            for pair in versions.windows(2) {
                assert!(
                    pair[0] <= pair[1],
                    "subscription {id} observed out-of-order versions: {versions:?}"
                );
            }
            assert_eq!(*versions.last().unwrap(), 120);
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn remote_connection_log_replay_and_live_events_are_exactly_once_and_ordered() {
        use std::sync::{Arc, Barrier};
        use std::time::Duration;
        use witcode_remote_host::MemoryRemoteSessionTransport;

        let manager = Arc::new(PlatformManager::new());
        let collected: Arc<Mutex<Vec<(String, Value)>>> = Arc::new(Mutex::new(Vec::new()));
        let manager_emit = Arc::clone(&manager);
        let collected_live = Arc::clone(&collected);
        let emitter: remote::PlatformEventEmitter = Arc::new(move |event, payload| {
            dispatch_platform_event_locked(
                &manager_emit,
                event,
                payload,
                |subscription_id, payload| {
                    collected_live
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner())
                        .push((subscription_id.to_owned(), payload));
                },
            );
        });
        let transport = MemoryRemoteSessionTransport::new();
        let runtime = Arc::new(remote::RemoteRuntime::from_transport(
            Arc::new(transport),
            emitter,
        ));
        manager.lock().remote = Some(Arc::clone(&runtime));

        let barrier = Arc::new(Barrier::new(2));
        let subscriber_manager = Arc::clone(&manager);
        let subscriber_collected = Arc::clone(&collected);
        let subscriber_barrier = Arc::clone(&barrier);
        let subscriber = tokio::task::spawn_blocking(move || {
            subscriber_barrier.wait();
            let mut ids = Vec::new();
            // Bounded loop with a short pause so the ordering lock cannot starve the producer.
            for _ in 0..25 {
                let collected_replay = Arc::clone(&subscriber_collected);
                let id = register_platform_subscription(
                    &subscriber_manager,
                    "onRemoteConnectionLog",
                    |subscription_id, payload| {
                        collected_replay
                            .lock()
                            .unwrap_or_else(|poisoned| poisoned.into_inner())
                            .push((subscription_id.to_owned(), payload));
                    },
                )
                .unwrap();
                ids.push(id);
                std::thread::sleep(Duration::from_millis(1));
            }
            ids
        });

        let producer_runtime = Arc::clone(&runtime);
        let producer_barrier = Arc::clone(&barrier);
        let producer = tokio::spawn(async move {
            producer_barrier.wait();
            for index in 0..12u64 {
                let request_id = format!("req-log-{index}");
                let result = producer_runtime
                    .connect_remote(
                        json!({
                            "kind": "server",
                            "url": "https://device.example:8443",
                            "name": "devbox",
                            "token": "secret-token",
                            "serverId": "srv-logs"
                        }),
                        Some(request_id),
                        None,
                    )
                    .await;
                assert_eq!(result["success"], json!(true));
                if let Some(session_id) = result["sessionId"].as_str() {
                    producer_runtime
                        .dispose_remote_session(session_id)
                        .await
                        .unwrap();
                }
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
        });
        producer.await.expect("producer task");
        let ids = subscriber.await.expect("subscriber task");
        assert!(!ids.is_empty());

        let final_logs = runtime.connection_logs();
        assert!(final_logs.len() >= 12);
        assert!(
            final_logs.len() < witcode_remote_host::DEFAULT_LOG_CAPACITY,
            "test must not overflow the replay mirror"
        );
        let collected = collected
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone();
        for id in ids {
            let delivered: Vec<Value> = collected
                .iter()
                .filter(|(subscription_id, _)| subscription_id == &id)
                .map(|(_, payload)| payload.clone())
                .collect();
            assert!(
                !delivered.is_empty(),
                "subscription {id} missing connection log replay"
            );
            // The initial replay plus subsequent live events must cover the current mirror
            // exactly once, in order (no duplicates, gaps or reordering).
            assert_eq!(
                delivered, final_logs,
                "subscription {id} saw duplicated, missing or reordered connection logs"
            );
        }
    }
}
