//! WebView2 / Tauri engine adapter for WitCode's embedded browser.
//!
//! The crate is split into two layers:
//!
//! - Pure, platform-independent logic ([`engine`], [`session`], [`context`], [`events`],
//!   [`png`], [`requests`]) that is unit-tested with a mock [`engine::Engine`].
//! - The Windows/Tauri implementation ([`windows`]) that creates real WebView2 child webviews
//!   through `Window::add_child` and talks to `ICoreWebView2Controller` / `ICoreWebView2` through
//!   `webview2-com`, plus a stub on non-Windows targets that fails explicitly.

pub mod context;
pub mod engine;
pub mod events;
pub mod png;
pub mod requests;
pub mod session;
pub mod surface_coordinator;

#[cfg(windows)]
pub mod windows;

pub use context::{
    clear_context_data, context_data_directory, data_root_for_context_directory,
    managed_context_roots, ContextKind,
};
pub use engine::{
    Bounds, CaptureClip, DataClearKind, DownloadResolve, Engine, EngineCallError, EngineEvent,
    EngineViewState, GuestSpec, ProfilePermissionRecord, ProfilePermissionState,
};
pub use events::{
    contract_permission_for_kind, download_interrupt_reason_name, ContractPermission,
};
pub use png::{parse_png_dimensions, validate_png, PngDimensions};
pub use session::{CaptureError, EngineSession, SessionConfig};
pub use surface_coordinator::{
    CoordinatorAction, PrepareOutcome, ReadyOutcome, ReleaseOutcome, SurfaceCoordinator,
    SurfaceReady, SurfaceReleasePayload, SurfaceRequest, SurfaceScaleMode, SurfaceScope,
    ViewportMode, DEFAULT_PREPARE_TIMEOUT_MS, MAX_QUEUED_REQUESTS, MAX_SURFACE_SCALE,
    MIN_SURFACE_SCALE,
};

#[cfg(windows)]
pub use windows::TauriEngine;

#[cfg(not(windows))]
pub use non_windows::TauriEngine;

#[cfg(not(windows))]
mod non_windows {
    use std::path::PathBuf;
    use std::time::Duration;

    use tauri::AppHandle;

    use crate::engine::{
        Bounds, CaptureClip, DataClearKind, DownloadResolve, Engine, EngineCallError, EngineEvent,
        GuestSpec,
    };

    /// Non-Windows placeholder engine: every operation fails explicitly instead of pretending a
    /// child webview exists.
    pub struct TauriEngine {
        _app: AppHandle,
    }

    impl TauriEngine {
        pub fn new(app: AppHandle) -> Self {
            Self { _app: app }
        }

        /// API parity with the Windows engine (no-op: no WebView2 data exists off Windows).
        pub fn with_data_root(self, _root: PathBuf) -> Self {
            self
        }

        /// API parity with the Windows engine (no-op: no WebView2 data exists off Windows).
        pub fn set_data_root(&self, _root: PathBuf) {}

        /// API parity with the Windows engine (no-op off Windows; WebView2 is Windows-only).
        pub fn with_allow_insecure_certificates(self, _allow: bool) -> Self {
            self
        }

        fn unsupported<T>(&self, what: &str) -> Result<T, String> {
            Err(format!(
                "WebView2 engine is only available on Windows: {what}"
            ))
        }
    }

    impl Engine for TauriEngine {
        fn create_guest(&self, _spec: GuestSpec) -> Result<(), String> {
            self.unsupported("create_guest")
        }
        fn destroy_guest(&self, _key: &str) -> Result<bool, String> {
            self.unsupported("destroy_guest")
        }
        fn navigate(&self, _key: &str, _url: &str) -> Result<(), String> {
            self.unsupported("navigate")
        }
        fn set_bounds(&self, _key: &str, _bounds: Bounds) -> Result<(), String> {
            self.unsupported("set_bounds")
        }
        fn set_visible(&self, _key: &str, _visible: bool) -> Result<(), String> {
            self.unsupported("set_visible")
        }
        fn set_zoom(&self, _key: &str, _zoom: f64) -> Result<(), String> {
            self.unsupported("set_zoom")
        }
        fn focus(&self, _key: &str) -> Result<(), String> {
            self.unsupported("focus")
        }
        fn cdp_call(
            &self,
            _key: &str,
            _method: &str,
            _params: &str,
            _timeout: Duration,
        ) -> Result<String, EngineCallError> {
            Err(EngineCallError::failed(
                "cdp_call",
                "WebView2 engine is only available on Windows",
            ))
        }
        fn capture_png(
            &self,
            _key: &str,
            _clip: Option<CaptureClip>,
            _timeout: Duration,
        ) -> Result<Vec<u8>, EngineCallError> {
            Err(EngineCallError::failed(
                "capture_png",
                "WebView2 engine is only available on Windows",
            ))
        }
        fn drain_events(&self) -> Vec<EngineEvent> {
            Vec::new()
        }
        fn has_guest(&self, _key: &str) -> bool {
            false
        }
        fn resolve_download(
            &self,
            _key: &str,
            _download_id: u64,
            _resolve: DownloadResolve,
        ) -> Result<(), String> {
            self.unsupported("resolve_download")
        }
        fn resolve_permission(
            &self,
            _key: &str,
            _request_id: u64,
            _allow: bool,
        ) -> Result<(), String> {
            self.unsupported("resolve_permission")
        }
        fn clear_browsing_data(&self, _kind: DataClearKind) -> Result<(), String> {
            self.unsupported("clear_browsing_data")
        }
    }
}
