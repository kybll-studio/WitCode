//! Engine abstraction shared by the Tauri/WebView2 adapter and pure-logic tests.
//!
//! All methods are synchronous and must be called from a worker thread (never the Tauri UI
//! thread): the Windows adapter dispatches COM/webview work to the UI thread and waits for the
//! result with a bounded timeout, which would deadlock if invoked from the UI thread itself.

use std::fmt;
use std::path::PathBuf;
use std::time::Duration;

use witcode_browser::url_policy::UrlPolicy;

/// Logical (CSS pixel) bounds relative to the parent window client area.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Bounds {
    pub x: f64,
    pub y: f64,
    pub width: f64,
    pub height: f64,
}

impl Bounds {
    pub const fn new(x: f64, y: f64, width: f64, height: f64) -> Self {
        Self {
            x,
            y,
            width,
            height,
        }
    }

    /// Clamps to a positive minimum size so a hidden placeholder never creates a zero-sized
    /// controller; callers hide the guest via [`Engine::set_visible`] instead.
    pub fn clamped(self) -> Self {
        Self {
            x: if self.x.is_finite() { self.x } else { 0.0 },
            y: if self.y.is_finite() { self.y } else { 0.0 },
            width: self.width.max(1.0),
            height: self.height.max(1.0),
        }
    }

    pub fn approx_eq(&self, other: &Bounds) -> bool {
        (self.x - other.x).abs() < 0.05
            && (self.y - other.y).abs() < 0.05
            && (self.width - other.width).abs() < 0.05
            && (self.height - other.height).abs() < 0.05
    }
}

/// CSS-pixel clip region for CDP `Page.captureScreenshot`.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct CaptureClip {
    pub x: f64,
    pub y: f64,
    pub width: f64,
    pub height: f64,
    /// CDP capture `scale`: 1 keeps CSS pixels, values below 1 downsample proportionally.
    pub scale: f64,
    /// Capture beyond the visible viewport (full page when clip covers the content size).
    pub capture_beyond_viewport: bool,
}

impl CaptureClip {
    /// Viewport clip with native CSS-pixel output and no full-page capture.
    pub fn new(x: f64, y: f64, width: f64, height: f64) -> Self {
        Self {
            x,
            y,
            width,
            height,
            scale: 1.0,
            capture_beyond_viewport: false,
        }
    }

    pub fn is_valid(&self) -> bool {
        self.x.is_finite()
            && self.y.is_finite()
            && self.width.is_finite()
            && self.height.is_finite()
            && self.scale.is_finite()
            && self.scale > 0.0
            && self.scale <= 1.0
            && self.x >= 0.0
            && self.y >= 0.0
            && self.width > 0.0
            && self.height > 0.0
    }
}

/// WebView2 profile/context partition kind.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ContextKind {
    /// Shared persistent profile (`persist:witcode-embedded-browser` and any non-private partition).
    Default,
    /// Isolated per-tab profile (`private:` partition).
    Private,
    /// Isolated per-tab profile for signed local previews (`witcode-html://`).
    Preview,
}

impl ContextKind {
    pub fn from_partition(partition: Option<&str>) -> Self {
        match partition {
            Some(value) if value.starts_with("private:") => Self::Private,
            _ => Self::Default,
        }
    }

    pub fn from_url(url: &str) -> Self {
        if url
            .trim()
            .to_ascii_lowercase()
            .starts_with("witcode-html://")
        {
            Self::Preview
        } else {
            Self::Default
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Default => "default",
            Self::Private => "private",
            Self::Preview => "preview",
        }
    }
}

/// Parameters for creating one native child webview.
#[derive(Clone)]
pub struct GuestSpec {
    /// Logical tab id; also the engine guest key.
    pub key: String,
    /// Window label that hosts the child webview (`Window::add_child`).
    pub window_label: String,
    /// WebView2 user data directory (from [`crate::context::context_data_directory`]).
    pub data_directory: PathBuf,
    /// Initial URL; the Windows adapter only admits `http:`, `https:` and `about:blank`.
    pub initial_url: String,
    /// Initial logical bounds.
    pub bounds: Bounds,
    /// Initial zoom factor (`1.0` = 100%).
    pub zoom: f64,
    /// Initial visibility.
    pub visible: bool,
    /// Fail-closed URL policy checked on every `NavigationStarting`.
    pub url_policy: UrlPolicy,
}

impl fmt::Debug for GuestSpec {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("GuestSpec")
            .field("key", &self.key)
            .field("window_label", &self.window_label)
            .field("data_directory", &self.data_directory)
            .field("initial_url", &self.initial_url)
            .field("bounds", &self.bounds)
            .field("zoom", &self.zoom)
            .field("visible", &self.visible)
            .finish_non_exhaustive()
    }
}

/// How a deferred `DownloadStarting` request (or an already-started download) is resolved.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DownloadResolve {
    /// Allow the download and write it to `path`: `SetResultFilePath(path)` + `SetHandled(true)` +
    /// deferral complete.
    AllowToPath(PathBuf),
    /// Cancel the download: `SetCancel(true)` + `SetHandled(true)` + deferral complete for a
    /// pending download; `DownloadOperation::Cancel()` for an active one.
    Cancel,
}

/// Data cleared by [`Engine::clear_browsing_data`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DataClearKind {
    /// Cache only (HTTP cache, cache storage and service-worker cache). Cookies and DOM storage
    /// are kept.
    Cache,
    /// All profile data (cookies, DOM storage, caches, history) plus managed context directories.
    All,
}

/// State applied to a WebView2 profile permission cache via
/// `ICoreWebView2Profile4::SetPermissionState`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ProfilePermissionState {
    Allow,
    Deny,
    Default,
}

/// One non-default profile permission setting reported by
/// `ICoreWebView2Profile4::GetNonDefaultPermissionSettings`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProfilePermissionRecord {
    /// Raw `COREWEBVIEW2_PERMISSION_KIND` value.
    pub kind: i32,
    pub origin: String,
    pub state: ProfilePermissionState,
}

/// Event mapping result (permission kind from `ICoreWebView2PermissionRequestedEventArgs`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum EngineEvent {
    NavigationStarted {
        key: String,
        url: String,
        is_redirect: bool,
        cancelled: bool,
    },
    NavigationCompleted {
        key: String,
        url: String,
        success: bool,
        http_status: Option<u16>,
        web_error_status: i32,
    },
    SourceChanged {
        key: String,
        url: String,
    },
    TitleChanged {
        key: String,
        title: String,
    },
    NewWindowRequested {
        key: String,
        url: String,
    },
    PermissionRequested {
        key: String,
        /// Engine-assigned id of the held deferral. `0` means no deferral is held: the request
        /// was already denied synchronously (unsupported kind, read failure, deferral limit).
        request_id: u64,
        kind: i32,
        permission: &'static str,
        uri: String,
        is_user_initiated: bool,
    },
    DownloadStarting {
        key: String,
        /// Engine-assigned id of the held deferral / pending download.
        download_id: u64,
        url: String,
        suggested_name: String,
        mime: String,
        total_bytes: Option<u64>,
    },
    DownloadProgress {
        key: String,
        download_id: u64,
        bytes_received: u64,
        total_bytes: Option<u64>,
        complete: bool,
        canceled: bool,
        interrupted: Option<String>,
    },
    ProcessFailed {
        key: String,
        kind: i32,
        kind_name: &'static str,
    },
    /// A WebView2 fail-closed interception failed (COM setter error or argument read failure).
    /// `fatal` marks failures where the platform layer must tear down the guest as remediation.
    InterceptionFailed {
        key: String,
        handler: &'static str,
        message: String,
        fatal: bool,
    },
    /// Internal wrapper emitted by the Windows engine: carries the guest instance token assigned
    /// before handlers were installed so stale callbacks from a destroyed/replaced guest can be
    /// discarded by the platform layer instead of acting on a healthy new guest.
    Tagged {
        key: String,
        generation: u64,
        event: Box<EngineEvent>,
    },
}

impl EngineEvent {
    pub fn key(&self) -> &str {
        match self {
            Self::NavigationStarted { key, .. }
            | Self::NavigationCompleted { key, .. }
            | Self::SourceChanged { key, .. }
            | Self::TitleChanged { key, .. }
            | Self::NewWindowRequested { key, .. }
            | Self::PermissionRequested { key, .. }
            | Self::DownloadStarting { key, .. }
            | Self::DownloadProgress { key, .. }
            | Self::ProcessFailed { key, .. }
            | Self::InterceptionFailed { key, .. }
            | Self::Tagged { key, .. } => key,
        }
    }

    /// Returns the inner event and its guest instance token when this event was tagged by the
    /// Windows engine. Untagged events (tests/mocks, engine-level notifications) return `None`.
    pub fn tagged_parts(&self) -> Option<(&str, u64, &EngineEvent)> {
        match self {
            Self::Tagged {
                key,
                generation,
                event,
            } => Some((key.as_str(), *generation, event)),
            _ => None,
        }
    }
}

/// Failure of a single engine call.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum EngineCallError {
    /// The target guest key does not exist.
    NotFound(String),
    /// The call did not complete within its timeout. Late completions are discarded.
    Timeout(String),
    /// Any other failure (COM error, invalid URL, closed webview, ...).
    Failed(String),
}

impl EngineCallError {
    pub fn not_found(what: impl Into<String>) -> Self {
        Self::NotFound(what.into())
    }

    pub fn timeout(what: impl Into<String>) -> Self {
        Self::Timeout(what.into())
    }

    pub fn failed(what: impl Into<String>, message: impl Into<String>) -> Self {
        Self::Failed(format!("{}: {}", what.into(), message.into()))
    }
}

impl fmt::Display for EngineCallError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotFound(message) => write!(f, "not found: {message}"),
            Self::Timeout(message) => write!(f, "timed out: {message}"),
            Self::Failed(message) => write!(f, "{message}"),
        }
    }
}

impl std::error::Error for EngineCallError {}

/// Authoritative live page state reported by the engine for one guest.
///
/// `url`/`title` are raw engine values (callers sanitize before exposing them); `loading` is
/// maintained from the engine's real navigation lifecycle because WebView2 has no `IsLoading`
/// property.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct EngineViewState {
    pub url: Option<String>,
    pub title: Option<String>,
    pub can_go_back: bool,
    pub can_go_forward: bool,
    pub loading: bool,
}

/// Raw engine adapter implemented by [`crate::windows::TauriEngine`] and the test mock.
pub trait Engine: Send + Sync {
    fn create_guest(&self, spec: GuestSpec) -> Result<(), String>;
    fn destroy_guest(&self, key: &str) -> Result<bool, String>;
    fn navigate(&self, key: &str, url: &str) -> Result<(), String>;
    fn set_bounds(&self, key: &str, bounds: Bounds) -> Result<(), String>;
    fn set_visible(&self, key: &str, visible: bool) -> Result<(), String>;
    fn set_zoom(&self, key: &str, zoom: f64) -> Result<(), String>;
    fn focus(&self, key: &str) -> Result<(), String>;
    fn cdp_call(
        &self,
        key: &str,
        method: &str,
        params: &str,
        timeout: Duration,
    ) -> Result<String, EngineCallError>;
    fn capture_png(
        &self,
        key: &str,
        clip: Option<CaptureClip>,
        timeout: Duration,
    ) -> Result<Vec<u8>, EngineCallError>;
    fn drain_events(&self) -> Vec<EngineEvent>;
    fn has_guest(&self, key: &str) -> bool;

    /// Navigates the guest's WebView2 history one entry back. Engines that cannot perform the
    /// operation fail explicitly instead of reporting a silent success.
    fn go_back(&self, _key: &str) -> Result<(), String> {
        Err("go_back is not supported by this engine".to_owned())
    }

    /// Navigates the guest's WebView2 history one entry forward.
    fn go_forward(&self, _key: &str) -> Result<(), String> {
        Err("go_forward is not supported by this engine".to_owned())
    }

    /// Reloads the guest's current document.
    fn reload(&self, _key: &str) -> Result<(), String> {
        Err("reload is not supported by this engine".to_owned())
    }

    /// Stops the guest's in-flight navigation.
    fn stop(&self, _key: &str) -> Result<(), String> {
        Err("stop is not supported by this engine".to_owned())
    }

    /// Reads the guest's authoritative URL, title, history availability and loading state.
    fn view_state(&self, _key: &str) -> Result<EngineViewState, String> {
        Err("view_state is not supported by this engine".to_owned())
    }

    /// Resolves a deferred `DownloadStarting` request. Unknown `download_id` values are an
    /// idempotent `Ok(())`. `Cancel` also cancels an already-started download tracked under
    /// `download_id`.
    ///
    /// The default implementation fails explicitly so engines that do not support downloads can
    /// never report a silent success.
    fn resolve_download(
        &self,
        _key: &str,
        _download_id: u64,
        _resolve: DownloadResolve,
    ) -> Result<(), String> {
        Err("resolve_download is not supported by this engine".to_owned())
    }

    /// Resolves a deferred `PermissionRequested` request: `allow = true` maps to
    /// `COREWEBVIEW2_PERMISSION_STATE_ALLOW`, `false` to `DENY`; `SetHandled(true)` and the
    /// deferral completion follow. Unknown `request_id` values are an idempotent `Ok(())`.
    fn resolve_permission(&self, _key: &str, _request_id: u64, _allow: bool) -> Result<(), String> {
        Err("resolve_permission is not supported by this engine".to_owned())
    }

    /// Clears browsing data for every managed WebView2 user data directory and active guest
    /// profile. Unsupported engines fail explicitly.
    fn clear_browsing_data(&self, _kind: DataClearKind) -> Result<(), String> {
        Err("clear_browsing_data is not supported by this engine".to_owned())
    }

    /// Current guest instance token used to tag callbacks, or `None` when no guest is live (or
    /// the engine does not tag events). Must match the `generation` on `EngineEvent::Tagged`.
    fn guest_generation(&self, _key: &str) -> Option<u64> {
        None
    }

    /// Applies a site-permission decision to the engine's WebView2 profile permission cache.
    /// `permission` is the contract name (`media`, `geolocation`, `notifications`,
    /// `clipboard-read`). Old runtimes without `ICoreWebView2Profile4` must fail explicitly
    /// instead of silently reporting success.
    fn set_profile_permission_state(
        &self,
        _origin: &str,
        _permission: &str,
        _state: ProfilePermissionState,
    ) -> Result<(), String> {
        Err("set_profile_permission_state is not supported by this engine".to_owned())
    }

    /// Lists non-default WebView2 profile permission settings for verification/diagnostics.
    /// Unsupported engines fail explicitly.
    fn profile_permission_settings(&self) -> Result<Vec<ProfilePermissionRecord>, String> {
        Err("profile_permission_settings is not supported by this engine".to_owned())
    }

    /// Navigates a guest to a verified signed local preview's `file://` source URL. Only this
    /// exact canonical file is allowed as a main-frame document until `expires_at` (Unix
    /// seconds); raw `file:` navigation and subresources stay blocked by the URL policy.
    fn navigate_preview(
        &self,
        _key: &str,
        _file_url: &str,
        _source_path: &std::path::Path,
        _expires_at: u64,
    ) -> Result<(), String> {
        Err("navigate_preview is not supported by this engine".to_owned())
    }
}

impl<E: Engine + ?Sized> Engine for std::sync::Arc<E> {
    fn create_guest(&self, spec: GuestSpec) -> Result<(), String> {
        (**self).create_guest(spec)
    }
    fn destroy_guest(&self, key: &str) -> Result<bool, String> {
        (**self).destroy_guest(key)
    }
    fn navigate(&self, key: &str, url: &str) -> Result<(), String> {
        (**self).navigate(key, url)
    }
    fn set_bounds(&self, key: &str, bounds: Bounds) -> Result<(), String> {
        (**self).set_bounds(key, bounds)
    }
    fn set_visible(&self, key: &str, visible: bool) -> Result<(), String> {
        (**self).set_visible(key, visible)
    }
    fn set_zoom(&self, key: &str, zoom: f64) -> Result<(), String> {
        (**self).set_zoom(key, zoom)
    }
    fn focus(&self, key: &str) -> Result<(), String> {
        (**self).focus(key)
    }
    fn cdp_call(
        &self,
        key: &str,
        method: &str,
        params: &str,
        timeout: Duration,
    ) -> Result<String, EngineCallError> {
        (**self).cdp_call(key, method, params, timeout)
    }
    fn capture_png(
        &self,
        key: &str,
        clip: Option<CaptureClip>,
        timeout: Duration,
    ) -> Result<Vec<u8>, EngineCallError> {
        (**self).capture_png(key, clip, timeout)
    }
    fn drain_events(&self) -> Vec<EngineEvent> {
        (**self).drain_events()
    }
    fn has_guest(&self, key: &str) -> bool {
        (**self).has_guest(key)
    }
    fn go_back(&self, key: &str) -> Result<(), String> {
        (**self).go_back(key)
    }
    fn go_forward(&self, key: &str) -> Result<(), String> {
        (**self).go_forward(key)
    }
    fn reload(&self, key: &str) -> Result<(), String> {
        (**self).reload(key)
    }
    fn stop(&self, key: &str) -> Result<(), String> {
        (**self).stop(key)
    }
    fn view_state(&self, key: &str) -> Result<EngineViewState, String> {
        (**self).view_state(key)
    }
    fn resolve_download(
        &self,
        key: &str,
        download_id: u64,
        resolve: DownloadResolve,
    ) -> Result<(), String> {
        (**self).resolve_download(key, download_id, resolve)
    }
    fn resolve_permission(&self, key: &str, request_id: u64, allow: bool) -> Result<(), String> {
        (**self).resolve_permission(key, request_id, allow)
    }
    fn clear_browsing_data(&self, kind: DataClearKind) -> Result<(), String> {
        (**self).clear_browsing_data(kind)
    }
    fn guest_generation(&self, key: &str) -> Option<u64> {
        (**self).guest_generation(key)
    }
    fn set_profile_permission_state(
        &self,
        origin: &str,
        permission: &str,
        state: ProfilePermissionState,
    ) -> Result<(), String> {
        (**self).set_profile_permission_state(origin, permission, state)
    }
    fn profile_permission_settings(&self) -> Result<Vec<ProfilePermissionRecord>, String> {
        (**self).profile_permission_settings()
    }
    fn navigate_preview(
        &self,
        key: &str,
        file_url: &str,
        source_path: &std::path::Path,
        expires_at: u64,
    ) -> Result<(), String> {
        (**self).navigate_preview(key, file_url, source_path, expires_at)
    }
}
