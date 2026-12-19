//! Agent browser tool port (G8 Q5-1d).
//!
//! Translates validated [`BrowserToolRequest`] actions built by `witcode-tools` into
//! [`BrowserManager`] operations against the embedded browser runtime. All ownership,
//! URL-policy, CDP allow-list, screenshot-limit, cancellation and timeout checks are enforced
//! here (defense in depth on top of the tool handler).

use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use base64::Engine as _;
use serde_json::{json, Value};
use tauri::{AppHandle, Manager};

use witcode_browser::cdp_policy;
use witcode_browser::host::{BrowserHistoryStep, BrowserViewReadyPayload, HostError, NewTab};
use witcode_browser::operation::operation_resets_resize_baseline;
use witcode_browser::tabs::{BrowserTab, OwnerScope, TabId, TabOrigin};
use witcode_browser::url_policy::{self, NavigationVerdict};
use witcode_browser_webview2::EngineCallError;
use witcode_host::{
    BrowserCloseResult, BrowserNavigationResult, BrowserNavigationStatus, BrowserPageState,
    BrowserRect, BrowserScreenshotClip, BrowserScreenshotResult, BrowserSnapshotElement,
    BrowserSnapshotResult, BrowserTabSummary, BrowserTabsAction, BrowserTabsResult,
    BrowserToolAction, BrowserToolError, BrowserToolPort, BrowserToolRequest, BrowserToolResponse,
    BrowserToolRoute, CancelToken, ToolContext,
};

use super::*;

const MAX_ROUTE_FIELD_CHARS: usize = 256;
const MAX_BROWSER_URL_CHARS: usize = 2048;
const MAX_BROWSER_URL_BYTES: usize = 8 * 1024;
const MAX_SNAPSHOT_MAX_ELEMENTS: usize = 500;
const DEFAULT_SNAPSHOT_MAX_ELEMENTS: usize = 200;
const MAX_SNAPSHOT_MAX_TEXT_CHARS: usize = 16_384;
const MAX_ELEMENT_ROLE_CHARS: usize = 64;
const MAX_ELEMENT_NAME_CHARS: usize = 256;
const MAX_ELEMENT_VALUE_CHARS: usize = 256;
const MAX_SNAPSHOT_BOUNDS_LOOKUPS: usize = 64;
const MAX_SCREENSHOT_WIDTH_PX: u32 = 1920;
const MAX_SCREENSHOT_HEIGHT_PX: u32 = 1080;
const MAX_SCREENSHOT_BYTES: u64 = 5 * 1024 * 1024;
const MAX_SCREENSHOT_MODEL_BASE64_CHARS: usize = 1_572_864;
const MAX_CLIP_DIMENSION: f64 = 7680.0;
const POLL_INTERVAL: Duration = Duration::from_millis(10);
const LOCK_POLL_INTERVAL: Duration = Duration::from_millis(5);
const NAVIGATION_FAILURE_SETTLE: Duration = Duration::from_millis(250);

const SNAPSHOT_FAILED: &str = "snapshot_failed";
const SCREENSHOT_FAILED: &str = "screenshot_failed";
const BROWSER_OPEN_FAILED: &str = "browser_open_failed";
const BROWSER_CLOSE_FAILED: &str = "browser_close_failed";
const BROWSER_TASK_FAILED: &str = "browser_task_failed";

const SNAPSHOT_TEXT_SCRIPT: &str =
    "(() => { try { const b = document.body; return b ? String(b.innerText || '') : ''; } catch (_) { return ''; } })()";

const SNAPSHOT_SKIP_ROLES: &[&str] = &[
    "",
    "none",
    "presentation",
    "generic",
    "ignored",
    "statictext",
    "inlinetextbox",
    "rootwebarea",
    "webarea",
    "linebreak",
    "listmarker",
];

const SNAPSHOT_KEEP_ROLES: &[&str] = &[
    "link",
    "button",
    "textbox",
    "searchbox",
    "checkbox",
    "radio",
    "combobox",
    "listbox",
    "option",
    "menuitem",
    "menuitemcheckbox",
    "menuitemradio",
    "slider",
    "spinbutton",
    "switch",
    "tab",
    "heading",
    "image",
    "img",
    "banner",
    "navigation",
    "main",
    "contentinfo",
    "complementary",
    "form",
    "region",
    "article",
    "dialog",
    "alert",
    "alertdialog",
    "status",
    "table",
    "grid",
    "tablist",
    "menubar",
    "toolbar",
    "tree",
    "treeitem",
    "progressbar",
    "meter",
    "list",
    "listitem",
    "row",
    "cell",
    "columnheader",
    "rowheader",
    "radiogroup",
];

/// Timeouts used by the Tauri browser tool port.
///
/// The defaults are sized so that the worst-case internal budget of every action stays
/// below its witcode-tools handler timeout (tabs 10s, open 15s, navigate 15s, back/forward/
/// reload 15s, snapshot 10s, screenshot 15s, close 10s) with margin for scheduling jitter:
///
/// - open: lock 2s (fresh tab lock is normally uncontended) + attach 6s + navigation 8s
///   + failure settle 0.25s ≈ 16.25s < 20s;
/// - navigate: lock 2s + navigation 8s + settle 0.25s ≈ 10.25s < 20s;
/// - back/forward/reload: lock 2s + CDP 2s + navigation 8s + settle 0.25s ≈ 12.25s < 20s;
/// - snapshot: lock 2s + AX CDP 2s + bounds budget 1s (each lookup ≤ 0.5s) + text CDP 2s
///   ≈ 7.5s < 10s;
/// - screenshot: lock 2s + layout CDP 2s + bounded capture < 20s;
/// - tabs/close: no lock or lock 2s + short bookkeeping/destroy < 10s.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AgentPortTimeouts {
    /// Budget for waiting on the per-tab agent operation lock.
    pub lock: Duration,
    /// Budget for waiting for the renderer to attach a guest after Open.
    pub attach: Duration,
    /// Budget for waiting for a navigation to complete (including failure settle).
    pub navigation: Duration,
    /// Per-call CDP budget.
    pub cdp: Duration,
    /// Per-lookup DOM.getBoxModel budget.
    pub bounds_lookup: Duration,
    /// Total budget for the snapshot bounds pass.
    pub bounds_budget: Duration,
}

impl Default for AgentPortTimeouts {
    fn default() -> Self {
        Self {
            lock: Duration::from_secs(2),
            attach: Duration::from_secs(6),
            navigation: Duration::from_secs(8),
            cdp: Duration::from_secs(2),
            bounds_lookup: Duration::from_millis(500),
            bounds_budget: Duration::from_secs(1),
        }
    }
}

/// Production [`BrowserToolPort`] backed by the managed [`BrowserManager`].
#[derive(Clone)]
pub struct TauriBrowserToolPort {
    app: AppHandle,
    timeouts: AgentPortTimeouts,
}

impl TauriBrowserToolPort {
    pub fn new(app: AppHandle) -> Self {
        Self {
            app,
            timeouts: AgentPortTimeouts::default(),
        }
    }

    pub fn with_timeouts(app: AppHandle, timeouts: AgentPortTimeouts) -> Self {
        Self { app, timeouts }
    }
}

/// Creates the production browser tool port for `app`.
pub fn browser_tool_port(app: &AppHandle) -> Arc<dyn BrowserToolPort> {
    Arc::new(TauriBrowserToolPort::new(app.clone()))
}

/// Attaches the browser tool port to the managed host runtime.
///
/// Prefer wiring this at startup after `BrowserManager` is managed; this helper triggers lazy
/// construction of [`crate::host::HostState`] when it was not initialized yet.
pub fn attach_browser_agent_port(app: &AppHandle) -> Result<(), String> {
    let host = app.state::<crate::host::HostState>();
    let services = host.services()?;
    if let Some(manager) = app.try_state::<BrowserManager>() {
        services
            .agent
            .set_browser_trusted_window_label(manager.trusted_window().to_owned());
    }
    services.agent.attach_browser_port(browser_tool_port(app));
    Ok(())
}

/// Per-tab engine navigation counters maintained by `BrowserManager` event handling.
#[derive(Debug, Clone, Copy, Default)]
pub(super) struct NavigationProgress {
    pub(super) started: u64,
    pub(super) completed: u64,
    pub(super) cancelled: u64,
    pub(super) last_success: Option<bool>,
}

impl BrowserToolPort for TauriBrowserToolPort {
    fn execute<'life0, 'life1, 'async_trait>(
        &'life0 self,
        request: BrowserToolRequest,
        context: &'life1 ToolContext,
    ) -> Pin<
        Box<
            dyn Future<Output = Result<BrowserToolResponse, BrowserToolError>>
                + Send
                + 'async_trait,
        >,
    >
    where
        'life0: 'async_trait,
        'life1: 'async_trait,
        Self: 'async_trait,
    {
        Box::pin(async move {
            if context.cancel.is_cancelled() {
                return Err(cancelled_error());
            }
            let app = self.app.clone();
            let timeouts = self.timeouts.clone();
            let cancel = context.cancel.clone();
            let route = {
                let Some(manager) = app.try_state::<BrowserManager>() else {
                    return Err(BrowserToolError::browser_not_available());
                };
                manager.validate_route(&request.route, context)?
            };
            let action = request.action;
            let result = tauri::async_runtime::spawn_blocking(move || {
                if cancel.is_cancelled() {
                    return Err(cancelled_error());
                }
                let Some(manager) = app.try_state::<BrowserManager>() else {
                    return Err(BrowserToolError::browser_not_available());
                };
                manager.execute_agent_tool_action(action, &route, &cancel, &timeouts)
            })
            .await;
            match result {
                Ok(inner) => inner,
                Err(_) => Err(BrowserToolError::new(
                    BROWSER_TASK_FAILED,
                    "The browser operation could not be completed.",
                )
                .recoverable(true)),
            }
        })
    }
}

#[derive(Debug, Clone)]
pub(super) struct ValidatedRoute {
    owner: OwnerScope,
    workspace_root: String,
}

#[derive(Clone, Copy, Debug, Default)]
struct NavigationBaseline {
    started: u64,
    completed: u64,
    cancelled: u64,
}

struct FailureCandidate {
    started: u64,
    completed: u64,
    since: Instant,
}

#[derive(Clone, Copy, Debug)]
enum HistoryOp {
    Back,
    Forward,
    Reload,
}

impl HistoryOp {
    fn operation_method(self) -> &'static str {
        match self {
            Self::Back => "back",
            Self::Forward => "forward",
            Self::Reload => "reload",
        }
    }

    fn expression(self) -> &'static str {
        match self {
            Self::Back => {
                "(() => { try { const nav = window.navigation; const can = nav && typeof nav.canGoBack === 'function' ? nav.canGoBack() : null; if (can === false || (can === null && history.length <= 1)) { return 'no_history'; } history.back(); return 'started'; } catch (_) { history.back(); return 'started'; } })()"
            }
            Self::Forward => {
                "(() => { try { const nav = window.navigation; const can = nav && typeof nav.canGoForward === 'function' ? nav.canGoForward() : null; if (can === false || (can === null && history.length <= 1)) { return 'no_history'; } history.forward(); return 'started'; } catch (_) { history.forward(); return 'started'; } })()"
            }
            Self::Reload => "location.reload()",
        }
    }
}

struct AxCandidate {
    role: String,
    name: String,
    value: Option<String>,
    enabled: Option<bool>,
    backend_id: Option<u64>,
}

impl BrowserManager {
    /// Validates one agent browser tool request against the tool context and owner scope.
    pub(super) fn validate_route(
        &self,
        route: &BrowserToolRoute,
        context: &ToolContext,
    ) -> Result<ValidatedRoute, BrowserToolError> {
        if context.cancel.is_cancelled() {
            return Err(cancelled_error());
        }
        let route_session =
            valid_route_field(&route.session_id).ok_or_else(|| invalid_route("sessionId"))?;
        let context_session = context.session_id.trim();
        if valid_route_field(context_session).is_none() || context_session != route_session {
            return Err(invalid_route("sessionId"));
        }
        let route_workspace = route
            .workspace_key
            .as_deref()
            .and_then(valid_route_field)
            .ok_or_else(|| invalid_route("workspaceKey"))?;
        let context_workspace = context
            .browser_workspace_key
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .ok_or_else(|| invalid_route("workspaceKey"))?;
        if context_workspace != route_workspace {
            return Err(invalid_route("workspaceKey"));
        }
        let route_remote = route
            .remote_session_id
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty());
        let context_remote = context
            .browser_remote_session_id
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty());
        if route_remote.is_some() || context_remote.is_some() {
            return Err(BrowserToolError::new(
                BrowserToolError::UNSUPPORTED,
                "Browser tools are only available for local sessions; remote sessions are not supported.",
            )
            .recoverable(false));
        }
        if let Some(raw) = route.trusted_window_label.as_deref() {
            if valid_route_field(raw).is_none() {
                return Err(invalid_route("trustedWindowLabel"));
            }
        }
        if let Some(raw) = context.browser_trusted_window_label.as_deref() {
            if valid_route_field(raw).is_none() {
                return Err(invalid_route("trustedWindowLabel"));
            }
        }
        let owner = OwnerScope::new(
            self.trusted_window.clone(),
            route_workspace.to_owned(),
            None,
            route_session.to_owned(),
        )
        .map_err(|_| invalid_route("sessionId"))?;
        Ok(ValidatedRoute {
            owner,
            workspace_root: route.workspace_root.clone(),
        })
    }

    /// Executes one validated request (test entry point; the async port wraps
    /// [`Self::execute_agent_tool_action`] in `spawn_blocking`).
    #[cfg(test)]
    pub(super) fn execute_agent_tool(
        &self,
        request: BrowserToolRequest,
        context: &ToolContext,
        timeouts: &AgentPortTimeouts,
    ) -> Result<BrowserToolResponse, BrowserToolError> {
        if context.cancel.is_cancelled() {
            return Err(cancelled_error());
        }
        let route = self.validate_route(&request.route, context)?;
        self.execute_agent_tool_action(request.action, &route, &context.cancel, timeouts)
    }

    pub(super) fn execute_agent_tool_action(
        &self,
        action: BrowserToolAction,
        route: &ValidatedRoute,
        cancel: &CancelToken,
        timeouts: &AgentPortTimeouts,
    ) -> Result<BrowserToolResponse, BrowserToolError> {
        if cancel.is_cancelled() {
            return Err(cancelled_error());
        }
        let _ = &route.workspace_root;
        match action {
            BrowserToolAction::Tabs { action, tab_id } => {
                self.agent_tabs(route, action, tab_id.as_deref(), cancel)
            }
            BrowserToolAction::Open { url, activate } => {
                self.agent_open(route, &url, activate, cancel, timeouts)
            }
            BrowserToolAction::Navigate {
                tab_id,
                url,
                activate,
            } => self.agent_navigate(route, tab_id.as_deref(), &url, activate, cancel, timeouts),
            BrowserToolAction::Back { tab_id } => {
                self.agent_history(route, tab_id.as_deref(), HistoryOp::Back, cancel, timeouts)
            }
            BrowserToolAction::Forward { tab_id } => self.agent_history(
                route,
                tab_id.as_deref(),
                HistoryOp::Forward,
                cancel,
                timeouts,
            ),
            BrowserToolAction::Reload { tab_id } => self.agent_history(
                route,
                tab_id.as_deref(),
                HistoryOp::Reload,
                cancel,
                timeouts,
            ),
            BrowserToolAction::Snapshot {
                tab_id,
                max_elements,
                include_text,
                max_text_chars,
            } => self.agent_snapshot(
                route,
                tab_id.as_deref(),
                max_elements,
                include_text,
                max_text_chars,
                cancel,
                timeouts,
            ),
            BrowserToolAction::Screenshot {
                tab_id,
                clip,
                full_page,
            } => self.agent_screenshot(route, tab_id.as_deref(), clip, full_page, cancel, timeouts),
            BrowserToolAction::Close { tab_id } => {
                self.agent_close(route, &tab_id, cancel, timeouts)
            }
        }
    }

    fn agent_lock(&self, key: &str) -> Arc<Mutex<()>> {
        let mut inner = self.lock_inner();
        Arc::clone(
            inner
                .agent_locks
                .entry(key.to_owned())
                .or_insert_with(|| Arc::new(Mutex::new(()))),
        )
    }

    fn with_agent_lock<T>(
        &self,
        key: &str,
        cancel: &CancelToken,
        budget: Duration,
        operation: impl FnOnce() -> Result<T, BrowserToolError>,
    ) -> Result<T, BrowserToolError> {
        let lock = self.agent_lock(key);
        let deadline = Instant::now() + budget;
        let _guard = loop {
            if cancel.is_cancelled() {
                return Err(cancelled_error());
            }
            match lock.try_lock() {
                Ok(guard) => break guard,
                Err(std::sync::TryLockError::Poisoned(poisoned)) => break poisoned.into_inner(),
                Err(std::sync::TryLockError::WouldBlock) => {
                    let now = Instant::now();
                    if now >= deadline {
                        return Err(BrowserToolError::new(
                            BrowserToolError::ACTION_TIMEOUT,
                            "Timed out waiting for another browser operation on this tab.",
                        )
                        .recoverable(true)
                        .retryable(true));
                    }
                    let wait = LOCK_POLL_INTERVAL.min(deadline.saturating_duration_since(now));
                    if !wait.is_zero() {
                        std::thread::sleep(wait);
                    }
                }
            }
        };
        operation()
    }

    fn validate_agent_url(
        &self,
        raw: &str,
        cancel: &CancelToken,
    ) -> Result<String, BrowserToolError> {
        if cancel.is_cancelled() {
            return Err(cancelled_error());
        }
        let trimmed = raw.trim();
        if trimmed.is_empty()
            || trimmed.chars().any(char::is_control)
            || trimmed.chars().count() > MAX_BROWSER_URL_CHARS
            || trimmed.len() > MAX_BROWSER_URL_BYTES
        {
            return Err(url_blocked(
                "The URL is empty, too long, or contains invalid characters.",
            ));
        }
        let normalized = url_policy::normalize_url(trimmed).map_err(url_blocked)?;
        let policy = {
            let inner = self.lock_inner();
            inner.host.url_policy().clone()
        };
        match policy.check_navigation(&normalized, unix_secs()) {
            Ok(NavigationVerdict::Web { .. }) => Ok(normalized),
            Ok(NavigationVerdict::AboutBlank) => Ok("about:blank".to_owned()),
            Ok(NavigationVerdict::Preview { .. }) => Err(url_blocked(
                "Local preview URLs are not supported by browser tools.",
            )),
            Err(refusal) => Err(url_blocked(format!(
                "Navigation refused ({}): {}",
                refusal.code(),
                refusal.agent_message(false)
            ))),
        }
    }

    fn emit_operation_for_tab(&self, tab: &BrowserTab, method: &str) {
        let payload = BrowserViewOperationPayload {
            workspace_key: tab.owner.workspace_key.clone(),
            remote_session_id: tab.owner.remote_session_id.clone(),
            session_id: tab.owner.session_id.clone(),
            tab_id: tab.id.as_str().to_owned(),
            browser_id: tab.browser_id.clone(),
            browser_generation: tab.browser_generation,
            resets_resize_baseline: operation_resets_resize_baseline(method, None),
        };
        self.emit_browser_operation(payload);
    }

    fn current_tab_for_owner(
        &self,
        tab_id: &TabId,
        owner: &OwnerScope,
    ) -> Result<BrowserTab, BrowserToolError> {
        let inner = self.lock_inner();
        let Some(tab) = inner.host.tab(tab_id) else {
            return Err(tab_not_found());
        };
        if tab.destroyed {
            return Err(tab_not_found());
        }
        if tab.owner != *owner {
            return Err(tab_not_found());
        }
        Ok(tab.clone())
    }

    fn agent_tabs(
        &self,
        route: &ValidatedRoute,
        action: BrowserTabsAction,
        tab_id: Option<&str>,
        cancel: &CancelToken,
    ) -> Result<BrowserToolResponse, BrowserToolError> {
        if cancel.is_cancelled() {
            return Err(cancelled_error());
        }
        // Engine events are drained lazily; poll first so a tab attached within the last ~200ms
        // is visible to this list request instead of appearing missing.
        self.poll();
        let inner = self.lock_inner();
        let mut owned: Vec<&BrowserTab> = inner
            .host
            .tabs()
            .filter(|tab| {
                !tab.destroyed && tab.origin == TabOrigin::Agent && tab.owner == route.owner
            })
            .collect();
        owned.sort_by(|a, b| {
            a.opened_at
                .cmp(&b.opened_at)
                .then_with(|| a.id.as_str().cmp(b.id.as_str()))
        });
        let active_tab_id = pick_active_tab(&owned).map(|tab| tab.id.as_str().to_owned());
        let tabs: Vec<BrowserTabSummary> = owned.iter().map(|tab| tab_summary(tab)).collect();
        match action {
            BrowserTabsAction::List => Ok(BrowserToolResponse::Tabs(BrowserTabsResult {
                tabs,
                active_tab_id,
                tab_id: None,
                state: None,
            })),
            BrowserTabsAction::State => {
                let target = match tab_id {
                    Some(raw) => {
                        let Some(id) = TabId::new(raw.to_owned()) else {
                            return Err(tab_not_found());
                        };
                        let Some(tab) = inner.host.tab(&id) else {
                            return Err(tab_not_found());
                        };
                        if tab.destroyed {
                            return Err(tab_not_found());
                        }
                        if tab.owner != route.owner || tab.origin != TabOrigin::Agent {
                            return Err(tab_not_found());
                        }
                        tab.clone()
                    }
                    None => pick_active_tab(&owned)
                        .cloned()
                        .ok_or_else(agent_tab_not_found)?,
                };
                Ok(BrowserToolResponse::Tabs(BrowserTabsResult {
                    tabs,
                    active_tab_id,
                    tab_id: Some(target.id.as_str().to_owned()),
                    state: Some(page_state_from_tab(&target)),
                }))
            }
        }
    }

    fn agent_open(
        &self,
        route: &ValidatedRoute,
        url: &str,
        activate: bool,
        cancel: &CancelToken,
        timeouts: &AgentPortTimeouts,
    ) -> Result<BrowserToolResponse, BrowserToolError> {
        let normalized = self.validate_agent_url(url, cancel)?;
        if cancel.is_cancelled() {
            return Err(cancelled_error());
        }
        let now_ms = unix_millis();
        let now_unix = unix_secs();
        let (tab_id, ready_payload, drain) = {
            let mut inner = self.lock_inner();
            let new_tab = NewTab::agent(route.owner.clone())
                .with_restore_url(normalized.clone())
                .with_opened_at(now_ms)
                .with_last_selected_at(now_ms);
            let tab = match inner.host.create_tab_at(new_tab, now_unix) {
                Ok(tab) => tab,
                Err(_error) => {
                    eprintln!("witcode: agent browser tab create failed");
                    return Err(BrowserToolError::new(
                        BROWSER_OPEN_FAILED,
                        "The browser tab could not be created.",
                    )
                    .recoverable(true));
                }
            };
            let tab_id = tab.id.clone();
            let key = tab_id.as_str().to_owned();
            if tab.restore_url.as_deref() != Some(normalized.as_str()) {
                let _ = inner.host.close_tab(&tab_id, &route.owner);
                let pending = self.collect_drain(&mut inner);
                drop(inner);
                self.finish_drain(pending);
                return Err(url_blocked(
                    "The URL is not allowed for browser navigation.",
                ));
            }
            if !normalized.eq_ignore_ascii_case("about:blank") {
                if let Err(error) =
                    inner
                        .host
                        .load_url(&tab_id, &route.owner, &normalized, now_unix)
                {
                    let _ = inner.host.close_tab(&tab_id, &route.owner);
                    let pending = self.collect_drain(&mut inner);
                    drop(inner);
                    self.finish_drain(pending);
                    return Err(map_host_navigation_error(&error));
                }
            }
            inner.pre_ready_tabs.insert(key);
            let latest = inner.host.tab(&tab_id).cloned().unwrap_or(tab);
            let payload = BrowserViewReadyPayload::from_tab(&latest).with_activate(activate);
            let pending = self.collect_drain(&mut inner);
            (tab_id, payload, pending)
        };
        self.finish_drain(drain);
        match serde_json::to_value(&ready_payload) {
            Ok(value) => self.emit_event("onBrowserViewReady", value),
            Err(error) => {
                eprintln!("witcode: failed to serialize agent browser-view-ready payload: {error}")
            }
        }
        // Seed the live view state right after ready with the same activate flag: `false` never
        // asks the renderer to switch focus, `true` matches the open request.
        self.emit_browser_view_state(&tab_id, activate);
        if let Some(tab) = {
            let inner = self.lock_inner();
            inner.host.tab(&tab_id).cloned()
        } {
            self.emit_operation_for_tab(&tab, "newTab");
        }
        let key = tab_id.as_str().to_owned();
        let outcome = self.with_agent_lock(&key, cancel, timeouts.lock, || {
            self.finish_open(
                &tab_id,
                &route.owner,
                &normalized,
                activate,
                cancel,
                timeouts,
            )
        });
        match outcome {
            Ok(result) => Ok(BrowserToolResponse::Open(result)),
            Err(error) => {
                self.durable_close_tab(&tab_id, &route.owner);
                Err(error)
            }
        }
    }

    fn finish_open(
        &self,
        tab_id: &TabId,
        owner: &OwnerScope,
        normalized_url: &str,
        activate: bool,
        cancel: &CancelToken,
        timeouts: &AgentPortTimeouts,
    ) -> Result<BrowserNavigationResult, BrowserToolError> {
        self.wait_for_attach(tab_id, owner, cancel, timeouts.attach)?;
        if cancel.is_cancelled() {
            return Err(cancelled_error());
        }
        if activate {
            if let Err(_error) = self.emit_browser_visibility(true, owner, Some(tab_id.as_str())) {
                eprintln!("witcode: agent browser visibility emit failed for tab {tab_id}");
            }
        }
        let status = if normalized_url.eq_ignore_ascii_case("about:blank") {
            BrowserNavigationStatus::Completed
        } else {
            self.wait_for_navigation(
                tab_id,
                owner,
                NavigationBaseline::default(),
                true,
                cancel,
                timeouts.navigation,
            )?
        };
        let tab = self.current_tab_for_owner(tab_id, owner)?;
        self.emit_browser_view_state(tab_id, activate);
        Ok(BrowserNavigationResult {
            tab_id: tab_id.as_str().to_owned(),
            state: page_state_from_tab(&tab),
            navigation: Some(status),
            visible: Some(activate),
        })
    }

    fn durable_close_tab(&self, tab_id: &TabId, owner: &OwnerScope) {
        let key = tab_id.as_str().to_owned();
        let op_lock = self.guest_op_lock(&key);
        let _op_guard = op_lock
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let drain = {
            let mut inner = self.lock_inner();
            let should_close = inner
                .host
                .tab(tab_id)
                .is_some_and(|tab| tab.owner == *owner && !tab.destroyed);
            if should_close {
                if let Err(_error) = inner.host.close_tab(tab_id, owner) {
                    eprintln!("witcode: agent browser rollback close failed for tab {key}");
                }
            }
            inner.last_activity.remove(&key);
            inner.pre_ready_tabs.remove(&key);
            inner.nav_progress.remove(&key);
            inner.last_view_state.remove(&key);
            if inner
                .agent_locks
                .get(&key)
                .is_some_and(|lock| Arc::strong_count(lock) == 1)
            {
                inner.agent_locks.remove(&key);
            }
            self.collect_drain(&mut inner)
        };
        self.finish_drain(drain);
    }

    fn wait_for_attach(
        &self,
        tab_id: &TabId,
        owner: &OwnerScope,
        cancel: &CancelToken,
        timeout: Duration,
    ) -> Result<(), BrowserToolError> {
        let deadline = Instant::now() + timeout;
        loop {
            if cancel.is_cancelled() {
                return Err(cancelled_error());
            }
            self.poll();
            let state = {
                let inner = self.lock_inner();
                let Some(tab) = inner.host.tab(tab_id) else {
                    return Err(tab_not_found());
                };
                if tab.destroyed {
                    return Err(tab_not_found());
                }
                if tab.owner != *owner {
                    return Err(tab_not_found());
                }
                if is_guest_attached(&inner, tab) {
                    Some(Ok(()))
                } else if !tab.residency.allows_guest_attach() {
                    Some(Err(tab_suspended()))
                } else {
                    None
                }
            };
            if let Some(result) = state {
                return result;
            }
            let now = Instant::now();
            if now >= deadline {
                return Err(BrowserToolError::new(
                    BrowserToolError::ATTACH_TIMEOUT,
                    "The browser tab did not become ready in time.",
                )
                .recoverable(true)
                .retryable(true));
            }
            let wait = POLL_INTERVAL.min(deadline.saturating_duration_since(now));
            if !wait.is_zero() {
                std::thread::sleep(wait);
            }
        }
    }

    fn wait_for_navigation(
        &self,
        tab_id: &TabId,
        owner: &OwnerScope,
        mut baseline: NavigationBaseline,
        fresh_tab: bool,
        cancel: &CancelToken,
        timeout: Duration,
    ) -> Result<BrowserNavigationStatus, BrowserToolError> {
        let deadline = Instant::now() + timeout;
        let mut failure: Option<FailureCandidate> = None;
        loop {
            if cancel.is_cancelled() {
                return Err(cancelled_error());
            }
            self.poll();
            let progress = {
                let inner = self.lock_inner();
                let Some(tab) = inner.host.tab(tab_id) else {
                    return Err(tab_not_found());
                };
                if tab.destroyed {
                    return Err(tab_not_found());
                }
                if tab.owner != *owner {
                    return Err(tab_not_found());
                }
                inner
                    .nav_progress
                    .get(tab_id.as_str())
                    .copied()
                    .unwrap_or_default()
            };
            let started_since = progress.started > baseline.started;
            let completed_since = progress.completed > baseline.completed;
            let cancelled_since = progress.cancelled > baseline.cancelled;
            let outstanding = progress.started.saturating_sub(progress.completed);
            if fresh_tab {
                if completed_since && progress.last_success == Some(true) {
                    return Ok(BrowserNavigationStatus::Completed);
                }
                if cancelled_since && progress.last_success == Some(false) {
                    return Err(url_blocked(
                        "The URL is not allowed for browser navigation.",
                    ));
                }
            } else if completed_since && !started_since {
                // Completion of a navigation started before our baseline: fold it and keep
                // waiting for the navigation this operation triggered.
                baseline.started = progress.started;
                baseline.completed = progress.completed;
                baseline.cancelled = progress.cancelled;
                failure = None;
            } else if started_since && completed_since && progress.last_success == Some(true) {
                return Ok(BrowserNavigationStatus::Completed);
            } else if started_since
                && completed_since
                && progress.last_success == Some(false)
                && outstanding == 0
                && cancelled_since
            {
                // The engine refused a navigation mid-flight because the URL policy rejected
                // it (for example a redirect to a blocked scheme); report it as url_blocked
                // instead of a generic navigation failure.
                return Err(url_blocked(
                    "The URL is not allowed for browser navigation.",
                ));
            }
            if completed_since
                && started_since
                && progress.last_success == Some(false)
                && outstanding == 0
            {
                match failure {
                    Some(ref candidate)
                        if candidate.started == progress.started
                            && candidate.completed == progress.completed =>
                    {
                        if candidate.since.elapsed() >= NAVIGATION_FAILURE_SETTLE {
                            return Err(BrowserToolError::new(
                                BrowserToolError::NAVIGATION_FAILED,
                                "The browser navigation failed.",
                            )
                            .recoverable(true));
                        }
                    }
                    _ => {
                        failure = Some(FailureCandidate {
                            started: progress.started,
                            completed: progress.completed,
                            since: Instant::now(),
                        });
                    }
                }
            } else if !(started_since && completed_since && progress.last_success == Some(false)) {
                failure = None;
            }
            let now = Instant::now();
            if now >= deadline {
                return Ok(BrowserNavigationStatus::Timeout);
            }
            let wait = POLL_INTERVAL.min(deadline.saturating_duration_since(now));
            if !wait.is_zero() {
                std::thread::sleep(wait);
            }
        }
    }

    fn agent_navigate(
        &self,
        route: &ValidatedRoute,
        tab_id: Option<&str>,
        url: &str,
        activate: bool,
        cancel: &CancelToken,
        timeouts: &AgentPortTimeouts,
    ) -> Result<BrowserToolResponse, BrowserToolError> {
        let normalized = self.validate_agent_url(url, cancel)?;
        let tab = {
            let inner = self.lock_inner();
            let tab = resolve_target_tab(&inner, &route.owner, tab_id)?;
            require_attached(&inner, &tab)?;
            tab
        };
        let key = tab.id.as_str().to_owned();
        let result = self.with_agent_lock(&key, cancel, timeouts.lock, || {
            self.emit_operation_for_tab(&tab, "navigate");
            if activate {
                if let Err(_error) = self.emit_browser_visibility(true, &route.owner, Some(&key)) {
                    eprintln!("witcode: agent browser visibility emit failed for tab {key}");
                }
            }
            self.poll();
            let baseline = {
                let op_lock = self.guest_op_lock(&key);
                let _op_guard = op_lock
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                let (session, baseline, drain, previous_meta) = {
                    let mut inner = self.lock_inner();
                    let current = resolve_target_tab(&inner, &route.owner, Some(&key))?;
                    require_attached(&inner, &current)?;
                    let progress = inner.nav_progress.get(&key).copied().unwrap_or_default();
                    let baseline = NavigationBaseline {
                        started: progress.started,
                        completed: progress.completed,
                        cancelled: progress.cancelled,
                    };
                    let previous_restore_url = current.restore_url.clone();
                    let previous_loading = current.loading;
                    let previous_history = inner.host.view_history(&current.id);
                    inner
                        .host
                        .load_url(&current.id, &route.owner, &normalized, unix_secs())
                        .map_err(|error| map_host_navigation_error(&error))?;
                    Self::touch_activity(&mut inner, &key, unix_millis());
                    let drain = self.collect_drain(&mut inner);
                    (
                        Arc::clone(&inner.session),
                        baseline,
                        drain,
                        (previous_restore_url, previous_loading, previous_history),
                    )
                };
                self.finish_drain(drain);
                if let Err(_error) = session.navigate(&key, &normalized) {
                    eprintln!("witcode: agent browser navigate failed for tab {key}");
                    // `load_url` already recorded the target URL and loading flag; roll the
                    // host metadata back (an empty string clears restore_url) so a failed
                    // navigation does not leave the tab pointing at a page that never loaded.
                    let (previous_restore_url, previous_loading, previous_history) = previous_meta;
                    {
                        let mut inner = self.lock_inner();
                        if let Err(error) =
                            inner.host.set_view_history(&tab.id, previous_history)
                        {
                            eprintln!(
                                "witcode: agent browser history rollback failed for tab {key}: {error}"
                            );
                        }
                    }
                    self.apply_residency_update(
                        &tab.id,
                        Some(previous_restore_url.unwrap_or_default()),
                        None,
                        Some(previous_loading),
                        unix_millis(),
                        unix_secs(),
                    );
                    if !session.has_guest(&key) {
                        return Err(guest_not_attached());
                    }
                    return Err(BrowserToolError::new(
                        BrowserToolError::NAVIGATION_FAILED,
                        "The browser navigation could not be started.",
                    )
                    .recoverable(true));
                }
                baseline
            };
            let status = self.wait_for_navigation(
                &tab.id,
                &route.owner,
                baseline,
                false,
                cancel,
                timeouts.navigation,
            )?;
            let current = self.current_tab_for_owner(&tab.id, &route.owner)?;
            self.emit_browser_view_state(&tab.id, activate);
            Ok(BrowserNavigationResult {
                tab_id: key.clone(),
                state: page_state_from_tab(&current),
                navigation: Some(status),
                visible: Some(activate),
            })
        })?;
        Ok(BrowserToolResponse::Navigate(result))
    }

    fn agent_history(
        &self,
        route: &ValidatedRoute,
        tab_id: Option<&str>,
        op: HistoryOp,
        cancel: &CancelToken,
        timeouts: &AgentPortTimeouts,
    ) -> Result<BrowserToolResponse, BrowserToolError> {
        let tab = {
            let inner = self.lock_inner();
            let tab = resolve_target_tab(&inner, &route.owner, tab_id)?;
            require_attached(&inner, &tab)?;
            tab
        };
        let key = tab.id.as_str().to_owned();
        let result = self.with_agent_lock(&key, cancel, timeouts.lock, || {
            self.emit_operation_for_tab(&tab, op.operation_method());
            self.poll();
            let baseline = {
                let op_lock = self.guest_op_lock(&key);
                let _op_guard = op_lock
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                let (session, baseline) = {
                    let inner = self.lock_inner();
                    let current = resolve_target_tab(&inner, &route.owner, Some(&key))?;
                    require_attached(&inner, &current)?;
                    let progress = inner.nav_progress.get(&key).copied().unwrap_or_default();
                    (
                        Arc::clone(&inner.session),
                        NavigationBaseline {
                            started: progress.started,
                            completed: progress.completed,
                            cancelled: progress.cancelled,
                        },
                    )
                };
                let params = json!({
                    "expression": op.expression(),
                    "returnByValue": true,
                });
                let evaluated = agent_cdp_call(
                    &session,
                    &key,
                    "Runtime.evaluate",
                    &params,
                    timeouts.cdp,
                    cancel,
                    BrowserToolError::NAVIGATION_FAILED,
                )?;
                if !matches!(op, HistoryOp::Reload)
                    && eval_string_result(&evaluated).as_deref() == Some("no_history")
                {
                    // Navigation API says there is no entry; avoid waiting the whole navigation
                    // budget for an event that will never arrive.
                    return Err(BrowserToolError::new(
                        BrowserToolError::NAVIGATION_FAILED,
                        "The browser has no history entry to navigate to.",
                    )
                    .recoverable(true));
                }
                baseline
            };
            let status = self.wait_for_navigation(
                &tab.id,
                &route.owner,
                baseline,
                false,
                cancel,
                timeouts.navigation,
            )?;
            if matches!(status, BrowserNavigationStatus::Completed) {
                let step = match op {
                    HistoryOp::Back => BrowserHistoryStep::Back,
                    HistoryOp::Forward => BrowserHistoryStep::Forward,
                    HistoryOp::Reload => BrowserHistoryStep::Reload,
                };
                let mut inner = self.lock_inner();
                if let Err(error) = inner.host.record_history_step(&tab.id, step) {
                    eprintln!(
                        "witcode: agent browser history update failed for tab {key}: {error}"
                    );
                }
            }
            let current = self.current_tab_for_owner(&tab.id, &route.owner)?;
            self.emit_browser_view_state(&tab.id, false);
            Ok(BrowserNavigationResult {
                tab_id: key.clone(),
                state: page_state_from_tab(&current),
                navigation: Some(status),
                visible: None,
            })
        })?;
        Ok(match op {
            HistoryOp::Back => BrowserToolResponse::Back(result),
            HistoryOp::Forward => BrowserToolResponse::Forward(result),
            HistoryOp::Reload => BrowserToolResponse::Reload(result),
        })
    }

    #[allow(clippy::too_many_arguments)]
    fn agent_snapshot(
        &self,
        route: &ValidatedRoute,
        tab_id: Option<&str>,
        max_elements: u32,
        include_text: bool,
        max_text_chars: u32,
        cancel: &CancelToken,
        timeouts: &AgentPortTimeouts,
    ) -> Result<BrowserToolResponse, BrowserToolError> {
        let element_limit = if max_elements == 0 {
            DEFAULT_SNAPSHOT_MAX_ELEMENTS
        } else {
            (max_elements as usize).min(MAX_SNAPSHOT_MAX_ELEMENTS)
        };
        let text_limit = if max_text_chars == 0 {
            MAX_SNAPSHOT_MAX_TEXT_CHARS
        } else {
            (max_text_chars as usize).min(MAX_SNAPSHOT_MAX_TEXT_CHARS)
        };
        let tab = {
            let inner = self.lock_inner();
            let tab = resolve_target_tab(&inner, &route.owner, tab_id)?;
            require_attached(&inner, &tab)?;
            tab
        };
        let key = tab.id.as_str().to_owned();
        self.with_agent_lock(&key, cancel, timeouts.lock, || {
            self.poll();
            let session = {
                let inner = self.lock_inner();
                let current = resolve_target_tab(&inner, &route.owner, Some(&key))?;
                require_attached(&inner, &current)?;
                Arc::clone(&inner.session)
            };
            if cancel.is_cancelled() {
                return Err(cancelled_error());
            }
            let ax = agent_cdp_call(
                &session,
                &key,
                "Accessibility.getFullAXTree",
                &json!({}),
                timeouts.cdp,
                cancel,
                SNAPSHOT_FAILED,
            )?;
            let nodes = extract_ax_nodes(&ax).ok_or_else(|| {
                BrowserToolError::new(
                    SNAPSHOT_FAILED,
                    "The browser returned an invalid accessibility tree.",
                )
                .recoverable(true)
            })?;
            let mut truncated = false;
            let mut candidates: Vec<AxCandidate> = Vec::new();
            for node in nodes {
                if let Some(candidate) = ax_candidate(node) {
                    candidates.push(candidate);
                }
            }
            if candidates.len() > element_limit {
                truncated = true;
                candidates.truncate(element_limit);
            }
            let backend_ids: Vec<Option<u64>> = candidates
                .iter()
                .map(|candidate| candidate.backend_id)
                .collect();
            let mut elements: Vec<BrowserSnapshotElement> = candidates
                .into_iter()
                .enumerate()
                .map(|(index, candidate)| BrowserSnapshotElement {
                    ref_id: format!("e{}", index + 1),
                    role: candidate.role,
                    name: candidate.name,
                    value: candidate.value,
                    bounds: None,
                    enabled: candidate.enabled,
                })
                .collect();
            let bounds_needed = backend_ids.iter().filter(|id| id.is_some()).count();
            if bounds_needed > MAX_SNAPSHOT_BOUNDS_LOOKUPS {
                truncated = true;
            }
            let bounds_deadline = Instant::now() + timeouts.bounds_budget;
            let mut bounds_lookups = 0usize;
            for (index, backend_id) in backend_ids.iter().enumerate() {
                let Some(backend_node_id) = backend_id else {
                    continue;
                };
                if bounds_lookups >= MAX_SNAPSHOT_BOUNDS_LOOKUPS {
                    truncated = true;
                    break;
                }
                if cancel.is_cancelled() {
                    return Err(cancelled_error());
                }
                if Instant::now() >= bounds_deadline {
                    // Time budget exhausted with this (and possibly later) needed bounds
                    // still unqueried: mark the snapshot truncated so the model does not
                    // read the missing bounds as "no bounds".
                    truncated = true;
                    break;
                }
                bounds_lookups += 1;
                let params = json!({ "backendNodeId": backend_node_id });
                match agent_cdp_call(
                    &session,
                    &key,
                    "DOM.getBoxModel",
                    &params,
                    timeouts.bounds_lookup,
                    cancel,
                    SNAPSHOT_FAILED,
                ) {
                    Ok(raw) => match parse_box_model(&raw) {
                        Some(rect) => elements[index].bounds = Some(rect),
                        None => {
                            truncated = true;
                            break;
                        }
                    },
                    Err(error) => {
                        if error.code == BrowserToolError::CANCELLED {
                            return Err(error);
                        }
                        truncated = true;
                        break;
                    }
                }
            }
            let mut text = String::new();
            if include_text {
                let params = json!({
                    "expression": SNAPSHOT_TEXT_SCRIPT,
                    "returnByValue": true,
                });
                let raw = agent_cdp_call(
                    &session,
                    &key,
                    "Runtime.evaluate",
                    &params,
                    timeouts.cdp,
                    cancel,
                    SNAPSHOT_FAILED,
                )?;
                let raw_text = eval_string_result(&raw).ok_or_else(|| {
                    BrowserToolError::new(
                        SNAPSHOT_FAILED,
                        "The browser returned an unexpected page text result.",
                    )
                    .recoverable(true)
                })?;
                let mut chars = raw_text
                    .chars()
                    .filter(|ch| *ch != '\r' && *ch != '\0' && !is_unsafe_snapshot_format_char(*ch))
                    .map(|ch| {
                        if matches!(ch as u32, 0x2028 | 0x2029) {
                            '\n'
                        } else {
                            ch
                        }
                    });
                text = chars.by_ref().take(text_limit).collect();
                if chars.next().is_some() {
                    truncated = true;
                }
            }
            let latest = {
                let inner = self.lock_inner();
                let Some(latest) = inner.host.tab(&tab.id) else {
                    return Err(tab_not_found());
                };
                if latest.destroyed {
                    return Err(tab_not_found());
                }
                if latest.owner != route.owner {
                    return Err(tab_not_found());
                }
                require_attached(&inner, latest)?;
                latest.clone()
            };
            Ok(BrowserToolResponse::Snapshot(BrowserSnapshotResult {
                tab_id: key.clone(),
                snapshot_id: format!("snap-{}", uuid::Uuid::new_v4()),
                url: state_url_for_tab(&latest),
                title: strip_unsafe_model_chars(&latest.title.clone().unwrap_or_default()),
                text,
                elements,
                truncated,
            }))
        })
    }

    #[allow(clippy::too_many_arguments)]
    fn agent_screenshot(
        &self,
        route: &ValidatedRoute,
        tab_id: Option<&str>,
        clip: Option<BrowserScreenshotClip>,
        full_page: bool,
        cancel: &CancelToken,
        timeouts: &AgentPortTimeouts,
    ) -> Result<BrowserToolResponse, BrowserToolError> {
        if cancel.is_cancelled() {
            return Err(cancelled_error());
        }
        let tab = {
            let inner = self.lock_inner();
            let tab = resolve_target_tab(&inner, &route.owner, tab_id)?;
            require_attached(&inner, &tab)?;
            tab
        };
        let key = tab.id.as_str().to_owned();
        self.with_agent_lock(&key, cancel, timeouts.lock, || {
            self.poll();
            let (session, web_contents_id) = {
                let inner = self.lock_inner();
                let current = resolve_target_tab(&inner, &route.owner, Some(&key))?;
                require_attached(&inner, &current)?;
                let web_contents_id = *inner
                    .native_guests
                    .get(&key)
                    .ok_or_else(guest_not_attached)?;
                (Arc::clone(&inner.session), web_contents_id)
            };
            let clip_args = match clip {
                Some(clip) if !full_page => Some(resolve_screenshot_clip(
                    &session, &key, clip, cancel, timeouts,
                )?),
                _ => None,
            };
            let mut full_page_capture = if full_page {
                let (width, height) = resolve_full_page_clip(&session, &key, cancel, timeouts)?;
                Some(FullPageCapture {
                    content_width: width,
                    content_height: height,
                    scale: initial_capture_scale(width, height),
                    adjusted: false,
                })
            } else {
                None
            };
            if cancel.is_cancelled() {
                return Err(cancelled_error());
            }
            let capture_clip = if let Some(ref full) = full_page_capture {
                Some(full.capture_clip())
            } else if let Some(clip) = clip_args {
                Some(
                    super::validate_clip(&clip)
                        .ok_or_else(clip_out_of_view)
                        .map(|_| {
                            witcode_browser_webview2::CaptureClip::new(
                                clip.x,
                                clip.y,
                                clip.width,
                                clip.height,
                            )
                        })?,
                )
            } else {
                None
            };
            let mut captured = self.capture_guest_page_with_clip(web_contents_id, capture_clip);
            if cancel.is_cancelled() {
                return Err(cancelled_error());
            }
            if let Some(ref mut full) = full_page_capture {
                for _ in 0..3 {
                    if captured_screenshot_fits(&captured) {
                        break;
                    }
                    full.reduce_scale(&captured);
                    captured = self
                        .capture_guest_page_with_clip(web_contents_id, Some(full.capture_clip()));
                    if cancel.is_cancelled() {
                        return Err(cancelled_error());
                    }
                }
            }
            let mut result = build_screenshot_result(&key, &captured)?;
            if let Some(full) = full_page_capture {
                let scale_permille = (full.scale * 1000.0).round().clamp(1.0, 1000.0) as u32;
                // The handler parses this safe token into model-visible text stating the original
                // content size and applied scale (no raw image bytes enter tool text).
                result.image_ref = Some(format!(
                    "downscaled_{}x{}_p{}",
                    full.content_width.round() as u32,
                    full.content_height.round() as u32,
                    scale_permille
                ));
                result.truncated = Some(full.adjusted || full.scale < 1.0);
            }
            Ok(BrowserToolResponse::Screenshot(result))
        })
    }

    fn agent_close(
        &self,
        route: &ValidatedRoute,
        tab_id: &str,
        cancel: &CancelToken,
        timeouts: &AgentPortTimeouts,
    ) -> Result<BrowserToolResponse, BrowserToolError> {
        let Some(tab_id) = TabId::new(tab_id.to_owned()) else {
            return Err(tab_not_found());
        };
        let key = tab_id.as_str().to_owned();
        let tab = {
            let inner = self.lock_inner();
            let Some(tab) = inner.host.tab(&tab_id) else {
                return Err(tab_not_found());
            };
            if tab.destroyed {
                return Err(tab_not_found());
            }
            if tab.owner != route.owner || tab.origin != TabOrigin::Agent {
                return Err(tab_not_found());
            }
            tab.clone()
        };
        let result = self.with_agent_lock(&key, cancel, timeouts.lock, || {
            self.emit_operation_for_tab(&tab, "closeTab");
            let op_lock = self.guest_op_lock(&key);
            let _op_guard = op_lock
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let drain = {
                let mut inner = self.lock_inner();
                let Some(current) = inner.host.tab(&tab_id) else {
                    return Err(tab_not_found());
                };
                if current.destroyed {
                    return Err(tab_not_found());
                }
                if current.owner != route.owner || current.origin != TabOrigin::Agent {
                    return Err(tab_not_found());
                }
                inner
                    .host
                    .close_tab(&tab_id, &route.owner)
                    .map_err(|error| map_close_error(&error))?;
                inner.last_activity.remove(&key);
                inner.pre_ready_tabs.remove(&key);
                inner.nav_progress.remove(&key);
                inner.last_view_state.remove(&key);
                self.collect_drain(&mut inner)
            };
            self.finish_drain(drain);
            Ok(BrowserToolResponse::Close(BrowserCloseResult {
                tab_id: key.clone(),
                closed: true,
            }))
        })?;
        // The lock Arc is still borrowed inside `with_agent_lock`; clean up after the guard is
        // released, and only when no other operation is holding the same per-tab lock.
        {
            let mut inner = self.lock_inner();
            if inner
                .agent_locks
                .get(&key)
                .is_some_and(|lock| Arc::strong_count(lock) == 1)
            {
                inner.agent_locks.remove(&key);
            }
        }
        Ok(result)
    }
}

fn valid_route_field(raw: &str) -> Option<&str> {
    let trimmed = raw.trim();
    if trimmed.is_empty()
        || trimmed.chars().count() > MAX_ROUTE_FIELD_CHARS
        || trimmed
            .chars()
            .any(|ch| ch.is_control() || matches!(ch as u32, 0x202A..=0x202E | 0x2066..=0x2069))
    {
        return None;
    }
    Some(trimmed)
}

fn invalid_route(field: &str) -> BrowserToolError {
    BrowserToolError::new(
        "browser_invalid_route",
        format!("browser tool route field `{field}` is missing or invalid"),
    )
    .recoverable(false)
}

fn cancelled_error() -> BrowserToolError {
    BrowserToolError::new(
        BrowserToolError::CANCELLED,
        "The browser operation was cancelled.",
    )
    .recoverable(false)
}

fn url_blocked(message: impl Into<String>) -> BrowserToolError {
    BrowserToolError::new(BrowserToolError::URL_BLOCKED, message).recoverable(true)
}

fn tab_not_found() -> BrowserToolError {
    BrowserToolError::new(
        BrowserToolError::TAB_NOT_FOUND,
        "The requested browser tab was not found.",
    )
    .recoverable(true)
}

fn agent_tab_not_found() -> BrowserToolError {
    BrowserToolError::new(
        BrowserToolError::TAB_NOT_FOUND,
        "No agent browser tab is open in this session.",
    )
    .recoverable(true)
}

fn tab_suspended() -> BrowserToolError {
    BrowserToolError::new(
        BrowserToolError::TAB_SUSPENDED,
        "The browser tab is suspended; reopen or reload it before retrying.",
    )
    .recoverable(true)
}

fn guest_not_attached() -> BrowserToolError {
    BrowserToolError::new(
        BrowserToolError::GUEST_NOT_ATTACHED,
        "The browser tab is not attached to a live browser view.",
    )
    .recoverable(true)
}

fn clip_out_of_view() -> BrowserToolError {
    BrowserToolError::new(
        "clip_out_of_view",
        "The screenshot clip must be a positive rectangle inside the visible viewport.",
    )
    .recoverable(true)
}

fn map_host_navigation_error(error: &HostError) -> BrowserToolError {
    match error {
        HostError::NavigationRefused { refusal, .. } => url_blocked(format!(
            "Navigation refused ({}): {}",
            refusal.code(),
            refusal.agent_message(false)
        )),
        HostError::ResidencySuspended(_) => tab_suspended(),
        HostError::WindowMismatch { .. }
        | HostError::WorkspaceMismatch { .. }
        | HostError::RemoteSessionMismatch { .. }
        | HostError::SessionMismatch { .. }
        | HostError::InvalidScope(_) => tab_not_found(),
        HostError::TabNotFound(_) | HostError::TabClosed(_) | HostError::TabDestroyed(_) => {
            tab_not_found()
        }
        _ => BrowserToolError::new(
            BrowserToolError::NAVIGATION_FAILED,
            "The browser navigation could not be started.",
        )
        .recoverable(true),
    }
}

fn map_close_error(error: &HostError) -> BrowserToolError {
    match error {
        HostError::WindowMismatch { .. }
        | HostError::WorkspaceMismatch { .. }
        | HostError::RemoteSessionMismatch { .. }
        | HostError::SessionMismatch { .. }
        | HostError::InvalidScope(_) => tab_not_found(),
        HostError::TabNotFound(_) | HostError::TabClosed(_) | HostError::TabDestroyed(_) => {
            tab_not_found()
        }
        _ => BrowserToolError::new(BROWSER_CLOSE_FAILED, "The browser tab could not be closed.")
            .recoverable(true),
    }
}

fn target_rank(tab: &BrowserTab) -> (bool, bool, u64, u64, &str) {
    (
        tab.selected && tab.visible,
        tab.selected,
        tab.last_selected_at.unwrap_or(0),
        tab.opened_at,
        tab.id.as_str(),
    )
}

fn pick_active_tab<'a>(tabs: &[&'a BrowserTab]) -> Option<&'a BrowserTab> {
    tabs.iter()
        .copied()
        .max_by(|a, b| target_rank(a).cmp(&target_rank(b)))
}

fn resolve_target_tab(
    inner: &BrowserInner,
    owner: &OwnerScope,
    requested: Option<&str>,
) -> Result<BrowserTab, BrowserToolError> {
    match requested {
        Some(raw) => {
            let Some(tab_id) = TabId::new(raw.to_owned()) else {
                return Err(tab_not_found());
            };
            let Some(tab) = inner.host.tab(&tab_id) else {
                return Err(tab_not_found());
            };
            if tab.destroyed {
                return Err(tab_not_found());
            }
            if tab.owner != *owner || tab.origin != TabOrigin::Agent {
                return Err(tab_not_found());
            }
            Ok(tab.clone())
        }
        None => {
            let candidates: Vec<&BrowserTab> = inner
                .host
                .tabs()
                .filter(|tab| {
                    !tab.destroyed && tab.origin == TabOrigin::Agent && tab.owner == *owner
                })
                .collect();
            pick_active_tab(&candidates)
                .cloned()
                .ok_or_else(agent_tab_not_found)
        }
    }
}

fn is_guest_attached(inner: &BrowserInner, tab: &BrowserTab) -> bool {
    let key = tab.id.as_str();
    tab.guest.is_some()
        && !inner.attaching.contains(key)
        && !inner.pending_destroys.contains_key(key)
        && inner.native_guests.contains_key(key)
        && inner.session.has_guest(key)
}

fn require_attached(inner: &BrowserInner, tab: &BrowserTab) -> Result<(), BrowserToolError> {
    if is_guest_attached(inner, tab) {
        Ok(())
    } else if !tab.residency.allows_guest_attach() {
        Err(tab_suspended())
    } else {
        Err(guest_not_attached())
    }
}

fn state_url_for_tab(tab: &BrowserTab) -> String {
    let Some(raw) = tab.restore_url.as_deref() else {
        return "about:blank".to_owned();
    };
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.chars().any(char::is_control) {
        return "about:blank".to_owned();
    }
    if trimmed.eq_ignore_ascii_case("about:blank") {
        return "about:blank".to_owned();
    }
    match tauri::Url::parse(trimmed) {
        Ok(parsed)
            if matches!(parsed.scheme(), "http" | "https")
                && parsed.host_str().is_some_and(|host| !host.is_empty())
                && parsed.username().is_empty()
                && parsed.password().is_none() =>
        {
            trimmed.to_owned()
        }
        _ => "about:blank".to_owned(),
    }
}

fn page_state_from_tab(tab: &BrowserTab) -> BrowserPageState {
    BrowserPageState {
        url: state_url_for_tab(tab),
        title: strip_unsafe_model_chars(tab.title.as_deref().unwrap_or("")),
        loading: tab.loading,
        residency: Some(tab.residency.as_str().to_owned()),
        can_go_back: None,
        can_go_forward: None,
    }
}

fn tab_summary(tab: &BrowserTab) -> BrowserTabSummary {
    BrowserTabSummary {
        tab_id: tab.id.as_str().to_owned(),
        title: strip_unsafe_model_chars(tab.title.as_deref().unwrap_or("")),
        url: state_url_for_tab(tab),
        loading: tab.loading,
        residency: Some(tab.residency.as_str().to_owned()),
        selected: tab.selected,
        active: tab.selected && tab.visible,
    }
}

fn cdp_error_present(raw: &Value) -> bool {
    if raw.get("error").is_some_and(|value| !value.is_null()) {
        return true;
    }
    if raw
        .get("exceptionDetails")
        .is_some_and(|value| !value.is_null())
    {
        return true;
    }
    if let Some(inner) = raw.get("result") {
        if inner.is_object() {
            if inner.get("error").is_some_and(|value| !value.is_null()) {
                return true;
            }
            if inner
                .get("exceptionDetails")
                .is_some_and(|value| !value.is_null())
            {
                return true;
            }
        }
    }
    false
}

type AgentCdpResult = Result<Value, BrowserToolError>;

fn agent_cdp_call(
    session: &SharedSession,
    key: &str,
    method: &str,
    params: &Value,
    timeout: Duration,
    cancel: &CancelToken,
    failure_code: &'static str,
) -> AgentCdpResult {
    if cancel.is_cancelled() {
        return Err(cancelled_error());
    }
    if let Err(_error) = cdp_policy::check_cdp(method, params, true) {
        // Only the fixed method name is logged; the policy error text is not echoed.
        eprintln!("witcode: agent browser CDP request rejected for {method}");
        return Err(BrowserToolError::new(
            BrowserToolError::UNSUPPORTED,
            "The browser runtime does not permit this operation.",
        )
        .recoverable(false));
    }
    let encoded = serde_json::to_string(params).map_err(|_| {
        BrowserToolError::new(failure_code, "The browser operation could not be prepared.")
            .recoverable(true)
    })?;
    let raw = match session.cdp_call(key, method, &encoded, timeout) {
        Ok(raw) => raw,
        Err(EngineCallError::NotFound(_)) => return Err(guest_not_attached()),
        Err(EngineCallError::Timeout(_)) => {
            return Err(BrowserToolError::new(
                BrowserToolError::ACTION_TIMEOUT,
                "The browser did not respond in time.",
            )
            .recoverable(true)
            .retryable(true));
        }
        Err(EngineCallError::Failed(_message)) => {
            // Engine errors may embed page URLs or local paths; log only the fixed method.
            eprintln!("witcode: agent browser CDP call {method} failed");
            return Err(BrowserToolError::new(
                failure_code,
                "The browser operation could not be completed.",
            )
            .recoverable(true));
        }
    };
    let value: Value = match serde_json::from_str(&raw) {
        Ok(value) => value,
        Err(_) => {
            return Err(BrowserToolError::new(
                failure_code,
                "The browser returned an unreadable response.",
            )
            .recoverable(true));
        }
    };
    if cdp_error_present(&value) {
        return Err(
            BrowserToolError::new(failure_code, "The browser rejected the operation.")
                .recoverable(true),
        );
    }
    Ok(value)
}

fn extract_ax_nodes(raw: &Value) -> Option<&[Value]> {
    if let Some(nodes) = raw.get("nodes").and_then(Value::as_array) {
        return Some(nodes.as_slice());
    }
    raw.get("result")
        .and_then(|result| result.get("nodes"))
        .and_then(Value::as_array)
        .map(|nodes| nodes.as_slice())
}

fn ax_string(value: Option<&Value>) -> String {
    match value {
        Some(Value::String(text)) => text.clone(),
        Some(Value::Object(object)) => object
            .get("value")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned(),
        _ => String::new(),
    }
}

/// Invisible Unicode format characters that must never reach model-visible snapshot text:
/// soft hyphen, Arabic letter mark, U+180E, zero-width characters and bidi marks
/// (U+200B-U+200F), bidi embeddings/overrides (U+202A-U+202E), bidi isolates and invisible
/// operators (U+2060-U+2069), BOM (U+FEFF), interlinear annotations (U+FFF9-U+FFFB) and tag
/// characters (U+E0000-U+E007F).
fn is_unsafe_snapshot_format_char(ch: char) -> bool {
    matches!(
        ch as u32,
        0x00AD
            | 0x061C
            | 0x180E
            | 0x200B..=0x200F
            | 0x202A..=0x202E
            | 0x2060..=0x2069
            | 0xFEFF
            | 0xFFF9..=0xFFFB
            | 0xE0000..=0xE007F
    )
}

/// Removes invisible Unicode format/bidi characters from a model-visible string while
/// leaving ordinary text (including newlines/tabs) untouched.
fn strip_unsafe_model_chars(raw: &str) -> String {
    raw.chars()
        .filter(|ch| !is_unsafe_snapshot_format_char(*ch))
        .collect()
}

fn clean_snapshot_field(raw: &str, max_chars: usize) -> String {
    let mut out = String::new();
    let mut count = 0usize;
    let mut last_space = true;
    for ch in raw.chars() {
        if is_unsafe_snapshot_format_char(ch) {
            continue;
        }
        let ch = if ch.is_control() || ch == '\u{00A0}' || matches!(ch as u32, 0x2028 | 0x2029) {
            ' '
        } else {
            ch
        };
        if ch == ' ' {
            if last_space {
                continue;
            }
            last_space = true;
        } else {
            last_space = false;
        }
        out.push(ch);
        count += 1;
        if count >= max_chars {
            break;
        }
    }
    out.trim().to_owned()
}

fn is_sensitive_snapshot_field(role: &str, name: &str) -> bool {
    let role_lower = role.trim().to_ascii_lowercase();
    let name_lower = name.trim().to_ascii_lowercase();
    let role_sensitive = role_lower == "password"
        || role_lower.starts_with("password")
        || role_lower.contains("password")
        || role_lower == "passwd";
    let name_sensitive = name_lower.contains("password")
        || name_lower.contains("passwd")
        || name_lower.contains("passcode")
        || name_lower.contains("passphrase")
        || name_lower.contains("contrase")
        || name_lower.contains("passwort")
        || name_lower.contains("senha")
        || name_lower.contains("пароль")
        || name.contains("密码")
        || name.contains("口令")
        || name.contains("密碼")
        || name.contains("パスワード");
    role_sensitive || name_sensitive
}

fn ax_property_bool(node: &Value, property_name: &str) -> Option<bool> {
    let properties = node.get("properties")?.as_array()?;
    for property in properties {
        if property
            .get("name")
            .and_then(Value::as_str)
            .is_some_and(|name| name.eq_ignore_ascii_case(property_name))
        {
            let value = property.get("value").and_then(|v| v.get("value"));
            if let Some(flag) = value.and_then(Value::as_bool) {
                return Some(flag);
            }
        }
    }
    None
}

fn ax_enabled(node: &Value) -> Option<bool> {
    ax_property_bool(node, "disabled").map(|disabled| !disabled)
}

/// Some Chromium/AX implementations expose a `protected` (or `password`) AX property on
/// password fields even when the accessible name/role carries no password hint. WebView2 on
/// Windows may instead omit that property and mask the AX value as U+2022 bullets (see
/// [`is_ax_masked_value`]), so both signals are checked.
fn ax_node_is_sensitive(node: &Value) -> bool {
    ax_property_bool(node, "protected").unwrap_or(false)
        || ax_property_bool(node, "password").unwrap_or(false)
        || node
            .get("protected")
            .and_then(Value::as_bool)
            .unwrap_or(false)
}

/// WebView2/Chromium masks password input values in the accessibility tree as bullet
/// characters (U+2022) instead of exposing plaintext, and may not expose a `protected`
/// property. Treat an AX value consisting solely of mask bullets as sensitive so such
/// fields never surface a value regardless of their accessible name.
fn is_ax_masked_value(value: &str) -> bool {
    !value.is_empty() && value.chars().all(|ch| ch == '\u{2022}')
}

fn ax_candidate(node: &Value) -> Option<AxCandidate> {
    if node
        .get("ignored")
        .and_then(Value::as_bool)
        .unwrap_or(false)
    {
        return None;
    }
    let raw_role = ax_string(node.get("role"));
    let role = clean_snapshot_field(&raw_role, MAX_ELEMENT_ROLE_CHARS).to_ascii_lowercase();
    if SNAPSHOT_SKIP_ROLES.contains(&role.as_str()) {
        return None;
    }
    let name = clean_snapshot_field(&ax_string(node.get("name")), MAX_ELEMENT_NAME_CHARS);
    let raw_value = clean_snapshot_field(&ax_string(node.get("value")), MAX_ELEMENT_VALUE_CHARS);
    let sensitive = is_sensitive_snapshot_field(&role, &name)
        || ax_node_is_sensitive(node)
        || is_ax_masked_value(&raw_value);
    let value = if raw_value.is_empty() || sensitive {
        None
    } else {
        Some(raw_value)
    };
    let keep = !name.is_empty() || value.is_some() || SNAPSHOT_KEEP_ROLES.contains(&role.as_str());
    if !keep {
        return None;
    }
    let enabled = ax_enabled(node);
    let backend_id = node.get("backendDOMNodeId").and_then(Value::as_u64);
    Some(AxCandidate {
        role,
        name,
        value,
        enabled,
        backend_id,
    })
}

fn parse_box_model(raw: &Value) -> Option<BrowserRect> {
    let model = raw
        .get("model")
        .or_else(|| raw.get("result").and_then(|result| result.get("model")))?;
    let quad = model
        .get("border")
        .or_else(|| model.get("content"))
        .or_else(|| model.get("padding"))?;
    let values = quad.as_array()?;
    if values.len() != 8 {
        return None;
    }
    let mut coords = [0.0f64; 8];
    for (index, value) in values.iter().enumerate() {
        let number = value.as_f64()?;
        if !number.is_finite() {
            return None;
        }
        coords[index] = number;
    }
    let min_x = coords[0].min(coords[2]).min(coords[4]).min(coords[6]);
    let max_x = coords[0].max(coords[2]).max(coords[4]).max(coords[6]);
    let min_y = coords[1].min(coords[3]).min(coords[5]).min(coords[7]);
    let max_y = coords[1].max(coords[3]).max(coords[5]).max(coords[7]);
    let width = max_x - min_x;
    let height = max_y - min_y;
    if width <= 0.0 || height <= 0.0 {
        return None;
    }
    Some(BrowserRect {
        x: min_x,
        y: min_y,
        width,
        height,
    })
}

fn eval_string_result(raw: &Value) -> Option<String> {
    if cdp_error_present(raw) {
        return None;
    }
    let root = match raw.get("result") {
        Some(Value::Object(object))
            if object.contains_key("result") || object.contains_key("exceptionDetails") =>
        {
            &raw["result"]
        }
        _ => raw,
    };
    let remote = root.get("result")?;
    if remote.get("type").and_then(Value::as_str) != Some("string") {
        return None;
    }
    remote
        .get("value")
        .and_then(Value::as_str)
        .map(str::to_owned)
}

fn layout_content_size(raw: &Value) -> Option<(f64, f64)> {
    let root = raw
        .get("cssContentSize")
        .or_else(|| raw.get("contentSize"))
        .or_else(|| {
            raw.get("result")
                .and_then(|result| result.get("cssContentSize"))
        })
        .or_else(|| {
            raw.get("result")
                .and_then(|result| result.get("contentSize"))
        })?;
    let width = root.get("width").and_then(Value::as_f64)?;
    let height = root.get("height").and_then(Value::as_f64)?;
    (width.is_finite() && height.is_finite() && width > 0.0 && height > 0.0)
        .then_some((width, height))
}

/// Full-page capture geometry. `scale` is passed to CDP so the PNG is downsampled at capture time;
/// no lossy re-encode is performed in the host process.
struct FullPageCapture {
    content_width: f64,
    content_height: f64,
    scale: f64,
    adjusted: bool,
}

impl FullPageCapture {
    fn capture_clip(&self) -> witcode_browser_webview2::CaptureClip {
        let mut clip = witcode_browser_webview2::CaptureClip::new(
            0.0,
            0.0,
            self.content_width,
            self.content_height,
        );
        clip.scale = self.scale;
        clip.capture_beyond_viewport = true;
        clip
    }

    fn reduce_scale(&mut self, captured: &Value) {
        let data = captured
            .get("dataBase64")
            .and_then(Value::as_str)
            .unwrap_or("");
        let bytes_over = captured
            .get("size")
            .and_then(Value::as_u64)
            .unwrap_or(0)
            .saturating_mul(2)
            > MAX_SCREENSHOT_BYTES;
        let chars_over = data.len() > MAX_SCREENSHOT_MODEL_BASE64_CHARS;
        let pixel_over = png_dimensions_from_base64(data).is_some_and(|(width, height)| {
            width > MAX_SCREENSHOT_WIDTH_PX || height > MAX_SCREENSHOT_HEIGHT_PX
        });
        let reduction = if pixel_over {
            let (width, height) =
                png_dimensions_from_base64(data).unwrap_or((MAX_SCREENSHOT_WIDTH_PX, 1));
            (f64::from(MAX_SCREENSHOT_WIDTH_PX) / f64::from(width))
                .min(f64::from(MAX_SCREENSHOT_HEIGHT_PX) / f64::from(height))
                .min(0.8)
        } else if bytes_over || chars_over {
            0.7
        } else {
            0.8
        };
        self.scale = (self.scale * reduction).max(0.05);
        self.adjusted = true;
    }
}

fn png_dimensions_from_base64(data: &str) -> Option<(u32, u32)> {
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(data.as_bytes())
        .ok()?;
    png_dimensions(&bytes)
}

fn initial_capture_scale(width: f64, height: f64) -> f64 {
    (f64::from(MAX_SCREENSHOT_WIDTH_PX) / width)
        .min(f64::from(MAX_SCREENSHOT_HEIGHT_PX) / height)
        .min(1.0)
}

fn captured_screenshot_fits(captured: &Value) -> bool {
    if captured.get("success").and_then(Value::as_bool) != Some(true) {
        return true; // let build_screenshot_result map the real capture error
    }
    let data = captured
        .get("dataBase64")
        .and_then(Value::as_str)
        .unwrap_or("");
    if data.len() > MAX_SCREENSHOT_MODEL_BASE64_CHARS {
        return false;
    }
    let size = captured.get("size").and_then(Value::as_u64).unwrap_or(0);
    if size > MAX_SCREENSHOT_BYTES {
        return false;
    }
    match png_dimensions_from_base64(data) {
        Some((width, height)) => {
            width <= MAX_SCREENSHOT_WIDTH_PX && height <= MAX_SCREENSHOT_HEIGHT_PX
        }
        None => true,
    }
}

fn resolve_full_page_clip(
    session: &SharedSession,
    key: &str,
    cancel: &CancelToken,
    timeouts: &AgentPortTimeouts,
) -> Result<(f64, f64), BrowserToolError> {
    let raw = agent_cdp_call(
        session,
        key,
        "Page.getLayoutMetrics",
        &json!({}),
        timeouts.cdp,
        cancel,
        SCREENSHOT_FAILED,
    )?;
    layout_content_size(&raw).ok_or_else(|| {
        BrowserToolError::new(
            SCREENSHOT_FAILED,
            "The browser could not report the full-page content size.",
        )
        .recoverable(true)
    })
}

fn resolve_screenshot_clip(
    session: &SharedSession,
    key: &str,
    clip: BrowserScreenshotClip,
    cancel: &CancelToken,
    timeouts: &AgentPortTimeouts,
) -> Result<ClipArgs, BrowserToolError> {
    let values = [clip.x, clip.y, clip.width, clip.height];
    if values.iter().any(|value| !value.is_finite())
        || clip.x < 0.0
        || clip.y < 0.0
        || clip.width <= 0.0
        || clip.height <= 0.0
        || clip.width > MAX_CLIP_DIMENSION
        || clip.height > MAX_CLIP_DIMENSION
    {
        return Err(clip_out_of_view());
    }
    let raw = agent_cdp_call(
        session,
        key,
        "Page.getLayoutMetrics",
        &json!({}),
        timeouts.cdp,
        cancel,
        SCREENSHOT_FAILED,
    )?;
    let (viewport_width, viewport_height) = layout_viewport_size(&raw).ok_or_else(|| {
        BrowserToolError::new(
            SCREENSHOT_FAILED,
            "The browser could not report the viewport size.",
        )
        .recoverable(true)
    })?;
    Ok(ClipArgs {
        x: clip.x,
        y: clip.y,
        width: clip.width,
        height: clip.height,
        viewport_width,
        viewport_height,
    })
}

fn layout_viewport_size(raw: &Value) -> Option<(f64, f64)> {
    let has_metrics = |value: &Value| {
        [
            "cssVisualViewport",
            "cssLayoutViewport",
            "visualViewport",
            "layoutViewport",
            "contentSize",
        ]
        .iter()
        .any(|field| value.get(*field).is_some())
    };
    let root = if has_metrics(raw) {
        raw
    } else if let Some(inner) = raw.get("result") {
        if has_metrics(inner) {
            inner
        } else {
            raw
        }
    } else {
        raw
    };
    for field in [
        "cssVisualViewport",
        "cssLayoutViewport",
        "visualViewport",
        "layoutViewport",
    ] {
        let Some(viewport) = root.get(field) else {
            continue;
        };
        let width = viewport.get("clientWidth").and_then(Value::as_f64);
        let height = viewport.get("clientHeight").and_then(Value::as_f64);
        if let (Some(width), Some(height)) = (width, height) {
            if width.is_finite() && height.is_finite() && width > 0.0 && height > 0.0 {
                return Some((width, height));
            }
        }
    }
    None
}

fn is_plausible_base64(data: &str) -> bool {
    if data.is_empty() || data.len() % 4 == 1 {
        return false;
    }
    let eq_start = data.find('=').unwrap_or(data.len());
    let padding = data.len() - eq_start;
    if padding > 2 || !data[eq_start..].bytes().all(|byte| byte == b'=') {
        return false;
    }
    data[..eq_start]
        .bytes()
        .all(|byte| byte.is_ascii_alphanumeric() || byte == b'+' || byte == b'/')
}

fn png_dimensions(bytes: &[u8]) -> Option<(u32, u32)> {
    const SIGNATURE: [u8; 8] = [0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a];
    if bytes.len() < 33 {
        return None;
    }
    if bytes.get(0..8) != Some(&SIGNATURE[..]) {
        return None;
    }
    if bytes.get(12..16) != Some(&b"IHDR"[..]) {
        return None;
    }
    let width = u32::from_be_bytes([bytes[16], bytes[17], bytes[18], bytes[19]]);
    let height = u32::from_be_bytes([bytes[20], bytes[21], bytes[22], bytes[23]]);
    if width == 0 || height == 0 {
        return None;
    }
    Some((width, height))
}

fn screenshot_too_large_chars(len: usize) -> BrowserToolError {
    BrowserToolError::new(
        BrowserToolError::SCREENSHOT_TOO_LARGE,
        format!(
            "screenshot image data is {len} base64 characters; the maximum attached to the model is {MAX_SCREENSHOT_MODEL_BASE64_CHARS} characters"
        ),
    )
    .recoverable(true)
}

fn build_screenshot_result(
    tab_id: &str,
    captured: &Value,
) -> Result<BrowserScreenshotResult, BrowserToolError> {
    if captured.get("success").and_then(Value::as_bool) != Some(true) {
        let code = captured
            .get("error")
            .and_then(Value::as_str)
            .unwrap_or("capture_failed");
        return Err(match code {
            "clip_out_of_view" => clip_out_of_view(),
            "capture_timeout" => BrowserToolError::new(
                BrowserToolError::ACTION_TIMEOUT,
                "The browser did not finish capturing the page in time.",
            )
            .recoverable(true)
            .retryable(true),
            "guest_not_found" | "guest_not_owned" => guest_not_attached(),
            "capture_in_progress" => BrowserToolError::new(
                SCREENSHOT_FAILED,
                "Another screenshot is already in progress.",
            )
            .recoverable(true)
            .retryable(true),
            _ => {
                BrowserToolError::new(SCREENSHOT_FAILED, "The browser could not capture the page.")
                    .recoverable(true)
            }
        });
    }
    let mime_type = captured
        .get("mimeType")
        .and_then(Value::as_str)
        .unwrap_or("");
    if !mime_type.eq_ignore_ascii_case("image/png") {
        return Err(BrowserToolError::new(
            SCREENSHOT_FAILED,
            "The browser returned an unsupported screenshot format.",
        )
        .recoverable(true));
    }
    let Some(data) = captured.get("dataBase64").and_then(Value::as_str) else {
        return Err(BrowserToolError::new(
            SCREENSHOT_FAILED,
            "The browser returned no screenshot data.",
        )
        .recoverable(true));
    };
    if data.len() > MAX_SCREENSHOT_MODEL_BASE64_CHARS {
        return Err(screenshot_too_large_chars(data.len()));
    }
    if !is_plausible_base64(data) {
        return Err(BrowserToolError::new(
            SCREENSHOT_FAILED,
            "The browser returned invalid screenshot data.",
        )
        .recoverable(true));
    }
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(data)
        .map_err(|_| {
            BrowserToolError::new(
                SCREENSHOT_FAILED,
                "The browser returned invalid screenshot data.",
            )
            .recoverable(true)
        })?;
    let declared_size = captured.get("size").and_then(Value::as_u64).unwrap_or(0);
    let actual_size = bytes.len() as u64;
    let size = declared_size.max(actual_size);
    if actual_size == 0 || size > MAX_SCREENSHOT_BYTES {
        return Err(BrowserToolError::new(
            BrowserToolError::SCREENSHOT_TOO_LARGE,
            format!(
                "screenshot is {size} bytes; the maximum allowed PNG size is {MAX_SCREENSHOT_BYTES} bytes"
            ),
        )
        .recoverable(true));
    }
    let Some((width, height)) = png_dimensions(&bytes) else {
        return Err(BrowserToolError::new(
            SCREENSHOT_FAILED,
            "The browser returned an invalid PNG image.",
        )
        .recoverable(true));
    };
    if width > MAX_SCREENSHOT_WIDTH_PX || height > MAX_SCREENSHOT_HEIGHT_PX {
        return Err(BrowserToolError::new(
            BrowserToolError::SCREENSHOT_TOO_LARGE,
            format!(
                "screenshot is {width}x{height} CSS pixels; the maximum is {MAX_SCREENSHOT_WIDTH_PX}x{MAX_SCREENSHOT_HEIGHT_PX}"
            ),
        )
        .recoverable(true));
    }
    Ok(BrowserScreenshotResult {
        tab_id: tab_id.to_owned(),
        mime_type: "image/png".to_owned(),
        width,
        height,
        size,
        data_base64: Some(data.to_owned()),
        image_ref: None,
        truncated: None,
    })
}
#[cfg(test)]
mod tests {
    use super::*;

    fn tiny_png() -> Vec<u8> {
        let mut bytes = vec![0u8; 40];
        bytes[..8].copy_from_slice(&[0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a]);
        bytes[12..16].copy_from_slice(b"IHDR");
        bytes[16..20].copy_from_slice(&10u32.to_be_bytes());
        bytes[20..24].copy_from_slice(&10u32.to_be_bytes());
        bytes
    }

    #[test]
    fn clean_snapshot_field_strips_unsafe_unicode_and_collapses_whitespace() {
        let raw = "Pa\u{202E}y\u{200D}Pal\u{FEFF}\u{061C}\u{2066}\u{2069}\u{200B}\t\u{00A0}  x\n";
        assert_eq!(clean_snapshot_field(raw, 64), "PayPal x");
        assert_eq!(clean_snapshot_field("a\u{2028}b\u{2029}c", 64), "a b c");
        assert_eq!(clean_snapshot_field("keep\u{202E}", 64), "keep");
        assert_eq!(strip_unsafe_model_chars("T\u{202E}itle\u{200F}"), "Title");
        let long = "\u{200B}".repeat(10) + &"a".repeat(300);
        assert_eq!(
            clean_snapshot_field(&long, MAX_ELEMENT_NAME_CHARS)
                .chars()
                .count(),
            MAX_ELEMENT_NAME_CHARS
        );
    }

    #[test]
    fn clean_snapshot_field_keeps_plain_text_and_single_spaces() {
        assert_eq!(clean_snapshot_field("  Hello   world  ", 64), "Hello world");
        assert_eq!(clean_snapshot_field("line1\nline2", 64), "line1 line2");
        assert_eq!(clean_snapshot_field("abcdef", 3), "abc");
    }

    #[test]
    fn ax_candidate_uses_protected_property_and_keyword_heuristics() {
        let plain = json!({
            "role": {"value": "textbox"},
            "name": {"value": "Name"},
            "value": {"value": "Alice"}
        });
        let candidate = ax_candidate(&plain).expect("plain candidate");
        assert_eq!(candidate.value.as_deref(), Some("Alice"));

        let protected = json!({
            "role": {"value": "textbox"},
            "name": {"value": "PIN"},
            "value": {"value": "pin-secret-123"},
            "properties": [{"name": "protected", "value": {"type": "boolean", "value": true}}]
        });
        let candidate = ax_candidate(&protected).expect("protected candidate");
        assert_eq!(candidate.name, "PIN");
        assert!(
            candidate.value.is_none(),
            "protected AX field value must be masked"
        );

        let password_prop = json!({
            "role": {"value": "textbox"},
            "name": {"value": "Code"},
            "value": {"value": "1234"},
            "properties": [{"name": "password", "value": {"type": "boolean", "value": true}}]
        });
        assert!(ax_candidate(&password_prop)
            .expect("candidate")
            .value
            .is_none());

        let unprotected_pin = json!({
            "role": {"value": "textbox"},
            "name": {"value": "PIN"},
            "value": {"value": "1234"},
            "properties": [{"name": "protected", "value": {"type": "boolean", "value": false}}]
        });
        assert_eq!(
            ax_candidate(&unprotected_pin)
                .expect("candidate")
                .value
                .as_deref(),
            Some("1234")
        );

        // WebView2 reports password fields as textboxes whose AX value is a run of U+2022
        // bullets (no protected/password property); the bullet heuristic must mask them.
        let masked_pin = json!({
            "role": {"value": "textbox"},
            "name": {"value": "PIN"},
            "value": {"value": "\u{2022}\u{2022}\u{2022}\u{2022}\u{2022}\u{2022}"}
        });
        let candidate = ax_candidate(&masked_pin).expect("masked candidate");
        assert_eq!(candidate.name, "PIN");
        assert!(
            candidate.value.is_none(),
            "bullet-masked AX password value must be masked"
        );

        let mixed_bullets = json!({
            "role": {"value": "textbox"},
            "name": {"value": "Note"},
            "value": {"value": "\u{2022} plain"}
        });
        assert_eq!(
            ax_candidate(&mixed_bullets)
                .expect("candidate")
                .value
                .as_deref(),
            Some("\u{2022} plain")
        );

        assert!(is_sensitive_snapshot_field("textbox", "Password field"));
        assert!(is_sensitive_snapshot_field("textbox", "请输入密码"));
        assert!(!is_sensitive_snapshot_field("textbox", "PIN"));
        assert!(is_sensitive_snapshot_field("password", ""));
    }

    #[test]
    fn build_screenshot_result_enforces_limits_and_maps_capture_errors() {
        let png = tiny_png();
        let encoded = base64::engine::general_purpose::STANDARD.encode(&png);
        let ok = json!({
            "success": true,
            "mimeType": "image/png",
            "dataBase64": encoded,
            "size": png.len()
        });
        let result = build_screenshot_result("tab-1", &ok).expect("valid screenshot");
        assert_eq!((result.width, result.height), (10, 10));
        assert_eq!(result.size, png.len() as u64);

        let oversized = "A".repeat(MAX_SCREENSHOT_MODEL_BASE64_CHARS + 1);
        let error = build_screenshot_result(
            "tab-1",
            &json!({
                "success": true,
                "mimeType": "image/png",
                "dataBase64": oversized,
                "size": 0
            }),
        )
        .unwrap_err();
        assert_eq!(error.code, BrowserToolError::SCREENSHOT_TOO_LARGE);
        assert!(error.message.contains("base64"));
        assert_eq!(error.recoverable, Some(true));

        let error = build_screenshot_result(
            "tab-1",
            &json!({
                "success": true,
                "mimeType": "image/png",
                "dataBase64": encoded,
                "size": MAX_SCREENSHOT_BYTES + 1
            }),
        )
        .unwrap_err();
        assert_eq!(error.code, BrowserToolError::SCREENSHOT_TOO_LARGE);
        assert!(error.message.contains("bytes"));
        assert!(error
            .message
            .contains(&(MAX_SCREENSHOT_BYTES + 1).to_string()));

        let error = build_screenshot_result(
            "tab-1",
            &json!({"success": false, "error": "capture_in_progress"}),
        )
        .unwrap_err();
        assert_eq!(error.code, SCREENSHOT_FAILED);
        assert_eq!(error.retryable, Some(true));

        let error = build_screenshot_result(
            "tab-1",
            &json!({"success": false, "error": "capture_timeout"}),
        )
        .unwrap_err();
        assert_eq!(error.code, BrowserToolError::ACTION_TIMEOUT);
        assert_eq!(error.retryable, Some(true));

        let error = build_screenshot_result(
            "tab-1",
            &json!({"success": false, "error": "capture_failed"}),
        )
        .unwrap_err();
        assert_eq!(error.code, SCREENSHOT_FAILED);
        assert!(error.message.contains("could not capture"));
        assert!(!error.message.contains("capture_failed"));
    }
}
