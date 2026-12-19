use std::collections::{HashMap, VecDeque};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc, Condvar, Mutex};
use std::time::Duration;

use serde_json::{json, Value};
use witcode_browser::downloads::{DownloadFailure, DownloadState};
use witcode_browser::host::AttachGuestParams;
use witcode_browser::permissions::{PermissionKey, PermissionState, PermissionStore};
use witcode_browser::persistence::{MemoryTabStore, PersistedTab, SharedTabStore};
use witcode_browser::preview_grant::{PreviewGrantError, PreviewGrantSigner};
use witcode_browser::tabs::{OwnerScope, RestoredTabShell, TabId, TabOrigin, ViewportSize};
use witcode_browser_webview2::{
    Bounds, CaptureClip, DataClearKind, DownloadResolve, Engine, EngineCallError, EngineEvent,
    EngineViewState, GuestSpec, ProfilePermissionRecord, ProfilePermissionState,
};

use witcode_host::{
    BrowserNavigationStatus, BrowserRect, BrowserScreenshotClip, BrowserTabsAction,
    BrowserToolAction, BrowserToolError, BrowserToolRequest, BrowserToolResponse, BrowserToolRoute,
    ToolContext,
};

use super::*;

fn crc32(bytes: &[u8]) -> u32 {
    let mut crc = 0xffff_ffffu32;
    for &byte in bytes {
        crc ^= u32::from(byte);
        for _ in 0..8 {
            let mask = (crc & 1).wrapping_neg();
            crc = (crc >> 1) ^ (0xedb8_8320 & mask);
        }
    }
    !crc
}

fn png_chunk(kind: &[u8; 4], data: &[u8]) -> Vec<u8> {
    let mut bytes = Vec::with_capacity(12 + data.len());
    bytes.extend_from_slice(&(data.len() as u32).to_be_bytes());
    bytes.extend_from_slice(kind);
    bytes.extend_from_slice(data);
    let mut crc_input = Vec::with_capacity(4 + data.len());
    crc_input.extend_from_slice(kind);
    crc_input.extend_from_slice(data);
    bytes.extend_from_slice(&crc32(&crc_input).to_be_bytes());
    bytes
}

fn test_png() -> Vec<u8> {
    test_png_with_size(640, 400)
}

fn test_png_with_size(width: u32, height: u32) -> Vec<u8> {
    let mut bytes = vec![0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a];
    let mut ihdr = Vec::new();
    ihdr.extend_from_slice(&width.to_be_bytes());
    ihdr.extend_from_slice(&height.to_be_bytes());
    ihdr.extend_from_slice(&[8, 6, 0, 0, 0]);
    bytes.extend_from_slice(&png_chunk(b"IHDR", &ihdr));
    bytes.extend_from_slice(&png_chunk(
        b"IDAT",
        &[0x78, 0x9c, 0x03, 0x00, 0x00, 0x00, 0x00, 0x01],
    ));
    bytes.extend_from_slice(&png_chunk(b"IEND", &[]));
    bytes
}

#[derive(Default)]
struct Gate {
    block_capture: bool,
    entered: usize,
    released: bool,
    block_create: bool,
    create_entered: usize,
    create_released: bool,
}

struct MockEngine {
    calls: Mutex<Vec<String>>,
    specs: Mutex<HashMap<String, GuestSpec>>,
    events: Mutex<VecDeque<EngineEvent>>,
    capture_result: Mutex<Option<Result<Vec<u8>, EngineCallError>>>,
    gate: Mutex<Gate>,
    gate_cv: Condvar,
    fail_destroy: AtomicBool,
    fail_create: AtomicBool,
    download_resolves: Mutex<Vec<(String, u64, DownloadResolve)>>,
    permission_resolves: Mutex<Vec<(String, u64, bool)>>,
    cleared_data: Mutex<Vec<DataClearKind>>,
    fail_clear: AtomicBool,
    profile_permission_calls: Mutex<Vec<(String, String, ProfilePermissionState)>>,
    profile_permission_fail: AtomicBool,
    preview_navigations: Mutex<Vec<(String, String, u64)>>,
    auto_navigation: AtomicBool,
    current_urls: Mutex<HashMap<String, String>>,
    navigation_titles: Mutex<HashMap<String, String>>,
    fail_next_navigation: AtomicBool,
    skip_next_navigation_events: AtomicBool,
    next_history_url: Mutex<Option<String>>,
    cdp_responses: Mutex<HashMap<String, VecDeque<String>>>,
    fail_next_navigate: AtomicBool,
    cancel_next_navigation: AtomicBool,
    next_cdp_error: Mutex<Option<EngineCallError>>,
    fail_next_history_action: AtomicBool,
    view_state_result: Mutex<Option<Result<EngineViewState, String>>>,
}

impl Default for MockEngine {
    fn default() -> Self {
        Self {
            calls: Mutex::new(Vec::new()),
            specs: Mutex::new(HashMap::new()),
            events: Mutex::new(VecDeque::new()),
            capture_result: Mutex::new(None),
            gate: Mutex::new(Gate::default()),
            gate_cv: Condvar::new(),
            fail_destroy: AtomicBool::new(false),
            fail_create: AtomicBool::new(false),
            download_resolves: Mutex::new(Vec::new()),
            permission_resolves: Mutex::new(Vec::new()),
            cleared_data: Mutex::new(Vec::new()),
            fail_clear: AtomicBool::new(false),
            profile_permission_calls: Mutex::new(Vec::new()),
            profile_permission_fail: AtomicBool::new(false),
            preview_navigations: Mutex::new(Vec::new()),
            auto_navigation: AtomicBool::new(false),
            current_urls: Mutex::new(HashMap::new()),
            navigation_titles: Mutex::new(HashMap::new()),
            fail_next_navigation: AtomicBool::new(false),
            skip_next_navigation_events: AtomicBool::new(false),
            next_history_url: Mutex::new(None),
            cdp_responses: Mutex::new(HashMap::new()),
            fail_next_navigate: AtomicBool::new(false),
            cancel_next_navigation: AtomicBool::new(false),
            next_cdp_error: Mutex::new(None),
            fail_next_history_action: AtomicBool::new(false),
            view_state_result: Mutex::new(None),
        }
    }
}

// The mock keeps the full engine observation surface; some accessors are only used by
// platform-gated browser suites.
#[allow(dead_code)]
impl MockEngine {
    fn record(&self, line: impl Into<String>) {
        self.calls.lock().unwrap().push(line.into());
    }

    fn calls(&self) -> Vec<String> {
        self.calls.lock().unwrap().clone()
    }

    fn clear_calls(&self) {
        self.calls.lock().unwrap().clear();
    }

    fn create_count(&self, key: &str) -> usize {
        self.calls()
            .iter()
            .filter(|line| line.starts_with(&format!("create:{key}:")))
            .count()
    }

    fn set_capture_result(&self, result: Result<Vec<u8>, EngineCallError>) {
        *self.capture_result.lock().unwrap() = Some(result);
    }

    fn block_capture(&self) {
        self.gate.lock().unwrap().block_capture = true;
    }

    fn wait_capture_entered(&self) {
        let mut gate = self.gate.lock().unwrap();
        while gate.entered == 0 {
            gate = self.gate_cv.wait(gate).unwrap();
        }
    }

    fn release_capture(&self) {
        let mut gate = self.gate.lock().unwrap();
        gate.released = true;
        self.gate_cv.notify_all();
    }

    fn push_event(&self, event: EngineEvent) {
        self.events.lock().unwrap().push_back(event);
    }

    fn block_create(&self) {
        self.gate.lock().unwrap().block_create = true;
    }

    fn wait_create_entered(&self) {
        let mut gate = self.gate.lock().unwrap();
        while gate.create_entered == 0 {
            gate = self.gate_cv.wait(gate).unwrap();
        }
    }

    fn release_create(&self) {
        let mut gate = self.gate.lock().unwrap();
        gate.create_released = true;
        self.gate_cv.notify_all();
    }

    fn fail_destroy(&self, fail: bool) {
        self.fail_destroy.store(fail, Ordering::SeqCst);
    }

    fn fail_create(&self, fail: bool) {
        self.fail_create.store(fail, Ordering::SeqCst);
    }

    fn download_resolves(&self) -> Vec<(String, u64, DownloadResolve)> {
        self.download_resolves.lock().unwrap().clone()
    }

    fn permission_resolves(&self) -> Vec<(String, u64, bool)> {
        self.permission_resolves.lock().unwrap().clone()
    }

    fn cleared_data(&self) -> Vec<DataClearKind> {
        self.cleared_data.lock().unwrap().clone()
    }

    fn fail_clear(&self, fail: bool) {
        self.fail_clear.store(fail, Ordering::SeqCst);
    }

    fn profile_permission_calls(&self) -> Vec<(String, String, ProfilePermissionState)> {
        self.profile_permission_calls.lock().unwrap().clone()
    }

    fn clear_profile_permission_calls(&self) {
        self.profile_permission_calls.lock().unwrap().clear();
    }

    fn fail_profile_permission(&self, fail: bool) {
        self.profile_permission_fail.store(fail, Ordering::SeqCst);
    }

    fn preview_navigations(&self) -> Vec<(String, String, u64)> {
        self.preview_navigations.lock().unwrap().clone()
    }

    fn enable_auto_navigation(&self) {
        self.auto_navigation.store(true, Ordering::SeqCst);
    }

    fn set_navigation_title(&self, url: &str, title: &str) {
        self.navigation_titles
            .lock()
            .unwrap()
            .insert(url.to_owned(), title.to_owned());
    }

    fn fail_next_navigation(&self) {
        self.fail_next_navigation.store(true, Ordering::SeqCst);
    }

    fn skip_next_navigation_events(&self) {
        self.skip_next_navigation_events
            .store(true, Ordering::SeqCst);
    }

    fn fail_next_navigate(&self) {
        self.fail_next_navigate.store(true, Ordering::SeqCst);
    }

    fn fail_next_history_action(&self) {
        self.fail_next_history_action.store(true, Ordering::SeqCst);
    }

    fn set_view_state(&self, result: Result<EngineViewState, String>) {
        *self.view_state_result.lock().unwrap() = Some(result);
    }

    fn history_outcome(&self) -> Result<(), String> {
        if self.fail_next_history_action.swap(false, Ordering::SeqCst) {
            Err("mock history action failure".to_owned())
        } else {
            Ok(())
        }
    }

    fn cancel_next_navigation_events(&self) {
        self.cancel_next_navigation.store(true, Ordering::SeqCst);
    }

    fn fail_next_cdp(&self, error: EngineCallError) {
        *self.next_cdp_error.lock().unwrap() = Some(error);
    }

    fn set_next_history_url(&self, url: Option<&str>) {
        *self.next_history_url.lock().unwrap() = url.map(str::to_owned);
    }

    fn queue_cdp_response(&self, method: &str, response: Value) {
        self.cdp_responses
            .lock()
            .unwrap()
            .entry(method.to_owned())
            .or_default()
            .push_back(response.to_string());
    }

    fn emit_mock_navigation(&self, key: &str, url: &str) {
        if self
            .skip_next_navigation_events
            .swap(false, Ordering::SeqCst)
        {
            return;
        }
        if self.cancel_next_navigation.swap(false, Ordering::SeqCst) {
            // Policy-refused navigation: the engine reports NavigationStarted{cancelled}
            // and no completion event (mod.rs synthesizes completed+1, last_success=false).
            self.push_event(EngineEvent::NavigationStarted {
                key: key.to_owned(),
                url: url.to_owned(),
                is_redirect: false,
                cancelled: true,
            });
            return;
        }
        let success = !self.fail_next_navigation.swap(false, Ordering::SeqCst);
        self.push_event(EngineEvent::NavigationStarted {
            key: key.to_owned(),
            url: url.to_owned(),
            is_redirect: false,
            cancelled: false,
        });
        if success {
            self.push_event(EngineEvent::SourceChanged {
                key: key.to_owned(),
                url: url.to_owned(),
            });
            if let Some(title) = self.navigation_titles.lock().unwrap().get(url).cloned() {
                self.push_event(EngineEvent::TitleChanged {
                    key: key.to_owned(),
                    title,
                });
            }
        }
        self.push_event(EngineEvent::NavigationCompleted {
            key: key.to_owned(),
            url: url.to_owned(),
            success,
            http_status: success.then_some(200),
            web_error_status: if success { 0 } else { -1 },
        });
    }

    fn push_download_starting(
        &self,
        key: &str,
        download_id: u64,
        url: &str,
        suggested_name: &str,
        mime: &str,
        total_bytes: Option<u64>,
    ) {
        self.push_event(EngineEvent::DownloadStarting {
            key: key.to_owned(),
            download_id,
            url: url.to_owned(),
            suggested_name: suggested_name.to_owned(),
            mime: mime.to_owned(),
            total_bytes,
        });
    }

    // Mirrors the CDP download-progress fields one-to-one for test fixtures.
    #[allow(clippy::too_many_arguments)]
    fn push_download_progress(
        &self,
        key: &str,
        download_id: u64,
        bytes_received: u64,
        total_bytes: Option<u64>,
        complete: bool,
        canceled: bool,
        interrupted: Option<&str>,
    ) {
        self.push_event(EngineEvent::DownloadProgress {
            key: key.to_owned(),
            download_id,
            bytes_received,
            total_bytes,
            complete,
            canceled,
            interrupted: interrupted.map(str::to_owned),
        });
    }

    fn push_permission_requested(&self, key: &str, request_id: u64, kind: i32, uri: &str) {
        self.push_event(EngineEvent::PermissionRequested {
            key: key.to_owned(),
            request_id,
            kind,
            permission: witcode_browser_webview2::events::permission_kind_name(kind),
            uri: uri.to_owned(),
            is_user_initiated: true,
        });
    }
}

impl Engine for MockEngine {
    fn create_guest(&self, spec: GuestSpec) -> Result<(), String> {
        self.record(format!(
            "create:{}:{}:{}:{}:{}:{}",
            spec.key,
            spec.data_directory.display(),
            spec.initial_url,
            spec.bounds.width,
            spec.bounds.height,
            spec.visible
        ));
        if self.fail_create.load(Ordering::SeqCst) {
            return Err("mock create failure".to_owned());
        }
        let should_block = self.gate.lock().unwrap().block_create;
        if should_block {
            let mut gate = self.gate.lock().unwrap();
            gate.create_entered += 1;
            self.gate_cv.notify_all();
            while !gate.create_released {
                gate = self.gate_cv.wait(gate).unwrap();
            }
        }
        // Re-checked after unblocking so a test can arm a failure while create is blocked and
        // simulate a native create that fails after the restore attach deadline has passed.
        if self.fail_create.load(Ordering::SeqCst) {
            return Err("mock create failure".to_owned());
        }
        let key = spec.key.clone();
        let initial_url = spec.initial_url.clone();
        self.specs.lock().unwrap().insert(key.clone(), spec);
        self.current_urls
            .lock()
            .unwrap()
            .insert(key.clone(), initial_url.clone());
        if self.auto_navigation.load(Ordering::SeqCst) {
            self.emit_mock_navigation(&key, &initial_url);
        }
        Ok(())
    }

    fn destroy_guest(&self, key: &str) -> Result<bool, String> {
        self.record(format!("destroy:{key}"));
        if self.fail_destroy.load(Ordering::SeqCst) {
            return Err("mock destroy failure".to_owned());
        }
        self.current_urls.lock().unwrap().remove(key);
        Ok(self.specs.lock().unwrap().remove(key).is_some())
    }

    fn navigate(&self, key: &str, url: &str) -> Result<(), String> {
        self.record(format!("navigate:{key}:{url}"));
        if self.fail_next_navigate.swap(false, Ordering::SeqCst) {
            return Err(format!(
                "mock navigate failure for {url} at C:\\mock\\engine.rs"
            ));
        }
        self.current_urls
            .lock()
            .unwrap()
            .insert(key.to_owned(), url.to_owned());
        if self.auto_navigation.load(Ordering::SeqCst) {
            self.emit_mock_navigation(key, url);
        }
        Ok(())
    }

    fn go_back(&self, key: &str) -> Result<(), String> {
        self.record(format!("go_back:{key}"));
        self.history_outcome()
    }

    fn go_forward(&self, key: &str) -> Result<(), String> {
        self.record(format!("go_forward:{key}"));
        self.history_outcome()
    }

    fn reload(&self, key: &str) -> Result<(), String> {
        self.record(format!("reload:{key}"));
        self.history_outcome()
    }

    fn stop(&self, key: &str) -> Result<(), String> {
        self.record(format!("stop:{key}"));
        self.history_outcome()
    }

    fn view_state(&self, key: &str) -> Result<EngineViewState, String> {
        self.record(format!("view_state:{key}"));
        if let Some(result) = self.view_state_result.lock().unwrap().take() {
            return result;
        }
        let url = self.current_urls.lock().unwrap().get(key).cloned();
        let title = url
            .as_ref()
            .and_then(|url| self.navigation_titles.lock().unwrap().get(url).cloned());
        Ok(EngineViewState {
            url,
            title,
            can_go_back: false,
            can_go_forward: false,
            loading: false,
        })
    }

    fn set_bounds(&self, key: &str, bounds: Bounds) -> Result<(), String> {
        self.record(format!(
            "bounds:{key}:{:.1},{:.1},{:.1},{:.1}",
            bounds.x, bounds.y, bounds.width, bounds.height
        ));
        Ok(())
    }

    fn set_visible(&self, key: &str, visible: bool) -> Result<(), String> {
        self.record(format!("visible:{key}:{visible}"));
        Ok(())
    }

    fn set_zoom(&self, key: &str, zoom: f64) -> Result<(), String> {
        self.record(format!("zoom:{key}:{zoom:.2}"));
        Ok(())
    }

    fn focus(&self, key: &str) -> Result<(), String> {
        self.record(format!("focus:{key}"));
        Ok(())
    }

    fn cdp_call(
        &self,
        key: &str,
        method: &str,
        params: &str,
        _timeout: Duration,
    ) -> Result<String, EngineCallError> {
        self.record(format!("cdp:{key}:{method}:{params}"));
        if let Some(error) = self.next_cdp_error.lock().unwrap().take() {
            return Err(error);
        }
        let queued = self
            .cdp_responses
            .lock()
            .unwrap()
            .get_mut(method)
            .and_then(|responses| responses.pop_front());
        if let Some(response) = queued {
            return Ok(response);
        }
        if self.auto_navigation.load(Ordering::SeqCst)
            && method == "Runtime.evaluate"
            && (params.contains("history.back()")
                || params.contains("history.forward()")
                || params.contains("location.reload()"))
        {
            let current = self
                .current_urls
                .lock()
                .unwrap()
                .get(key)
                .cloned()
                .unwrap_or_default();
            let url = if params.contains("location.reload()") {
                current
            } else {
                self.next_history_url
                    .lock()
                    .unwrap()
                    .take()
                    .unwrap_or(current)
            };
            self.current_urls
                .lock()
                .unwrap()
                .insert(key.to_owned(), url.clone());
            self.emit_mock_navigation(key, &url);
            return Ok("{\"result\":{\"type\":\"undefined\"}}".to_owned());
        }
        Ok("{\"result\":{}}".to_owned())
    }

    fn capture_png(
        &self,
        key: &str,
        clip: Option<CaptureClip>,
        _timeout: Duration,
    ) -> Result<Vec<u8>, EngineCallError> {
        self.record(match clip {
            Some(clip) => format!(
                "capture:{key}:clip:{:.0},{:.0},{:.0},{:.0}",
                clip.x, clip.y, clip.width, clip.height
            ),
            None => format!("capture:{key}"),
        });
        let should_block = self.gate.lock().unwrap().block_capture;
        if should_block {
            let mut gate = self.gate.lock().unwrap();
            gate.entered += 1;
            self.gate_cv.notify_all();
            while !gate.released {
                gate = self.gate_cv.wait(gate).unwrap();
            }
        }
        self.capture_result
            .lock()
            .unwrap()
            .take()
            .unwrap_or_else(|| Ok(test_png()))
    }

    fn drain_events(&self) -> Vec<EngineEvent> {
        self.events.lock().unwrap().drain(..).collect()
    }

    fn has_guest(&self, key: &str) -> bool {
        self.specs.lock().unwrap().contains_key(key)
    }

    fn resolve_download(
        &self,
        key: &str,
        download_id: u64,
        resolve: DownloadResolve,
    ) -> Result<(), String> {
        self.record(format!(
            "resolve_download:{key}:{download_id}:{}",
            match &resolve {
                DownloadResolve::Cancel => "cancel".to_owned(),
                DownloadResolve::AllowToPath(path) => format!("allow:{}", path.display()),
            }
        ));
        self.download_resolves
            .lock()
            .unwrap()
            .push((key.to_owned(), download_id, resolve));
        Ok(())
    }

    fn resolve_permission(&self, key: &str, request_id: u64, allow: bool) -> Result<(), String> {
        self.record(format!("resolve_permission:{key}:{request_id}:{allow}"));
        self.permission_resolves
            .lock()
            .unwrap()
            .push((key.to_owned(), request_id, allow));
        Ok(())
    }

    fn clear_browsing_data(&self, kind: DataClearKind) -> Result<(), String> {
        self.record(format!("clear_browsing_data:{kind:?}"));
        if self.fail_clear.load(Ordering::SeqCst) {
            return Err("mock clear failure".to_owned());
        }
        self.cleared_data.lock().unwrap().push(kind);
        Ok(())
    }

    fn set_profile_permission_state(
        &self,
        origin: &str,
        permission: &str,
        state: ProfilePermissionState,
    ) -> Result<(), String> {
        let label = match state {
            ProfilePermissionState::Allow => "allow",
            ProfilePermissionState::Deny => "deny",
            ProfilePermissionState::Default => "default",
        };
        self.record(format!("profile_permission:{origin}:{permission}:{label}"));
        if self.profile_permission_fail.load(Ordering::SeqCst) {
            return Err("mock profile permission failure".to_owned());
        }
        self.profile_permission_calls.lock().unwrap().push((
            origin.to_owned(),
            permission.to_owned(),
            state,
        ));
        Ok(())
    }

    fn profile_permission_settings(&self) -> Result<Vec<ProfilePermissionRecord>, String> {
        Ok(Vec::new())
    }

    fn navigate_preview(
        &self,
        key: &str,
        file_url: &str,
        _source_path: &std::path::Path,
        expires_at: u64,
    ) -> Result<(), String> {
        self.record(format!("navigate_preview:{key}:{file_url}:{expires_at}"));
        self.preview_navigations.lock().unwrap().push((
            key.to_owned(),
            file_url.to_owned(),
            expires_at,
        ));
        Ok(())
    }
}

type Emitted = Arc<Mutex<Vec<(String, Value)>>>;

struct Setup {
    manager: Arc<BrowserManager>,
    mock: Arc<MockEngine>,
    emitted: Emitted,
    data_root: PathBuf,
}

fn setup_with(
    store: Option<SharedTabStore>,
    configure: impl FnOnce(&mut BrowserConfig),
    save_dialog: Option<SaveDialog>,
) -> Setup {
    let mock = Arc::new(MockEngine::default());
    let emitted: Emitted = Arc::new(Mutex::new(Vec::new()));
    let emitted_cb = Arc::clone(&emitted);
    let data_root =
        std::env::temp_dir().join(format!("witcode-browser-b1-unit-{}", uuid::Uuid::new_v4()));
    let mut config = BrowserConfig {
        data_root: data_root.clone(),
        window_label: Some("test-window".to_owned()),
        tab_store: store,
        session_config: SessionConfig {
            stabilize_delay: Duration::from_millis(1),
            capture_timeout: Duration::from_millis(300),
        },
        tab_limit: DEFAULT_TAB_LIMIT,
        suspend_ack_timeout_ms: SUSPEND_ACK_TIMEOUT_MS,
        restore_attach_timeout_ms: RESTORE_ATTACH_TIMEOUT_MS,
        human_save_timeout_ms: HUMAN_SAVE_TIMEOUT_MS,
        permission_store_path: Some(data_root.join("site-permissions.json")),
        preview_signing_key_path: None,
        permission_prompt_timeout_ms: PERMISSION_PROMPT_TIMEOUT_MS,
        allow_insecure_certificates: false,
    };
    configure(&mut config);
    let engine: SharedEngine = Arc::clone(&mock) as Arc<dyn Engine>;
    let mut manager = BrowserManager::with_engine(
        engine,
        config,
        "test-window".to_owned(),
        move |event, payload| {
            emitted_cb.lock().unwrap().push((event.to_owned(), payload));
        },
    );
    if let Some(dialog) = save_dialog {
        manager = manager.with_save_dialog(dialog);
    }
    Setup {
        manager: Arc::new(manager),
        mock,
        emitted,
        data_root,
    }
}

fn setup(store: Option<SharedTabStore>) -> (Arc<BrowserManager>, Arc<MockEngine>, Emitted) {
    let setup = setup_with(store, |_| {}, None);
    (setup.manager, setup.mock, setup.emitted)
}

fn act(method: &str, payload: Value) -> BrowserAction {
    parse_browser_action(method, &[payload])
        .unwrap_or_else(|| panic!("{method} should be a browser method"))
        .unwrap_or_else(|error| panic!("{method} arguments should parse: {error}"))
}

fn run(manager: &BrowserManager, method: &str, payload: Value) -> Result<Value, String> {
    manager.execute(act(method, payload))
}

fn report_payload(tab_id: &str, selected: bool, visible: bool) -> Value {
    json!({
        "tabId": tab_id,
        "workspaceKey": "ws-1",
        "sessionId": "s-1",
        "selected": selected,
        "visible": visible,
        "currentTask": true,
        "loading": false
    })
}

fn attach_payload(tab_id: &str, wc: i64) -> Value {
    json!({
        "key": tab_id,
        "webContentsId": wc,
        "active": true,
        "workspaceKey": "ws-1",
        "sessionId": "s-1"
    })
}

fn emitted_events(emitted: &Emitted) -> Vec<(String, Value)> {
    emitted.lock().unwrap().clone()
}

fn emitted_named(emitted: &Emitted, event: &str) -> Vec<Value> {
    emitted
        .lock()
        .unwrap()
        .iter()
        .filter(|(name, _)| name == event)
        .map(|(_, payload)| payload.clone())
        .collect()
}

fn clear_emitted(emitted: &Emitted) {
    emitted.lock().unwrap().clear();
}

fn test_dir(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "witcode-browser-b1-{name}-{}",
        uuid::Uuid::new_v4()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn create_agent_tab(manager: &BrowserManager, tab_id: &str) -> TabId {
    let id = TabId::new(tab_id).unwrap();
    let owner = OwnerScope::new("test-window", "ws-1", None, "s-1").unwrap();
    let mut inner = manager.lock_inner();
    inner
        .host
        .create_tab_at(
            NewTab::agent(owner)
                .with_id(id.clone())
                .with_opened_at(unix_millis()),
            unix_secs(),
        )
        .unwrap();
    id
}

/// Reports and attaches a human tab, then clears calls/events captured during setup.
fn setup_live_user_tab(setup: &Setup, tab_id: &str, wc: i64) {
    run(
        &setup.manager,
        "browserViewReportResidency",
        report_payload(tab_id, true, true),
    )
    .unwrap();
    let attached = run(
        &setup.manager,
        "browserViewAttachGuest",
        attach_payload(tab_id, wc),
    )
    .unwrap();
    assert_eq!(attached["ok"], json!(true), "attach: {attached}");
    setup.mock.clear_calls();
    clear_emitted(&setup.emitted);
}

fn setup_agent_tab_with_guest(setup: &Setup, tab_id: &str, wc: i64) {
    create_agent_tab(&setup.manager, tab_id);
    let attached = run(
        &setup.manager,
        "browserViewAttachGuest",
        attach_payload(tab_id, wc),
    )
    .unwrap();
    assert_eq!(attached["ok"], json!(true), "attach: {attached}");
    setup.mock.clear_calls();
    clear_emitted(&setup.emitted);
}

fn background_payload(tab_id: &str) -> Value {
    json!({
        "tabId": tab_id,
        "workspaceKey": "ws-1",
        "sessionId": "s-1",
        "selected": false,
        "visible": false,
        "currentTask": false,
        "loading": false
    })
}

type ResponderQueue = Arc<Mutex<Vec<SaveDialogResponder>>>;

fn setup_with_responder_queue(
    configure: impl FnOnce(&mut BrowserConfig),
) -> (Setup, ResponderQueue) {
    let queue: ResponderQueue = Arc::new(Mutex::new(Vec::new()));
    let queue_cb = Arc::clone(&queue);
    let setup = setup_with(
        None,
        configure,
        Some(Box::new(move |_name, respond| {
            queue_cb.lock().unwrap().push(respond);
        })),
    );
    (setup, queue)
}

fn pop_responder(queue: &ResponderQueue) -> SaveDialogResponder {
    let responder = queue.lock().unwrap().pop().expect("queued save dialog");
    responder
}

#[test]
fn report_residency_adopts_tab_and_attach_creates_guest_visible_only_after_geometry() {
    let (manager, mock, emitted) = setup(None);
    let report = json!({
        "tabId": "tab-1",
        "workspaceKey": "ws-1",
        "sessionId": "s-1",
        "selected": true,
        "visible": true,
        "currentTask": true,
        "loading": false,
        "restoreUrl": "https://example.com/a",
        "title": "Example"
    });
    run(&manager, "browserViewReportResidency", report).unwrap();
    assert!(emitted_events(&emitted).is_empty());

    let result = run(
        &manager,
        "browserViewAttachGuest",
        attach_payload("tab-1", 41),
    )
    .unwrap();
    assert_eq!(result, json!({ "ok": true, "guestGeneration": 1 }));
    let calls = mock.calls();
    assert_eq!(calls.len(), 1, "unexpected calls: {calls:?}");
    assert!(calls[0].starts_with("create:tab-1:"));
    let spec = mock.specs.lock().unwrap().get("tab-1").cloned().unwrap();
    assert_eq!(spec.initial_url, "https://example.com/a");
    assert!(spec.data_directory.ends_with("default"));
    assert!(
        !spec.visible,
        "guest stays hidden until placeholder geometry"
    );

    mock.clear_calls();
    run(
        &manager,
        "browserViewUpdateViewport",
        json!({
            "tabId": "tab-1",
            "rect": { "x": 10, "y": 20, "width": 480, "height": 320, "visible": true }
        }),
    )
    .unwrap();
    assert_eq!(
        mock.calls(),
        vec![
            "bounds:tab-1:10.0,20.0,480.0,320.0".to_owned(),
            "visible:tab-1:true".to_owned(),
        ]
    );
}

#[test]
fn attach_adopts_when_scope_present_rejects_without_workspace_and_is_idempotent_per_guest() {
    let (manager, mock, _emitted) = setup(None);

    let ok = run(
        &manager,
        "browserViewAttachGuest",
        attach_payload("tab-2", 42),
    )
    .unwrap();
    assert_eq!(ok, json!({ "ok": true, "guestGeneration": 1 }));

    let rejected = run(
        &manager,
        "browserViewAttachGuest",
        json!({ "key": "tab-3", "webContentsId": 43 }),
    )
    .unwrap();
    assert_eq!(
        rejected,
        json!({ "ok": false, "reason": "not-found", "recoveryRequested": false })
    );
    assert_eq!(mock.create_count("tab-3"), 0);

    // Re-attaching the same webContents id keeps the native guest (no flicker / reload).
    let second = run(
        &manager,
        "browserViewAttachGuest",
        attach_payload("tab-2", 42),
    )
    .unwrap();
    assert_eq!(second, json!({ "ok": true, "guestGeneration": 2 }));
    assert_eq!(mock.create_count("tab-2"), 1);

    // A different webContents id replaces the native guest.
    let third = run(
        &manager,
        "browserViewAttachGuest",
        attach_payload("tab-2", 44),
    )
    .unwrap();
    assert_eq!(third, json!({ "ok": true, "guestGeneration": 3 }));
    assert_eq!(mock.create_count("tab-2"), 2);
    assert!(mock.calls().iter().any(|line| line == "destroy:tab-2"));
}

#[test]
fn owner_scope_mismatches_are_rejected_explicitly() {
    let (manager, mock, _emitted) = setup(None);
    run(
        &manager,
        "browserViewReportResidency",
        report_payload("tab-1", true, true),
    )
    .unwrap();

    let wrong_workspace = json!({
        "tabId": "tab-1", "workspaceKey": "ws-2", "sessionId": "s-1",
        "selected": true, "visible": true, "currentTask": true, "loading": false
    });
    let error = run(&manager, "browserViewReportResidency", wrong_workspace).unwrap_err();
    assert!(error.contains("workspace mismatch"), "unexpected: {error}");

    let wrong_session = json!({
        "tabId": "tab-1", "workspaceKey": "ws-1", "sessionId": "s-2",
        "selected": true, "visible": true, "currentTask": true, "loading": false
    });
    let error = run(&manager, "browserViewReportResidency", wrong_session).unwrap_err();
    assert!(error.contains("session mismatch"), "unexpected: {error}");

    let attach_wrong_workspace = json!({
        "key": "tab-1", "webContentsId": 41, "active": true,
        "workspaceKey": "ws-2", "sessionId": "s-1"
    });
    let rejected = run(&manager, "browserViewAttachGuest", attach_wrong_workspace).unwrap();
    assert_eq!(
        rejected,
        json!({ "ok": false, "reason": "workspace-mismatch", "recoveryRequested": false })
    );
    assert_eq!(mock.create_count("tab-1"), 0);

    let error = run(
        &manager,
        "browserViewCloseTab",
        json!({ "tabId": "tab-1", "workspaceKey": "ws-2", "sessionId": "s-1" }),
    )
    .unwrap_err();
    assert!(error.contains("workspace mismatch"), "unexpected: {error}");

    let error = run(
        &manager,
        "browserViewUpdateViewport",
        json!({ "tabId": "missing-tab", "viewport": { "width": 800, "height": 600 } }),
    )
    .unwrap_err();
    assert!(error.contains("tab not found"), "unexpected: {error}");
}

#[test]
fn update_viewport_emits_event_on_change_and_drives_engine_surface() {
    let (manager, mock, emitted) = setup(None);
    run(
        &manager,
        "browserViewReportResidency",
        report_payload("tab-1", true, true),
    )
    .unwrap();
    run(
        &manager,
        "browserViewAttachGuest",
        attach_payload("tab-1", 41),
    )
    .unwrap();
    mock.clear_calls();

    run(
        &manager,
        "browserViewUpdateViewport",
        json!({
            "tabId": "tab-1",
            "viewport": { "width": 800, "height": 600 },
            "rect": { "x": 4, "y": 8, "width": 400, "height": 300, "visible": true }
        }),
    )
    .unwrap();
    assert_eq!(
        mock.calls(),
        vec![
            "bounds:tab-1:4.0,8.0,400.0,300.0".to_owned(),
            "zoom:tab-1:0.50".to_owned(),
            "visible:tab-1:true".to_owned(),
        ]
    );
    let events = emitted_events(&emitted);
    assert_eq!(events.len(), 1);
    assert_eq!(events[0].0, "onBrowserViewViewportChanged");
    assert_eq!(
        events[0].1,
        json!({
            "workspaceKey": "ws-1",
            "sessionId": "s-1",
            "tabId": "tab-1",
            "browserId": "unclaimed-iab",
            "browserGeneration": 1,
            "viewport": { "width": 800, "height": 600 }
        })
    );

    // Same viewport again: no duplicate event, no redundant engine calls.
    mock.clear_calls();
    run(
        &manager,
        "browserViewUpdateViewport",
        json!({ "tabId": "tab-1", "viewport": { "width": 800, "height": 600 } }),
    )
    .unwrap();
    assert_eq!(emitted_events(&emitted).len(), 1);
    assert!(mock.calls().is_empty());

    // null viewport restores the natural zoom without echoing an event.
    run(
        &manager,
        "browserViewUpdateViewport",
        json!({ "tabId": "tab-1", "viewport": null }),
    )
    .unwrap();
    assert_eq!(emitted_events(&emitted).len(), 1);
    assert_eq!(mock.calls(), vec!["zoom:tab-1:1.00".to_owned()]);

    // Geometry-only update hides the guest without touching viewport state.
    mock.clear_calls();
    run(
        &manager,
        "browserViewUpdateViewport",
        json!({
            "tabId": "tab-1",
            "rect": { "x": 5, "y": 6, "width": 320, "height": 240, "visible": false }
        }),
    )
    .unwrap();
    assert_eq!(
        mock.calls(),
        vec![
            "bounds:tab-1:5.0,6.0,320.0,240.0".to_owned(),
            "visible:tab-1:false".to_owned(),
        ]
    );

    // Out-of-range viewport is rejected by the host viewport validation.
    let error = run(
        &manager,
        "browserViewUpdateViewport",
        json!({ "tabId": "tab-1", "viewport": { "width": 100, "height": 600 } }),
    )
    .unwrap_err();
    assert!(error.contains("invalid viewport"), "unexpected: {error}");
}

#[test]
fn load_url_applies_policy_and_navigates_attached_guest() {
    let (manager, mock, _emitted) = setup(None);
    run(
        &manager,
        "browserViewReportResidency",
        report_payload("tab-1", true, true),
    )
    .unwrap();
    run(
        &manager,
        "browserViewAttachGuest",
        attach_payload("tab-1", 41),
    )
    .unwrap();
    mock.clear_calls();

    let result = run(
        &manager,
        "browserViewLoadUrl",
        json!({ "webContentsId": 41, "url": "https://example.com/page" }),
    )
    .unwrap();
    assert_eq!(result, Value::Null);
    assert_eq!(
        mock.calls(),
        vec!["navigate:tab-1:https://example.com/page".to_owned()]
    );
    {
        let inner = manager.lock_inner();
        let tab = inner
            .host
            .tab(&TabId::new("tab-1").unwrap())
            .expect("tab exists");
        assert_eq!(tab.restore_url.as_deref(), Some("https://example.com/page"));
        assert!(tab.loading);
    }

    for (url, expected) in [
        ("file:///C:/Windows/win.ini", "browser.address.file"),
        (
            "https://user:pass@example.com/",
            "browser.address.credentials",
        ),
        ("javascript:alert(1)", "navigation refused"),
    ] {
        let error = run(
            &manager,
            "browserViewLoadUrl",
            json!({ "webContentsId": 41, "url": url }),
        )
        .unwrap_err();
        assert!(
            error.contains(expected),
            "url {url}: unexpected error {error}"
        );
    }
    assert_eq!(
        mock.calls(),
        vec!["navigate:tab-1:https://example.com/page".to_owned()],
        "refused URLs must never reach the engine"
    );

    let error = run(
        &manager,
        "browserViewLoadUrl",
        json!({ "webContentsId": 999, "url": "https://example.com/" }),
    )
    .unwrap_err();
    assert!(error.contains("guest not found"), "unexpected: {error}");
}

#[test]
fn cross_window_guest_is_not_owned_for_load_url_and_capture() {
    let (manager, _mock, _emitted) = setup(None);
    let other_owner = OwnerScope::new("other-window", "ws-1", None, "s-1").unwrap();
    {
        let mut inner = manager.lock_inner();
        let tab = inner
            .host
            .create_tab_at(
                NewTab::user(other_owner).with_id(TabId::new("foreign-tab").unwrap()),
                unix_secs(),
            )
            .unwrap();
        let attached = inner.host.attach_guest(
            AttachGuestParams {
                key: tab.id.as_str().to_owned(),
                web_contents_id: 77,
                active: true,
                window_label: "other-window".to_owned(),
                workspace_key: Some("ws-1".to_owned()),
                remote_session_id: None,
                session_id: Some("s-1".to_owned()),
                residency_generation: None,
            },
            1,
        );
        assert!(attached.is_ok());
    }

    let error = run(
        &manager,
        "browserViewLoadUrl",
        json!({ "webContentsId": 77, "url": "https://example.com/" }),
    )
    .unwrap_err();
    assert!(
        error.contains("not owned by this window"),
        "unexpected: {error}"
    );

    let captured = run(
        &manager,
        "captureBrowserGuestPage",
        json!({ "webContentsId": 77 }),
    )
    .unwrap();
    assert_eq!(
        captured,
        json!({ "success": false, "error": "guest_not_owned" })
    );
}

const NATIVE_NAV_METHODS: [&str; 5] = [
    "browserViewGoBack",
    "browserViewGoForward",
    "browserViewReload",
    "browserViewStop",
    "browserViewGetViewState",
];

const NATIVE_HISTORY_METHODS: [&str; 4] = [
    "browserViewGoBack",
    "browserViewGoForward",
    "browserViewReload",
    "browserViewStop",
];

fn history_flags(manager: &BrowserManager, tab_id: &str) -> (bool, bool) {
    let tab = TabId::new(tab_id.to_owned()).unwrap();
    let inner = manager.lock_inner();
    let history = inner.host.view_history(&tab);
    (history.can_go_back, history.can_go_forward)
}

#[test]
fn native_navigation_methods_reject_unknown_foreign_and_unattached_guests() {
    for method in NATIVE_NAV_METHODS {
        let (manager, _mock, emitted) = setup(None);
        let error = run(&manager, method, json!({ "webContentsId": 999 })).unwrap_err();
        assert!(
            error.starts_with(&format!("{method}: guest not found")),
            "{method}: {error}"
        );
        assert!(
            emitted_events(&emitted).is_empty(),
            "{method} must not emit on rejection"
        );
    }

    let (manager, _mock, emitted) = setup(None);
    {
        let mut inner = manager.lock_inner();
        let other_owner = OwnerScope::new("other-window", "ws-1", None, "s-1").unwrap();
        let tab = inner
            .host
            .create_tab_at(
                NewTab::user(other_owner).with_id(TabId::new("foreign-nav").unwrap()),
                unix_secs(),
            )
            .unwrap();
        let attached = inner.host.attach_guest(
            AttachGuestParams {
                key: tab.id.as_str().to_owned(),
                web_contents_id: 77,
                active: true,
                window_label: "other-window".to_owned(),
                workspace_key: Some("ws-1".to_owned()),
                remote_session_id: None,
                session_id: Some("s-1".to_owned()),
                residency_generation: None,
            },
            1,
        );
        assert!(attached.is_ok(), "foreign attach: {attached:?}");
    }
    for method in NATIVE_NAV_METHODS {
        let error = run(&manager, method, json!({ "webContentsId": 77 })).unwrap_err();
        assert!(
            error.contains("not owned by this window"),
            "{method}: {error}"
        );
        assert!(emitted_events(&emitted).is_empty(), "{method}");
    }

    let setup = setup_with(None, |_| {}, None);
    setup_live_user_tab(&setup, "tab-1", 41);
    {
        let mut inner = setup.manager.lock_inner();
        inner.native_guests.remove("tab-1");
    }
    for method in NATIVE_NAV_METHODS {
        let error = run(&setup.manager, method, json!({ "webContentsId": 41 })).unwrap_err();
        assert!(error.contains("guest is not attached"), "{method}: {error}");
        assert!(
            emitted_named(&setup.emitted, "onBrowserViewState").is_empty(),
            "{method} must not emit when unattached"
        );
    }
    let _ = std::fs::remove_dir_all(&setup.data_root);
}

#[test]
fn native_back_forward_reload_and_stop_track_logical_history_and_emit_once() {
    let setup = setup_with(None, |_| {}, None);
    setup_live_user_tab(&setup, "tab-1", 41);
    run(
        &setup.manager,
        "browserViewLoadUrl",
        json!({ "webContentsId": 41, "url": "https://example.test/a" }),
    )
    .unwrap();
    run(
        &setup.manager,
        "browserViewLoadUrl",
        json!({ "webContentsId": 41, "url": "https://example.test/b" }),
    )
    .unwrap();
    setup.mock.clear_calls();
    clear_emitted(&setup.emitted);
    assert_eq!(history_flags(&setup.manager, "tab-1"), (true, false));

    let value = run(
        &setup.manager,
        "browserViewGoBack",
        json!({ "webContentsId": 41 }),
    )
    .unwrap();
    assert_eq!(value, Value::Null);
    assert!(setup.mock.calls().contains(&"go_back:tab-1".to_owned()));
    let states = emitted_named(&setup.emitted, "onBrowserViewState");
    assert_eq!(states.len(), 1, "back: {states:?}");
    assert_eq!(states[0]["activate"], json!(false));
    assert_eq!(states[0]["canGoBack"], json!(false));
    assert_eq!(states[0]["canGoForward"], json!(true));
    assert_eq!(history_flags(&setup.manager, "tab-1"), (false, true));

    clear_emitted(&setup.emitted);
    let value = run(
        &setup.manager,
        "browserViewGoForward",
        json!({ "webContentsId": 41 }),
    )
    .unwrap();
    assert_eq!(value, Value::Null);
    assert!(setup.mock.calls().contains(&"go_forward:tab-1".to_owned()));
    let states = emitted_named(&setup.emitted, "onBrowserViewState");
    assert_eq!(states.len(), 1, "forward: {states:?}");
    assert_eq!(states[0]["activate"], json!(false));
    assert_eq!(states[0]["canGoBack"], json!(true));
    assert_eq!(states[0]["canGoForward"], json!(false));

    for (method, call) in [
        ("browserViewReload", "reload:tab-1"),
        ("browserViewStop", "stop:tab-1"),
    ] {
        clear_emitted(&setup.emitted);
        let value = run(&setup.manager, method, json!({ "webContentsId": 41 })).unwrap();
        assert_eq!(value, Value::Null);
        assert!(setup.mock.calls().contains(&call.to_owned()));
        let states = emitted_named(&setup.emitted, "onBrowserViewState");
        assert_eq!(states.len(), 1, "{method}: {states:?}");
        assert_eq!(states[0]["activate"], json!(false));
        assert_eq!(states[0]["canGoBack"], json!(true));
        assert_eq!(states[0]["canGoForward"], json!(false));
    }
    let _ = std::fs::remove_dir_all(&setup.data_root);
}

#[test]
fn native_navigation_engine_failure_does_not_emit_or_change_history() {
    let setup = setup_with(None, |_| {}, None);
    setup_live_user_tab(&setup, "tab-1", 41);
    run(
        &setup.manager,
        "browserViewLoadUrl",
        json!({ "webContentsId": 41, "url": "https://example.test/a" }),
    )
    .unwrap();
    run(
        &setup.manager,
        "browserViewLoadUrl",
        json!({ "webContentsId": 41, "url": "https://example.test/b" }),
    )
    .unwrap();
    let before = history_flags(&setup.manager, "tab-1");
    assert_eq!(before, (true, false));
    for method in NATIVE_HISTORY_METHODS {
        clear_emitted(&setup.emitted);
        setup.mock.fail_next_history_action();
        let error = run(&setup.manager, method, json!({ "webContentsId": 41 })).unwrap_err();
        assert!(
            error.starts_with(&format!("{method}: engine navigation failed")),
            "{method}: {error}"
        );
        assert!(
            emitted_named(&setup.emitted, "onBrowserViewState").is_empty(),
            "{method} must not emit on engine failure"
        );
        assert_eq!(
            history_flags(&setup.manager, "tab-1"),
            before,
            "{method} must not change logical history"
        );
    }
    let _ = std::fs::remove_dir_all(&setup.data_root);
}

#[test]
fn get_view_state_returns_engine_truth_sanitized_and_updates_history() {
    let setup = setup_with(None, |_| {}, None);
    setup_live_user_tab(&setup, "tab-1", 41);
    setup.mock.set_view_state(Ok(EngineViewState {
        url: Some("https://alice:hunter2@example.test/secret?x=1".to_owned()),
        title: Some("  Hello\u{0007}World  ".to_owned()),
        can_go_back: true,
        can_go_forward: true,
        loading: true,
    }));
    let state = run(
        &setup.manager,
        "browserViewGetViewState",
        json!({ "webContentsId": 41 }),
    )
    .unwrap();
    assert_eq!(state["workspaceKey"], json!("ws-1"));
    assert_eq!(state["sessionId"], json!("s-1"));
    assert_eq!(state["tabId"], json!("tab-1"));
    assert!(state["browserId"].is_string(), "{state}");
    assert_eq!(state["url"], json!("https://example.test/secret?x=1"));
    assert_eq!(state["title"], json!("  HelloWorld  "));
    assert_eq!(state["loading"], json!(true));
    assert_eq!(state["canGoBack"], json!(true));
    assert_eq!(state["canGoForward"], json!(true));
    assert_eq!(state["activate"], json!(false));
    assert_eq!(history_flags(&setup.manager, "tab-1"), (true, true));
    assert!(emitted_named(&setup.emitted, "onBrowserViewState").is_empty());

    setup
        .mock
        .set_view_state(Err("mock view state failure".to_owned()));
    let error = run(
        &setup.manager,
        "browserViewGetViewState",
        json!({ "webContentsId": 41 }),
    )
    .unwrap_err();
    assert!(
        error.starts_with("browserViewGetViewState: engine view state failed"),
        "{error}"
    );
    assert!(emitted_named(&setup.emitted, "onBrowserViewState").is_empty());
    let _ = std::fs::remove_dir_all(&setup.data_root);
}

#[test]
fn close_tab_emits_notification_destroys_guest_and_rejects_followups() {
    let (manager, mock, emitted) = setup(None);
    run(
        &manager,
        "browserViewReportResidency",
        report_payload("tab-1", true, true),
    )
    .unwrap();
    run(
        &manager,
        "browserViewAttachGuest",
        attach_payload("tab-1", 41),
    )
    .unwrap();
    mock.clear_calls();
    emitted.lock().unwrap().clear();

    let result = run(
        &manager,
        "browserViewCloseTab",
        json!({ "tabId": "tab-1", "workspaceKey": "ws-1", "sessionId": "s-1" }),
    )
    .unwrap();
    assert_eq!(result, Value::Null);
    assert_eq!(
        emitted_events(&emitted),
        vec![(
            "onBrowserViewCloseTab".to_owned(),
            json!({ "tabId": "tab-1", "workspaceKey": "ws-1", "sessionId": "s-1" })
        )]
    );
    assert!(mock.calls().contains(&"destroy:tab-1".to_owned()));

    let report_error = run(
        &manager,
        "browserViewReportResidency",
        report_payload("tab-1", true, true),
    )
    .unwrap_err();
    assert!(
        report_error.contains("closed"),
        "unexpected: {report_error}"
    );
    let close_error = run(
        &manager,
        "browserViewCloseTab",
        json!({ "tabId": "tab-1", "workspaceKey": "ws-1", "sessionId": "s-1" }),
    )
    .unwrap_err();
    assert!(close_error.contains("closed"), "unexpected: {close_error}");
    let attach = run(
        &manager,
        "browserViewAttachGuest",
        attach_payload("tab-1", 42),
    )
    .unwrap();
    assert_eq!(
        attach,
        json!({ "ok": false, "reason": "closed", "recoveryRequested": false })
    );
}

#[test]
fn restore_tabs_restores_persisted_shells_across_instances_and_reports_orphans() {
    let store: SharedTabStore = Arc::new(MemoryTabStore::new());
    let (first, _mock, _emitted) = setup(Some(Arc::clone(&store)));
    let report = json!({
        "tabId": "tab-p",
        "workspaceKey": "ws-1",
        "sessionId": "s-1",
        "selected": true,
        "visible": true,
        "currentTask": true,
        "loading": false,
        "restoreUrl": "https://example.com/saved",
        "title": "Saved"
    });
    run(&first, "browserViewReportResidency", report).unwrap();
    drop(first);

    let (second, _mock2, emitted) = setup(Some(Arc::clone(&store)));
    let restored = run(
        &second,
        "browserViewRestoreTabs",
        json!({ "workspaceKey": "ws-1", "sessionId": "s-1" }),
    )
    .unwrap();
    let shells = restored.as_array().expect("array of shells");
    assert_eq!(shells.len(), 1, "restored: {restored}");
    let shell = &shells[0];
    assert_eq!(shell["tabId"], json!("tab-p"));
    assert_eq!(shell["workspaceKey"], json!("ws-1"));
    assert_eq!(shell["sessionId"], json!("s-1"));
    assert!(shell.get("remoteSessionId").is_none());
    assert_eq!(shell["browserId"], json!("unclaimed-iab"));
    assert_eq!(shell["browserGeneration"], json!(1));
    assert_eq!(shell["origin"], json!("user"));
    assert_eq!(shell["restoreUrl"], json!("https://example.com/saved"));
    assert_eq!(shell["title"], json!("Saved"));
    assert_eq!(shell["faviconUrl"], json!(null));
    assert!(shell["openedAt"].as_u64().is_some());
    assert!(shell["lastSelectedAt"].as_u64().is_some());

    // Already live in this host: a second restore does not duplicate the shell.
    let again = run(
        &second,
        "browserViewRestoreTabs",
        json!({ "workspaceKey": "ws-1", "sessionId": "s-1" }),
    )
    .unwrap();
    assert_eq!(again, json!([]));

    // Invalid persisted browser id becomes a recovery orphan: deleted + close notification.
    store
        .save(&PersistedTab::new(
            "test-window",
            RestoredTabShell {
                tab_id: TabId::new("orphan-1").unwrap(),
                workspace_key: "ws-1".to_owned(),
                remote_session_id: None,
                session_id: "s-1".to_owned(),
                browser_id: "!!invalid!!".to_owned(),
                browser_generation: 1,
                origin: TabOrigin::User,
                restore_url: None,
                title: None,
                favicon_url: None,
                opened_at: 1,
                last_selected_at: None,
            },
        ))
        .unwrap();
    let restored = run(
        &second,
        "browserViewRestoreTabs",
        json!({ "workspaceKey": "ws-1", "sessionId": "s-1" }),
    )
    .unwrap();
    assert_eq!(restored, json!([]));
    assert_eq!(
        emitted_events(&emitted),
        vec![(
            "onBrowserViewCloseTab".to_owned(),
            json!({
                "tabId": "orphan-1",
                "workspaceKey": "ws-1",
                "sessionId": "s-1",
                "reason": "recovery-orphan"
            })
        )]
    );
    assert!(store
        .list()
        .unwrap()
        .iter()
        .all(|row| row.shell.tab_id.as_str() != "orphan-1"));
}

#[test]
fn capture_guest_page_returns_png_and_maps_error_codes() {
    let (manager, mock, _emitted) = setup(None);
    run(
        &manager,
        "browserViewReportResidency",
        report_payload("tab-1", true, true),
    )
    .unwrap();
    run(
        &manager,
        "browserViewAttachGuest",
        attach_payload("tab-1", 41),
    )
    .unwrap();
    mock.clear_calls();

    // Hidden guest (no placeholder rect yet): capture uses the visibility lease.
    let captured = run(
        &manager,
        "captureBrowserGuestPage",
        json!({ "webContentsId": 41 }),
    )
    .unwrap();
    let png = test_png();
    assert_eq!(captured["success"], json!(true));
    assert_eq!(captured["mimeType"], json!("image/png"));
    assert_eq!(captured["size"], json!(png.len()));
    let decoded = base64::engine::general_purpose::STANDARD
        .decode(captured["dataBase64"].as_str().unwrap())
        .unwrap();
    assert_eq!(decoded, png);
    assert_eq!(
        mock.calls(),
        vec![
            "visible:tab-1:true".to_owned(),
            "capture:tab-1".to_owned(),
            "visible:tab-1:false".to_owned(),
        ]
    );

    mock.clear_calls();
    let clipped = run(
        &manager,
        "captureBrowserGuestPage",
        json!({
            "webContentsId": 41,
            "clip": {
                "x": 10, "y": 20, "width": 100, "height": 50,
                "viewportWidth": 640, "viewportHeight": 400
            }
        }),
    )
    .unwrap();
    assert_eq!(clipped["success"], json!(true));
    assert_eq!(
        mock.calls(),
        vec![
            "visible:tab-1:true".to_owned(),
            "capture:tab-1:clip:10,20,100,50".to_owned(),
            "visible:tab-1:false".to_owned(),
        ]
    );

    mock.clear_calls();
    let out_of_view = run(
        &manager,
        "captureBrowserGuestPage",
        json!({
            "webContentsId": 41,
            "clip": {
                "x": 600, "y": 0, "width": 100, "height": 50,
                "viewportWidth": 640, "viewportHeight": 400
            }
        }),
    )
    .unwrap();
    assert_eq!(
        out_of_view,
        json!({ "success": false, "error": "clip_out_of_view" })
    );
    assert!(mock.calls().is_empty());

    let missing = run(
        &manager,
        "captureBrowserGuestPage",
        json!({ "webContentsId": 999 }),
    )
    .unwrap();
    assert_eq!(
        missing,
        json!({ "success": false, "error": "guest_not_found" })
    );

    mock.set_capture_result(Err(EngineCallError::timeout("cdp")));
    let timeout = run(
        &manager,
        "captureBrowserGuestPage",
        json!({ "webContentsId": 41 }),
    )
    .unwrap();
    assert_eq!(
        timeout,
        json!({ "success": false, "error": "capture_timeout" })
    );

    mock.set_capture_result(Err(EngineCallError::failed("cdp", "boom")));
    let failed = run(
        &manager,
        "captureBrowserGuestPage",
        json!({ "webContentsId": 41 }),
    )
    .unwrap();
    assert_eq!(
        failed,
        json!({ "success": false, "error": "capture_failed" })
    );

    let detach = run(
        &manager,
        "browserViewDetachGuest",
        json!({ "key": "tab-1", "webContentsId": 41 }),
    )
    .unwrap();
    assert_eq!(detach, json!(true));
    let stale_detach = run(
        &manager,
        "browserViewDetachGuest",
        json!({ "key": "tab-1", "webContentsId": 41 }),
    )
    .unwrap();
    assert_eq!(stale_detach, json!(false));
    let gone = run(
        &manager,
        "captureBrowserGuestPage",
        json!({ "webContentsId": 41 }),
    )
    .unwrap();
    assert_eq!(
        gone,
        json!({ "success": false, "error": "guest_not_found" })
    );
}

#[test]
fn concurrent_capture_reports_capture_in_progress() {
    let (manager, mock, _emitted) = setup(None);
    run(
        &manager,
        "browserViewReportResidency",
        report_payload("tab-1", true, true),
    )
    .unwrap();
    run(
        &manager,
        "browserViewAttachGuest",
        attach_payload("tab-1", 41),
    )
    .unwrap();
    mock.block_capture();

    let thread_manager = Arc::clone(&manager);
    let handle = std::thread::spawn(move || {
        run(
            &thread_manager,
            "captureBrowserGuestPage",
            json!({ "webContentsId": 41 }),
        )
    });
    mock.wait_capture_entered();
    let busy = run(
        &manager,
        "captureBrowserGuestPage",
        json!({ "webContentsId": 41 }),
    )
    .unwrap();
    assert_eq!(
        busy,
        json!({ "success": false, "error": "capture_in_progress" })
    );
    mock.release_capture();
    let finished = handle.join().unwrap().unwrap();
    assert_eq!(finished["success"], json!(true));
}

#[test]
fn poll_updates_tab_metadata_and_loading_and_ignores_cancelled_navigation() {
    let (manager, mock, _emitted) = setup(None);
    run(
        &manager,
        "browserViewReportResidency",
        report_payload("tab-1", true, true),
    )
    .unwrap();
    run(
        &manager,
        "browserViewAttachGuest",
        attach_payload("tab-1", 41),
    )
    .unwrap();

    mock.push_event(EngineEvent::NavigationStarted {
        key: "tab-1".to_owned(),
        url: "https://example.com/".to_owned(),
        is_redirect: false,
        cancelled: false,
    });
    manager.poll();
    {
        let inner = manager.lock_inner();
        let tab = inner.host.tab(&TabId::new("tab-1").unwrap()).unwrap();
        assert!(tab.loading);
    }

    mock.push_event(EngineEvent::SourceChanged {
        key: "tab-1".to_owned(),
        url: "https://example.com/new".to_owned(),
    });
    mock.push_event(EngineEvent::TitleChanged {
        key: "tab-1".to_owned(),
        title: "New Title".to_owned(),
    });
    mock.push_event(EngineEvent::NavigationStarted {
        key: "tab-1".to_owned(),
        url: "file:///C:/Windows/win.ini".to_owned(),
        is_redirect: false,
        cancelled: true,
    });
    mock.push_event(EngineEvent::NavigationCompleted {
        key: "tab-1".to_owned(),
        url: String::new(),
        success: false,
        http_status: Some(404),
        web_error_status: 7,
    });
    manager.poll();
    {
        let inner = manager.lock_inner();
        let tab = inner.host.tab(&TabId::new("tab-1").unwrap()).unwrap();
        assert_eq!(tab.restore_url.as_deref(), Some("https://example.com/new"));
        assert_eq!(tab.title.as_deref(), Some("New Title"));
        assert!(!tab.loading);
    }
}

#[test]
fn validate_clip_and_safe_initial_url_cover_boundaries() {
    let valid = ClipArgs {
        x: 0.0,
        y: 0.0,
        width: 640.0,
        height: 400.0,
        viewport_width: 640.0,
        viewport_height: 400.0,
    };
    assert_eq!(
        validate_clip(&valid),
        Some(CaptureClip::new(0.0, 0.0, 640.0, 400.0))
    );
    let mut zero_width = valid;
    zero_width.width = 0.0;
    assert!(validate_clip(&zero_width).is_none());
    let mut negative = valid;
    negative.x = -1.0;
    assert!(validate_clip(&negative).is_none());
    let mut overflow = valid;
    overflow.y = 360.5;
    overflow.height = 40.0;
    assert!(validate_clip(&overflow).is_some(), "half-pixel tolerance");
    overflow.y = 361.0;
    assert!(validate_clip(&overflow).is_none());
    let mut infinite = valid;
    infinite.viewport_width = f64::INFINITY;
    assert!(validate_clip(&infinite).is_none());

    assert_eq!(safe_initial_url(None), "about:blank");
    assert_eq!(safe_initial_url(Some("  ")), "about:blank");
    assert_eq!(
        safe_initial_url(Some("https://example.com/x")),
        "https://example.com/x"
    );
    assert_eq!(safe_initial_url(Some("about:blank")), "about:blank");
    assert_eq!(safe_initial_url(Some("file:///C:/x")), "about:blank");
    assert_eq!(safe_initial_url(Some("witcode-html://a/b")), "about:blank");
    assert_eq!(
        safe_initial_url(Some("https://user:pass@example.com/x")),
        "about:blank"
    );
    assert_eq!(
        safe_initial_url(Some("https://user@example.com/")),
        "about:blank"
    );
    assert_eq!(safe_initial_url(Some("https://")), "about:blank");
    assert_eq!(
        safe_initial_url(Some("https://example.com/a b")),
        "about:blank"
    );
}

#[test]
fn viewport_size_type_is_reused_from_core_contract() {
    let size = ViewportSize::new(800, 600).unwrap();
    let action = act(
        "browserViewUpdateViewport",
        json!({ "tabId": "tab-1", "viewport": { "width": 800, "height": 600 } }),
    );
    match action {
        BrowserAction::UpdateViewport(args) => {
            assert_eq!(args.viewport, Some(Some(size)));
        }
        other => panic!("unexpected action: {other:?}"),
    }
}

#[test]
fn pending_viewport_report_for_unknown_tab_is_cached_and_used_when_attaching() {
    let (manager, mock, _emitted) = setup(None);
    let result = run(
        &manager,
        "browserViewUpdateViewport",
        json!({
            "tabId": "tab-late",
            "rect": { "x": 12, "y": 34, "width": 500, "height": 360, "visible": true }
        }),
    )
    .unwrap();
    assert_eq!(result, Value::Null);
    {
        let inner = manager.lock_inner();
        let cached = inner.surfaces.get("tab-late").expect("rect cached");
        assert_eq!(cached.width, 500.0);
        assert_eq!(cached.height, 360.0);
        assert!(inner.host.tab(&TabId::new("tab-late").unwrap()).is_none());
    }

    run(
        &manager,
        "browserViewReportResidency",
        report_payload("tab-late", true, true),
    )
    .unwrap();
    let attached = run(
        &manager,
        "browserViewAttachGuest",
        attach_payload("tab-late", 51),
    )
    .unwrap();
    assert_eq!(attached, json!({ "ok": true, "guestGeneration": 1 }));
    let spec = mock
        .specs
        .lock()
        .unwrap()
        .get("tab-late")
        .cloned()
        .expect("guest created");
    assert_eq!(spec.bounds, Bounds::new(12.0, 34.0, 500.0, 360.0));
    assert_ne!(spec.bounds, Bounds::new(0.0, 0.0, 640.0, 480.0));
    assert!(
        spec.visible,
        "cached visible rect must create a visible guest"
    );
}

#[test]
fn reattaching_same_web_contents_id_to_another_tab_destroys_previous_guest() {
    let (manager, mock, _emitted) = setup(None);
    run(
        &manager,
        "browserViewReportResidency",
        report_payload("tab-a", true, true),
    )
    .unwrap();
    run(
        &manager,
        "browserViewAttachGuest",
        attach_payload("tab-a", 42),
    )
    .unwrap();
    run(
        &manager,
        "browserViewReportResidency",
        report_payload("tab-b", true, true),
    )
    .unwrap();
    mock.clear_calls();

    let attached = run(
        &manager,
        "browserViewAttachGuest",
        attach_payload("tab-b", 42),
    )
    .unwrap();
    assert_eq!(attached["ok"], json!(true));
    let calls = mock.calls();
    assert!(
        calls.iter().any(|line| line == "destroy:tab-a"),
        "previous guest must be destroyed, calls: {calls:?}"
    );
    {
        let inner = manager.lock_inner();
        assert!(!inner.session.has_guest("tab-a"));
        assert!(!inner.native_guests.contains_key("tab-a"));
        assert_eq!(inner.native_guests.get("tab-b"), Some(&42));
        assert!(inner
            .host
            .tab(&TabId::new("tab-a").unwrap())
            .and_then(|tab| tab.guest.as_ref())
            .is_none());
    }

    mock.clear_calls();
    run(
        &manager,
        "browserViewUpdateViewport",
        json!({
            "tabId": "tab-a",
            "rect": { "x": 1, "y": 2, "width": 100, "height": 100, "visible": true }
        }),
    )
    .unwrap();
    let calls = mock.calls();
    assert!(
        calls.iter().all(|line| !line.contains("tab-a")),
        "displaced tab must not receive surface calls: {calls:?}"
    );
}

#[test]
fn capture_result_is_discarded_when_guest_is_rebound_during_capture() {
    let (manager, mock, _emitted) = setup(None);
    run(
        &manager,
        "browserViewReportResidency",
        report_payload("tab-c", true, true),
    )
    .unwrap();
    run(
        &manager,
        "browserViewAttachGuest",
        attach_payload("tab-c", 61),
    )
    .unwrap();
    mock.block_capture();

    let thread_manager = Arc::clone(&manager);
    let handle = std::thread::spawn(move || {
        run(
            &thread_manager,
            "captureBrowserGuestPage",
            json!({ "webContentsId": 61 }),
        )
    });
    mock.wait_capture_entered();
    let rebound = run(
        &manager,
        "browserViewAttachGuest",
        attach_payload("tab-c", 62),
    )
    .unwrap();
    assert_eq!(rebound["ok"], json!(true));
    mock.release_capture();
    let result = handle.join().unwrap().unwrap();
    assert_eq!(
        result,
        json!({ "success": false, "error": "capture_failed" }),
        "capture from the replaced guest must not be reported as success"
    );
}

#[test]
fn report_residency_is_not_blocked_by_a_slow_attach_engine_call() {
    let (manager, mock, _emitted) = setup(None);
    run(
        &manager,
        "browserViewReportResidency",
        report_payload("tab-slow", true, true),
    )
    .unwrap();
    mock.block_create();
    let thread_manager = Arc::clone(&manager);
    let attach_handle = std::thread::spawn(move || {
        run(
            &thread_manager,
            "browserViewAttachGuest",
            attach_payload("tab-slow", 71),
        )
    });
    mock.wait_create_entered();

    let (tx, rx) = mpsc::channel();
    let query_manager = Arc::clone(&manager);
    let query = std::thread::spawn(move || {
        let result = run(
            &query_manager,
            "browserViewReportResidency",
            report_payload("tab-fast", true, true),
        );
        let has_slow = {
            let inner = query_manager.lock_inner();
            inner.session.has_guest("tab-slow")
        };
        let _ = tx.send((result.is_ok(), has_slow));
    });
    let (reported, has_slow) = rx
        .recv_timeout(Duration::from_secs(2))
        .expect("report_residency must not wait for the blocking attach engine call");
    assert!(reported);
    // The guest is published only after the engine create succeeds (attach two-phase), so a
    // blocked create must not be visible in the session yet.
    assert!(!has_slow);
    mock.release_create();
    let attached = attach_handle.join().unwrap().unwrap();
    assert_eq!(attached["ok"], json!(true));
    assert!(manager.lock_inner().session.has_guest("tab-slow"));
    query.join().unwrap();
}

#[test]
fn failed_destroy_is_retried_by_the_event_pump() {
    let (manager, mock, _emitted) = setup(None);
    run(
        &manager,
        "browserViewReportResidency",
        report_payload("tab-r", true, true),
    )
    .unwrap();
    run(
        &manager,
        "browserViewAttachGuest",
        attach_payload("tab-r", 81),
    )
    .unwrap();
    mock.fail_destroy(true);
    let closed = run(
        &manager,
        "browserViewCloseTab",
        json!({ "tabId": "tab-r", "workspaceKey": "ws-1", "sessionId": "s-1" }),
    )
    .unwrap();
    assert_eq!(closed, Value::Null);
    {
        let inner = manager.lock_inner();
        assert!(inner.session.has_guest("tab-r"));
        assert!(inner.pending_destroys.contains_key("tab-r"));
    }

    mock.fail_destroy(false);
    manager.poll();
    {
        let inner = manager.lock_inner();
        assert!(!inner.session.has_guest("tab-r"));
        assert!(!inner.pending_destroys.contains_key("tab-r"));
        assert!(!inner.native_guests.contains_key("tab-r"));
    }
    assert_eq!(
        mock.calls()
            .iter()
            .filter(|line| line.as_str() == "destroy:tab-r")
            .count(),
        2
    );
}

#[test]
fn fatal_interception_failure_destroys_guest_fail_closed() {
    let (manager, mock, _emitted) = setup(None);
    run(
        &manager,
        "browserViewReportResidency",
        report_payload("tab-i", true, true),
    )
    .unwrap();
    run(
        &manager,
        "browserViewAttachGuest",
        attach_payload("tab-i", 91),
    )
    .unwrap();

    mock.push_event(EngineEvent::InterceptionFailed {
        key: "tab-i".to_owned(),
        handler: "PermissionRequested",
        message: "SetState failed".to_owned(),
        fatal: false,
    });
    manager.poll();
    assert!(manager.lock_inner().session.has_guest("tab-i"));

    {
        let mut inner = manager.lock_inner();
        inner.pre_ready_tabs.insert("tab-i".to_owned());
        inner
            .nav_progress
            .insert("tab-i".to_owned(), Default::default());
        inner
            .agent_locks
            .insert("tab-i".to_owned(), Arc::new(Mutex::new(())));
        inner.last_activity.insert("tab-i".to_owned(), 123);
    }
    mock.push_event(EngineEvent::InterceptionFailed {
        key: "tab-i".to_owned(),
        handler: "NewWindowRequested",
        message: "SetHandled failed".to_owned(),
        fatal: true,
    });
    manager.poll();
    {
        let inner = manager.lock_inner();
        assert!(!inner.session.has_guest("tab-i"));
        assert!(!inner.native_guests.contains_key("tab-i"));
        assert!(!inner.pre_ready_tabs.contains("tab-i"));
        assert!(!inner.nav_progress.contains_key("tab-i"));
        assert!(!inner.agent_locks.contains_key("tab-i"));
        assert!(!inner.last_activity.contains_key("tab-i"));
    }
    assert!(mock.calls().iter().any(|line| line == "destroy:tab-i"));
}

#[test]
fn log_helpers_redact_url_secrets_and_control_characters() {
    assert_eq!(
        sanitize_url_for_log("https://example.com/path?token=secret#frag"),
        "https://example.com"
    );
    assert_eq!(
        sanitize_url_for_log("https://user:pass@example.com:8443/path?token=secret"),
        "https://example.com:8443"
    );
    assert_eq!(
        sanitize_url_for_log("http://127.0.0.1:8080/a?x=1"),
        "http://127.0.0.1:8080"
    );
    assert!(!sanitize_url_for_log("https://u:p@example.com/?t=secret").contains("secret"));
    assert_eq!(
        sanitize_url_for_log("file:///C:/Users/Admin/secret.txt"),
        "file:[redacted]"
    );
    assert_eq!(
        sanitize_url_for_log("https://example.com/a\nforged line"),
        "[redacted-url]"
    );
    assert_eq!(sanitize_url_for_log(""), "<empty>");
    assert_eq!(sanitize_log_text("a\nb\0c"), "a b c");
    assert_eq!(
        sanitize_log_text("load failed for https://user:pass@example.com/secret?token=abc"),
        "load failed for https://example.com"
    );
    assert_eq!(
        sanitize_log_text("open C:\\Users\\Admin\\secret.txt failed"),
        "open [path] failed"
    );
    assert_eq!(
        sanitize_log_text("see (file:///C:/Users/Admin/secret.txt)"),
        "see (file:[redacted])"
    );
    assert_eq!(
        sanitize_log_text("bad /home/user/.ssh/id_rsa"),
        "bad [path]"
    );
    assert_eq!(
        sanitize_log_text("bad \\\\server\\share\\secret.txt"),
        "bad [path]"
    );
    assert_eq!(
        sanitize_log_text("open C:\\Program Files\\Secret\\token.txt failed"),
        "open [path] failed"
    );
    assert_eq!(
        sanitize_log_text("open /home/user/My Documents/secret.txt failed"),
        "open [path] failed"
    );
    assert_eq!(
        sanitize_log_text("see (C:\\Program Files\\Secret\\token.txt)"),
        "see ([path])"
    );
    let redacted = sanitize_log_text("token=abc https://u:p@h.example/x?secret=1");
    assert!(!redacted.contains("secret"));
    assert!(!redacted.contains("token=abc https://u:p"));
}

// ---- B2 residency / events / downloads ------------------------------------------------------

fn transition_event(tab_id: &str, generation: u64, residency: &str) -> Value {
    json!({
        "tabId": tab_id,
        "workspaceKey": "ws-1",
        "sessionId": "s-1",
        "browserId": "unclaimed-iab",
        "browserGeneration": 1,
        "generation": generation,
        "residency": residency
    })
}

#[test]
fn promote_draft_tabs_upgrades_draft_tabs_and_rejects_non_drafts() {
    let store: SharedTabStore = Arc::new(MemoryTabStore::new());
    let setup = setup_with(Some(store), |_| {}, None);
    let draft_report = json!({
        "tabId": "tab-draft",
        "workspaceKey": "ws-1",
        "sessionId": "unscoped",
        "selected": true,
        "visible": true,
        "currentTask": true,
        "loading": false
    });
    run(&setup.manager, "browserViewReportResidency", draft_report).unwrap();

    let promoted = run(
        &setup.manager,
        "browserViewPromoteDraftTabs",
        json!({
            "tabIds": ["tab-draft", "tab-unknown", "tab-draft"],
            "workspaceKey": "ws-1",
            "sessionId": "s-1"
        }),
    )
    .unwrap();
    assert_eq!(promoted, json!(["tab-draft"]));
    {
        let inner = setup.manager.lock_inner();
        let tab = inner
            .host
            .tab(&TabId::new("tab-draft").unwrap())
            .expect("promoted tab");
        assert_eq!(tab.owner.session_id, "s-1");
    }

    // Promoting an already-promoted tab to the same session is a no-op.
    let again = run(
        &setup.manager,
        "browserViewPromoteDraftTabs",
        json!({
            "tabIds": ["tab-draft"],
            "workspaceKey": "ws-1",
            "sessionId": "s-1"
        }),
    )
    .unwrap();
    assert_eq!(again, json!([]));

    // Non-draft tabs cannot be moved to another session.
    let error = run(
        &setup.manager,
        "browserViewPromoteDraftTabs",
        json!({
            "tabIds": ["tab-draft"],
            "workspaceKey": "ws-1",
            "sessionId": "s-other"
        }),
    )
    .unwrap_err();
    assert!(error.contains("session mismatch"), "{error}");

    // Promoting to the unscoped draft session itself is rejected.
    let error = run(
        &setup.manager,
        "browserViewPromoteDraftTabs",
        json!({
            "tabIds": ["tab-draft"],
            "workspaceKey": "ws-1",
            "sessionId": "unscoped"
        }),
    )
    .unwrap_err();
    assert!(error.contains("unscoped"), "{error}");

    // Malformed arguments are rejected by the action parser.
    let error = parse_browser_action(
        "browserViewPromoteDraftTabs",
        &[json!({
            "tabIds": "tab-draft",
            "workspaceKey": "ws-1",
            "sessionId": "s-1"
        })],
    )
    .expect("browser method")
    .unwrap_err();
    assert!(error.contains("tabIds"), "{error}");
}

#[test]
fn budget_limit_durable_closes_oldest_unprotected_background_tab() {
    let setup = setup_with(None, |config| config.tab_limit = 1, None);
    setup_live_user_tab(&setup, "tab-a", 41);
    run(
        &setup.manager,
        "browserViewReportResidency",
        background_payload("tab-a"),
    )
    .unwrap();
    assert_eq!(
        emitted_events(&setup.emitted),
        vec![(
            "onBrowserViewSuspend".to_owned(),
            transition_event("tab-a", 0, "live-background")
        )]
    );
    setup.mock.clear_calls();
    clear_emitted(&setup.emitted);

    // Reporting a second live tab exceeds the budget: the background tab is durably closed,
    // never suspended (durable close semantics; no `onBrowserViewSuspend` for the victim).
    run(
        &setup.manager,
        "browserViewReportResidency",
        report_payload("tab-b", true, true),
    )
    .unwrap();
    assert_eq!(
        emitted_events(&setup.emitted),
        vec![(
            "onBrowserViewCloseTab".to_owned(),
            json!({ "tabId": "tab-a", "workspaceKey": "ws-1", "sessionId": "s-1" })
        )]
    );
    assert!(setup.mock.calls().contains(&"destroy:tab-a".to_owned()));
    {
        let inner = setup.manager.lock_inner();
        let tab_a = TabId::new("tab-a").unwrap();
        let tab_b = TabId::new("tab-b").unwrap();
        assert!(inner.host.tab(&tab_a).is_none());
        assert!(inner.host.is_closed(&tab_a));
        assert!(inner.host.tab(&tab_b).is_some());
        assert!(inner.residency_timers.is_empty());
        assert!(!inner.session.has_guest("tab-a"));
    }
    let _ = std::fs::remove_dir_all(&setup.data_root);
}

#[test]
fn budget_limit_never_evicts_protected_visible_tabs() {
    let setup = setup_with(None, |config| config.tab_limit = 1, None);
    setup_live_user_tab(&setup, "tab-a", 41);
    run(
        &setup.manager,
        "browserViewReportResidency",
        report_payload("tab-b", true, true),
    )
    .unwrap();
    assert!(emitted_named(&setup.emitted, "onBrowserViewCloseTab").is_empty());
    assert!(emitted_named(&setup.emitted, "onBrowserViewSuspend").is_empty());
    assert!(setup.mock.calls().is_empty());
    {
        let inner = setup.manager.lock_inner();
        assert!(inner.host.tab(&TabId::new("tab-a").unwrap()).is_some());
        assert!(inner.host.tab(&TabId::new("tab-b").unwrap()).is_some());
    }
    let _ = std::fs::remove_dir_all(&setup.data_root);
}

#[test]
fn suspend_ready_acknowledges_generation_and_destroys_guest() {
    let setup = setup_with(None, |_| {}, None);
    setup_live_user_tab(&setup, "tab-a", 41);
    run(
        &setup.manager,
        "browserViewReportResidency",
        background_payload("tab-a"),
    )
    .unwrap();
    setup.mock.clear_calls();
    clear_emitted(&setup.emitted);

    setup.manager.request_suspend("tab-a").unwrap();
    assert_eq!(
        emitted_events(&setup.emitted),
        vec![(
            "onBrowserViewSuspend".to_owned(),
            transition_event("tab-a", 1, "suspended")
        )]
    );
    assert!(!setup
        .mock
        .calls()
        .iter()
        .any(|line| line == "destroy:tab-a"));
    {
        let inner = setup.manager.lock_inner();
        let tab = inner.host.tab(&TabId::new("tab-a").unwrap()).expect("tab");
        assert!(matches!(
            tab.residency,
            ResidencyState::SuspendPending { generation: 1, .. }
        ));
        assert!(matches!(
            inner.residency_timers.get("tab-a"),
            Some(ResidencyTimer::SuspendReady { generation: 1, .. })
        ));
    }
    clear_emitted(&setup.emitted);

    assert_eq!(
        run(
            &setup.manager,
            "browserViewSuspendReady",
            json!({ "tabId": "tab-a", "generation": 1 })
        )
        .unwrap(),
        Value::Null
    );
    assert!(setup.mock.calls().contains(&"destroy:tab-a".to_owned()));
    assert!(emitted_events(&setup.emitted).is_empty());
    {
        let inner = setup.manager.lock_inner();
        let tab = inner.host.tab(&TabId::new("tab-a").unwrap()).expect("tab");
        assert!(matches!(
            tab.residency,
            ResidencyState::Suspended { generation: 1, .. }
        ));
        assert!(!inner.session.has_guest("tab-a"));
        assert!(inner.residency_timers.is_empty());
    }

    setup.mock.clear_calls();
    // Repeated, stale and unknown-tab acknowledgements are idempotent no-ops.
    for payload in [
        json!({ "tabId": "tab-a", "generation": 1 }),
        json!({ "tabId": "tab-a", "generation": 0 }),
        json!({ "tabId": "tab-missing", "generation": 1 }),
    ] {
        assert_eq!(
            run(&setup.manager, "browserViewSuspendReady", payload).unwrap(),
            Value::Null
        );
    }
    assert!(setup.mock.calls().is_empty());
    assert!(emitted_events(&setup.emitted).is_empty());
    let _ = std::fs::remove_dir_all(&setup.data_root);
}

#[test]
fn suspend_timeout_destroys_guest_without_extra_events() {
    let setup = setup_with(None, |config| config.suspend_ack_timeout_ms = 20, None);
    setup_live_user_tab(&setup, "tab-a", 41);
    run(
        &setup.manager,
        "browserViewReportResidency",
        background_payload("tab-a"),
    )
    .unwrap();
    setup.manager.request_suspend("tab-a").unwrap();
    clear_emitted(&setup.emitted);
    setup.mock.clear_calls();

    std::thread::sleep(Duration::from_millis(60));
    setup.manager.poll();
    assert!(emitted_events(&setup.emitted).is_empty());
    assert!(setup.mock.calls().contains(&"destroy:tab-a".to_owned()));
    {
        let inner = setup.manager.lock_inner();
        let tab = inner.host.tab(&TabId::new("tab-a").unwrap()).expect("tab");
        assert!(matches!(
            tab.residency,
            ResidencyState::Suspended { generation: 1, .. }
        ));
        assert!(!inner.session.has_guest("tab-a"));
        assert!(inner.residency_timers.is_empty());
    }
    let destroys = setup
        .mock
        .calls()
        .iter()
        .filter(|line| *line == "destroy:tab-a")
        .count();
    setup.manager.poll();
    let destroys_after = setup
        .mock
        .calls()
        .iter()
        .filter(|line| *line == "destroy:tab-a")
        .count();
    assert_eq!(destroys, 1);
    assert_eq!(destroys_after, 1);
    let _ = std::fs::remove_dir_all(&setup.data_root);
}

#[test]
fn ensure_resident_restores_tab_and_attach_completes_with_live_visible() {
    let setup = setup_with(None, |_| {}, None);
    setup_live_user_tab(&setup, "tab-a", 41);
    run(
        &setup.manager,
        "browserViewReportResidency",
        background_payload("tab-a"),
    )
    .unwrap();
    setup.manager.request_suspend("tab-a").unwrap();
    run(
        &setup.manager,
        "browserViewSuspendReady",
        json!({ "tabId": "tab-a", "generation": 1 }),
    )
    .unwrap();
    setup.mock.clear_calls();
    clear_emitted(&setup.emitted);

    // The renderer reports awake while suspended: flags update without a residency event.
    run(
        &setup.manager,
        "browserViewReportResidency",
        report_payload("tab-a", true, true),
    )
    .unwrap();
    assert!(emitted_events(&setup.emitted).is_empty());
    {
        let inner = setup.manager.lock_inner();
        let tab = inner.host.tab(&TabId::new("tab-a").unwrap()).expect("tab");
        assert!(tab.selected && tab.visible && tab.current_task);
        assert!(matches!(
            tab.residency,
            ResidencyState::Suspended { generation: 1, .. }
        ));
    }

    assert_eq!(
        run(
            &setup.manager,
            "browserViewEnsureResident",
            json!({ "tabId": "tab-a", "workspaceKey": "ws-1", "sessionId": "s-1" })
        )
        .unwrap(),
        Value::Null
    );
    assert_eq!(
        emitted_events(&setup.emitted),
        vec![(
            "onBrowserViewRestore".to_owned(),
            transition_event("tab-a", 2, "restoring")
        )]
    );
    {
        let inner = setup.manager.lock_inner();
        let tab = inner.host.tab(&TabId::new("tab-a").unwrap()).expect("tab");
        assert!(matches!(
            tab.residency,
            ResidencyState::Restoring { generation: 2, .. }
        ));
        assert!(matches!(
            inner.residency_timers.get("tab-a"),
            Some(ResidencyTimer::Attach { generation: 2, .. })
        ));
    }
    clear_emitted(&setup.emitted);

    let mut attach = attach_payload("tab-a", 42);
    attach["residencyGeneration"] = json!(2);
    let attached = run(&setup.manager, "browserViewAttachGuest", attach).unwrap();
    assert_eq!(attached["ok"], json!(true), "attach: {attached}");
    assert_eq!(
        emitted_events(&setup.emitted),
        vec![(
            "onBrowserViewRestore".to_owned(),
            transition_event("tab-a", 2, "live-visible")
        )]
    );
    assert!(emitted_named(&setup.emitted, "onBrowserViewReady").is_empty());
    {
        let inner = setup.manager.lock_inner();
        let tab = inner.host.tab(&TabId::new("tab-a").unwrap()).expect("tab");
        assert!(matches!(
            tab.residency,
            ResidencyState::LiveVisible { generation: 2 }
        ));
        assert!(inner.session.has_guest("tab-a"));
        assert!(inner.residency_timers.is_empty());
    }

    let error = run(
        &setup.manager,
        "browserViewEnsureResident",
        json!({ "tabId": "tab-a", "workspaceKey": "ws-1", "sessionId": "s-1" }),
    )
    .unwrap_err();
    assert!(error.contains("not suspended"), "{error}");
    let error = run(
        &setup.manager,
        "browserViewEnsureResident",
        json!({ "tabId": "tab-missing", "workspaceKey": "ws-1", "sessionId": "s-1" }),
    )
    .unwrap_err();
    assert!(error.contains("not found"), "{error}");
    let _ = std::fs::remove_dir_all(&setup.data_root);
}

#[test]
fn restore_timeout_returns_tab_to_suspended_and_allows_retry() {
    let setup = setup_with(
        None,
        |config| {
            config.suspend_ack_timeout_ms = 5_000;
            config.restore_attach_timeout_ms = 20;
        },
        None,
    );
    setup_live_user_tab(&setup, "tab-a", 41);
    run(
        &setup.manager,
        "browserViewReportResidency",
        background_payload("tab-a"),
    )
    .unwrap();
    setup.manager.request_suspend("tab-a").unwrap();
    run(
        &setup.manager,
        "browserViewSuspendReady",
        json!({ "tabId": "tab-a", "generation": 1 }),
    )
    .unwrap();
    setup.mock.clear_calls();
    clear_emitted(&setup.emitted);

    run(
        &setup.manager,
        "browserViewReportResidency",
        report_payload("tab-a", true, true),
    )
    .unwrap();
    run(
        &setup.manager,
        "browserViewEnsureResident",
        json!({ "tabId": "tab-a", "workspaceKey": "ws-1", "sessionId": "s-1" }),
    )
    .unwrap();
    assert_eq!(
        emitted_events(&setup.emitted),
        vec![(
            "onBrowserViewRestore".to_owned(),
            transition_event("tab-a", 2, "restoring")
        )]
    );
    clear_emitted(&setup.emitted);

    std::thread::sleep(Duration::from_millis(60));
    setup.manager.poll();
    assert_eq!(
        emitted_events(&setup.emitted),
        vec![(
            "onBrowserViewRestore".to_owned(),
            transition_event("tab-a", 2, "suspended")
        )]
    );
    {
        let inner = setup.manager.lock_inner();
        let tab = inner.host.tab(&TabId::new("tab-a").unwrap()).expect("tab");
        assert!(matches!(
            tab.residency,
            ResidencyState::Suspended { generation: 2, .. }
        ));
        assert!(!inner.session.has_guest("tab-a"));
        assert!(inner.residency_timers.is_empty());
    }

    clear_emitted(&setup.emitted);
    // A timed-out restore can be retried with the next generation.
    run(
        &setup.manager,
        "browserViewEnsureResident",
        json!({ "tabId": "tab-a", "workspaceKey": "ws-1", "sessionId": "s-1" }),
    )
    .unwrap();
    assert_eq!(
        emitted_events(&setup.emitted),
        vec![(
            "onBrowserViewRestore".to_owned(),
            transition_event("tab-a", 3, "restoring")
        )]
    );
    let _ = std::fs::remove_dir_all(&setup.data_root);
}

#[test]
fn restore_attach_timer_is_deferred_while_native_create_is_in_flight() {
    let setup = setup_with(
        None,
        |config| {
            config.suspend_ack_timeout_ms = 5_000;
            config.restore_attach_timeout_ms = 20;
        },
        None,
    );
    setup_live_user_tab(&setup, "tab-a", 41);
    run(
        &setup.manager,
        "browserViewReportResidency",
        background_payload("tab-a"),
    )
    .unwrap();
    setup.manager.request_suspend("tab-a").unwrap();
    run(
        &setup.manager,
        "browserViewSuspendReady",
        json!({ "tabId": "tab-a", "generation": 1 }),
    )
    .unwrap();
    setup.mock.clear_calls();
    clear_emitted(&setup.emitted);
    run(
        &setup.manager,
        "browserViewReportResidency",
        report_payload("tab-a", true, true),
    )
    .unwrap();
    run(
        &setup.manager,
        "browserViewEnsureResident",
        json!({ "tabId": "tab-a", "workspaceKey": "ws-1", "sessionId": "s-1" }),
    )
    .unwrap();
    assert_eq!(
        emitted_events(&setup.emitted),
        vec![(
            "onBrowserViewRestore".to_owned(),
            transition_event("tab-a", 2, "restoring")
        )]
    );
    clear_emitted(&setup.emitted);

    // Block the native create off-lock and let the restore attach deadline pass while it is
    // still in flight. The event pump must defer the expiry instead of forcing the tab back to
    // suspended underneath the attach that is completing it.
    setup.mock.block_create();
    let thread_manager = Arc::clone(&setup.manager);
    let attach_handle = std::thread::spawn(move || {
        let mut attach = attach_payload("tab-a", 42);
        attach["residencyGeneration"] = json!(2);
        run(&thread_manager, "browserViewAttachGuest", attach)
    });
    setup.mock.wait_create_entered();
    std::thread::sleep(Duration::from_millis(60));
    setup.manager.poll();
    {
        let inner = setup.manager.lock_inner();
        let tab = inner.host.tab(&TabId::new("tab-a").unwrap()).expect("tab");
        assert!(matches!(
            tab.residency,
            ResidencyState::Restoring { generation: 2, .. }
        ));
        assert!(matches!(
            inner.residency_timers.get("tab-a"),
            Some(ResidencyTimer::Attach { generation: 2, .. })
        ));
        assert!(inner.attaching.contains("tab-a"));
    }
    assert!(
        emitted_events(&setup.emitted).is_empty(),
        "deferred timer must not emit a suspended transition: {:?}",
        emitted_events(&setup.emitted)
    );

    setup.mock.release_create();
    let attached = attach_handle.join().unwrap().unwrap();
    assert_eq!(attached["ok"], json!(true), "attach: {attached}");
    assert_eq!(
        emitted_events(&setup.emitted),
        vec![(
            "onBrowserViewRestore".to_owned(),
            transition_event("tab-a", 2, "live-visible")
        )],
        "attach must emit live-visible and never a preceding suspended transition"
    );
    {
        let inner = setup.manager.lock_inner();
        let tab = inner.host.tab(&TabId::new("tab-a").unwrap()).expect("tab");
        assert!(matches!(
            tab.residency,
            ResidencyState::LiveVisible { generation: 2 }
        ));
        assert!(inner.session.has_guest("tab-a"));
        assert!(!inner.attaching.contains("tab-a"));
        assert!(inner.residency_timers.is_empty());
    }
    let _ = std::fs::remove_dir_all(&setup.data_root);
}

#[test]
fn failed_native_create_keeps_restore_timer_and_next_poll_returns_to_suspended() {
    let setup = setup_with(
        None,
        |config| {
            config.suspend_ack_timeout_ms = 5_000;
            config.restore_attach_timeout_ms = 20;
        },
        None,
    );
    setup_live_user_tab(&setup, "tab-a", 41);
    run(
        &setup.manager,
        "browserViewReportResidency",
        background_payload("tab-a"),
    )
    .unwrap();
    setup.manager.request_suspend("tab-a").unwrap();
    run(
        &setup.manager,
        "browserViewSuspendReady",
        json!({ "tabId": "tab-a", "generation": 1 }),
    )
    .unwrap();
    setup.mock.clear_calls();
    clear_emitted(&setup.emitted);
    run(
        &setup.manager,
        "browserViewReportResidency",
        report_payload("tab-a", true, true),
    )
    .unwrap();
    run(
        &setup.manager,
        "browserViewEnsureResident",
        json!({ "tabId": "tab-a", "workspaceKey": "ws-1", "sessionId": "s-1" }),
    )
    .unwrap();
    assert_eq!(
        emitted_events(&setup.emitted),
        vec![(
            "onBrowserViewRestore".to_owned(),
            transition_event("tab-a", 2, "restoring")
        )]
    );
    clear_emitted(&setup.emitted);

    setup.mock.block_create();
    let thread_manager = Arc::clone(&setup.manager);
    let attach_handle = std::thread::spawn(move || {
        let mut attach = attach_payload("tab-a", 42);
        attach["residencyGeneration"] = json!(2);
        run(&thread_manager, "browserViewAttachGuest", attach)
    });
    setup.mock.wait_create_entered();
    std::thread::sleep(Duration::from_millis(60));
    setup.manager.poll();
    {
        let inner = setup.manager.lock_inner();
        let tab = inner.host.tab(&TabId::new("tab-a").unwrap()).expect("tab");
        assert!(matches!(
            tab.residency,
            ResidencyState::Restoring { generation: 2, .. }
        ));
        assert!(matches!(
            inner.residency_timers.get("tab-a"),
            Some(ResidencyTimer::Attach { generation: 2, .. })
        ));
        assert!(inner.attaching.contains("tab-a"));
    }
    assert!(emitted_events(&setup.emitted).is_empty());

    // The blocked native create now fails; the attach exits and clears the in-flight marker
    // while the host state and attach timer remain untouched.
    setup.mock.fail_create(true);
    setup.mock.release_create();
    let error = attach_handle.join().unwrap().unwrap_err();
    assert!(
        error.contains("failed to create native browser guest"),
        "{error}"
    );
    {
        let inner = setup.manager.lock_inner();
        assert!(!inner.attaching.contains("tab-a"));
        assert!(!inner.session.has_guest("tab-a"));
        let tab = inner.host.tab(&TabId::new("tab-a").unwrap()).expect("tab");
        assert!(matches!(
            tab.residency,
            ResidencyState::Restoring { generation: 2, .. }
        ));
        assert!(matches!(
            inner.residency_timers.get("tab-a"),
            Some(ResidencyTimer::Attach { generation: 2, .. })
        ));
    }
    assert!(emitted_events(&setup.emitted).is_empty());

    // The deadline already passed during the failed create; the next poll expires the preserved
    // timer and falls back to suspended so the renderer can retry with the next generation.
    setup.manager.poll();
    assert_eq!(
        emitted_events(&setup.emitted),
        vec![(
            "onBrowserViewRestore".to_owned(),
            transition_event("tab-a", 2, "suspended")
        )]
    );
    {
        let inner = setup.manager.lock_inner();
        let tab = inner.host.tab(&TabId::new("tab-a").unwrap()).expect("tab");
        assert!(matches!(
            tab.residency,
            ResidencyState::Suspended { generation: 2, .. }
        ));
        assert!(!inner.session.has_guest("tab-a"));
        assert!(inner.attaching.is_empty());
        assert!(inner.residency_timers.is_empty());
    }
    setup.mock.fail_create(false);
    let _ = std::fs::remove_dir_all(&setup.data_root);
}

#[test]
fn operation_and_visibility_events_match_contract_payloads() {
    let setup = setup_with(None, |_| {}, None);
    let manager = &setup.manager;
    run(
        manager,
        "browserViewReportResidency",
        report_payload("tab-1", true, true),
    )
    .unwrap();
    clear_emitted(&setup.emitted);

    manager.emit_browser_operation(BrowserViewOperationPayload {
        workspace_key: "ws-1".to_owned(),
        remote_session_id: None,
        session_id: "s-1".to_owned(),
        tab_id: "tab-1".to_owned(),
        browser_id: "unclaimed-iab".to_owned(),
        browser_generation: 1,
        resets_resize_baseline: true,
    });
    assert_eq!(
        emitted_events(&setup.emitted),
        vec![(
            "onBrowserViewOperation".to_owned(),
            json!({
                "workspaceKey": "ws-1",
                "sessionId": "s-1",
                "tabId": "tab-1",
                "browserId": "unclaimed-iab",
                "browserGeneration": 1,
                "resetsResizeBaseline": true
            })
        )]
    );

    let op = |resets: bool| {
        json!({
            "workspaceKey": "ws-1",
            "sessionId": "s-1",
            "tabId": "tab-1",
            "browserId": "unclaimed-iab",
            "browserGeneration": 1,
            "resetsResizeBaseline": resets
        })
    };
    let expect_op = |command: Value, result: Option<Value>, resets: bool| {
        clear_emitted(&setup.emitted);
        assert!(
            manager.emit_browser_operation_for_command(&command, result.as_ref()),
            "expected operation event for {command}"
        );
        assert_eq!(
            emitted_events(&setup.emitted),
            vec![("onBrowserViewOperation".to_owned(), op(resets))]
        );
    };
    expect_op(
        json!({ "method": "browserVisibilitySet", "visible": true, "tabId": "tab-1" }),
        None,
        true,
    );
    expect_op(
        json!({ "method": "browserVisibilitySet", "visible": false, "tabId": "tab-1" }),
        None,
        false,
    );
    expect_op(
        json!({ "method": "navigate" }),
        Some(json!({ "ok": true, "meta": { "tabId": "tab-1" }, "tab": { "tabId": "tab-other" } })),
        false,
    );
    expect_op(
        json!({ "method": "newTab", "tabId": "" }),
        Some(json!({ "ok": true, "tab": { "tabId": "tab-1" } })),
        true,
    );
    expect_op(
        json!({ "method": "navigate", "tabId": "tab-1" }),
        Some(json!({ "ok": false })),
        false,
    );

    clear_emitted(&setup.emitted);
    assert!(!manager.emit_browser_operation_for_command(
        &json!({ "method": "navigate" }),
        Some(&json!({ "ok": false, "meta": { "tabId": "tab-1" } })),
    ));
    assert!(!manager.emit_browser_operation_for_command(
        &json!({ "method": "navigate" }),
        Some(&json!({ "ok": true, "meta": { "tabId": "tab-missing" } })),
    ));
    assert!(emitted_events(&setup.emitted).is_empty());

    let owner = OwnerScope::new("test-window", "ws-1", None, "s-1").unwrap();
    clear_emitted(&setup.emitted);
    manager
        .emit_browser_visibility(false, &owner, Some("tab-1"))
        .unwrap();
    assert_eq!(
        emitted_events(&setup.emitted),
        vec![(
            "onBrowserViewVisibility".to_owned(),
            json!({
                "visible": false,
                "workspaceKey": "ws-1",
                "sessionId": "s-1",
                "tabId": "tab-1",
                "browserId": "unclaimed-iab",
                "browserGeneration": 1
            })
        )]
    );
    clear_emitted(&setup.emitted);
    manager.emit_browser_visibility(true, &owner, None).unwrap();
    assert_eq!(
        emitted_events(&setup.emitted),
        vec![(
            "onBrowserViewVisibility".to_owned(),
            json!({
                "visible": true,
                "workspaceKey": "ws-1",
                "sessionId": "s-1",
                "browserId": "unclaimed-iab",
                "browserGeneration": 1
            })
        )]
    );

    // Absent remote session: remoteSessionId is omitted from the payload.
    let remote_report = json!({
        "tabId": "tab-remote",
        "workspaceKey": "ws-1",
        "remoteSessionId": "rs-1",
        "sessionId": "s-1",
        "selected": true,
        "visible": true,
        "currentTask": true,
        "loading": false
    });
    run(manager, "browserViewReportResidency", remote_report).unwrap();
    clear_emitted(&setup.emitted);
    let remote_owner =
        OwnerScope::new("test-window", "ws-1", Some("rs-1".to_owned()), "s-1").unwrap();
    manager
        .emit_browser_visibility(false, &remote_owner, Some("tab-remote"))
        .unwrap();
    assert_eq!(
        emitted_events(&setup.emitted),
        vec![(
            "onBrowserViewVisibility".to_owned(),
            json!({
                "visible": false,
                "workspaceKey": "ws-1",
                "remoteSessionId": "rs-1",
                "sessionId": "s-1",
                "tabId": "tab-remote",
                "browserId": "unclaimed-iab",
                "browserGeneration": 1
            })
        )]
    );

    let wrong_owner = OwnerScope::new("other-window", "ws-1", None, "s-1").unwrap();
    let error = manager
        .emit_browser_visibility(false, &wrong_owner, Some("tab-1"))
        .unwrap_err();
    assert!(error.contains("not owned"), "{error}");
    let error = manager
        .emit_browser_visibility(false, &owner, Some("tab-missing"))
        .unwrap_err();
    assert!(error.contains("not found"), "{error}");
    let no_tab_owner = OwnerScope::new("test-window", "ws-1", None, "s-2").unwrap();
    let error = manager
        .emit_browser_visibility(false, &no_tab_owner, None)
        .unwrap_err();
    assert!(error.contains("no browser tab"), "{error}");
    let _ = std::fs::remove_dir_all(&setup.data_root);
}

#[test]
fn ready_event_emitted_once_on_first_agent_tab_attach_and_not_on_failed_create() {
    let setup = setup_with(None, |_| {}, None);
    create_agent_tab(&setup.manager, "tab-agent");
    clear_emitted(&setup.emitted);

    let attached = run(
        &setup.manager,
        "browserViewAttachGuest",
        attach_payload("tab-agent", 61),
    )
    .unwrap();
    assert_eq!(attached["ok"], json!(true), "attach: {attached}");
    assert_eq!(
        emitted_events(&setup.emitted),
        vec![
            (
                "onBrowserViewReady".to_owned(),
                json!({
                    "workspaceKey": "ws-1",
                    "sessionId": "s-1",
                    "tabId": "tab-agent",
                    "browserId": "iab:1",
                    "browserGeneration": 1,
                    "loading": false
                })
            ),
            (
                "onBrowserViewState".to_owned(),
                json!({
                    "workspaceKey": "ws-1",
                    "sessionId": "s-1",
                    "tabId": "tab-agent",
                    "browserId": "iab:1",
                    "browserGeneration": 1,
                    "activate": true,
                    "loading": false,
                    "canGoBack": false,
                    "canGoForward": false
                })
            )
        ]
    );

    clear_emitted(&setup.emitted);
    let again = run(
        &setup.manager,
        "browserViewAttachGuest",
        attach_payload("tab-agent", 61),
    )
    .unwrap();
    assert_eq!(again["ok"], json!(true), "reattach: {again}");
    assert!(emitted_events(&setup.emitted).is_empty());

    create_agent_tab(&setup.manager, "tab-agent-fail");
    clear_emitted(&setup.emitted);
    setup.mock.fail_create(true);
    let error = run(
        &setup.manager,
        "browserViewAttachGuest",
        attach_payload("tab-agent-fail", 62),
    )
    .unwrap_err();
    setup.mock.fail_create(false);
    assert!(
        error.contains("failed to create native browser guest"),
        "{error}"
    );
    assert!(emitted_named(&setup.emitted, "onBrowserViewReady").is_empty());
    assert!(emitted_named(&setup.emitted, "onBrowserViewState").is_empty());
    assert!(emitted_events(&setup.emitted).is_empty());
    let _ = std::fs::remove_dir_all(&setup.data_root);
}

#[test]
fn download_agent_allow_creates_unique_paths_and_emits_download_started() {
    let setup = setup_with(None, |_| {}, None);
    setup_agent_tab_with_guest(&setup, "tab-agent", 61);
    let url = "http://127.0.0.1:8080/file.txt";
    let tab_dir = setup.data_root.join("downloads").join("tab-agent");
    std::fs::create_dir_all(&tab_dir).unwrap();
    // An existing file with the suggested name forces the `-1` suffix.
    std::fs::write(tab_dir.join("report.txt"), b"existing").unwrap();

    setup
        .mock
        .push_download_starting("tab-agent", 7, url, "report.txt", "text/plain", Some(10));
    setup
        .mock
        .push_download_starting("tab-agent", 8, url, "other.txt", "text/plain", Some(10));
    setup.manager.poll();

    assert_eq!(
        setup.mock.download_resolves(),
        vec![
            (
                "tab-agent".to_owned(),
                7,
                DownloadResolve::AllowToPath(tab_dir.join("report-1.txt"))
            ),
            (
                "tab-agent".to_owned(),
                8,
                DownloadResolve::AllowToPath(tab_dir.join("other.txt"))
            ),
        ]
    );
    assert_eq!(
        emitted_events(&setup.emitted),
        vec![
            (
                "onBrowserViewDownloadStarted".to_owned(),
                json!({ "webContentsId": 61, "urls": [url] })
            ),
            (
                "onBrowserViewDownloadStarted".to_owned(),
                json!({ "webContentsId": 61, "urls": [url] })
            ),
        ]
    );
    {
        let inner = setup.manager.lock_inner();
        assert_eq!(inner.pending_downloads.len(), 2);
        assert!(inner.pending_downloads.contains_key(&7));
        assert!(inner.pending_downloads.contains_key(&8));
        let records: Vec<_> = inner.host.downloads().records().cloned().collect();
        assert_eq!(records.len(), 2);
        assert!(records
            .iter()
            .all(|record| record.state == DownloadState::Pending && record.path.is_none()));
        assert_eq!(
            inner
                .host
                .tab(&TabId::new("tab-agent").unwrap())
                .unwrap()
                .browser_id,
            "iab:1"
        );
    }
    let _ = std::fs::remove_dir_all(&setup.data_root);
}

#[test]
fn download_agent_rejects_dangerous_too_large_and_disallowed_urls() {
    let setup = setup_with(None, |_| {}, None);
    setup_agent_tab_with_guest(&setup, "tab-agent", 61);
    setup.mock.push_download_starting(
        "tab-agent",
        20,
        "http://127.0.0.1:8080/evil.exe",
        "evil.exe",
        "application/octet-stream",
        Some(10),
    );
    setup.mock.push_download_starting(
        "tab-agent",
        21,
        "http://127.0.0.1:8080/big.bin",
        "big.bin",
        "application/octet-stream",
        Some(6 * 1024 * 1024),
    );
    setup.mock.push_download_starting(
        "tab-agent",
        22,
        "file:///C:/secret.txt",
        "secret.txt",
        "text/plain",
        Some(10),
    );
    setup.mock.push_download_starting(
        "tab-agent",
        23,
        "http://127.0.0.1:8080/installer.bin",
        "installer.bin",
        "application/x-msdownload",
        Some(10),
    );
    setup.manager.poll();

    assert_eq!(
        setup.mock.download_resolves(),
        vec![
            ("tab-agent".to_owned(), 20, DownloadResolve::Cancel),
            ("tab-agent".to_owned(), 21, DownloadResolve::Cancel),
            ("tab-agent".to_owned(), 22, DownloadResolve::Cancel),
            ("tab-agent".to_owned(), 23, DownloadResolve::Cancel),
        ]
    );
    assert!(emitted_events(&setup.emitted).is_empty());
    {
        let inner = setup.manager.lock_inner();
        assert!(inner.pending_downloads.is_empty());
        assert_eq!(inner.host.downloads().records().count(), 0);
    }
    // Rejected starts never create the agent download directory or files.
    assert!(!setup.data_root.join("downloads").exists());
    let _ = std::fs::remove_dir_all(&setup.data_root);
}

#[test]
fn download_human_save_accepts_valid_path_and_cancels_when_dismissed_or_illegal() {
    let (setup, queue) = setup_with_responder_queue(|_| {});
    setup_live_user_tab(&setup, "tab-u", 41);
    let save_dir = test_dir("save");
    let raw = save_dir.join("report.txt");
    let expected = validate_user_save_path(raw.to_str().unwrap(), &[]).unwrap();
    let url = "http://127.0.0.1:8080/file.txt";

    setup
        .mock
        .push_download_starting("tab-u", 7, url, "report.txt", "text/plain", Some(10));
    setup.manager.poll();
    assert_eq!(
        emitted_events(&setup.emitted),
        vec![(
            "onBrowserViewDownloadStarted".to_owned(),
            json!({ "webContentsId": 41, "urls": [url] })
        )]
    );
    assert_eq!(queue.lock().unwrap().len(), 1);
    assert!(setup.mock.download_resolves().is_empty());
    {
        let inner = setup.manager.lock_inner();
        assert_eq!(
            inner
                .host
                .downloads()
                .pending_save_count(&TabId::new("tab-u").unwrap()),
            1
        );
        assert!(inner.pending_downloads.contains_key(&7));
    }
    pop_responder(&queue)(Some(raw.clone()));
    assert_eq!(
        setup.mock.download_resolves(),
        vec![(
            "tab-u".to_owned(),
            7,
            DownloadResolve::AllowToPath(expected)
        )]
    );
    {
        let inner = setup.manager.lock_inner();
        assert_eq!(inner.host.downloads().pending_save_total(), 0);
        assert!(inner.pending_downloads.is_empty());
    }
    clear_emitted(&setup.emitted);

    // Dismissing the save dialog cancels the download.
    setup
        .mock
        .push_download_starting("tab-u", 8, url, "cancel.txt", "text/plain", Some(10));
    setup.manager.poll();
    assert_eq!(queue.lock().unwrap().len(), 1);
    pop_responder(&queue)(None);
    assert_eq!(
        setup.mock.download_resolves().last(),
        Some(&("tab-u".to_owned(), 8, DownloadResolve::Cancel))
    );
    assert!(setup.manager.lock_inner().pending_downloads.is_empty());
    clear_emitted(&setup.emitted);

    // A destination inside the browser data root is rejected fail-closed.
    std::fs::create_dir_all(&setup.data_root).unwrap();
    let forbidden = setup.data_root.join("inside.txt");
    setup
        .mock
        .push_download_starting("tab-u", 9, url, "inside.txt", "text/plain", Some(10));
    setup.manager.poll();
    pop_responder(&queue)(Some(forbidden.clone()));
    assert_eq!(
        setup.mock.download_resolves().last(),
        Some(&("tab-u".to_owned(), 9, DownloadResolve::Cancel))
    );
    assert!(!forbidden.exists());
    assert_eq!(
        setup
            .manager
            .lock_inner()
            .host
            .downloads()
            .pending_save_total(),
        0
    );
    clear_emitted(&setup.emitted);

    // Dangerous executable: the human dialog still runs (event emitted); cancel keeps it safe.
    setup.mock.push_download_starting(
        "tab-u",
        10,
        "http://127.0.0.1:8080/evil.exe",
        "evil.exe",
        "application/octet-stream",
        Some(10),
    );
    setup.manager.poll();
    assert_eq!(
        emitted_named(&setup.emitted, "onBrowserViewDownloadStarted").len(),
        1
    );
    pop_responder(&queue)(None);
    assert_eq!(
        setup.mock.download_resolves().last(),
        Some(&("tab-u".to_owned(), 10, DownloadResolve::Cancel))
    );
    assert!(!save_dir.join("evil.exe").exists());
    let _ = std::fs::remove_dir_all(&save_dir);
    let _ = std::fs::remove_dir_all(&setup.data_root);
}

#[test]
fn download_human_save_timeout_cancels_and_ignores_late_dialog_answer() {
    let (setup, queue) = setup_with_responder_queue(|config| config.human_save_timeout_ms = 20);
    setup_live_user_tab(&setup, "tab-u", 41);
    let url = "http://127.0.0.1:8080/file.txt";
    setup
        .mock
        .push_download_starting("tab-u", 30, url, "slow.txt", "text/plain", Some(10));
    setup.manager.poll();
    assert_eq!(queue.lock().unwrap().len(), 1);
    assert!(setup.mock.download_resolves().is_empty());
    {
        let inner = setup.manager.lock_inner();
        assert!(inner.pending_downloads.contains_key(&30));
        assert_eq!(inner.host.downloads().pending_save_total(), 1);
    }

    std::thread::sleep(Duration::from_millis(60));
    setup.manager.poll();
    assert_eq!(
        setup.mock.download_resolves(),
        vec![("tab-u".to_owned(), 30, DownloadResolve::Cancel)]
    );
    {
        let inner = setup.manager.lock_inner();
        assert!(inner.pending_downloads.is_empty());
        assert_eq!(inner.host.downloads().pending_save_total(), 0);
    }

    // A late answer from the abandoned dialog must not resolve the engine download again.
    let save_dir = test_dir("late-save");
    pop_responder(&queue)(Some(save_dir.join("late.txt")));
    assert_eq!(setup.mock.download_resolves().len(), 1);
    let _ = std::fs::remove_dir_all(&save_dir);
    let _ = std::fs::remove_dir_all(&setup.data_root);
}

#[test]
fn download_progress_enforces_size_limit_cleans_up_and_close_tab_cancels_pending() {
    let setup = setup_with(None, |_| {}, None);
    setup_agent_tab_with_guest(&setup, "tab-agent", 61);
    let url = "http://127.0.0.1:8080/stream.bin";

    setup.mock.push_download_starting(
        "tab-agent",
        1,
        url,
        "stream.bin",
        "application/octet-stream",
        None,
    );
    setup.manager.poll();
    assert_eq!(setup.mock.download_resolves().len(), 1);
    assert!(matches!(
        setup.mock.download_resolves()[0].2,
        DownloadResolve::AllowToPath(_)
    ));
    setup
        .mock
        .push_download_progress("tab-agent", 1, 6 * 1024 * 1024, None, false, false, None);
    setup.manager.poll();
    assert_eq!(
        setup.mock.download_resolves().last(),
        Some(&("tab-agent".to_owned(), 1, DownloadResolve::Cancel))
    );
    {
        let inner = setup.manager.lock_inner();
        assert!(!inner.pending_downloads.contains_key(&1));
        let record = inner
            .host
            .downloads()
            .record(1)
            .cloned()
            .expect("agent record 1");
        assert_eq!(record.state, DownloadState::Failed);
        assert_eq!(record.error, Some(DownloadFailure::TooLarge));
    }

    // Completing a download removes its pending entry without canceling.
    setup.mock.push_download_starting(
        "tab-agent",
        2,
        url,
        "ok.bin",
        "application/octet-stream",
        Some(100),
    );
    setup.manager.poll();
    // Terminal Completed requires a real file inside {data_root}/downloads; create the reserved
    // target so verification succeeds instead of failing the record.
    let path_for_2 = {
        let inner = setup.manager.lock_inner();
        inner
            .pending_downloads
            .get(&2)
            .and_then(|pending| pending.path.clone())
            .expect("download 2 reserves a path")
    };
    std::fs::write(&path_for_2, b"ok").unwrap();
    setup
        .mock
        .push_download_progress("tab-agent", 2, 50, Some(100), false, false, None);
    setup.manager.poll();
    assert!(setup
        .manager
        .lock_inner()
        .pending_downloads
        .contains_key(&2));
    setup
        .mock
        .push_download_progress("tab-agent", 2, 100, Some(100), true, false, None);
    setup.manager.poll();
    assert!(setup
        .mock
        .download_resolves()
        .iter()
        .all(|(_, id, resolve)| *id != 2 || !matches!(resolve, DownloadResolve::Cancel)));
    {
        let inner = setup.manager.lock_inner();
        assert!(inner.pending_downloads.is_empty());
        let record = inner
            .host
            .downloads()
            .record(2)
            .cloned()
            .expect("agent record 2");
        assert_eq!(record.state, DownloadState::Completed);
    }

    // Closing a tab cancels its in-flight agent download.
    setup.mock.push_download_starting(
        "tab-agent",
        3,
        url,
        "pending.bin",
        "application/octet-stream",
        Some(1000),
    );
    setup.manager.poll();
    assert!(setup
        .manager
        .lock_inner()
        .pending_downloads
        .contains_key(&3));
    run(
        &setup.manager,
        "browserViewCloseTab",
        json!({ "tabId": "tab-agent", "workspaceKey": "ws-1", "sessionId": "s-1" }),
    )
    .unwrap();
    assert_eq!(
        setup.mock.download_resolves().last(),
        Some(&("tab-agent".to_owned(), 3, DownloadResolve::Cancel))
    );
    assert!(setup.manager.lock_inner().pending_downloads.is_empty());
    let _ = std::fs::remove_dir_all(&setup.data_root);
}

#[test]
fn close_tab_cancels_pending_human_save_and_ignores_late_answer() {
    let (setup, queue) = setup_with_responder_queue(|_| {});
    setup_live_user_tab(&setup, "tab-u", 41);
    let url = "http://127.0.0.1:8080/file.txt";
    setup
        .mock
        .push_download_starting("tab-u", 40, url, "pending.txt", "text/plain", Some(10));
    setup.manager.poll();
    assert_eq!(
        setup
            .manager
            .lock_inner()
            .host
            .downloads()
            .pending_save_total(),
        1
    );
    setup.mock.clear_calls();
    clear_emitted(&setup.emitted);

    run(
        &setup.manager,
        "browserViewCloseTab",
        json!({ "tabId": "tab-u", "workspaceKey": "ws-1", "sessionId": "s-1" }),
    )
    .unwrap();
    assert_eq!(
        emitted_events(&setup.emitted),
        vec![(
            "onBrowserViewCloseTab".to_owned(),
            json!({ "tabId": "tab-u", "workspaceKey": "ws-1", "sessionId": "s-1" })
        )]
    );
    assert_eq!(
        setup.mock.download_resolves(),
        vec![("tab-u".to_owned(), 40, DownloadResolve::Cancel)]
    );
    assert!(setup.mock.calls().contains(&"destroy:tab-u".to_owned()));
    {
        let inner = setup.manager.lock_inner();
        assert!(inner.pending_downloads.is_empty());
        assert_eq!(inner.host.downloads().pending_save_total(), 0);
    }

    // A late answer from the closed tab's abandoned dialog must not resolve again.
    let save_dir = test_dir("closed-save");
    pop_responder(&queue)(Some(save_dir.join("x.txt")));
    assert_eq!(setup.mock.download_resolves().len(), 1);
    let _ = std::fs::remove_dir_all(&save_dir);
    let _ = std::fs::remove_dir_all(&setup.data_root);
}

#[test]
fn download_human_pending_save_limit_rejects_fifth_dialog() {
    let (setup, queue) = setup_with_responder_queue(|_| {});
    setup_live_user_tab(&setup, "tab-u", 41);
    let url = "http://127.0.0.1:8080/file.txt";
    for index in 0..5u64 {
        setup.mock.push_download_starting(
            "tab-u",
            50 + index,
            url,
            &format!("file-{index}.txt"),
            "text/plain",
            Some(10),
        );
    }
    setup.manager.poll();
    assert_eq!(
        emitted_named(&setup.emitted, "onBrowserViewDownloadStarted").len(),
        4
    );
    assert_eq!(queue.lock().unwrap().len(), 4);
    assert_eq!(
        setup.mock.download_resolves(),
        vec![("tab-u".to_owned(), 54, DownloadResolve::Cancel)]
    );
    {
        let inner = setup.manager.lock_inner();
        assert_eq!(inner.pending_downloads.len(), 4);
        assert_eq!(
            inner
                .host
                .downloads()
                .pending_save_count(&TabId::new("tab-u").unwrap()),
            4
        );
        assert_eq!(inner.host.downloads().pending_save_total(), 4);
    }
    let _ = std::fs::remove_dir_all(&setup.data_root);
}

// ---- G8 B3: permissions / site permissions / preview source ---------------------------------

fn permission_prompts(emitted: &Emitted) -> Vec<Value> {
    emitted_named(emitted, "onEmbeddedBrowserPermissionPrompt")
}

fn push_permission(setup: &Setup, key: &str, request_id: u64, kind: i32, uri: &str) {
    setup
        .mock
        .push_permission_requested(key, request_id, kind, uri);
    setup.manager.poll();
}

fn last_prompt(emitted: &Emitted) -> Value {
    permission_prompts(emitted)
        .last()
        .cloned()
        .expect("permission prompt emitted")
}

fn resolve_prompt(
    manager: &BrowserManager,
    request_id: &str,
    action: &str,
) -> Result<Value, String> {
    run(
        manager,
        "resolveEmbeddedBrowserPermissionPrompt",
        json!({
            "requestId": request_id,
            "resolution": { "action": action }
        }),
    )
}

fn site_permissions(setup: &Setup) -> Value {
    run(
        &setup.manager,
        "getEmbeddedBrowserSitePermissions",
        json!({}),
    )
    .unwrap()
}

#[test]
fn permission_prompt_asks_and_emits_contract_payload() {
    let setup = setup_with(None, |_| {}, None);
    setup_live_user_tab(&setup, "tab-u", 41);
    push_permission(&setup, "tab-u", 7, 4, "http://127.0.0.1:1234/page");

    let prompts = permission_prompts(&setup.emitted);
    assert_eq!(prompts.len(), 1);
    let payload = &prompts[0];
    let request_id = payload["requestId"].as_str().expect("requestId");
    let parsed = uuid::Uuid::parse_str(request_id).expect("requestId is a UUID");
    assert_eq!(parsed.get_version_num(), 4);
    assert_eq!(
        payload,
        &json!({
            "requestId": request_id,
            "kind": "permission",
            "origin": "http://127.0.0.1:1234",
            "permission": "notifications",
            "guestWebContentsId": 41
        })
    );
    assert!(
        setup.mock.permission_resolves().is_empty(),
        "prompt must wait for the user"
    );
    {
        let inner = setup.manager.lock_inner();
        assert_eq!(inner.pending_permissions.len(), 1);
        let pending = inner.pending_permissions.values().next().unwrap();
        assert!(pending.deadline_ms > 0);
        assert_eq!(pending.entries.len(), 1);
        assert_eq!(pending.entries[0].engine_request_id, 7);
    }
    let _ = std::fs::remove_dir_all(&setup.data_root);
}

#[test]
fn permission_allow_session_allows_for_visit_without_persisting() {
    let setup = setup_with(None, |_| {}, None);
    setup_live_user_tab(&setup, "tab-u", 41);
    push_permission(&setup, "tab-u", 7, 4, "http://127.0.0.1:1234/page");
    let request_id = last_prompt(&setup.emitted)["requestId"]
        .as_str()
        .unwrap()
        .to_owned();
    clear_emitted(&setup.emitted);

    assert_eq!(
        resolve_prompt(&setup.manager, &request_id, "allow-session").unwrap(),
        Value::Null
    );
    assert_eq!(
        setup.mock.permission_resolves(),
        vec![("tab-u".to_owned(), 7, true)]
    );
    assert_eq!(site_permissions(&setup), json!({}));

    // Same visit: the next request is allowed immediately without prompting.
    push_permission(&setup, "tab-u", 8, 4, "http://127.0.0.1:1234/other");
    assert!(permission_prompts(&setup.emitted).is_empty());
    assert_eq!(
        setup.mock.permission_resolves(),
        vec![("tab-u".to_owned(), 7, true), ("tab-u".to_owned(), 8, true)]
    );
    {
        let inner = setup.manager.lock_inner();
        assert!(inner.pending_permissions.is_empty());
        let visit = inner
            .visit_permissions
            .get(&TabId::new("tab-u").unwrap())
            .expect("visit permissions");
        assert_eq!(
            visit.get(
                "http://127.0.0.1:1234",
                &PermissionKey::new("notifications").unwrap()
            ),
            Some(PermissionState::Allow)
        );
    }
    let _ = std::fs::remove_dir_all(&setup.data_root);
}

#[test]
fn permission_allow_always_persists_and_immediate_allows_later_requests() {
    let setup = setup_with(None, |_| {}, None);
    setup_live_user_tab(&setup, "tab-u", 41);
    push_permission(&setup, "tab-u", 7, 4, "http://127.0.0.1:1234/page");
    let request_id = last_prompt(&setup.emitted)["requestId"]
        .as_str()
        .unwrap()
        .to_owned();

    assert_eq!(
        resolve_prompt(&setup.manager, &request_id, "allow-always").unwrap(),
        Value::Null
    );
    assert_eq!(
        setup.mock.permission_resolves(),
        vec![("tab-u".to_owned(), 7, true)]
    );
    assert_eq!(
        site_permissions(&setup),
        json!({ "http://127.0.0.1:1234": { "notifications": "allow" } })
    );
    let path = setup.data_root.join("site-permissions.json");
    assert!(path.exists(), "allow-always must persist the store JSON");
    let reopened = PermissionStore::open(&path).unwrap();
    assert_eq!(
        reopened.get(
            "http://127.0.0.1:1234",
            &PermissionKey::new("notifications").unwrap()
        ),
        Some(PermissionState::Allow)
    );

    clear_emitted(&setup.emitted);
    push_permission(&setup, "tab-u", 8, 4, "http://127.0.0.1:1234/again");
    assert!(permission_prompts(&setup.emitted).is_empty());
    assert_eq!(
        setup.mock.permission_resolves(),
        vec![("tab-u".to_owned(), 7, true), ("tab-u".to_owned(), 8, true)]
    );
    let _ = std::fs::remove_dir_all(&setup.data_root);
}

#[test]
fn permission_dismiss_and_cancel_deny_without_recording() {
    for (index, action) in ["dismiss", "cancel"].into_iter().enumerate() {
        let setup = setup_with(None, |_| {}, None);
        setup_live_user_tab(&setup, "tab-u", 41);
        let engine_request_id = 20 + index as u64;
        push_permission(
            &setup,
            "tab-u",
            engine_request_id,
            4,
            "http://127.0.0.1:1234/page",
        );
        let request_id = last_prompt(&setup.emitted)["requestId"]
            .as_str()
            .unwrap()
            .to_owned();

        assert_eq!(
            resolve_prompt(&setup.manager, &request_id, action).unwrap(),
            Value::Null
        );
        assert_eq!(
            setup.mock.permission_resolves(),
            vec![("tab-u".to_owned(), engine_request_id, false)]
        );
        assert_eq!(site_permissions(&setup), json!({}));
        {
            let inner = setup.manager.lock_inner();
            assert!(inner.pending_permissions.is_empty());
            assert!(inner.visit_permissions.is_empty());
        }
        let _ = std::fs::remove_dir_all(&setup.data_root);
    }
}

#[test]
fn permission_block_always_persists_deny_and_suppresses_prompts() {
    let setup = setup_with(None, |_| {}, None);
    setup_live_user_tab(&setup, "tab-u", 41);
    push_permission(&setup, "tab-u", 7, 4, "http://127.0.0.1:1234/page");
    let request_id = last_prompt(&setup.emitted)["requestId"]
        .as_str()
        .unwrap()
        .to_owned();

    assert_eq!(
        resolve_prompt(&setup.manager, &request_id, "block-always").unwrap(),
        Value::Null
    );
    assert_eq!(
        setup.mock.permission_resolves(),
        vec![("tab-u".to_owned(), 7, false)]
    );
    assert_eq!(
        site_permissions(&setup),
        json!({ "http://127.0.0.1:1234": { "notifications": "deny" } })
    );

    clear_emitted(&setup.emitted);
    push_permission(&setup, "tab-u", 8, 4, "http://127.0.0.1:1234/page2");
    assert!(permission_prompts(&setup.emitted).is_empty());
    assert_eq!(
        setup.mock.permission_resolves(),
        vec![
            ("tab-u".to_owned(), 7, false),
            ("tab-u".to_owned(), 8, false)
        ]
    );
    assert_eq!(
        site_permissions(&setup),
        json!({ "http://127.0.0.1:1234": { "notifications": "deny" } })
    );
    let _ = std::fs::remove_dir_all(&setup.data_root);
}

#[test]
fn permission_resolve_ignores_malformed_and_unknown_requests() {
    let setup = setup_with(None, |_| {}, None);
    setup_live_user_tab(&setup, "tab-u", 41);
    push_permission(&setup, "tab-u", 7, 4, "http://127.0.0.1:1234/page");
    let request_id = last_prompt(&setup.emitted)["requestId"]
        .as_str()
        .unwrap()
        .to_owned();

    // Unknown requestId is silently ignored.
    assert_eq!(
        resolve_prompt(&setup.manager, "nope", "allow-always").unwrap(),
        Value::Null
    );
    assert!(setup.mock.permission_resolves().is_empty());

    // Malformed/incomplete payloads on a live prompt are ignored and do not consume it.
    for payload in [
        json!({ "requestId": request_id, "resolution": { "action": "share-screen" } }),
        json!({ "requestId": request_id, "resolution": { "action": "select-device" } }),
        json!({ "requestId": request_id, "resolution": { "action": "bogus" } }),
        json!({ "requestId": request_id, "resolution": null }),
        json!({ "requestId": "", "resolution": { "action": "allow-always" } }),
        json!({ "action": "bogus" }),
        json!({}),
    ] {
        assert_eq!(
            run(
                &setup.manager,
                "resolveEmbeddedBrowserPermissionPrompt",
                payload
            )
            .unwrap(),
            Value::Null
        );
    }
    assert!(setup.mock.permission_resolves().is_empty());
    assert_eq!(
        setup.manager.lock_inner().pending_permissions.len(),
        1,
        "ignored resolve payloads must not consume the pending prompt"
    );

    // Non-object payloads resolve to Ok(Null) without consuming the pending prompt.
    for payload in [json!("bad"), json!(["x"]), json!(7), Value::Null] {
        assert_eq!(
            run(
                &setup.manager,
                "resolveEmbeddedBrowserPermissionPrompt",
                payload
            )
            .unwrap(),
            Value::Null
        );
        assert_eq!(
            setup.manager.lock_inner().pending_permissions.len(),
            1,
            "non-object resolve payloads must not consume the pending prompt"
        );
    }

    // The live prompt is still resolvable afterwards.
    assert_eq!(
        resolve_prompt(&setup.manager, &request_id, "dismiss").unwrap(),
        Value::Null
    );
    assert_eq!(
        setup.mock.permission_resolves(),
        vec![("tab-u".to_owned(), 7, false)]
    );
    let _ = std::fs::remove_dir_all(&setup.data_root);
}

#[test]
fn permission_prompt_timeout_denies_and_ignores_late_resolve() {
    let setup = setup_with(
        None,
        |config| config.permission_prompt_timeout_ms = 30,
        None,
    );
    setup_live_user_tab(&setup, "tab-u", 41);
    push_permission(&setup, "tab-u", 7, 4, "http://127.0.0.1:1234/page");
    let request_id = last_prompt(&setup.emitted)["requestId"]
        .as_str()
        .unwrap()
        .to_owned();
    assert!(setup.mock.permission_resolves().is_empty());

    std::thread::sleep(Duration::from_millis(60));
    setup.manager.poll();
    assert_eq!(
        setup.mock.permission_resolves(),
        vec![("tab-u".to_owned(), 7, false)]
    );
    assert_eq!(site_permissions(&setup), json!({}));
    assert!(setup.manager.lock_inner().pending_permissions.is_empty());

    // A late resolve for the expired promptId is ignored with no side effects.
    assert_eq!(
        resolve_prompt(&setup.manager, &request_id, "allow-always").unwrap(),
        Value::Null
    );
    assert_eq!(setup.mock.permission_resolves().len(), 1);
    assert_eq!(site_permissions(&setup), json!({}));
    let _ = std::fs::remove_dir_all(&setup.data_root);
}

#[test]
fn permission_media_maps_microphone_and_camera_to_media_key() {
    let setup = setup_with(None, |_| {}, None);
    setup_live_user_tab(&setup, "tab-u", 41);

    push_permission(&setup, "tab-u", 7, 1, "http://127.0.0.1:1234/page");
    let first = last_prompt(&setup.emitted);
    assert_eq!(first["permission"], json!("media"));
    assert_eq!(first["mediaTypes"], json!(["audio"]));
    assert_eq!(first["origin"], json!("http://127.0.0.1:1234"));
    let request_id = first["requestId"].as_str().unwrap().to_owned();
    assert_eq!(
        resolve_prompt(&setup.manager, &request_id, "allow-always").unwrap(),
        Value::Null
    );
    assert_eq!(
        setup.mock.permission_resolves(),
        vec![("tab-u".to_owned(), 7, true)]
    );
    assert_eq!(
        site_permissions(&setup),
        json!({ "http://127.0.0.1:1234": { "media": "allow" } })
    );

    clear_emitted(&setup.emitted);
    push_permission(&setup, "tab-u", 8, 2, "http://127.0.0.1:5678/cam");
    let second = last_prompt(&setup.emitted);
    assert_eq!(second["permission"], json!("media"));
    assert_eq!(second["mediaTypes"], json!(["video"]));
    assert_eq!(second["origin"], json!("http://127.0.0.1:5678"));
    let request_id = second["requestId"].as_str().unwrap().to_owned();
    assert_eq!(
        resolve_prompt(&setup.manager, &request_id, "allow-always").unwrap(),
        Value::Null
    );
    let snapshot = site_permissions(&setup);
    assert_eq!(snapshot["http://127.0.0.1:1234"]["media"], json!("allow"));
    assert_eq!(snapshot["http://127.0.0.1:5678"]["media"], json!("allow"));
    assert_eq!(
        snapshot,
        json!({
            "http://127.0.0.1:1234": { "media": "allow" },
            "http://127.0.0.1:5678": { "media": "allow" }
        })
    );
    let _ = std::fs::remove_dir_all(&setup.data_root);
}

#[test]
fn permission_unsupported_kinds_are_denied_without_prompt() {
    let setup = setup_with(None, |_| {}, None);
    setup_live_user_tab(&setup, "tab-u", 41);
    let mut expected = Vec::new();
    for (index, kind) in [9, 0, 5, 7, 8, 10, 11, 12, 99].into_iter().enumerate() {
        let request_id = 30 + index as u64;
        push_permission(
            &setup,
            "tab-u",
            request_id,
            kind,
            "http://127.0.0.1:1234/page",
        );
        expected.push(("tab-u".to_owned(), request_id, false));
    }
    // Real-engine unsupported kinds arrive with request_id = 0 (already denied synchronously).
    push_permission(&setup, "tab-u", 0, 9, "http://127.0.0.1:1234/page");
    expected.push(("tab-u".to_owned(), 0, false));
    assert!(permission_prompts(&setup.emitted).is_empty());
    assert_eq!(setup.mock.permission_resolves(), expected);
    assert!(setup.manager.lock_inner().pending_permissions.is_empty());
    let _ = std::fs::remove_dir_all(&setup.data_root);
}

#[test]
fn permission_untrusted_and_non_http_origins_deny_without_prompt() {
    let setup = setup_with(None, |_| {}, None);
    setup_live_user_tab(&setup, "tab-u", 41);
    let mut expected = Vec::new();
    for (index, uri) in [
        "http://example.com/",
        "http://localhost.evil.com/",
        "http://localhost@evil.com/",
        "https://user:pw@example.com/",
        "file:///C:/x.html",
        "witcode-html://1.aaaa.bbbb/x/index.html",
        "about:blank",
    ]
    .into_iter()
    .enumerate()
    {
        let request_id = 40 + index as u64;
        push_permission(&setup, "tab-u", request_id, 4, uri);
        expected.push(("tab-u".to_owned(), request_id, false));
    }
    assert!(permission_prompts(&setup.emitted).is_empty());
    assert_eq!(setup.mock.permission_resolves(), expected);
    assert_eq!(site_permissions(&setup), json!({}));
    assert!(setup.manager.lock_inner().pending_permissions.is_empty());
    let _ = std::fs::remove_dir_all(&setup.data_root);
}

#[test]
fn permission_agent_tab_allow_is_one_time_and_never_persisted() {
    let setup = setup_with(None, |_| {}, None);
    setup_agent_tab_with_guest(&setup, "tab-agent", 42);
    push_permission(&setup, "tab-agent", 7, 4, "http://127.0.0.1:1234/page");
    let prompt = last_prompt(&setup.emitted);
    assert_eq!(prompt["guestWebContentsId"], json!(42));
    let request_id = prompt["requestId"].as_str().unwrap().to_owned();
    assert_eq!(
        resolve_prompt(&setup.manager, &request_id, "allow-always").unwrap(),
        Value::Null
    );
    assert_eq!(
        setup.mock.permission_resolves(),
        vec![("tab-agent".to_owned(), 7, true)]
    );
    assert_eq!(site_permissions(&setup), json!({}));
    assert!(
        !setup.data_root.join("site-permissions.json").exists(),
        "agent allow must not write the permission store"
    );

    // Agent tabs never inherit grants: the next request prompts again.
    clear_emitted(&setup.emitted);
    push_permission(&setup, "tab-agent", 8, 4, "http://127.0.0.1:1234/page");
    let second = last_prompt(&setup.emitted);
    let request_id = second["requestId"].as_str().unwrap().to_owned();
    assert_eq!(
        resolve_prompt(&setup.manager, &request_id, "dismiss").unwrap(),
        Value::Null
    );
    assert_eq!(
        setup.mock.permission_resolves(),
        vec![
            ("tab-agent".to_owned(), 7, true),
            ("tab-agent".to_owned(), 8, false)
        ]
    );
    assert_eq!(site_permissions(&setup), json!({}));
    let _ = std::fs::remove_dir_all(&setup.data_root);
}

#[test]
fn site_permission_crud_validates_and_round_trips() {
    let setup = setup_with(None, |_| {}, None);
    assert_eq!(site_permissions(&setup), json!({}));

    let origin = "https://example.com";
    assert_eq!(
        run(
            &setup.manager,
            "setEmbeddedBrowserSitePermission",
            json!({ "origin": origin, "permission": "media", "state": "allow" })
        )
        .unwrap(),
        json!({ "https://example.com": { "media": "allow" } })
    );
    assert_eq!(
        run(
            &setup.manager,
            "setEmbeddedBrowserSitePermission",
            json!({ "origin": origin, "permission": "media", "state": "deny" })
        )
        .unwrap(),
        json!({ "https://example.com": { "media": "deny" } })
    );
    assert_eq!(
        run(
            &setup.manager,
            "setEmbeddedBrowserSitePermission",
            json!({ "origin": origin, "permission": "media", "state": "ask" })
        )
        .unwrap(),
        json!({})
    );

    run(
        &setup.manager,
        "setEmbeddedBrowserSitePermission",
        json!({ "origin": origin, "permission": "media", "state": "allow" }),
    )
    .unwrap();
    run(
        &setup.manager,
        "setEmbeddedBrowserSitePermission",
        json!({ "origin": origin, "permission": "notifications", "state": "deny" }),
    )
    .unwrap();
    run(
        &setup.manager,
        "setEmbeddedBrowserSitePermission",
        json!({ "origin": "http://localhost:3000", "permission": "geolocation", "state": "allow" }),
    )
    .unwrap();
    assert_eq!(
        run(
            &setup.manager,
            "resetEmbeddedBrowserSitePermission",
            json!({ "origin": origin })
        )
        .unwrap(),
        json!({ "http://localhost:3000": { "geolocation": "allow" } })
    );
    assert_eq!(
        run(
            &setup.manager,
            "clearEmbeddedBrowserSitePermissions",
            json!({})
        )
        .unwrap(),
        json!({})
    );
    assert_eq!(site_permissions(&setup), json!({}));

    // Persistence roundtrip through the JSON store.
    run(
        &setup.manager,
        "setEmbeddedBrowserSitePermission",
        json!({ "origin": origin, "permission": "media", "state": "allow" }),
    )
    .unwrap();
    let reopened = PermissionStore::open(setup.data_root.join("site-permissions.json")).unwrap();
    assert_eq!(
        reopened.get(origin, &PermissionKey::new("media").unwrap()),
        Some(PermissionState::Allow)
    );
    run(
        &setup.manager,
        "clearEmbeddedBrowserSitePermissions",
        json!({}),
    )
    .unwrap();

    // Invalid origins, non-whitelisted permissions and invalid states are rejected.
    for bad_origin in [
        "file:///x",
        "not a url",
        "http://example.com",
        "witcode-html://1.aaaa.bbbb/x/index.html",
    ] {
        let error = run(
            &setup.manager,
            "setEmbeddedBrowserSitePermission",
            json!({ "origin": bad_origin, "permission": "media", "state": "allow" }),
        )
        .unwrap_err();
        assert!(
            error.contains("setEmbeddedBrowserSitePermission"),
            "{bad_origin}: {error}"
        );
    }
    let error = run(
        &setup.manager,
        "setEmbeddedBrowserSitePermission",
        json!({ "origin": origin, "permission": "foo", "state": "allow" }),
    )
    .unwrap_err();
    assert!(error.contains("unsupported permission"), "{error}");
    let state_error = parse_browser_action(
        "setEmbeddedBrowserSitePermission",
        &[json!({ "origin": origin, "permission": "media", "state": "always" })],
    )
    .unwrap()
    .unwrap_err();
    assert!(state_error.contains("state must be"), "{state_error}");
    let reset_error = run(
        &setup.manager,
        "resetEmbeddedBrowserSitePermission",
        json!({ "origin": "not a url" }),
    )
    .unwrap_err();
    assert!(
        reset_error.contains("resetEmbeddedBrowserSitePermission"),
        "{reset_error}"
    );
    assert_eq!(site_permissions(&setup), json!({}));
    let _ = std::fs::remove_dir_all(&setup.data_root);
}

#[test]
fn resolve_browser_preview_source_verifies_signatures_and_files() {
    let root = test_dir("preview-root");
    std::fs::write(
        root.join("index.html"),
        b"<!doctype html><html><body>ok</body></html>",
    )
    .unwrap();
    std::fs::write(root.join("x.txt"), b"plain").unwrap();

    let setup = setup_with(
        None,
        |config| {
            config.preview_signing_key_path = Some(config.data_root.join("preview-signing.key"));
        },
        None,
    );
    let key_path = setup.data_root.join("preview-signing.key");
    let key = std::fs::read(&key_path).unwrap();
    assert_eq!(key.len(), PREVIEW_SIGNING_KEY_BYTES);
    let signer = PreviewGrantSigner::new(&key).unwrap();
    let now = unix_secs();
    let signed = signer.sign_with_ttl(&root, "index.html", now, 60).unwrap();
    let resolved = run(
        &setup.manager,
        "resolveBrowserPreviewSource",
        json!(signed.clone()),
    )
    .unwrap();
    let expected = signer.verify(&signed, now).unwrap().file_url;
    assert_eq!(resolved, json!(expected));
    assert!(expected.starts_with("file:///"));
    assert!(expected.ends_with("/index.html"));

    // Flip one signature character -> null.
    let mut tampered = signed.clone();
    let scheme_end = tampered.find("://").unwrap() + 3;
    let host_end = scheme_end + tampered[scheme_end..].find('/').unwrap();
    let host = &tampered[scheme_end..host_end];
    let dot = host.find('.').unwrap();
    let sig_pos = scheme_end + dot + 1;
    let current = tampered.as_bytes()[sig_pos];
    let replacement = if current == b'0' { "1" } else { "0" };
    tampered.replace_range(sig_pos..sig_pos + 1, replacement);
    assert_eq!(
        run(
            &setup.manager,
            "resolveBrowserPreviewSource",
            json!(tampered)
        )
        .unwrap(),
        Value::Null
    );

    // Non-preview, non-HTML, expired and missing targets all return null.
    assert_eq!(
        run(
            &setup.manager,
            "resolveBrowserPreviewSource",
            json!("https://example.com/x.html")
        )
        .unwrap(),
        Value::Null
    );
    let non_html_url = signed.replace("index.html", "x.txt");
    assert_eq!(
        run(
            &setup.manager,
            "resolveBrowserPreviewSource",
            json!(non_html_url)
        )
        .unwrap(),
        Value::Null
    );
    let expired = signer
        .sign(&root, "index.html", now.saturating_sub(5))
        .unwrap();
    assert_eq!(
        run(
            &setup.manager,
            "resolveBrowserPreviewSource",
            json!(expired)
        )
        .unwrap(),
        Value::Null
    );
    let zero_ttl = signer.sign_with_ttl(&root, "index.html", now, 0).unwrap();
    assert_eq!(
        run(
            &setup.manager,
            "resolveBrowserPreviewSource",
            json!(zero_ttl)
        )
        .unwrap(),
        Value::Null
    );
    let missing = signer
        .sign_with_ttl(&root, "missing.html", now, 60)
        .unwrap();
    assert_eq!(
        run(
            &setup.manager,
            "resolveBrowserPreviewSource",
            json!(missing)
        )
        .unwrap(),
        Value::Null
    );
    assert_eq!(
        signer.sign(&root, "x.txt", now + 60).unwrap_err(),
        PreviewGrantError::NotHtml
    );

    // No configured signer -> null even for a genuinely signed URL.
    let unconfigured = setup_with(None, |_| {}, None);
    assert_eq!(
        run(
            &unconfigured.manager,
            "resolveBrowserPreviewSource",
            json!(signed)
        )
        .unwrap(),
        Value::Null
    );

    let _ = std::fs::remove_dir_all(&setup.data_root);
    let _ = std::fs::remove_dir_all(&unconfigured.data_root);
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn preview_signing_key_generates_once_and_fails_closed_on_bad_files() {
    let dir = test_dir("preview-key");
    let path = dir.join("preview-signing.key");
    let first = load_or_create_preview_signing_key(&path).unwrap();
    assert_eq!(first.len(), PREVIEW_SIGNING_KEY_BYTES);
    assert_eq!(std::fs::read(&path).unwrap(), first);
    let second = load_or_create_preview_signing_key(&path).unwrap();
    assert_eq!(second, first, "existing key must not be overwritten");

    let short = dir.join("short.key");
    std::fs::write(&short, [7u8; 16]).unwrap();
    assert!(load_or_create_preview_signing_key(&short).is_err());
    assert_eq!(
        std::fs::read(&short).unwrap().len(),
        16,
        "bad key file must not be overwritten"
    );
    assert!(load_or_create_preview_signer(&short).is_err());
    let empty = dir.join("empty.key");
    std::fs::write(&empty, []).unwrap();
    assert!(load_or_create_preview_signing_key(&empty).is_err());

    let as_dir = dir.join("dir.key");
    std::fs::create_dir_all(&as_dir).unwrap();
    assert!(load_or_create_preview_signing_key(&as_dir).is_err());
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn corrupt_site_permission_store_falls_back_to_memory_without_overwriting() {
    let root = test_dir("corrupt-perms");
    let path = root.join("site-permissions.json");
    std::fs::write(&path, "{not json").unwrap();
    let setup = setup_with(
        None,
        |config| {
            config.permission_store_path = Some(path.clone());
        },
        None,
    );
    assert_eq!(site_permissions(&setup), json!({}));
    let snapshot = run(
        &setup.manager,
        "setEmbeddedBrowserSitePermission",
        json!({ "origin": "https://example.com", "permission": "media", "state": "allow" }),
    )
    .unwrap();
    assert_eq!(snapshot["https://example.com"]["media"], json!("allow"));
    assert_eq!(
        std::fs::read_to_string(&path).unwrap(),
        "{not json",
        "corrupt store file must not be overwritten"
    );
    let _ = std::fs::remove_dir_all(&root);
    let _ = std::fs::remove_dir_all(&setup.data_root);
}

#[test]
fn permission_navigation_and_close_clear_visit_and_deny_pending() {
    let setup = setup_with(None, |_| {}, None);
    setup_live_user_tab(&setup, "tab-u", 41);
    push_permission(&setup, "tab-u", 7, 4, "http://127.0.0.1:1234/page");
    let request_id = last_prompt(&setup.emitted)["requestId"]
        .as_str()
        .unwrap()
        .to_owned();
    assert_eq!(
        resolve_prompt(&setup.manager, &request_id, "allow-session").unwrap(),
        Value::Null
    );

    // The visit grant covers the current page.
    clear_emitted(&setup.emitted);
    push_permission(&setup, "tab-u", 8, 4, "http://127.0.0.1:1234/page");
    assert!(permission_prompts(&setup.emitted).is_empty());
    assert_eq!(
        setup.mock.permission_resolves().last().cloned(),
        Some(("tab-u".to_owned(), 8, true))
    );

    // Navigating away drops the visit grant -> the next request prompts again.
    clear_emitted(&setup.emitted);
    setup.mock.push_event(EngineEvent::NavigationStarted {
        key: "tab-u".to_owned(),
        url: "http://127.0.0.1:1234/next".to_owned(),
        is_redirect: false,
        cancelled: false,
    });
    setup.manager.poll();
    push_permission(&setup, "tab-u", 9, 4, "http://127.0.0.1:1234/next");
    let prompt = last_prompt(&setup.emitted);
    let pending_id = prompt["requestId"].as_str().unwrap().to_owned();
    let resolved_before = setup.mock.permission_resolves().len();

    // A second navigation denies the pending prompt (fail-closed) and drops it.
    setup.mock.push_event(EngineEvent::NavigationStarted {
        key: "tab-u".to_owned(),
        url: "http://127.0.0.1:1234/third".to_owned(),
        is_redirect: false,
        cancelled: false,
    });
    setup.manager.poll();
    assert_eq!(
        setup.mock.permission_resolves().last().cloned(),
        Some(("tab-u".to_owned(), 9, false))
    );
    assert_eq!(setup.mock.permission_resolves().len(), resolved_before + 1);
    assert!(setup.manager.lock_inner().pending_permissions.is_empty());
    assert_eq!(
        resolve_prompt(&setup.manager, &pending_id, "allow-always").unwrap(),
        Value::Null
    );
    assert_eq!(setup.mock.permission_resolves().len(), resolved_before + 1);
    assert_eq!(site_permissions(&setup), json!({}));

    // Closing the tab denies pending prompts and clears visit permissions.
    clear_emitted(&setup.emitted);
    push_permission(&setup, "tab-u", 10, 4, "http://127.0.0.1:1234/third");
    assert_eq!(permission_prompts(&setup.emitted).len(), 1);
    run(
        &setup.manager,
        "browserViewCloseTab",
        json!({ "tabId": "tab-u", "workspaceKey": "ws-1", "sessionId": "s-1" }),
    )
    .unwrap();
    assert!(setup
        .mock
        .permission_resolves()
        .contains(&("tab-u".to_owned(), 10, false)));
    {
        let inner = setup.manager.lock_inner();
        assert!(inner.pending_permissions.is_empty());
        assert!(inner.visit_permissions.is_empty());
    }
    let _ = std::fs::remove_dir_all(&setup.data_root);
}

#[test]
fn permission_concurrent_same_tab_requests_share_one_prompt() {
    let setup = setup_with(None, |_| {}, None);
    setup_live_user_tab(&setup, "tab-u", 41);
    setup
        .mock
        .push_permission_requested("tab-u", 7, 4, "http://127.0.0.1:1234/page");
    setup
        .mock
        .push_permission_requested("tab-u", 8, 4, "http://127.0.0.1:1234/page");
    setup.manager.poll();
    assert_eq!(permission_prompts(&setup.emitted).len(), 1);
    let request_id = last_prompt(&setup.emitted)["requestId"]
        .as_str()
        .unwrap()
        .to_owned();
    {
        let inner = setup.manager.lock_inner();
        let pending = inner.pending_permissions.values().next().unwrap();
        assert_eq!(pending.entries.len(), 2);
    }
    assert_eq!(
        resolve_prompt(&setup.manager, &request_id, "allow-session").unwrap(),
        Value::Null
    );
    assert_eq!(
        setup.mock.permission_resolves(),
        vec![("tab-u".to_owned(), 7, true), ("tab-u".to_owned(), 8, true)]
    );
    assert_eq!(permission_prompts(&setup.emitted).len(), 1);
    let _ = std::fs::remove_dir_all(&setup.data_root);
}

#[test]
fn permission_media_requests_merge_media_types_on_shared_prompt() {
    let setup = setup_with(None, |_| {}, None);
    setup_live_user_tab(&setup, "tab-u", 41);
    setup
        .mock
        .push_permission_requested("tab-u", 7, 1, "http://127.0.0.1:1234/page");
    setup
        .mock
        .push_permission_requested("tab-u", 8, 2, "http://127.0.0.1:1234/page");
    setup.manager.poll();
    let prompts = permission_prompts(&setup.emitted);
    assert_eq!(
        prompts.len(),
        2,
        "mediaTypes update re-emits same requestId"
    );
    assert_eq!(prompts[0]["requestId"], prompts[1]["requestId"]);
    assert_eq!(prompts[0]["mediaTypes"], json!(["audio"]));
    assert_eq!(prompts[1]["mediaTypes"], json!(["audio", "video"]));
    let request_id = prompts[1]["requestId"].as_str().unwrap().to_owned();
    assert_eq!(
        resolve_prompt(&setup.manager, &request_id, "allow-session").unwrap(),
        Value::Null
    );
    assert_eq!(
        setup.mock.permission_resolves(),
        vec![("tab-u".to_owned(), 7, true), ("tab-u".to_owned(), 8, true)]
    );
    assert_eq!(site_permissions(&setup), json!({}));
    let _ = std::fs::remove_dir_all(&setup.data_root);
}

#[test]
fn permission_persist_failure_denies_and_prompts_again() {
    let setup = setup_with(None, |_| {}, None);
    setup_live_user_tab(&setup, "tab-u", 41);
    let store_path = setup.data_root.join("site-permissions.json");
    std::fs::create_dir_all(&setup.data_root).unwrap();
    std::fs::create_dir(&store_path).unwrap();

    push_permission(&setup, "tab-u", 7, 4, "http://127.0.0.1:1234/page");
    let request_id = last_prompt(&setup.emitted)["requestId"]
        .as_str()
        .unwrap()
        .to_owned();
    assert_eq!(
        resolve_prompt(&setup.manager, &request_id, "allow-always").unwrap(),
        Value::Null
    );
    assert_eq!(
        setup.mock.permission_resolves(),
        vec![("tab-u".to_owned(), 7, false)],
        "persistence failure must deny the engine"
    );
    assert_eq!(site_permissions(&setup), json!({}));
    {
        let inner = setup.manager.lock_inner();
        assert!(inner.host.permissions().list().is_empty());
        assert!(inner.pending_permissions.is_empty());
        assert!(inner.visit_permissions.is_empty());
    }

    // The failed allow is not retained: the next request prompts again instead of auto-allowing.
    clear_emitted(&setup.emitted);
    push_permission(&setup, "tab-u", 8, 4, "http://127.0.0.1:1234/again");
    assert_eq!(permission_prompts(&setup.emitted).len(), 1);
    assert_eq!(setup.mock.permission_resolves().len(), 1);
    assert_eq!(setup.manager.lock_inner().pending_permissions.len(), 1);
    let _ = std::fs::remove_dir_all(&setup.data_root);
}

#[test]
fn site_permission_write_failure_rolls_back_and_redacts() {
    let setup = setup_with(None, |_| {}, None);
    let origin = "https://example.com";
    run(
        &setup.manager,
        "setEmbeddedBrowserSitePermission",
        json!({ "origin": origin, "permission": "media", "state": "allow" }),
    )
    .unwrap();
    let path = setup.data_root.join("site-permissions.json");
    std::fs::remove_file(&path).unwrap();
    std::fs::create_dir(&path).unwrap();

    let error = run(
        &setup.manager,
        "setEmbeddedBrowserSitePermission",
        json!({ "origin": origin, "permission": "media", "state": "deny" }),
    )
    .unwrap_err();
    assert_eq!(
        error,
        "setEmbeddedBrowserSitePermission failed: site permission store I/O failed"
    );
    assert!(!error.contains("site-permissions.json"));
    assert!(!error.contains(&setup.data_root.display().to_string()));
    assert!(!error.contains(origin));

    let error = run(
        &setup.manager,
        "resetEmbeddedBrowserSitePermission",
        json!({ "origin": origin }),
    )
    .unwrap_err();
    assert_eq!(
        error,
        "resetEmbeddedBrowserSitePermission failed: site permission store I/O failed"
    );
    let error = run(
        &setup.manager,
        "clearEmbeddedBrowserSitePermissions",
        json!({}),
    )
    .unwrap_err();
    assert_eq!(
        error,
        "clearEmbeddedBrowserSitePermissions failed: site permission store I/O failed"
    );
    assert_eq!(
        site_permissions(&setup),
        json!({ "https://example.com": { "media": "allow" } })
    );

    // Invalid origins, preview origins and unsupported capabilities never echo secrets.
    for (origin, expected) in [
        (
            "http://user:secret@evil.example/private?token=abc",
            "setEmbeddedBrowserSitePermission failed: origin is not trustworthy and cannot be saved",
        ),
        (
            "witcode-html://1.aaaa.bbbb/private?token=abc",
            "setEmbeddedBrowserSitePermission failed: preview origin cannot be saved",
        ),
    ] {
        let error = run(
            &setup.manager,
            "setEmbeddedBrowserSitePermission",
            json!({ "origin": origin, "permission": "media", "state": "allow" }),
        )
        .unwrap_err();
        assert_eq!(error, expected);
        assert!(!error.contains("secret") && !error.contains("token") && !error.contains("aaaa"));
    }
    let error = run(
        &setup.manager,
        "setEmbeddedBrowserSitePermission",
        json!({ "origin": origin, "permission": "secret-capability", "state": "allow" }),
    )
    .unwrap_err();
    assert_eq!(
        error,
        "setEmbeddedBrowserSitePermission: unsupported permission"
    );
    assert!(!error.contains("secret"));
    let _ = std::fs::remove_dir_all(&setup.data_root);
}

#[test]
fn permission_pending_limit_rejects_the_33rd_request() {
    let setup = setup_with(None, |_| {}, None);
    setup_live_user_tab(&setup, "tab-u", 41);
    for i in 0..32u16 {
        let uri = format!("http://127.0.0.1:{}/page", 2000 + i);
        push_permission(&setup, "tab-u", 100 + u64::from(i), 4, &uri);
    }
    assert_eq!(permission_prompts(&setup.emitted).len(), 32);
    assert!(setup.mock.permission_resolves().is_empty());
    {
        let inner = setup.manager.lock_inner();
        assert_eq!(inner.pending_permissions.len(), 32);
        assert_eq!(
            inner
                .pending_permissions
                .values()
                .map(|pending| pending.entries.len())
                .sum::<usize>(),
            32
        );
    }

    push_permission(&setup, "tab-u", 200, 4, "http://127.0.0.1:9999/over");
    assert_eq!(permission_prompts(&setup.emitted).len(), 32);
    assert_eq!(
        setup.mock.permission_resolves(),
        vec![("tab-u".to_owned(), 200, false)]
    );
    {
        let inner = setup.manager.lock_inner();
        assert_eq!(inner.pending_permissions.len(), 32);
        assert_eq!(
            inner
                .pending_permissions
                .values()
                .map(|pending| pending.entries.len())
                .sum::<usize>(),
            32
        );
    }
    let _ = std::fs::remove_dir_all(&setup.data_root);
}

#[test]
fn permission_remote_session_stays_ram_only() {
    let setup = setup_with(None, |_| {}, None);
    run(
        &setup.manager,
        "browserViewReportResidency",
        json!({
            "tabId": "tab-remote",
            "workspaceKey": "ws-1",
            "remoteSessionId": "rs-1",
            "sessionId": "s-1",
            "selected": true,
            "visible": true,
            "currentTask": true,
            "loading": false
        }),
    )
    .unwrap();
    let mut payload = attach_payload("tab-remote", 46);
    payload["remoteSessionId"] = json!("rs-1");
    let attached = run(&setup.manager, "browserViewAttachGuest", payload).unwrap();
    assert_eq!(attached["ok"], json!(true), "attach: {attached}");
    setup.mock.clear_calls();
    clear_emitted(&setup.emitted);

    push_permission(&setup, "tab-remote", 7, 4, "http://127.0.0.1:1234/page");
    let request_id = last_prompt(&setup.emitted)["requestId"]
        .as_str()
        .unwrap()
        .to_owned();
    assert_eq!(
        resolve_prompt(&setup.manager, &request_id, "allow-session").unwrap(),
        Value::Null
    );
    assert_eq!(
        setup.mock.permission_resolves(),
        vec![("tab-remote".to_owned(), 7, true)]
    );
    assert_eq!(site_permissions(&setup), json!({}));
    let store_path = setup.data_root.join("site-permissions.json");
    assert!(
        !store_path.exists(),
        "remote-session permission must not touch disk"
    );
    let notification = PermissionKey::new("notifications").unwrap();
    {
        let inner = setup.manager.lock_inner();
        let session_scope = witcode_browser::permissions::PermissionScope::Session("rs-1".into());
        assert_eq!(
            inner.host.permissions().get_scoped(
                &session_scope,
                "http://127.0.0.1:1234",
                &notification
            ),
            Some(PermissionState::Allow)
        );
        assert_eq!(
            inner.host.permissions().get_scoped(
                &witcode_browser::permissions::PermissionScope::Profile,
                "http://127.0.0.1:1234",
                &notification
            ),
            None
        );
    }

    // The same remote session reuses the RAM grant; another origin still prompts.
    clear_emitted(&setup.emitted);
    push_permission(&setup, "tab-remote", 8, 4, "http://127.0.0.1:1234/next");
    assert!(permission_prompts(&setup.emitted).is_empty());
    assert_eq!(
        setup.mock.permission_resolves().last().cloned(),
        Some(("tab-remote".to_owned(), 8, true))
    );

    // allow-always on a remote tab is still session-scoped and never profile-persisted.
    clear_emitted(&setup.emitted);
    push_permission(&setup, "tab-remote", 9, 4, "http://127.0.0.1:5678/page");
    let request_id = last_prompt(&setup.emitted)["requestId"]
        .as_str()
        .unwrap()
        .to_owned();
    assert_eq!(
        resolve_prompt(&setup.manager, &request_id, "allow-always").unwrap(),
        Value::Null
    );
    assert_eq!(site_permissions(&setup), json!({}));
    assert!(!store_path.exists());
    let _ = std::fs::remove_dir_all(&setup.data_root);
}

#[test]
fn permission_invalid_destroyed_untrusted_and_guestless_tabs_are_denied() {
    let setup = setup_with(None, |_| {}, None);
    setup_live_user_tab(&setup, "tab-u", 41);
    clear_emitted(&setup.emitted);

    // Report a human tab without attaching a guest.
    run(
        &setup.manager,
        "browserViewReportResidency",
        report_payload("tab-noguest", true, true),
    )
    .unwrap();

    // A tab owned by a different (non-trusted) window.
    {
        let id = TabId::new("tab-other").unwrap();
        let owner = OwnerScope::new("other-window", "ws-1", None, "s-1").unwrap();
        let mut inner = setup.manager.lock_inner();
        inner
            .host
            .create_tab_at(
                NewTab::agent(owner)
                    .with_id(id)
                    .with_opened_at(unix_millis()),
                unix_secs(),
            )
            .unwrap();
    }

    // A destroyed tab that still has a guest record.
    setup_agent_tab_with_guest(&setup, "tab-dead", 47);
    {
        let id = TabId::new("tab-dead").unwrap();
        let mut inner = setup.manager.lock_inner();
        inner.host.mark_tab_destroyed(&id).unwrap();
    }
    clear_emitted(&setup.emitted);

    for (key, request_id) in [
        ("bad id", 60u64),
        ("tab-missing", 61),
        ("tab-noguest", 62),
        ("tab-other", 63),
        ("tab-dead", 64),
    ] {
        push_permission(&setup, key, request_id, 4, "http://127.0.0.1:1234/page");
    }
    assert!(
        permission_prompts(&setup.emitted).is_empty(),
        "invalid/destroyed/untrusted/guestless tabs must never prompt"
    );
    assert_eq!(
        setup.mock.permission_resolves(),
        vec![
            ("bad id".to_owned(), 60, false),
            ("tab-missing".to_owned(), 61, false),
            ("tab-noguest".to_owned(), 62, false),
            ("tab-other".to_owned(), 63, false),
            ("tab-dead".to_owned(), 64, false),
        ]
    );
    assert_eq!(site_permissions(&setup), json!({}));
    assert!(setup.manager.lock_inner().pending_permissions.is_empty());
    let _ = std::fs::remove_dir_all(&setup.data_root);
}

fn agent_route_context(workspace: &str, session: &str) -> (BrowserToolRoute, ToolContext) {
    let context = ToolContext::new("C:\\workspace", "C:\\workspace", session)
        .with_browser_route(workspace, None)
        .with_browser_trusted_window_label("test-window");
    let route = BrowserToolRoute {
        session_id: session.to_owned(),
        workspace_root: "C:\\workspace".to_owned(),
        workspace_key: Some(workspace.to_owned()),
        remote_session_id: None,
        trusted_window_label: Some("test-window".to_owned()),
        turn_id: None,
        tool_call_id: "call-1".to_owned(),
        trace_id: "trace-1".to_owned(),
    };
    (route, context)
}

fn agent_call_with_timeouts(
    manager: &BrowserManager,
    context: &ToolContext,
    route: &BrowserToolRoute,
    action: BrowserToolAction,
    timeouts: &AgentPortTimeouts,
) -> Result<BrowserToolResponse, BrowserToolError> {
    manager.execute_agent_tool(
        BrowserToolRequest {
            route: route.clone(),
            action,
        },
        context,
        timeouts,
    )
}

fn agent_call(
    manager: &BrowserManager,
    context: &ToolContext,
    route: &BrowserToolRoute,
    action: BrowserToolAction,
) -> Result<BrowserToolResponse, BrowserToolError> {
    agent_call_with_timeouts(
        manager,
        context,
        route,
        action,
        &AgentPortTimeouts::default(),
    )
}

fn spawn_auto_attach(
    manager: Arc<BrowserManager>,
    emitted: Emitted,
    wc: i64,
) -> std::thread::JoinHandle<()> {
    std::thread::spawn(move || {
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        loop {
            let tab_id = emitted
                .lock()
                .unwrap()
                .iter()
                .find(|(name, _)| name == "onBrowserViewReady")
                .and_then(|(_, payload)| payload.get("tabId").and_then(Value::as_str))
                .map(str::to_owned);
            if let Some(tab_id) = tab_id {
                let result = run(
                    &manager,
                    "browserViewAttachGuest",
                    json!({
                        "key": tab_id,
                        "webContentsId": wc,
                        "active": false,
                        "workspaceKey": "ws-1",
                        "sessionId": "s-1"
                    }),
                )
                .unwrap();
                assert_eq!(result["ok"], json!(true), "attach failed: {result}");
                return;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "timed out waiting for onBrowserViewReady"
            );
            std::thread::sleep(Duration::from_millis(5));
        }
    })
}

/// Mirrors the production renderer order for an Agent `browser_open`: the UI answers
/// `onBrowserViewReady` by mounting an empty shell, whose residency effect reports
/// `restoreUrl: null` before `browserViewAttachGuest` attaches the native guest.
fn spawn_auto_empty_shell_report_then_attach(
    manager: Arc<BrowserManager>,
    emitted: Emitted,
    wc: i64,
) -> std::thread::JoinHandle<()> {
    std::thread::spawn(move || {
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        loop {
            let tab_id = emitted
                .lock()
                .unwrap()
                .iter()
                .find(|(name, _)| name == "onBrowserViewReady")
                .and_then(|(_, payload)| payload.get("tabId").and_then(Value::as_str))
                .map(str::to_owned);
            if let Some(tab_id) = tab_id {
                let report = json!({
                    "tabId": tab_id.clone(),
                    "workspaceKey": "ws-1",
                    "sessionId": "s-1",
                    "selected": true,
                    "visible": true,
                    "currentTask": true,
                    "loading": false,
                    "restoreUrl": null,
                    "title": null
                });
                run(&manager, "browserViewReportResidency", report).unwrap();
                let result = run(
                    &manager,
                    "browserViewAttachGuest",
                    json!({
                        "key": tab_id,
                        "webContentsId": wc,
                        "active": false,
                        "workspaceKey": "ws-1",
                        "sessionId": "s-1"
                    }),
                )
                .unwrap();
                assert_eq!(result["ok"], json!(true), "attach failed: {result}");
                return;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "timed out waiting for onBrowserViewReady"
            );
            std::thread::sleep(Duration::from_millis(5));
        }
    })
}

#[test]
fn agent_route_validation_rejects_remote_mismatch_and_missing_workspace() {
    let (manager, _mock, _emitted) = setup(None);
    let (route, context) = agent_route_context("ws-1", "s-1");
    let list = || BrowserToolAction::Tabs {
        action: BrowserTabsAction::List,
        tab_id: None,
    };
    assert!(agent_call(&manager, &context, &route, list()).is_ok());

    let remote_context = ToolContext::new("C:\\workspace", "C:\\workspace", "s-1")
        .with_browser_route("ws-1", Some("remote-1".to_owned()))
        .with_browser_trusted_window_label("test-window");
    let error = agent_call(&manager, &remote_context, &route, list()).unwrap_err();
    assert_eq!(error.code, BrowserToolError::UNSUPPORTED);
    assert_eq!(error.recoverable, Some(false));
    assert!(!error.message.contains("remote-1"));

    let (mut bad_workspace, _) = agent_route_context("ws-1", "s-1");
    bad_workspace.workspace_key = Some("ws-2".to_owned());
    assert_eq!(
        agent_call(&manager, &context, &bad_workspace, list())
            .unwrap_err()
            .code,
        "browser_invalid_route"
    );

    let (mut bad_session, _) = agent_route_context("ws-1", "s-1");
    bad_session.session_id = "s-2".to_owned();
    assert_eq!(
        agent_call(&manager, &context, &bad_session, list())
            .unwrap_err()
            .code,
        "browser_invalid_route"
    );

    let no_route_context = ToolContext::new("C:\\workspace", "C:\\workspace", "s-1");
    assert_eq!(
        agent_call(&manager, &no_route_context, &route, list())
            .unwrap_err()
            .code,
        "browser_invalid_route"
    );
}

#[test]
fn agent_tabs_lists_only_owned_agent_tabs_and_reports_state() {
    let (manager, _mock, _emitted) = setup(None);
    let (route, context) = agent_route_context("ws-1", "s-1");
    create_agent_tab(&manager, "tab-1");
    {
        let mut inner = manager.lock_inner();
        let other = OwnerScope::new("test-window", "ws-1", None, "s-2").unwrap();
        inner
            .host
            .create_tab_at(
                NewTab::agent(other)
                    .with_id(TabId::new("tab-2").unwrap())
                    .with_opened_at(unix_millis()),
                unix_secs(),
            )
            .unwrap();
        let owner = OwnerScope::new("test-window", "ws-1", None, "s-1").unwrap();
        inner
            .host
            .create_tab_at(
                NewTab::user(owner)
                    .with_id(TabId::new("tab-3").unwrap())
                    .with_opened_at(unix_millis()),
                unix_secs(),
            )
            .unwrap();
    }

    let response = agent_call(
        &manager,
        &context,
        &route,
        BrowserToolAction::Tabs {
            action: BrowserTabsAction::List,
            tab_id: None,
        },
    )
    .unwrap();
    let BrowserToolResponse::Tabs(result) = response else {
        panic!("expected tabs response");
    };
    assert_eq!(result.tabs.len(), 1);
    assert_eq!(result.tabs[0].tab_id, "tab-1");
    assert_eq!(result.active_tab_id.as_deref(), Some("tab-1"));
    assert_eq!(result.tabs[0].residency.as_deref(), Some("live-visible"));
    assert!(result.tab_id.is_none() && result.state.is_none());

    let response = agent_call(
        &manager,
        &context,
        &route,
        BrowserToolAction::Tabs {
            action: BrowserTabsAction::State,
            tab_id: None,
        },
    )
    .unwrap();
    let BrowserToolResponse::Tabs(result) = response else {
        panic!("expected tabs response");
    };
    assert_eq!(result.tab_id.as_deref(), Some("tab-1"));
    let state = result.state.unwrap();
    assert_eq!(state.url, "about:blank");
    assert_eq!(state.residency.as_deref(), Some("live-visible"));

    for (tab_id, expected) in [
        ("tab-2", BrowserToolError::TAB_NOT_FOUND),
        ("tab-3", BrowserToolError::TAB_NOT_FOUND),
        ("tab-missing", BrowserToolError::TAB_NOT_FOUND),
    ] {
        let error = agent_call(
            &manager,
            &context,
            &route,
            BrowserToolAction::Tabs {
                action: BrowserTabsAction::State,
                tab_id: Some(tab_id.to_owned()),
            },
        )
        .unwrap_err();
        assert_eq!(error.code, expected, "tab {tab_id}");
    }
}

#[test]
fn agent_open_emits_ready_once_waits_for_attach_and_navigates() {
    let setup = setup_with(None, |_| {}, None);
    setup.mock.enable_auto_navigation();
    setup
        .mock
        .set_navigation_title("https://example.com/page", "Example Page");
    let (route, context) = agent_route_context("ws-1", "s-1");
    let attach = spawn_auto_attach(Arc::clone(&setup.manager), Arc::clone(&setup.emitted), 77);
    let response = agent_call(
        &setup.manager,
        &context,
        &route,
        BrowserToolAction::Open {
            url: "https://example.com/page".to_owned(),
            activate: true,
        },
    )
    .unwrap();
    attach.join().unwrap();
    let BrowserToolResponse::Open(result) = response else {
        panic!("expected open response");
    };
    assert_eq!(result.tab_id, "tab-1");
    assert_eq!(result.state.url, "https://example.com/page");
    assert_eq!(result.state.title, "Example Page");
    assert!(!result.state.loading);
    assert_eq!(result.navigation, Some(BrowserNavigationStatus::Completed));
    assert_eq!(result.visible, Some(true));

    let ready = emitted_named(&setup.emitted, "onBrowserViewReady");
    assert_eq!(ready.len(), 1, "ready must be emitted once: {ready:?}");
    assert_eq!(ready[0]["tabId"], json!("tab-1"));
    assert_eq!(ready[0]["workspaceKey"], json!("ws-1"));
    assert_eq!(ready[0]["sessionId"], json!("s-1"));
    assert_eq!(ready[0]["browserId"], json!("iab:1"));

    let operations = emitted_named(&setup.emitted, "onBrowserViewOperation");
    assert_eq!(operations.len(), 1);
    assert_eq!(operations[0]["tabId"], json!("tab-1"));
    assert_eq!(operations[0]["resetsResizeBaseline"], json!(true));

    let visibility = emitted_named(&setup.emitted, "onBrowserViewVisibility");
    assert_eq!(visibility.len(), 1);
    assert_eq!(visibility[0]["visible"], json!(true));
    assert_eq!(visibility[0]["tabId"], json!("tab-1"));

    let calls = setup.mock.calls();
    assert!(
        calls.iter().any(|line| line.starts_with("create:tab-1:")),
        "calls: {calls:?}"
    );
    assert!(
        !calls.iter().any(|line| line.starts_with("navigate:tab-1:")),
        "initial navigation must use GuestSpec initial_url: {calls:?}"
    );
    let _ = std::fs::remove_dir_all(&setup.data_root);
}

#[test]
fn agent_open_without_activate_skips_visibility_event() {
    let setup = setup_with(None, |_| {}, None);
    setup.mock.enable_auto_navigation();
    let (route, context) = agent_route_context("ws-1", "s-1");
    let attach = spawn_auto_attach(Arc::clone(&setup.manager), Arc::clone(&setup.emitted), 78);
    let response = agent_call(
        &setup.manager,
        &context,
        &route,
        BrowserToolAction::Open {
            url: "about:blank".to_owned(),
            activate: false,
        },
    )
    .unwrap();
    attach.join().unwrap();
    let BrowserToolResponse::Open(result) = response else {
        panic!("expected open response");
    };
    assert_eq!(result.navigation, Some(BrowserNavigationStatus::Completed));
    assert_eq!(result.visible, Some(false));
    assert!(emitted_named(&setup.emitted, "onBrowserViewVisibility").is_empty());
    let ready = emitted_named(&setup.emitted, "onBrowserViewReady");
    assert_eq!(ready.len(), 1);
    assert_eq!(ready[0]["activate"], json!(false));
    let _ = std::fs::remove_dir_all(&setup.data_root);
}

#[test]
fn agent_open_empty_shell_residency_report_keeps_restore_url_for_attach() {
    let setup = setup_with(None, |_| {}, None);
    setup.mock.enable_auto_navigation();
    let (route, context) = agent_route_context("ws-1", "s-1");
    let url = "https://example.com/agent-target";
    let attach = spawn_auto_empty_shell_report_then_attach(
        Arc::clone(&setup.manager),
        Arc::clone(&setup.emitted),
        79,
    );
    let response = agent_call(
        &setup.manager,
        &context,
        &route,
        BrowserToolAction::Open {
            url: url.to_owned(),
            activate: false,
        },
    )
    .unwrap();
    attach.join().unwrap();
    let BrowserToolResponse::Open(result) = response else {
        panic!("expected open response");
    };
    assert_eq!(result.tab_id, "tab-1");
    assert_eq!(result.navigation, Some(BrowserNavigationStatus::Completed));
    assert_eq!(
        result.state.url, url,
        "restore URL must survive the empty-shell residency report"
    );
    assert_eq!(result.visible, Some(false));

    let id = TabId::new("tab-1").unwrap();
    {
        let inner = setup.manager.lock_inner();
        let tab = inner.host.tab(&id).unwrap();
        assert_eq!(tab.origin, TabOrigin::Agent);
        assert_eq!(tab.restore_url.as_deref(), Some(url));
    }
    let spec = setup
        .mock
        .specs
        .lock()
        .unwrap()
        .get("tab-1")
        .cloned()
        .unwrap();
    assert_eq!(
        spec.initial_url, url,
        "guest must be created with the target URL"
    );
    let calls = setup.mock.calls();
    assert!(
        calls.iter().any(|line| line.starts_with("create:tab-1:")),
        "calls: {calls:?}"
    );
    assert!(
        !calls.iter().any(|line| line.starts_with("navigate:tab-1:")),
        "initial navigation must use GuestSpec initial_url: {calls:?}"
    );
    let _ = std::fs::remove_dir_all(&setup.data_root);
}

#[test]
fn human_tab_report_residency_null_restore_url_still_clears() {
    let (manager, mock, _emitted) = setup(None);
    let human_report = |restore_url: Option<&str>| {
        json!({
            "tabId": "tab-human",
            "workspaceKey": "ws-1",
            "sessionId": "s-1",
            "selected": true,
            "visible": true,
            "currentTask": true,
            "loading": false,
            "restoreUrl": restore_url,
            "title": null
        })
    };
    run(
        &manager,
        "browserViewReportResidency",
        human_report(Some("https://example.com/human")),
    )
    .unwrap();
    let id = TabId::new("tab-human").unwrap();
    {
        let inner = manager.lock_inner();
        let tab = inner.host.tab(&id).unwrap();
        assert_eq!(tab.origin, TabOrigin::User);
        assert_eq!(
            tab.restore_url.as_deref(),
            Some("https://example.com/human")
        );
    }

    run(&manager, "browserViewReportResidency", human_report(None)).unwrap();
    {
        let inner = manager.lock_inner();
        let tab = inner.host.tab(&id).unwrap();
        assert_eq!(tab.restore_url, None, "human null clear must still apply");
    }
    let attached = run(
        &manager,
        "browserViewAttachGuest",
        attach_payload("tab-human", 61),
    )
    .unwrap();
    assert_eq!(attached["ok"], json!(true), "attach: {attached}");
    let spec = mock
        .specs
        .lock()
        .unwrap()
        .get("tab-human")
        .cloned()
        .unwrap();
    assert_eq!(spec.initial_url, "about:blank");
}

#[test]
fn agent_tab_report_residency_non_empty_restore_url_still_updates() {
    let (manager, mock, _emitted) = setup(None);
    let id = create_agent_tab(&manager, "tab-1");
    let report = |restore_url: &str| {
        json!({
            "tabId": "tab-1",
            "workspaceKey": "ws-1",
            "sessionId": "s-1",
            "selected": true,
            "visible": true,
            "currentTask": true,
            "loading": false,
            "restoreUrl": restore_url,
            "title": null
        })
    };
    run(
        &manager,
        "browserViewReportResidency",
        report("https://example.com/initial"),
    )
    .unwrap();
    {
        let inner = manager.lock_inner();
        let tab = inner.host.tab(&id).unwrap();
        assert_eq!(tab.origin, TabOrigin::Agent);
        assert_eq!(
            tab.restore_url.as_deref(),
            Some("https://example.com/initial")
        );
    }
    run(
        &manager,
        "browserViewReportResidency",
        report("https://example.com/updated"),
    )
    .unwrap();
    {
        let inner = manager.lock_inner();
        let tab = inner.host.tab(&id).unwrap();
        assert_eq!(
            tab.restore_url.as_deref(),
            Some("https://example.com/updated")
        );
    }
    let attached = run(
        &manager,
        "browserViewAttachGuest",
        attach_payload("tab-1", 62),
    )
    .unwrap();
    assert_eq!(attached["ok"], json!(true), "attach: {attached}");
    let spec = mock.specs.lock().unwrap().get("tab-1").cloned().unwrap();
    assert_eq!(spec.initial_url, "https://example.com/updated");
}

#[test]
fn agent_open_attach_timeout_rolls_back_tab_and_emits_close() {
    let setup = setup_with(None, |_| {}, None);
    setup.mock.enable_auto_navigation();
    let (route, context) = agent_route_context("ws-1", "s-1");
    let timeouts = AgentPortTimeouts {
        lock: Duration::from_millis(60),
        attach: Duration::from_millis(60),
        navigation: Duration::from_millis(120),
        cdp: Duration::from_millis(60),
        bounds_lookup: Duration::from_millis(60),
        bounds_budget: Duration::from_millis(120),
    };
    let error = agent_call_with_timeouts(
        &setup.manager,
        &context,
        &route,
        BrowserToolAction::Open {
            url: "https://example.com/never".to_owned(),
            activate: true,
        },
        &timeouts,
    )
    .unwrap_err();
    assert_eq!(error.code, BrowserToolError::ATTACH_TIMEOUT);
    {
        let inner = setup.manager.lock_inner();
        assert_eq!(inner.host.tab_count(), 0, "timed-out open must roll back");
        assert!(!inner.pre_ready_tabs.contains("tab-1"));
        assert!(!inner.agent_locks.contains_key("tab-1"));
    }
    assert_eq!(emitted_named(&setup.emitted, "onBrowserViewReady").len(), 1);
    let close = emitted_named(&setup.emitted, "onBrowserViewCloseTab");
    assert_eq!(close.len(), 1);
    assert_eq!(close[0]["tabId"], json!("tab-1"));
    assert!(emitted_named(&setup.emitted, "onBrowserViewVisibility").is_empty());
    let _ = std::fs::remove_dir_all(&setup.data_root);
}

#[test]
fn agent_open_rejects_blocked_urls_without_creating_a_tab() {
    let (manager, mock, emitted) = setup(None);
    let (route, context) = agent_route_context("ws-1", "s-1");
    for url in [
        "",
        "file:///C:/secret.txt",
        "https://user:pass@example.com/private",
        "javascript:alert(1)",
        "witcode-html://1.aaaa.bbbb/index.html",
        "data:text/html,hi",
    ] {
        let error = agent_call(
            &manager,
            &context,
            &route,
            BrowserToolAction::Open {
                url: url.to_owned(),
                activate: false,
            },
        )
        .unwrap_err();
        assert_eq!(error.code, BrowserToolError::URL_BLOCKED, "url {url}");
        assert!(!error.message.contains("secret.txt"));
        assert!(!error.message.contains("pass@"));
    }
    assert_eq!(manager.lock_inner().host.tab_count(), 0);
    assert!(
        mock.calls().is_empty(),
        "blocked URL must not touch the engine: {:?}",
        mock.calls()
    );
    assert!(emitted_named(&emitted, "onBrowserViewReady").is_empty());
}

#[test]
fn agent_navigation_updates_browser_use_side_pane_state() {
    let setup = setup_with(None, |_| {}, None);
    setup.mock.enable_auto_navigation();
    setup
        .mock
        .set_navigation_title("https://example.com/b", "Page B");
    setup_agent_tab_with_guest(&setup, "tab-1", 51);
    let (route, context) = agent_route_context("ws-1", "s-1");
    clear_emitted(&setup.emitted);

    let response = agent_call(
        &setup.manager,
        &context,
        &route,
        BrowserToolAction::Navigate {
            tab_id: Some("tab-1".to_owned()),
            url: "https://example.com/b".to_owned(),
            activate: false,
        },
    )
    .unwrap();
    let BrowserToolResponse::Navigate(result) = response else {
        panic!("expected navigate response");
    };
    assert_eq!(result.state.url, "https://example.com/b");
    assert_eq!(result.state.title, "Page B");
    let ready = emitted_named(&setup.emitted, "onBrowserViewReady");
    assert!(
        ready.is_empty(),
        "navigate must not replay ready: {ready:?}"
    );
    let ops = emitted_named(&setup.emitted, "onBrowserViewOperation");
    assert!(ops.iter().any(|payload| payload["tabId"] == json!("tab-1")));
    let _ = std::fs::remove_dir_all(&setup.data_root);
}

#[test]
fn agent_navigate_validates_url_and_waits_for_navigation() {
    let setup = setup_with(None, |_| {}, None);
    setup.mock.enable_auto_navigation();
    setup
        .mock
        .set_navigation_title("https://example.com/b", "Page B");
    setup_agent_tab_with_guest(&setup, "tab-1", 51);
    let (route, context) = agent_route_context("ws-1", "s-1");

    let response = agent_call(
        &setup.manager,
        &context,
        &route,
        BrowserToolAction::Navigate {
            tab_id: Some("tab-1".to_owned()),
            url: "https://example.com/b".to_owned(),
            activate: true,
        },
    )
    .unwrap();
    let BrowserToolResponse::Navigate(result) = response else {
        panic!("expected navigate response");
    };
    assert_eq!(result.tab_id, "tab-1");
    assert_eq!(result.state.url, "https://example.com/b");
    assert_eq!(result.state.title, "Page B");
    assert_eq!(result.navigation, Some(BrowserNavigationStatus::Completed));
    assert_eq!(result.visible, Some(true));
    let calls = setup.mock.calls();
    assert!(
        calls
            .iter()
            .any(|line| line == "navigate:tab-1:https://example.com/b"),
        "calls: {calls:?}"
    );
    assert!(emitted_named(&setup.emitted, "onBrowserViewOperation")
        .iter()
        .any(|payload| payload["tabId"] == json!("tab-1")
            && payload["resetsResizeBaseline"] == json!(false)));
    assert!(emitted_named(&setup.emitted, "onBrowserViewVisibility")
        .iter()
        .any(|payload| payload["visible"] == json!(true) && payload["tabId"] == json!("tab-1")));

    setup.mock.clear_calls();
    let error = agent_call(
        &setup.manager,
        &context,
        &route,
        BrowserToolAction::Navigate {
            tab_id: Some("tab-1".to_owned()),
            url: "file:///C:/secret.txt".to_owned(),
            activate: false,
        },
    )
    .unwrap_err();
    assert_eq!(error.code, BrowserToolError::URL_BLOCKED);
    assert!(setup.mock.calls().is_empty());

    let error = agent_call(
        &setup.manager,
        &context,
        &route,
        BrowserToolAction::Navigate {
            tab_id: Some("tab-missing".to_owned()),
            url: "https://example.com/b".to_owned(),
            activate: false,
        },
    )
    .unwrap_err();
    assert_eq!(error.code, BrowserToolError::TAB_NOT_FOUND);

    create_agent_tab(&setup.manager, "tab-2");
    let error = agent_call(
        &setup.manager,
        &context,
        &route,
        BrowserToolAction::Navigate {
            tab_id: Some("tab-2".to_owned()),
            url: "https://example.com/b".to_owned(),
            activate: false,
        },
    )
    .unwrap_err();
    assert_eq!(error.code, BrowserToolError::GUEST_NOT_ATTACHED);

    {
        let mut inner = setup.manager.lock_inner();
        let other = OwnerScope::new("test-window", "ws-1", None, "s-2").unwrap();
        inner
            .host
            .create_tab_at(
                NewTab::agent(other)
                    .with_id(TabId::new("tab-other").unwrap())
                    .with_opened_at(unix_millis()),
                unix_secs(),
            )
            .unwrap();
    }
    run(
        &setup.manager,
        "browserViewAttachGuest",
        json!({
            "key": "tab-other",
            "webContentsId": 53,
            "active": false,
            "workspaceKey": "ws-1",
            "sessionId": "s-2"
        }),
    )
    .unwrap();
    let error = agent_call(
        &setup.manager,
        &context,
        &route,
        BrowserToolAction::Navigate {
            tab_id: Some("tab-other".to_owned()),
            url: "https://example.com/b".to_owned(),
            activate: false,
        },
    )
    .unwrap_err();
    assert_eq!(error.code, BrowserToolError::TAB_NOT_FOUND);
    let _ = std::fs::remove_dir_all(&setup.data_root);
}

#[test]
fn agent_navigate_ignores_stale_completion_and_settles_old_failure_before_new_start() {
    let setup = setup_with(None, |_| {}, None);
    setup.mock.enable_auto_navigation();
    setup_agent_tab_with_guest(&setup, "tab-1", 51);
    let (route, context) = agent_route_context("ws-1", "s-1");

    // An unmatched completion is folded instead of being mistaken for this navigate.
    setup
        .mock
        .emit_mock_navigation("tab-1", "https://example.com/stale");
    let response = agent_call(
        &setup.manager,
        &context,
        &route,
        BrowserToolAction::Navigate {
            tab_id: Some("tab-1".to_owned()),
            url: "https://example.com/current".to_owned(),
            activate: false,
        },
    )
    .unwrap();
    let BrowserToolResponse::Navigate(result) = response else {
        panic!("expected navigate response");
    };
    assert_eq!(result.navigation, Some(BrowserNavigationStatus::Completed));
    assert_eq!(result.state.url, "https://example.com/current");

    // A failed navigation that completes before this operation starts must settle: a new
    // successful navigation is still reported as Completed, not as a stale failure.
    setup.mock.fail_next_navigation();
    setup
        .mock
        .emit_mock_navigation("tab-1", "https://example.com/old-failure");
    // Wait past the failure-settle window (250ms) so this old failure cannot poison the next
    // navigation with a stale failure candidate.
    std::thread::sleep(Duration::from_millis(300));
    let response = agent_call(
        &setup.manager,
        &context,
        &route,
        BrowserToolAction::Navigate {
            tab_id: Some("tab-1".to_owned()),
            url: "https://example.com/new-success".to_owned(),
            activate: false,
        },
    )
    .unwrap();
    let BrowserToolResponse::Navigate(result) = response else {
        panic!("expected navigate response");
    };
    assert_eq!(result.navigation, Some(BrowserNavigationStatus::Completed));
    assert_eq!(result.state.url, "https://example.com/new-success");
    let _ = std::fs::remove_dir_all(&setup.data_root);
}

#[test]
fn agent_navigation_failure_and_timeout_are_reported() {
    let setup = setup_with(None, |_| {}, None);
    setup.mock.enable_auto_navigation();
    setup_agent_tab_with_guest(&setup, "tab-1", 51);
    let (route, context) = agent_route_context("ws-1", "s-1");

    setup.mock.fail_next_navigation();
    let error = agent_call(
        &setup.manager,
        &context,
        &route,
        BrowserToolAction::Navigate {
            tab_id: None,
            url: "https://example.com/fail".to_owned(),
            activate: false,
        },
    )
    .unwrap_err();
    assert_eq!(error.code, BrowserToolError::NAVIGATION_FAILED);
    assert!(!error.message.contains("example.com"));

    setup.mock.skip_next_navigation_events();
    let timeouts = AgentPortTimeouts {
        lock: Duration::from_millis(80),
        attach: Duration::from_millis(80),
        navigation: Duration::from_millis(120),
        cdp: Duration::from_millis(80),
        bounds_lookup: Duration::from_millis(80),
        bounds_budget: Duration::from_millis(120),
    };
    let response = agent_call_with_timeouts(
        &setup.manager,
        &context,
        &route,
        BrowserToolAction::Navigate {
            tab_id: Some("tab-1".to_owned()),
            url: "https://example.com/slow".to_owned(),
            activate: false,
        },
        &timeouts,
    )
    .unwrap();
    let BrowserToolResponse::Navigate(result) = response else {
        panic!("expected navigate response");
    };
    assert_eq!(result.navigation, Some(BrowserNavigationStatus::Timeout));
    let _ = std::fs::remove_dir_all(&setup.data_root);
}

#[test]
fn agent_history_commands_use_fixed_runtime_expressions() {
    let setup = setup_with(None, |_| {}, None);
    setup.mock.enable_auto_navigation();
    setup_agent_tab_with_guest(&setup, "tab-1", 51);
    let (route, context) = agent_route_context("ws-1", "s-1");

    setup
        .mock
        .set_next_history_url(Some("https://example.com/prev"));
    let response = agent_call(
        &setup.manager,
        &context,
        &route,
        BrowserToolAction::Back { tab_id: None },
    )
    .unwrap();
    let BrowserToolResponse::Back(result) = response else {
        panic!("expected back response");
    };
    assert_eq!(result.navigation, Some(BrowserNavigationStatus::Completed));
    assert_eq!(result.state.url, "https://example.com/prev");
    assert!(setup
        .mock
        .calls()
        .iter()
        .any(|line| line.contains("Runtime.evaluate") && line.contains("history.back()")));

    setup.mock.clear_calls();
    setup
        .mock
        .set_next_history_url(Some("https://example.com/next"));
    let response = agent_call(
        &setup.manager,
        &context,
        &route,
        BrowserToolAction::Forward {
            tab_id: Some("tab-1".to_owned()),
        },
    )
    .unwrap();
    let BrowserToolResponse::Forward(result) = response else {
        panic!("expected forward response");
    };
    assert_eq!(result.state.url, "https://example.com/next");
    assert!(setup
        .mock
        .calls()
        .iter()
        .any(|line| line.contains("history.forward()")));

    setup.mock.clear_calls();
    let response = agent_call(
        &setup.manager,
        &context,
        &route,
        BrowserToolAction::Reload {
            tab_id: Some("tab-1".to_owned()),
        },
    )
    .unwrap();
    let BrowserToolResponse::Reload(result) = response else {
        panic!("expected reload response");
    };
    assert_eq!(result.state.url, "https://example.com/next");
    assert_eq!(result.navigation, Some(BrowserNavigationStatus::Completed));
    assert!(setup
        .mock
        .calls()
        .iter()
        .any(|line| line.contains("location.reload()")));
    assert!(emitted_named(&setup.emitted, "onBrowserViewOperation")
        .iter()
        .any(|payload| payload["resetsResizeBaseline"] == json!(false)));
    let _ = std::fs::remove_dir_all(&setup.data_root);
}

#[test]
fn agent_history_no_history_fails_fast() {
    let setup = setup_with(None, |_| {}, None);
    setup.mock.enable_auto_navigation();
    setup_agent_tab_with_guest(&setup, "tab-1", 51);
    let (route, context) = agent_route_context("ws-1", "s-1");
    setup.mock.queue_cdp_response(
        "Runtime.evaluate",
        json!({"result": {"result": {"type": "string", "value": "no_history"}}}),
    );
    let started = std::time::Instant::now();
    let error = agent_call(
        &setup.manager,
        &context,
        &route,
        BrowserToolAction::Back { tab_id: None },
    )
    .unwrap_err();
    assert_eq!(error.code, BrowserToolError::NAVIGATION_FAILED);
    assert!(started.elapsed() < Duration::from_secs(2));
    let _ = std::fs::remove_dir_all(&setup.data_root);
}

#[test]
fn agent_port_default_timeouts_match_handler_budgets() {
    let timeouts = AgentPortTimeouts::default();
    assert_eq!(timeouts.attach, Duration::from_secs(6));
    assert_eq!(timeouts.navigation, Duration::from_secs(8));
    assert_eq!(timeouts.lock, Duration::from_secs(2));
    assert_eq!(timeouts.cdp, Duration::from_secs(2));
}

#[test]
fn agent_snapshot_parses_ax_tree_bounds_text_and_masks_passwords() {
    let setup = setup_with(None, |_| {}, None);
    setup.mock.enable_auto_navigation();
    setup_agent_tab_with_guest(&setup, "tab-1", 51);
    let (route, context) = agent_route_context("ws-1", "s-1");
    setup.mock.queue_cdp_response(
        "Accessibility.getFullAXTree",
        json!({
            "nodes": [
                {"ignored": true, "role": {"value": "button"}, "name": {"value": "Hidden"}},
                {"role": {"value": "RootWebArea"}, "name": {"value": "Doc"}},
                {"role": {"value": "button"}, "name": {"value": "Submit"}, "backendDOMNodeId": 101,
                 "properties": [{"name": "disabled", "value": {"value": true}}]},
                {"role": {"value": "textbox"}, "name": {"value": "Password"}, "value": {"value": "secret123"}},
                {"role": {"value": "link"}, "name": {"value": "Docs"}, "backendDOMNodeId": 102},
                {"role": {"value": "link"}, "name": {"value": "Later"}, "backendDOMNodeId": 103},
                {"role": {"value": "StaticText"}, "name": {"value": "Static copy"}}
            ]
        }),
    );
    setup.mock.queue_cdp_response(
        "DOM.getBoxModel",
        json!({"model": {"border": [10, 20, 110, 20, 110, 50, 10, 50]}}),
    );
    setup
        .mock
        .queue_cdp_response("DOM.getBoxModel", json!({"error": {"message": "no box"}}));
    setup.mock.queue_cdp_response(
        "DOM.getBoxModel",
        json!({"model": {"border": [0, 0, 10, 0, 10, 10, 0, 10]}}),
    );
    setup.mock.queue_cdp_response(
        "Runtime.evaluate",
        json!({"result": {"type": "string", "value": "Hello world"}}),
    );

    let response = agent_call(
        &setup.manager,
        &context,
        &route,
        BrowserToolAction::Snapshot {
            tab_id: Some("tab-1".to_owned()),
            max_elements: 10,
            include_text: true,
            max_text_chars: 5,
        },
    )
    .unwrap();
    let BrowserToolResponse::Snapshot(result) = response else {
        panic!("expected snapshot response");
    };
    assert_eq!(result.tab_id, "tab-1");
    assert!(result.snapshot_id.starts_with("snap-"));
    assert_eq!(result.url, "about:blank");
    assert_eq!(result.text, "Hello");
    assert!(result.truncated, "text truncation must set truncated");
    assert_eq!(result.elements.len(), 4, "elements: {:?}", result.elements);
    assert_eq!(result.elements[0].ref_id, "e1");
    assert_eq!(result.elements[0].role, "button");
    assert_eq!(result.elements[0].name, "Submit");
    assert_eq!(result.elements[0].enabled, Some(false));
    assert_eq!(
        result.elements[0].bounds,
        Some(BrowserRect {
            x: 10.0,
            y: 20.0,
            width: 100.0,
            height: 30.0,
        })
    );
    assert_eq!(result.elements[1].role, "textbox");
    assert_eq!(result.elements[1].name, "Password");
    assert!(
        result.elements[1].value.is_none(),
        "password values must be masked"
    );
    assert!(result.elements[2].bounds.is_none());
    assert!(result.elements[3].bounds.is_none());
    let box_calls = setup
        .mock
        .calls()
        .into_iter()
        .filter(|line| line.contains("DOM.getBoxModel"))
        .count();
    assert_eq!(
        box_calls, 2,
        "first failed bounds lookup must stop further queries"
    );
    let _ = std::fs::remove_dir_all(&setup.data_root);
}

#[test]
fn agent_snapshot_accepts_wrapped_responses_and_fails_closed() {
    let setup = setup_with(None, |_| {}, None);
    setup.mock.enable_auto_navigation();
    setup_agent_tab_with_guest(&setup, "tab-1", 51);
    let (route, context) = agent_route_context("ws-1", "s-1");
    setup.mock.queue_cdp_response(
        "Accessibility.getFullAXTree",
        json!({"result": {"nodes": [{"role": {"value": "button"}, "name": {"value": "Go"}}]}}),
    );
    setup.mock.queue_cdp_response(
        "Runtime.evaluate",
        json!({"result": {"result": {"type": "string", "value": "Wrapped text"}, "exceptionDetails": null}}),
    );
    let response = agent_call(
        &setup.manager,
        &context,
        &route,
        BrowserToolAction::Snapshot {
            tab_id: None,
            max_elements: 1,
            include_text: true,
            max_text_chars: 100,
        },
    )
    .unwrap();
    let BrowserToolResponse::Snapshot(result) = response else {
        panic!("expected snapshot response");
    };
    assert_eq!(result.elements.len(), 1);
    assert_eq!(result.elements[0].name, "Go");
    assert_eq!(result.text, "Wrapped text");
    assert!(
        !result.truncated,
        "small snapshot without lookup errors must not be marked truncated"
    );

    setup.mock.queue_cdp_response(
        "Accessibility.getFullAXTree",
        json!({"error": {"message": "boom"}}),
    );
    let error = agent_call(
        &setup.manager,
        &context,
        &route,
        BrowserToolAction::Snapshot {
            tab_id: None,
            max_elements: 1,
            include_text: false,
            max_text_chars: 0,
        },
    )
    .unwrap_err();
    assert_eq!(error.code, "snapshot_failed");
    assert!(!error.message.contains("boom"));

    setup.mock.queue_cdp_response(
        "Accessibility.getFullAXTree",
        json!({"nodes": [{"role": {"value": "button"}, "name": {"value": "Go"}}]}),
    );
    setup.mock.queue_cdp_response(
        "Runtime.evaluate",
        json!({"result": {"type": "object"}, "exceptionDetails": {"text": "Uncaught"}}),
    );
    let error = agent_call(
        &setup.manager,
        &context,
        &route,
        BrowserToolAction::Snapshot {
            tab_id: None,
            max_elements: 1,
            include_text: true,
            max_text_chars: 10,
        },
    )
    .unwrap_err();
    assert_eq!(error.code, "snapshot_failed");

    setup.mock.queue_cdp_response(
        "Accessibility.getFullAXTree",
        json!({"nodes": [
            {"role": {"value": "button"}, "name": {"value": "A"}},
            {"role": {"value": "button"}, "name": {"value": "B"}},
            {"role": {"value": "button"}, "name": {"value": "C"}}
        ]}),
    );
    let response = agent_call(
        &setup.manager,
        &context,
        &route,
        BrowserToolAction::Snapshot {
            tab_id: None,
            max_elements: 2,
            include_text: false,
            max_text_chars: 0,
        },
    )
    .unwrap();
    let BrowserToolResponse::Snapshot(result) = response else {
        panic!("expected snapshot response");
    };
    assert_eq!(result.elements.len(), 2);
    assert!(result.truncated);
    assert_eq!(result.elements[1].ref_id, "e2");
    let _ = std::fs::remove_dir_all(&setup.data_root);
}

#[test]
fn agent_screenshot_returns_png_and_enforces_clip_full_page_and_limits() {
    let setup = setup_with(None, |_| {}, None);
    setup.mock.enable_auto_navigation();
    setup_agent_tab_with_guest(&setup, "tab-1", 51);
    let (route, context) = agent_route_context("ws-1", "s-1");

    let response = agent_call(
        &setup.manager,
        &context,
        &route,
        BrowserToolAction::Screenshot {
            tab_id: Some("tab-1".to_owned()),
            clip: None,
            full_page: false,
        },
    )
    .unwrap();
    let BrowserToolResponse::Screenshot(result) = response else {
        panic!("expected screenshot response");
    };
    assert_eq!(result.tab_id, "tab-1");
    assert_eq!(result.mime_type, "image/png");
    assert_eq!((result.width, result.height), (640, 400));
    assert_eq!(result.size, test_png().len() as u64);
    assert!(result.data_base64.is_some());
    assert!(result.image_ref.is_none());
    assert!(setup
        .mock
        .calls()
        .iter()
        .any(|line| line == "capture:tab-1"));

    setup.mock.clear_calls();
    setup.mock.queue_cdp_response(
        "Page.getLayoutMetrics",
        json!({"cssVisualViewport": {"clientWidth": 800.0, "clientHeight": 600.0}}),
    );
    setup
        .mock
        .set_capture_result(Ok(test_png_with_size(100, 50)));
    let response = agent_call(
        &setup.manager,
        &context,
        &route,
        BrowserToolAction::Screenshot {
            tab_id: None,
            clip: Some(BrowserScreenshotClip {
                x: 10.0,
                y: 20.0,
                width: 100.0,
                height: 50.0,
            }),
            full_page: false,
        },
    )
    .unwrap();
    let BrowserToolResponse::Screenshot(result) = response else {
        panic!("expected screenshot response");
    };
    assert_eq!((result.width, result.height), (100, 50));
    assert!(
        setup
            .mock
            .calls()
            .iter()
            .any(|line| line == "capture:tab-1:clip:10,20,100,50"),
        "calls: {:?}",
        setup.mock.calls()
    );
    assert!(setup
        .mock
        .calls()
        .iter()
        .any(|line| line.contains("cdp:tab-1:Page.getLayoutMetrics:")));

    setup.mock.clear_calls();
    setup.mock.queue_cdp_response(
        "Page.getLayoutMetrics",
        json!({"cssVisualViewport": {"clientWidth": 800.0, "clientHeight": 600.0}}),
    );
    let error = agent_call(
        &setup.manager,
        &context,
        &route,
        BrowserToolAction::Screenshot {
            tab_id: None,
            clip: Some(BrowserScreenshotClip {
                x: 700.0,
                y: 0.0,
                width: 200.0,
                height: 50.0,
            }),
            full_page: false,
        },
    )
    .unwrap_err();
    assert_eq!(error.code, "clip_out_of_view");
    assert!(!setup
        .mock
        .calls()
        .iter()
        .any(|line| line.starts_with("capture:")));

    setup.mock.clear_calls();
    let error = agent_call(
        &setup.manager,
        &context,
        &route,
        BrowserToolAction::Screenshot {
            tab_id: None,
            clip: Some(BrowserScreenshotClip {
                x: -1.0,
                y: 0.0,
                width: 10.0,
                height: 10.0,
            }),
            full_page: false,
        },
    )
    .unwrap_err();
    assert_eq!(error.code, "clip_out_of_view");
    assert!(setup.mock.calls().is_empty());

    setup.mock.clear_calls();
    setup.mock.set_capture_result(Ok(test_png()));
    setup.mock.queue_cdp_response(
        "Page.getLayoutMetrics",
        json!({"cssContentSize": {"width": 3840.0, "height": 2160.0}}),
    );
    let full = agent_call(
        &setup.manager,
        &context,
        &route,
        BrowserToolAction::Screenshot {
            tab_id: None,
            clip: None,
            full_page: true,
        },
    )
    .unwrap();
    let BrowserToolResponse::Screenshot(full) = full else {
        panic!("expected screenshot response");
    };
    assert_eq!(full.width, 640);
    assert_eq!(full.truncated, Some(true));
    assert_eq!(full.image_ref.as_deref(), Some("downscaled_3840x2160_p500"));
    assert!(setup
        .mock
        .calls()
        .iter()
        .any(|line| line.contains("cdp:tab-1:Page.getLayoutMetrics:")));
    assert!(setup
        .mock
        .calls()
        .iter()
        .any(|line| line == "capture:tab-1:clip:0,0,3840,2160"));

    setup
        .mock
        .set_capture_result(Ok(test_png_with_size(2000, 100)));
    let error = agent_call(
        &setup.manager,
        &context,
        &route,
        BrowserToolAction::Screenshot {
            tab_id: None,
            clip: None,
            full_page: false,
        },
    )
    .unwrap_err();
    assert_eq!(error.code, BrowserToolError::SCREENSHOT_TOO_LARGE);
    assert!(error.message.contains("2000x100"));
    assert!(error.message.contains("1920x1080"));

    setup.mock.set_capture_result(Ok(vec![0u8; 40]));
    let error = agent_call(
        &setup.manager,
        &context,
        &route,
        BrowserToolAction::Screenshot {
            tab_id: None,
            clip: None,
            full_page: false,
        },
    )
    .unwrap_err();
    assert_eq!(error.code, "screenshot_failed");

    setup
        .mock
        .set_capture_result(Err(EngineCallError::Timeout("capture".to_owned())));
    let error = agent_call(
        &setup.manager,
        &context,
        &route,
        BrowserToolAction::Screenshot {
            tab_id: None,
            clip: None,
            full_page: false,
        },
    )
    .unwrap_err();
    assert_eq!(error.code, BrowserToolError::ACTION_TIMEOUT);

    setup
        .mock
        .set_capture_result(Err(EngineCallError::Failed("capture: boom".to_owned())));
    let error = agent_call(
        &setup.manager,
        &context,
        &route,
        BrowserToolAction::Screenshot {
            tab_id: None,
            clip: None,
            full_page: false,
        },
    )
    .unwrap_err();
    assert_eq!(error.code, "screenshot_failed");
    assert!(!error.message.contains("boom"));
    let _ = std::fs::remove_dir_all(&setup.data_root);
}

#[test]
fn agent_close_emits_close_destroys_guest_and_rejects_foreign_tabs() {
    let setup = setup_with(None, |_| {}, None);
    setup.mock.enable_auto_navigation();
    setup_agent_tab_with_guest(&setup, "tab-1", 51);
    let (route, context) = agent_route_context("ws-1", "s-1");
    let response = agent_call(
        &setup.manager,
        &context,
        &route,
        BrowserToolAction::Close {
            tab_id: "tab-1".to_owned(),
        },
    )
    .unwrap();
    let BrowserToolResponse::Close(result) = response else {
        panic!("expected close response");
    };
    assert_eq!(result.tab_id, "tab-1");
    assert!(result.closed);
    assert!(setup
        .mock
        .calls()
        .iter()
        .any(|line| line == "destroy:tab-1"));
    let close = emitted_named(&setup.emitted, "onBrowserViewCloseTab");
    assert_eq!(close.len(), 1);
    assert_eq!(close[0]["tabId"], json!("tab-1"));
    assert!(emitted_named(&setup.emitted, "onBrowserViewOperation")
        .iter()
        .any(|payload| payload["tabId"] == json!("tab-1")));
    assert_eq!(setup.manager.lock_inner().host.tab_count(), 0);

    let error = agent_call(
        &setup.manager,
        &context,
        &route,
        BrowserToolAction::Close {
            tab_id: "tab-1".to_owned(),
        },
    )
    .unwrap_err();
    assert_eq!(error.code, BrowserToolError::TAB_NOT_FOUND);

    {
        let mut inner = setup.manager.lock_inner();
        let owner = OwnerScope::new("test-window", "ws-1", None, "s-1").unwrap();
        inner
            .host
            .create_tab_at(
                NewTab::user(owner)
                    .with_id(TabId::new("tab-user").unwrap())
                    .with_opened_at(unix_millis()),
                unix_secs(),
            )
            .unwrap();
        let other = OwnerScope::new("test-window", "ws-1", None, "s-2").unwrap();
        inner
            .host
            .create_tab_at(
                NewTab::agent(other)
                    .with_id(TabId::new("tab-other").unwrap())
                    .with_opened_at(unix_millis()),
                unix_secs(),
            )
            .unwrap();
    }
    for tab_id in ["tab-user", "tab-other"] {
        let error = agent_call(
            &setup.manager,
            &context,
            &route,
            BrowserToolAction::Close {
                tab_id: tab_id.to_owned(),
            },
        )
        .unwrap_err();
        assert_eq!(error.code, BrowserToolError::TAB_NOT_FOUND, "tab {tab_id}");
    }
    assert_eq!(setup.manager.lock_inner().host.tab_count(), 2);
    let _ = std::fs::remove_dir_all(&setup.data_root);
}

#[test]
fn agent_open_cancel_during_attach_rolls_back_tab() {
    let setup = setup_with(None, |_| {}, None);
    setup.mock.enable_auto_navigation();
    let (route, context) = agent_route_context("ws-1", "s-1");
    let cancel = context.cancel.clone();
    let emitted = Arc::clone(&setup.emitted);
    let canceller = std::thread::spawn(move || {
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        loop {
            let ready = emitted
                .lock()
                .unwrap()
                .iter()
                .any(|(name, _)| name == "onBrowserViewReady");
            if ready {
                cancel.cancel();
                return;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "timed out waiting for onBrowserViewReady"
            );
            std::thread::sleep(Duration::from_millis(5));
        }
    });
    let timeouts = AgentPortTimeouts {
        lock: Duration::from_millis(100),
        attach: Duration::from_secs(2),
        navigation: Duration::from_secs(2),
        cdp: Duration::from_millis(100),
        bounds_lookup: Duration::from_millis(100),
        bounds_budget: Duration::from_millis(100),
    };
    let error = agent_call_with_timeouts(
        &setup.manager,
        &context,
        &route,
        BrowserToolAction::Open {
            url: "https://example.com/cancel".to_owned(),
            activate: false,
        },
        &timeouts,
    )
    .unwrap_err();
    canceller.join().unwrap();
    assert_eq!(error.code, BrowserToolError::CANCELLED);
    assert_eq!(setup.manager.lock_inner().host.tab_count(), 0);
    assert_eq!(
        emitted_named(&setup.emitted, "onBrowserViewCloseTab").len(),
        1
    );

    let (route, context) = agent_route_context("ws-1", "s-1");
    context.cancel.cancel();
    let error = agent_call(
        &setup.manager,
        &context,
        &route,
        BrowserToolAction::Tabs {
            action: BrowserTabsAction::List,
            tab_id: None,
        },
    )
    .unwrap_err();
    assert_eq!(error.code, BrowserToolError::CANCELLED);
    let _ = std::fs::remove_dir_all(&setup.data_root);
}

#[test]
fn agent_snapshot_truncated_covers_bounds_cap_failures_and_deadline() {
    let setup = setup_with(None, |_| {}, None);
    setup.mock.enable_auto_navigation();
    setup_agent_tab_with_guest(&setup, "tab-1", 51);
    let (route, context) = agent_route_context("ws-1", "s-1");
    let snapshot = |timeouts: &AgentPortTimeouts| {
        agent_call_with_timeouts(
            &setup.manager,
            &context,
            &route,
            BrowserToolAction::Snapshot {
                tab_id: Some("tab-1".to_owned()),
                max_elements: 200,
                include_text: false,
                max_text_chars: 0,
            },
            timeouts,
        )
    };
    let box_calls = |setup: &Setup| {
        setup
            .mock
            .calls()
            .iter()
            .filter(|line| line.contains(":DOM.getBoxModel:"))
            .count()
    };

    // 1. More than 64 elements need bounds: only 64 lookups run and truncated is set.
    let nodes: Vec<Value> = (1..=70)
        .map(|index| {
            json!({
                "role": {"value": "button"},
                "name": {"value": format!("B{index}")},
                "backendDOMNodeId": index
            })
        })
        .collect();
    setup
        .mock
        .queue_cdp_response("Accessibility.getFullAXTree", json!({ "nodes": nodes }));
    for _ in 0..64 {
        setup.mock.queue_cdp_response(
            "DOM.getBoxModel",
            json!({"model": {"border": [0, 0, 10, 0, 10, 10, 0, 10]}}),
        );
    }
    let response = snapshot(&AgentPortTimeouts::default()).unwrap();
    let BrowserToolResponse::Snapshot(result) = response else {
        panic!("expected snapshot response");
    };
    assert!(result.truncated, "bounds lookup cap must set truncated");
    assert_eq!(result.elements.len(), 70);
    assert_eq!(
        result
            .elements
            .iter()
            .filter(|element| element.bounds.is_some())
            .count(),
        64
    );
    assert!(result.elements[64].bounds.is_none());
    assert_eq!(box_calls(&setup), 64, "bounds lookups must be capped at 64");

    // 2. Elements without a backend id need no bounds and do not count as truncated.
    setup.mock.clear_calls();
    let mut nodes: Vec<Value> = (1..=64)
        .map(|index| {
            json!({
                "role": {"value": "button"},
                "name": {"value": format!("B{index}")},
                "backendDOMNodeId": index
            })
        })
        .collect();
    for index in 0..5 {
        nodes.push(json!({
            "role": {"value": "button"},
            "name": {"value": format!("NoBounds{index}")}
        }));
    }
    setup
        .mock
        .queue_cdp_response("Accessibility.getFullAXTree", json!({ "nodes": nodes }));
    for _ in 0..64 {
        setup.mock.queue_cdp_response(
            "DOM.getBoxModel",
            json!({"model": {"border": [0, 0, 10, 0, 10, 10, 0, 10]}}),
        );
    }
    let response = snapshot(&AgentPortTimeouts::default()).unwrap();
    let BrowserToolResponse::Snapshot(result) = response else {
        panic!("expected snapshot response");
    };
    assert!(
        !result.truncated,
        "64 bounds lookups with no errors must not set truncated"
    );
    assert_eq!(result.elements.len(), 69);
    assert_eq!(
        result
            .elements
            .iter()
            .filter(|element| element.bounds.is_some())
            .count(),
        64
    );

    // 3. A box model that fails to parse stops the pass and sets truncated.
    setup.mock.clear_calls();
    setup.mock.queue_cdp_response(
        "Accessibility.getFullAXTree",
        json!({"nodes": [
            {"role": {"value": "button"}, "name": {"value": "A"}, "backendDOMNodeId": 101},
            {"role": {"value": "button"}, "name": {"value": "B"}, "backendDOMNodeId": 102}
        ]}),
    );
    setup.mock.queue_cdp_response(
        "DOM.getBoxModel",
        json!({"model": {"border": [0, 0, 10, 0, 10, 10, 0, 10]}}),
    );
    setup
        .mock
        .queue_cdp_response("DOM.getBoxModel", json!({"model": {"border": [1]}}));
    let response = snapshot(&AgentPortTimeouts::default()).unwrap();
    let BrowserToolResponse::Snapshot(result) = response else {
        panic!("expected snapshot response");
    };
    assert!(result.truncated, "parse failure must set truncated");
    assert!(result.elements[0].bounds.is_some());
    assert!(result.elements[1].bounds.is_none());
    assert_eq!(box_calls(&setup), 2);

    // 4. A CDP error during bounds stops the pass and sets truncated.
    setup.mock.clear_calls();
    setup.mock.queue_cdp_response(
        "Accessibility.getFullAXTree",
        json!({"nodes": [
            {"role": {"value": "button"}, "name": {"value": "A"}, "backendDOMNodeId": 103},
            {"role": {"value": "button"}, "name": {"value": "B"}, "backendDOMNodeId": 104}
        ]}),
    );
    setup.mock.queue_cdp_response(
        "DOM.getBoxModel",
        json!({"model": {"border": [0, 0, 10, 0, 10, 10, 0, 10]}}),
    );
    setup
        .mock
        .queue_cdp_response("DOM.getBoxModel", json!({"error": {"message": "no box"}}));
    let response = snapshot(&AgentPortTimeouts::default()).unwrap();
    let BrowserToolResponse::Snapshot(result) = response else {
        panic!("expected snapshot response");
    };
    assert!(result.truncated, "lookup error must set truncated");
    assert!(result.elements[0].bounds.is_some());
    assert!(result.elements[1].bounds.is_none());
    assert_eq!(box_calls(&setup), 2);

    // 5. An exhausted bounds budget leaves later bounds unqueried and sets truncated.
    setup.mock.clear_calls();
    setup.mock.queue_cdp_response(
        "Accessibility.getFullAXTree",
        json!({"nodes": [
            {"role": {"value": "button"}, "name": {"value": "A"}, "backendDOMNodeId": 105},
            {"role": {"value": "button"}, "name": {"value": "B"}, "backendDOMNodeId": 106}
        ]}),
    );
    setup.mock.queue_cdp_response(
        "DOM.getBoxModel",
        json!({"model": {"border": [0, 0, 10, 0, 10, 10, 0, 10]}}),
    );
    let timeouts = AgentPortTimeouts {
        bounds_budget: Duration::ZERO,
        ..AgentPortTimeouts::default()
    };
    let response = snapshot(&timeouts).unwrap();
    let BrowserToolResponse::Snapshot(result) = response else {
        panic!("expected snapshot response");
    };
    assert!(result.truncated, "expired bounds budget must set truncated");
    assert!(result
        .elements
        .iter()
        .all(|element| element.bounds.is_none()));
    assert_eq!(box_calls(&setup), 0);
    let _ = std::fs::remove_dir_all(&setup.data_root);
}

#[test]
fn agent_snapshot_masks_protected_password_without_keyword_name() {
    let setup = setup_with(None, |_| {}, None);
    setup.mock.enable_auto_navigation();
    setup_agent_tab_with_guest(&setup, "tab-1", 51);
    let (route, context) = agent_route_context("ws-1", "s-1");
    setup.mock.queue_cdp_response(
        "Accessibility.getFullAXTree",
        json!({"nodes": [
            {"role": {"value": "textbox"}, "name": {"value": "PIN"}, "value": {"value": "pin-secret-123"},
             "properties": [{"name": "protected", "value": {"type": "boolean", "value": true}}]},
            {"role": {"value": "textbox"}, "name": {"value": "Name field"}, "value": {"value": "Alice"}}
        ]}),
    );
    let response = agent_call(
        &setup.manager,
        &context,
        &route,
        BrowserToolAction::Snapshot {
            tab_id: Some("tab-1".to_owned()),
            max_elements: 10,
            include_text: false,
            max_text_chars: 0,
        },
    )
    .unwrap();
    let BrowserToolResponse::Snapshot(result) = response else {
        panic!("expected snapshot response");
    };
    let pin = result
        .elements
        .iter()
        .find(|element| element.name == "PIN")
        .expect("PIN element");
    assert!(
        pin.value.is_none(),
        "protected password value must be masked"
    );
    let name = result
        .elements
        .iter()
        .find(|element| element.name == "Name field")
        .expect("Name field element");
    assert_eq!(name.value.as_deref(), Some("Alice"));
    let _ = std::fs::remove_dir_all(&setup.data_root);
}

#[test]
fn agent_snapshot_strips_unicode_bidi_and_format_characters() {
    let setup = setup_with(None, |_| {}, None);
    setup.mock.enable_auto_navigation();
    setup_agent_tab_with_guest(&setup, "tab-1", 51);
    let (route, context) = agent_route_context("ws-1", "s-1");
    setup.mock.queue_cdp_response(
        "Accessibility.getFullAXTree",
        json!({"nodes": [
            {"role": {"value": "button"}, "name": {"value": "Pay\u{202E}Pal\u{200D}\u{FEFF}"},
             "value": {"value": "x\u{202E}y"}}
        ]}),
    );
    setup.mock.queue_cdp_response(
        "Runtime.evaluate",
        json!({"result": {"type": "string", "value": "safe\u{202E}text\nnext\tcol\u{200B}\u{061C}"}}),
    );
    let response = agent_call(
        &setup.manager,
        &context,
        &route,
        BrowserToolAction::Snapshot {
            tab_id: Some("tab-1".to_owned()),
            max_elements: 10,
            include_text: true,
            max_text_chars: 100,
        },
    )
    .unwrap();
    let BrowserToolResponse::Snapshot(result) = response else {
        panic!("expected snapshot response");
    };
    assert_eq!(result.elements[0].name, "PayPal");
    assert_eq!(result.elements[0].value.as_deref(), Some("xy"));
    assert_eq!(result.text, "safetext\nnext\tcol");
    let _ = std::fs::remove_dir_all(&setup.data_root);
}

#[test]
fn agent_navigate_policy_cancelled_navigation_reports_url_blocked() {
    let setup = setup_with(None, |_| {}, None);
    setup.mock.enable_auto_navigation();
    setup_agent_tab_with_guest(&setup, "tab-1", 51);
    let (route, context) = agent_route_context("ws-1", "s-1");
    setup.mock.cancel_next_navigation_events();
    let error = agent_call(
        &setup.manager,
        &context,
        &route,
        BrowserToolAction::Navigate {
            tab_id: Some("tab-1".to_owned()),
            url: "https://example.com/redirected-to-blocked".to_owned(),
            activate: false,
        },
    )
    .unwrap_err();
    assert_eq!(error.code, BrowserToolError::URL_BLOCKED);
    assert_eq!(error.recoverable, Some(true));
    assert!(!error.message.contains("example.com"));
    let _ = std::fs::remove_dir_all(&setup.data_root);
}

#[test]
fn agent_navigate_failure_rolls_back_host_metadata() {
    let setup = setup_with(None, |_| {}, None);
    setup.mock.enable_auto_navigation();
    setup_agent_tab_with_guest(&setup, "tab-1", 51);
    // Settle the initial about:blank auto-navigation emitted during attach; the failed
    // navigate below must roll host metadata back to this settled state.
    setup.manager.poll();
    let (route, context) = agent_route_context("ws-1", "s-1");
    let (previous_restore_url, previous_loading) = {
        let inner = setup.manager.lock_inner();
        let tab = inner.host.tab(&TabId::new("tab-1").unwrap()).unwrap();
        (tab.restore_url.clone(), tab.loading)
    };
    assert_eq!(previous_restore_url.as_deref(), Some("about:blank"));
    assert!(!previous_loading);
    setup.mock.fail_next_navigate();
    let error = agent_call(
        &setup.manager,
        &context,
        &route,
        BrowserToolAction::Navigate {
            tab_id: Some("tab-1".to_owned()),
            url: "https://example.com/never-loaded".to_owned(),
            activate: false,
        },
    )
    .unwrap_err();
    assert_eq!(error.code, BrowserToolError::NAVIGATION_FAILED);
    assert!(!error.message.contains("example.com"));
    {
        let inner = setup.manager.lock_inner();
        let tab = inner.host.tab(&TabId::new("tab-1").unwrap()).unwrap();
        assert_eq!(
            tab.restore_url, previous_restore_url,
            "failed navigate must roll back restore_url"
        );
        assert_ne!(
            tab.restore_url.as_deref(),
            Some("https://example.com/never-loaded")
        );
        assert_eq!(
            tab.loading, previous_loading,
            "failed navigate must roll back loading"
        );
    }

    let response = agent_call(
        &setup.manager,
        &context,
        &route,
        BrowserToolAction::Navigate {
            tab_id: Some("tab-1".to_owned()),
            url: "https://example.com/loaded".to_owned(),
            activate: false,
        },
    )
    .unwrap();
    let BrowserToolResponse::Navigate(result) = response else {
        panic!("expected navigate response");
    };
    assert_eq!(result.navigation, Some(BrowserNavigationStatus::Completed));
    let _ = std::fs::remove_dir_all(&setup.data_root);
}

#[test]
fn agent_snapshot_cdp_timeout_reports_action_timeout_and_releases_tab_lock() {
    let setup = setup_with(None, |_| {}, None);
    setup.mock.enable_auto_navigation();
    setup_agent_tab_with_guest(&setup, "tab-1", 51);
    let (route, context) = agent_route_context("ws-1", "s-1");
    setup.mock.fail_next_cdp(EngineCallError::Timeout(
        "Accessibility.getFullAXTree timed out at https://example.com/secret".to_owned(),
    ));
    let error = agent_call(
        &setup.manager,
        &context,
        &route,
        BrowserToolAction::Snapshot {
            tab_id: Some("tab-1".to_owned()),
            max_elements: 10,
            include_text: false,
            max_text_chars: 0,
        },
    )
    .unwrap_err();
    assert_eq!(error.code, BrowserToolError::ACTION_TIMEOUT);
    assert_eq!(error.retryable, Some(true));
    assert!(!error.message.contains("example.com"));

    setup.mock.queue_cdp_response(
        "Accessibility.getFullAXTree",
        json!({"nodes": [{"role": {"value": "button"}, "name": {"value": "Go"}}]}),
    );
    let response = agent_call(
        &setup.manager,
        &context,
        &route,
        BrowserToolAction::Snapshot {
            tab_id: Some("tab-1".to_owned()),
            max_elements: 10,
            include_text: false,
            max_text_chars: 0,
        },
    )
    .unwrap();
    let BrowserToolResponse::Snapshot(result) = response else {
        panic!("expected snapshot response");
    };
    assert_eq!(result.elements.len(), 1);
    assert!(!result.truncated);
    let _ = std::fs::remove_dir_all(&setup.data_root);
}

#[test]
fn agent_destroy_guest_paths_clear_agent_bookkeeping() {
    let setup = setup_with(None, |_| {}, None);
    setup.mock.enable_auto_navigation();
    setup_agent_tab_with_guest(&setup, "tab-1", 51);
    {
        let mut inner = setup.manager.lock_inner();
        inner.pre_ready_tabs.insert("tab-1".to_owned());
        inner
            .nav_progress
            .insert("tab-1".to_owned(), Default::default());
        inner
            .agent_locks
            .insert("tab-1".to_owned(), Arc::new(Mutex::new(())));
        inner.last_activity.insert("tab-1".to_owned(), 999);
        let owner = OwnerScope::new("test-window", "ws-1", None, "s-1").unwrap();
        inner
            .host
            .close_tab(&TabId::new("tab-1").unwrap(), &owner)
            .unwrap();
        let pending = setup.manager.collect_drain(&mut inner);
        drop(inner);
        setup.manager.finish_drain(pending);
    }
    {
        let inner = setup.manager.lock_inner();
        assert!(!inner.pre_ready_tabs.contains("tab-1"));
        assert!(!inner.nav_progress.contains_key("tab-1"));
        assert!(!inner.agent_locks.contains_key("tab-1"));
        assert!(!inner.last_activity.contains_key("tab-1"));
    }
    assert!(setup
        .mock
        .calls()
        .iter()
        .any(|line| line == "destroy:tab-1"));
    let _ = std::fs::remove_dir_all(&setup.data_root);
}

#[test]
fn agent_open_without_activate_emits_live_view_state_without_stealing_focus() {
    let setup = setup_with(None, |_| {}, None);
    setup.mock.enable_auto_navigation();
    setup
        .mock
        .set_navigation_title("https://example.com/page", "Example Page");
    let (route, context) = agent_route_context("ws-1", "s-1");
    let attach = spawn_auto_attach(Arc::clone(&setup.manager), Arc::clone(&setup.emitted), 80);
    let response = agent_call(
        &setup.manager,
        &context,
        &route,
        BrowserToolAction::Open {
            url: "https://example.com/page".to_owned(),
            activate: false,
        },
    )
    .unwrap();
    attach.join().unwrap();
    let BrowserToolResponse::Open(result) = response else {
        panic!("expected open response");
    };
    assert_eq!(result.navigation, Some(BrowserNavigationStatus::Completed));

    assert!(emitted_named(&setup.emitted, "onBrowserViewVisibility").is_empty());
    let ready = emitted_named(&setup.emitted, "onBrowserViewReady");
    assert_eq!(ready.len(), 1, "ready: {ready:?}");
    assert_eq!(ready[0]["tabId"], json!("tab-1"));
    let states = emitted_named(&setup.emitted, "onBrowserViewState");
    assert!(!states.is_empty(), "open must emit live view state");
    for payload in &states {
        assert_eq!(
            payload["activate"],
            json!(false),
            "activate:false must never request focus: {payload}"
        );
        assert_eq!(payload["tabId"], json!("tab-1"));
        assert_eq!(payload["workspaceKey"], json!("ws-1"));
        assert_eq!(payload["sessionId"], json!("s-1"));
        assert_eq!(payload["browserGeneration"], json!(1));
        assert!(payload.get("browserId").and_then(Value::as_str).is_some());
        assert!(payload["loading"].is_boolean(), "loading: {payload}");
        assert!(payload["canGoBack"].is_boolean(), "{payload}");
        assert!(payload["canGoForward"].is_boolean(), "{payload}");
    }
    let last = states.last().unwrap();
    assert_eq!(last["url"], json!("https://example.com/page"));
    assert_eq!(last["title"], json!("Example Page"));
    assert_eq!(last["loading"], json!(false));
    assert_eq!(last["canGoBack"], json!(false));
    assert_eq!(last["canGoForward"], json!(false));
    assert!(
        states
            .iter()
            .any(|payload| payload["loading"] == json!(true)),
        "open should publish a loading snapshot before completion: {states:?}"
    );
    let _ = std::fs::remove_dir_all(&setup.data_root);
}

#[test]
fn agent_navigation_and_history_emit_view_state_with_scope_and_history_flags() {
    let setup = setup_with(None, |_| {}, None);
    setup.mock.enable_auto_navigation();
    setup
        .mock
        .set_navigation_title("https://example.com/a", "Page A");
    setup
        .mock
        .set_navigation_title("https://example.com/b", "Page B");
    let (route, context) = agent_route_context("ws-1", "s-1");
    let attach = spawn_auto_attach(Arc::clone(&setup.manager), Arc::clone(&setup.emitted), 81);
    agent_call(
        &setup.manager,
        &context,
        &route,
        BrowserToolAction::Open {
            url: "https://example.com/a".to_owned(),
            activate: false,
        },
    )
    .unwrap();
    attach.join().unwrap();
    clear_emitted(&setup.emitted);

    agent_call(
        &setup.manager,
        &context,
        &route,
        BrowserToolAction::Navigate {
            tab_id: Some("tab-1".to_owned()),
            url: "https://example.com/b".to_owned(),
            activate: false,
        },
    )
    .unwrap();
    assert!(emitted_named(&setup.emitted, "onBrowserViewReady").is_empty());
    assert!(emitted_named(&setup.emitted, "onBrowserViewVisibility").is_empty());
    let states = emitted_named(&setup.emitted, "onBrowserViewState");
    let last = states.last().expect("navigate must emit view state");
    assert_eq!(last["url"], json!("https://example.com/b"));
    assert_eq!(last["title"], json!("Page B"));
    assert_eq!(last["loading"], json!(false));
    assert_eq!(last["canGoBack"], json!(true));
    assert_eq!(last["canGoForward"], json!(false));
    assert_eq!(last["activate"], json!(false));
    assert_eq!(last["tabId"], json!("tab-1"));
    assert_eq!(last["workspaceKey"], json!("ws-1"));
    assert_eq!(last["sessionId"], json!("s-1"));
    assert!(states
        .iter()
        .all(|payload| payload["activate"] == json!(false)));
    assert!(
        states
            .iter()
            .any(|payload| payload["loading"] == json!(true)),
        "navigate should publish a loading snapshot: {states:?}"
    );

    clear_emitted(&setup.emitted);
    setup
        .mock
        .set_next_history_url(Some("https://example.com/a"));
    let response = agent_call(
        &setup.manager,
        &context,
        &route,
        BrowserToolAction::Back {
            tab_id: Some("tab-1".to_owned()),
        },
    )
    .unwrap();
    assert!(matches!(response, BrowserToolResponse::Back(_)));
    assert!(emitted_named(&setup.emitted, "onBrowserViewReady").is_empty());
    assert!(emitted_named(&setup.emitted, "onBrowserViewVisibility").is_empty());
    let states = emitted_named(&setup.emitted, "onBrowserViewState");
    let last = states.last().expect("back must emit view state");
    assert_eq!(last["url"], json!("https://example.com/a"));
    assert_eq!(last["title"], json!("Page A"));
    assert_eq!(last["loading"], json!(false));
    assert_eq!(last["canGoBack"], json!(false));
    assert_eq!(last["canGoForward"], json!(true));
    assert_eq!(last["activate"], json!(false));
    assert!(states
        .iter()
        .all(|payload| payload["activate"] == json!(false)));

    clear_emitted(&setup.emitted);
    setup
        .mock
        .set_next_history_url(Some("https://example.com/b"));
    let response = agent_call(
        &setup.manager,
        &context,
        &route,
        BrowserToolAction::Forward {
            tab_id: Some("tab-1".to_owned()),
        },
    )
    .unwrap();
    assert!(matches!(response, BrowserToolResponse::Forward(_)));
    let states = emitted_named(&setup.emitted, "onBrowserViewState");
    let last = states.last().expect("forward must emit view state");
    assert_eq!(last["url"], json!("https://example.com/b"));
    assert_eq!(last["title"], json!("Page B"));
    assert_eq!(last["loading"], json!(false));
    assert_eq!(last["canGoBack"], json!(true));
    assert_eq!(last["canGoForward"], json!(false));
    assert_eq!(last["activate"], json!(false));

    clear_emitted(&setup.emitted);
    let response = agent_call(
        &setup.manager,
        &context,
        &route,
        BrowserToolAction::Reload {
            tab_id: Some("tab-1".to_owned()),
        },
    )
    .unwrap();
    assert!(matches!(response, BrowserToolResponse::Reload(_)));
    assert!(emitted_named(&setup.emitted, "onBrowserViewReady").is_empty());
    let states = emitted_named(&setup.emitted, "onBrowserViewState");
    let last = states.last().expect("reload must emit view state");
    assert_eq!(last["url"], json!("https://example.com/b"));
    assert_eq!(last["title"], json!("Page B"));
    assert_eq!(last["loading"], json!(false));
    assert_eq!(last["canGoBack"], json!(true));
    assert_eq!(last["canGoForward"], json!(false));
    assert_eq!(last["activate"], json!(false));
    assert!(states
        .iter()
        .any(|payload| payload["loading"] == json!(true)));
    let _ = std::fs::remove_dir_all(&setup.data_root);
}

#[test]
fn browser_view_state_metadata_refresh_is_scoped_sanitized_and_does_not_steal_focus() {
    let setup = setup_with(None, |_| {}, None);
    setup_agent_tab_with_guest(&setup, "tab-1", 51);
    {
        let mut inner = setup.manager.lock_inner();
        let other = OwnerScope::new("test-window", "ws-1", None, "s-2").unwrap();
        inner
            .host
            .create_tab_at(
                NewTab::agent(other)
                    .with_id(TabId::new("tab-s2").unwrap())
                    .with_opened_at(unix_millis()),
                unix_secs(),
            )
            .unwrap();
    }
    run(
        &setup.manager,
        "browserViewAttachGuest",
        json!({
            "key": "tab-s2",
            "webContentsId": 55,
            "active": false,
            "workspaceKey": "ws-1",
            "sessionId": "s-2"
        }),
    )
    .unwrap();
    clear_emitted(&setup.emitted);

    setup.mock.push_event(EngineEvent::NavigationStarted {
        key: "tab-1".to_owned(),
        url: "https://example.com/meta".to_owned(),
        is_redirect: false,
        cancelled: false,
    });
    setup.mock.push_event(EngineEvent::SourceChanged {
        key: "tab-1".to_owned(),
        url: "https://example.com/meta".to_owned(),
    });
    setup.mock.push_event(EngineEvent::TitleChanged {
        key: "tab-1".to_owned(),
        title: "  Meta\u{0007}Title  ".to_owned(),
    });
    setup.mock.push_event(EngineEvent::NavigationCompleted {
        key: "tab-1".to_owned(),
        url: "https://example.com/meta".to_owned(),
        success: true,
        http_status: Some(200),
        web_error_status: 0,
    });
    setup.manager.poll();

    let states = emitted_named(&setup.emitted, "onBrowserViewState");
    assert!(!states.is_empty(), "metadata refresh must emit view state");
    for payload in &states {
        assert_eq!(payload["tabId"], json!("tab-1"));
        assert_eq!(payload["workspaceKey"], json!("ws-1"));
        assert_eq!(payload["sessionId"], json!("s-1"));
        assert_eq!(
            payload["activate"],
            json!(false),
            "metadata refresh must not request focus: {payload}"
        );
    }
    let last = states.last().unwrap();
    assert_eq!(last["url"], json!("https://example.com/meta"));
    assert_eq!(last["title"], json!("MetaTitle"));
    assert_eq!(last["loading"], json!(false));
    assert_eq!(last["canGoBack"], json!(false));
    assert_eq!(last["canGoForward"], json!(false));
    assert!(states
        .iter()
        .any(|payload| payload["loading"] == json!(true)));

    // A credential-bearing URL is rejected by restore-URL policy or stripped by the view-state
    // sanitizer; either way credentials never appear in the renderer event stream.
    clear_emitted(&setup.emitted);
    setup.mock.push_event(EngineEvent::SourceChanged {
        key: "tab-1".to_owned(),
        url: "https://alice:secret@example.com/private".to_owned(),
    });
    setup.mock.push_event(EngineEvent::TitleChanged {
        key: "tab-1".to_owned(),
        title: "Credential Page".to_owned(),
    });
    setup.manager.poll();
    let states = emitted_named(&setup.emitted, "onBrowserViewState");
    assert!(!states.is_empty());
    for payload in &states {
        let serialized = payload.to_string();
        assert!(
            !serialized.contains("alice") && !serialized.contains("secret"),
            "credentials leaked into view state: {serialized}"
        );
        assert_eq!(payload["activate"], json!(false));
        assert_eq!(payload["tabId"], json!("tab-1"));
    }
    let last = states.last().unwrap();
    assert_ne!(
        last["url"],
        json!("https://alice:secret@example.com/private"),
        "raw credential URL must never be emitted"
    );
    assert_eq!(last["title"], json!("Credential Page"));

    // Another session's tab reports metadata only for its own owner scope/tab identity.
    clear_emitted(&setup.emitted);
    setup.mock.push_event(EngineEvent::SourceChanged {
        key: "tab-s2".to_owned(),
        url: "https://example.com/other".to_owned(),
    });
    setup.mock.push_event(EngineEvent::TitleChanged {
        key: "tab-s2".to_owned(),
        title: "Other Page".to_owned(),
    });
    setup.manager.poll();
    let states = emitted_named(&setup.emitted, "onBrowserViewState");
    assert!(!states.is_empty());
    for payload in &states {
        assert_eq!(payload["tabId"], json!("tab-s2"));
        assert_eq!(payload["sessionId"], json!("s-2"));
        assert_eq!(payload["workspaceKey"], json!("ws-1"));
        assert_eq!(payload["activate"], json!(false));
    }
    let last = states.last().unwrap();
    assert_eq!(last["url"], json!("https://example.com/other"));
    assert_eq!(last["title"], json!("Other Page"));
    assert_eq!(last["loading"], json!(false));
    let _ = std::fs::remove_dir_all(&setup.data_root);
}

#[test]
fn browser_view_load_url_emits_authoritative_view_state_with_activate_false() {
    let setup = setup_with(None, |_| {}, None);
    setup_live_user_tab(&setup, "tab-1", 41);
    setup.mock.enable_auto_navigation();
    setup
        .mock
        .set_navigation_title("https://example.com/page", "Example Page");

    run(
        &setup.manager,
        "browserViewLoadUrl",
        json!({ "webContentsId": 41, "url": "https://example.com/page" }),
    )
    .unwrap();
    setup.manager.poll();

    let states = emitted_named(&setup.emitted, "onBrowserViewState");
    assert!(!states.is_empty(), "loadUrl must emit view state");
    for payload in &states {
        assert_eq!(payload["tabId"], json!("tab-1"));
        assert_eq!(payload["activate"], json!(false));
    }
    let last = states.last().unwrap();
    assert_eq!(last["url"], json!("https://example.com/page"));
    assert_eq!(last["title"], json!("Example Page"));
    assert_eq!(last["loading"], json!(false));
    assert_eq!(last["canGoBack"], json!(false));
    assert_eq!(last["canGoForward"], json!(false));
    let _ = std::fs::remove_dir_all(&setup.data_root);
}

fn preview_setup() -> Setup {
    setup_with(
        None,
        |config| {
            config.preview_signing_key_path = Some(config.data_root.join("preview-signing.key"));
        },
        None,
    )
}

fn broad_root_path() -> String {
    if cfg!(windows) {
        let temp = std::env::temp_dir();
        let text = temp.to_string_lossy();
        format!("{}\\", &text[..2])
    } else {
        "/".to_owned()
    }
}

#[test]
fn sign_browser_preview_url_signs_workspace_html_and_reports_typed_failures() {
    let root = test_dir("sign-preview 工作区");
    let nested = root.join("子 目录");
    std::fs::create_dir_all(&nested).unwrap();
    let html_path = nested.join("pelican bike.html");
    std::fs::write(&html_path, b"<!doctype html><html><body>ok</body></html>").unwrap();
    std::fs::write(root.join("notes.txt"), b"plain").unwrap();
    let outside_root = test_dir("sign-preview-outside");
    std::fs::write(
        outside_root.join("outside.html"),
        b"<!doctype html><html><body>outside</body></html>",
    )
    .unwrap();

    let setup = preview_setup();
    let root_str = root.to_string_lossy().to_string();
    let file_url =
        witcode_browser::url_policy::local_display_url(&root_str, "子 目录/pelican bike.html", "");
    let signed = run(
        &setup.manager,
        "signBrowserPreviewUrl",
        json!({ "workspaceRoot": root_str, "filePath": file_url }),
    )
    .unwrap();
    assert_eq!(signed["success"], json!(true), "sign result: {signed}");
    let signed_url = signed["url"].as_str().unwrap();
    assert!(
        signed_url.starts_with("witcode-html://"),
        "expected signed preview URL, got {signed_url}"
    );
    // The signed URL still verifies through the existing policy and resolves back to the file.
    let resolved = run(
        &setup.manager,
        "resolveBrowserPreviewSource",
        json!(signed_url),
    )
    .unwrap();
    let resolved_text = resolved.as_str().expect("resolved preview source");
    assert!(resolved_text.starts_with("file:///"));
    assert!(resolved_text.contains("pelican"));
    assert!(resolved_text.ends_with(".html"));

    // Plain absolute filesystem paths (forward-slash form on Windows) are accepted too.
    let absolute_path = html_path.to_string_lossy().replace('\\', "/");
    let signed_path = run(
        &setup.manager,
        "signBrowserPreviewUrl",
        json!({ "workspaceRoot": root_str, "filePath": absolute_path }),
    )
    .unwrap();
    assert_eq!(signed_path["success"], json!(true), "{signed_path}");

    // Failures return stable codes and never echo the path or root.
    let outside_url = witcode_browser::url_policy::local_display_url(
        &outside_root.to_string_lossy(),
        "outside.html",
        "",
    );
    let outside = run(
        &setup.manager,
        "signBrowserPreviewUrl",
        json!({ "workspaceRoot": root_str, "filePath": outside_url }),
    )
    .unwrap();
    assert_eq!(
        outside,
        json!({ "success": false, "code": "outside_workspace" })
    );

    let txt_url = witcode_browser::url_policy::local_display_url(&root_str, "notes.txt", "");
    let not_html = run(
        &setup.manager,
        "signBrowserPreviewUrl",
        json!({ "workspaceRoot": root_str, "filePath": txt_url }),
    )
    .unwrap();
    assert_eq!(not_html, json!({ "success": false, "code": "not_html" }));

    let missing_url = witcode_browser::url_policy::local_display_url(&root_str, "missing.html", "");
    let missing = run(
        &setup.manager,
        "signBrowserPreviewUrl",
        json!({ "workspaceRoot": root_str, "filePath": missing_url }),
    )
    .unwrap();
    assert_eq!(
        missing,
        json!({ "success": false, "code": "target_not_found" })
    );

    let relative = run(
        &setup.manager,
        "signBrowserPreviewUrl",
        json!({ "workspaceRoot": root_str, "filePath": "pelican-bike.html" }),
    )
    .unwrap();
    assert_eq!(
        relative,
        json!({ "success": false, "code": "target_not_absolute" })
    );

    let broad = run(
        &setup.manager,
        "signBrowserPreviewUrl",
        json!({ "workspaceRoot": broad_root_path(), "filePath": html_path.to_string_lossy() }),
    )
    .unwrap();
    assert_eq!(
        broad,
        json!({ "success": false, "code": "workspace_root_unsafe" })
    );

    // No key configured -> fail closed with a signing_unavailable code.
    let unsigned_setup = setup_with(None, |_| {}, None);
    let unsigned = run(
        &unsigned_setup.manager,
        "signBrowserPreviewUrl",
        json!({ "workspaceRoot": root_str, "filePath": file_url }),
    )
    .unwrap();
    assert_eq!(
        unsigned,
        json!({ "success": false, "code": "signing_unavailable" })
    );

    let _ = std::fs::remove_dir_all(&root);
    let _ = std::fs::remove_dir_all(&outside_root);
    let _ = std::fs::remove_dir_all(&setup.data_root);
    let _ = std::fs::remove_dir_all(&unsigned_setup.data_root);
}

#[test]
fn load_url_signs_workspace_local_html_preview_and_keeps_outside_file_refused() {
    let root = test_dir("load-url-preview 中文");
    let html_path = root.join("pelican bike.html");
    std::fs::write(&html_path, b"<!doctype html><html><body>ok</body></html>").unwrap();
    let outside_root = test_dir("load-url-preview-outside");
    std::fs::write(
        outside_root.join("outside.html"),
        b"<!doctype html><html><body>outside</body></html>",
    )
    .unwrap();
    let setup = preview_setup();
    let root_str = root.to_string_lossy().to_string();
    run(
        &setup.manager,
        "browserViewReportResidency",
        json!({
            "tabId": "tab-1",
            "workspaceKey": root_str,
            "sessionId": "s-1",
            "selected": true,
            "visible": true,
            "currentTask": true,
            "loading": false
        }),
    )
    .unwrap();
    let attached = run(
        &setup.manager,
        "browserViewAttachGuest",
        json!({
            "key": "tab-1",
            "webContentsId": 41,
            "active": true,
            "workspaceKey": root_str,
            "sessionId": "s-1"
        }),
    )
    .unwrap();
    assert_eq!(attached["ok"], json!(true), "attach: {attached}");
    setup.mock.clear_calls();

    let file_url =
        witcode_browser::url_policy::local_display_url(&root_str, "pelican bike.html", "");
    let result = run(
        &setup.manager,
        "browserViewLoadUrl",
        json!({ "webContentsId": 41, "url": file_url }),
    )
    .unwrap();
    let signed_url = result
        .as_str()
        .expect("loadUrl must return the signed preview URL");
    assert!(
        signed_url.starts_with("witcode-html://"),
        "expected signed preview URL, got {signed_url}"
    );
    let previews = setup.mock.preview_navigations();
    assert_eq!(previews.len(), 1);
    assert_eq!(previews[0].0, "tab-1");
    assert!(
        previews[0].1.starts_with("file:///") && previews[0].1.ends_with("pelican%20bike.html"),
        "unexpected source file URL: {}",
        previews[0].1
    );

    // Renderer-main flow: signBrowserPreviewUrl signs first, then the embedded browser tab
    // loads the signed witcode-html:// URL (what the card/file-tree entry does after this fix).
    let pre_signed = run(
        &setup.manager,
        "signBrowserPreviewUrl",
        json!({ "workspaceRoot": root_str, "filePath": file_url }),
    )
    .unwrap();
    assert_eq!(pre_signed["success"], json!(true), "{pre_signed}");
    let pre_signed_url = pre_signed["url"].as_str().unwrap();
    run(
        &setup.manager,
        "browserViewLoadUrl",
        json!({ "webContentsId": 41, "url": pre_signed_url }),
    )
    .unwrap();
    let previews = setup.mock.preview_navigations();
    assert_eq!(previews.len(), 2);
    assert_eq!(previews[1].0, "tab-1");
    assert!(previews[1].1.ends_with("pelican%20bike.html"));

    // A local HTML outside the tab owner's workspace stays fail-closed (raw file:// refusal).
    let outside_url = witcode_browser::url_policy::local_display_url(
        &outside_root.to_string_lossy(),
        "outside.html",
        "",
    );
    let error = run(
        &setup.manager,
        "browserViewLoadUrl",
        json!({ "webContentsId": 41, "url": outside_url }),
    )
    .unwrap_err();
    assert!(
        error.contains("browser.address.file"),
        "expected file-scheme refusal, got {error}"
    );

    let _ = std::fs::remove_dir_all(&root);
    let _ = std::fs::remove_dir_all(&outside_root);
    let _ = std::fs::remove_dir_all(&setup.data_root);
}
