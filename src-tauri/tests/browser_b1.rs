//! G8 Phase B1 end-to-end integration test for the embedded-browser platform bridge.
//!
//! Ignored by default. Run on an interactive Windows desktop with WebView2 Runtime:
//!
//! ```text
//! $env:RUN_WEBVIEW2_TESTS='1'
//! cargo test --manifest-path src-tauri/Cargo.toml --test browser_b1 -- --ignored --nocapture
//! ```
//!
//! Drives the real Tauri event loop (hidden window `b1-window`), the production
//! `BrowserManager` + `TauriEngine` (WebView2 child webview through `Window::add_child`), a local
//! HTTP origin and the `witcode_platform_call` / `witcode_platform_subscribe` dispatch path:
//! restoreTabs -> reportResidency -> attachGuest -> updateViewport (rect + viewport) -> loadUrl ->
//! captureBrowserGuestPage (full, clipped, hidden lease) -> detach/re-attach -> closeTab with
//! `onBrowserViewCloseTab` / `onBrowserViewViewportChanged` notifications. Artifacts are written
//! to `tmp/phase1/g8/b1-artifacts/`.

#![cfg(windows)]

use std::io::{Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::panic::AssertUnwindSafe;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use base64::Engine as _;
use serde_json::{json, Value};
use tauri::{AppHandle, Listener, Manager, WindowBuilder};
use witcode_browser::persistence::{PersistedTab, SqliteTabStore, TabStore};
use witcode_browser::tabs::{RestoredTabShell, TabOrigin};
use witcode_browser_webview2::{parse_png_dimensions, SessionConfig};
use witcode_desktop_lib::platform;
use witcode_desktop_lib::platform::browser::{BrowserConfig, BrowserManager};
use witcode_desktop_lib::PLATFORM_EVENT;

const TEST_WINDOW_LABEL: &str = "b1-window";
const WORKSPACE_KEY: &str = "ws-b1";
const SESSION_ID: &str = "s-b1";
const TAB_ID: &str = "tab-b1";

const PAGE_ONE_HTML: &str = r#"<!doctype html>
<html>
<head>
<meta charset="utf-8">
<title>B1 Page One</title>
<style>
  html, body { margin: 0; height: 100%; font-family: "Segoe UI", sans-serif; }
  body {
    background: linear-gradient(135deg, #0f172a 0%, #1d4ed8 45%, #f97316 80%, #fde047 100%);
    color: #f8fafc; padding: 28px; box-sizing: border-box;
  }
  h1 { margin: 0 0 14px; font-size: 34px; text-shadow: 0 2px 8px rgba(0,0,0,.5); }
  p { font-size: 18px; max-width: 520px; line-height: 1.5; }
  .chips { display: flex; gap: 12px; margin-top: 18px; }
  .chip { width: 90px; height: 60px; border-radius: 12px; }
  .c1 { background: #22d3ee; } .c2 { background: #a855f7; } .c3 { background: #22c55e; } .c4 { background: #ef4444; }
</style>
</head>
<body>
<h1 id="heading">WebView2 B1 Page One</h1>
<p>The quick brown fox jumps over the lazy dog — 内嵌浏览器 B1 截图验收页面（第一页）。</p>
<div class="chips"><div class="chip c1"></div><div class="chip c2"></div><div class="chip c3"></div><div class="chip c4"></div></div>
<script>window.__b1Ready = true;</script>
</body>
</html>
"#;

const PAGE_TWO_HTML: &str = r#"<!doctype html>
<html>
<head>
<meta charset="utf-8">
<title>B1 Page Two</title>
<style>
  html, body { margin: 0; height: 100%; font-family: "Segoe UI", sans-serif; }
  body {
    background: radial-gradient(circle at 30% 30%, #064e3b 0%, #10b981 55%, #ecfdf5 100%);
    color: #052e16; padding: 28px; box-sizing: border-box;
  }
  h1 { margin: 0 0 14px; font-size: 34px; }
  p { font-size: 18px; max-width: 520px; line-height: 1.5; }
</style>
</head>
<body>
<h1 id="heading">WebView2 B1 Page Two</h1>
<p>Second page loaded through browserViewLoadUrl — 第二页内容，用于验证导航后的截图发生变化。</p>
</body>
</html>
"#;

struct LocalServer {
    addr: SocketAddr,
    stop: Arc<AtomicBool>,
    handle: Option<thread::JoinHandle<()>>,
    requests: Arc<Mutex<Vec<String>>>,
}

/// Reads one HTTP request while tolerating WebView2 speculative/preconnect sockets. An idle
/// socket may be opened without a request for several seconds; treating that empty read as `GET /`
/// both poisons request assertions and delays the real document when the single server thread is
/// still blocked on it. Each connection gets its own thread so a speculative socket cannot stall
/// other requests.
fn read_http_request(stream: &mut TcpStream) -> Option<String> {
    let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
    let mut buf = Vec::with_capacity(1024);
    let mut chunk = [0u8; 1024];
    loop {
        match stream.read(&mut chunk) {
            Ok(0) => break,
            Ok(n) => {
                buf.extend_from_slice(&chunk[..n]);
                if buf.windows(4).any(|window| window == b"\r\n\r\n") || buf.len() >= 8192 {
                    break;
                }
            }
            Err(error)
                if matches!(
                    error.kind(),
                    std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                ) =>
            {
                break;
            }
            Err(_) => break,
        }
    }
    if buf.is_empty() {
        return None;
    }
    let request = String::from_utf8_lossy(&buf).into_owned();
    if !request
        .lines()
        .next()
        .is_some_and(|line| line.split_whitespace().count() >= 2)
    {
        return None;
    }
    Some(request)
}

fn record_request(requests: &Mutex<Vec<String>>, request: &str) -> String {
    let raw_path = request
        .lines()
        .next()
        .and_then(|line| line.split_whitespace().nth(1))
        .unwrap_or("/")
        .to_owned();
    requests.lock().unwrap().push(raw_path.clone());
    raw_path
}

fn wait_for_request_count(requests: &Mutex<Vec<String>>, count: usize, timeout: Duration) -> bool {
    let deadline = Instant::now() + timeout;
    loop {
        if requests.lock().unwrap().len() >= count {
            return true;
        }
        if Instant::now() >= deadline {
            return false;
        }
        thread::sleep(Duration::from_millis(50));
    }
}

impl LocalServer {
    fn start() -> std::io::Result<Self> {
        let listener = TcpListener::bind(("127.0.0.1", 0))?;
        listener.set_nonblocking(true)?;
        let addr = listener.local_addr()?;
        let base = Arc::new(format!("http://{addr}"));
        let stop = Arc::new(AtomicBool::new(false));
        let requests = Arc::new(Mutex::new(Vec::new()));
        let stop_thread = Arc::clone(&stop);
        let requests_thread = Arc::clone(&requests);
        let handle = thread::spawn(move || {
            while !stop_thread.load(Ordering::Relaxed) {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        let requests_conn = Arc::clone(&requests_thread);
                        let base_conn = Arc::clone(&base);
                        thread::spawn(move || {
                            let Some(request) = read_http_request(&mut stream) else {
                                return;
                            };
                            let raw_path = record_request(&requests_conn, &request);
                            let path = raw_path.split('?').next().unwrap_or("/");
                            let (status, extra_headers, body): (&str, String, String) = match path {
                            "/" => ("200 OK", String::new(), PAGE_ONE_HTML.to_owned()),
                            "/page2" => ("200 OK", String::new(), PAGE_TWO_HTML.to_owned()),
                            "/frames" => (
                                "200 OK",
                                String::new(),
                                format!(
                                    "<!doctype html><html><head><meta charset=\"utf-8\"><title>Frames Page</title></head><body><h1>Frames</h1><iframe src=\"{base_conn}/allowed-frame\"></iframe><iframe src=\"http://user:pass@{addr}/blocked-frame\"></iframe></body></html>"
                                ),
                            ),
                            "/allowed-frame" => (
                                "200 OK",
                                String::new(),
                                "<!doctype html><html><body>allowed frame</body></html>"
                                    .to_owned(),
                            ),
                            "/blocked-frame" => (
                                "200 OK",
                                String::new(),
                                "<!doctype html><html><body>blocked frame</body></html>"
                                    .to_owned(),
                            ),
                            "/redirect-credential" => (
                                "302 Found",
                                format!("Location: http://user:pass@{addr}/after-redirect\r\n"),
                                String::new(),
                            ),
                            "/after-redirect" => (
                                "200 OK",
                                String::new(),
                                "<!doctype html><html><body>redirect target</body></html>"
                                    .to_owned(),
                            ),
                            "/favicon.ico" => ("204 No Content", String::new(), String::new()),
                            _ => (
                                "404 Not Found",
                                String::new(),
                                "<html><body>not found</body></html>".to_owned(),
                            ),
                        };
                            let response = format!(
                            "HTTP/1.1 {status}\r\nContent-Type: text/html; charset=utf-8\r\n{extra_headers}Content-Length: {}\r\nCache-Control: no-store\r\nConnection: close\r\n\r\n{body}",
                            body.len()
                        );
                            let _ = stream.write_all(response.as_bytes());
                            let _ = stream.flush();
                        });
                    }
                    Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(10));
                    }
                    Err(_) => thread::sleep(Duration::from_millis(10)),
                }
            }
        });
        Ok(Self {
            addr,
            stop,
            handle: Some(handle),
            requests,
        })
    }

    fn url(&self, path: &str) -> String {
        format!("http://{}{}", self.addr, path)
    }

    fn requests(&self) -> Vec<String> {
        self.requests.lock().unwrap().clone()
    }
}

impl Drop for LocalServer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

#[derive(Default)]
struct StepLog {
    entries: Mutex<Vec<Value>>,
}

impl StepLog {
    fn record(&self, name: &str, ok: bool, detail: impl Into<String>) {
        let detail = detail.into();
        println!(
            "[B1] {} | {} | {}",
            if ok { "PASS" } else { "FAIL" },
            name,
            detail
        );
        self.entries.lock().unwrap().push(json!({
            "name": name,
            "ok": ok,
            "detail": detail,
        }));
    }

    fn pass(&self, name: &str, detail: impl Into<String>) {
        self.record(name, true, detail);
    }

    fn snapshot(&self) -> Vec<Value> {
        self.entries.lock().unwrap().clone()
    }
}

type EventLog = Arc<Mutex<Vec<Value>>>;
type SubscriptionIds = Arc<Mutex<(String, String)>>;

fn save_artifact(dir: &Path, name: &str, bytes: &[u8]) -> PathBuf {
    let path = dir.join(name);
    if let Err(error) = std::fs::write(&path, bytes) {
        eprintln!("[B1] failed to write artifact {}: {error}", path.display());
    }
    path
}

async fn call(handle: &AppHandle, method: &str, payload: Value) -> Result<Value, String> {
    let action = platform::parse_action(method, Some(json!([payload])))?;
    platform::execute_action(handle, action).await
}

fn wait_for_event(
    events: &EventLog,
    subscription_id: &str,
    timeout: Duration,
    predicate: impl Fn(&Value) -> bool,
) -> Option<Value> {
    let deadline = Instant::now() + timeout;
    loop {
        {
            let guard = events.lock().unwrap();
            if let Some(found) = guard.iter().find(|entry| {
                entry["subscriptionId"].as_str() == Some(subscription_id)
                    && predicate(&entry["payload"])
            }) {
                return Some(found.clone());
            }
        }
        if Instant::now() >= deadline {
            return None;
        }
        thread::sleep(Duration::from_millis(50));
    }
}

async fn capture_once(
    handle: &AppHandle,
    web_contents_id: i64,
    clip: Option<Value>,
) -> Result<Result<Vec<u8>, String>, String> {
    let mut payload = json!({ "webContentsId": web_contents_id });
    if let Some(clip) = clip {
        payload["clip"] = clip;
    }
    let value = call(handle, "captureBrowserGuestPage", payload).await?;
    if value["success"] == json!(true) {
        let encoded = value["dataBase64"]
            .as_str()
            .ok_or_else(|| format!("capture result missing dataBase64: {value}"))?;
        let bytes = base64::engine::general_purpose::STANDARD
            .decode(encoded)
            .map_err(|error| format!("capture base64 decode failed: {error}"))?;
        Ok(Ok(bytes))
    } else {
        Ok(Err(value["error"]
            .as_str()
            .unwrap_or("missing_error")
            .to_owned()))
    }
}

async fn capture_until(
    handle: &AppHandle,
    web_contents_id: i64,
    clip: Option<Value>,
    timeout: Duration,
    accept: impl Fn(&[u8]) -> bool,
) -> Result<Vec<u8>, String> {
    let deadline = Instant::now() + timeout;
    let mut last = String::from("no capture attempt");
    while Instant::now() < deadline {
        match capture_once(handle, web_contents_id, clip.clone()).await {
            Ok(Ok(bytes)) => {
                if accept(&bytes) {
                    return Ok(bytes);
                }
                last = format!("PNG {} bytes not accepted yet", bytes.len());
            }
            Ok(Err(error)) => last = format!("capture error: {error}"),
            Err(error) => last = format!("call error: {error}"),
        }
        thread::sleep(Duration::from_millis(250));
    }
    Err(format!(
        "capture did not reach the expected content within {}s: {last}",
        timeout.as_secs()
    ))
}

fn png_detail(bytes: &[u8]) -> String {
    match parse_png_dimensions(bytes) {
        Ok(dims) => format!("{} bytes, PNG {}x{}", bytes.len(), dims.width, dims.height),
        Err(error) => format!("{} bytes, INVALID PNG: {error}", bytes.len()),
    }
}

fn expect_png(bytes: &[u8], min_width: u32, min_height: u32) -> Result<(u32, u32), String> {
    let dims = parse_png_dimensions(bytes).map_err(|error| format!("invalid PNG: {error}"))?;
    if dims.width < min_width || dims.height < min_height {
        return Err(format!(
            "PNG {}x{} smaller than expected minimum {}x{}",
            dims.width, dims.height, min_width, min_height
        ));
    }
    Ok((dims.width, dims.height))
}

async fn run_b1_async(
    handle: &AppHandle,
    server: &LocalServer,
    artifacts: &Path,
    log: &StepLog,
    events: &EventLog,
    subscriptions: &SubscriptionIds,
) -> Result<(), String> {
    let (close_sub, viewport_sub) = {
        let guard = subscriptions.lock().unwrap();
        (guard.0.clone(), guard.1.clone())
    };
    let page_one = server.url("/");
    let page_two = server.url("/page2");
    log.pass(
        "local_http_origin",
        format!(
            "listening on {} (page1={page_one}, page2={page_two})",
            server.addr
        ),
    );

    // 1. restoreTabs returns the persisted shell prepared before app startup.
    let restored = call(
        handle,
        "browserViewRestoreTabs",
        json!({ "workspaceKey": WORKSPACE_KEY, "sessionId": SESSION_ID }),
    )
    .await
    .map_err(|error| format!("restoreTabs failed: {error}"))?;
    let shells = restored.as_array().cloned().unwrap_or_default();
    let first = shells.first().cloned().unwrap_or(Value::Null);
    if first["tabId"] != json!("tab-restored")
        || first["title"] != json!("Saved Page")
        || first["restoreUrl"] != json!("https://example.com/saved")
        || first["sessionId"] != json!(SESSION_ID)
        || first["origin"] != json!("user")
        || first["browserId"] != json!("unclaimed-iab")
        || first["faviconUrl"] != json!(null)
    {
        return Err(format!("unexpected restoreTabs result: {restored}"));
    }
    log.pass(
        "browserViewRestoreTabs",
        format!("restored {} persisted shell(s): {restored}", shells.len()),
    );
    if shells.len() != 1 {
        return Err(format!("expected exactly 1 restored shell, got {restored}"));
    }

    // 2. reportResidency adopts the logical tab.
    // `restoreUrl` is intentionally absent here: an explicit null clears the stored restore URL,
    // and this payload is reused after the hidden-residency step to restore visibility without
    // discarding the page-two restore URL recorded there.
    let report_visible = json!({
        "tabId": TAB_ID,
        "workspaceKey": WORKSPACE_KEY,
        "sessionId": SESSION_ID,
        "selected": true,
        "visible": true,
        "currentTask": true,
        "loading": false,
        "title": "B1 Tab",
        "faviconUrl": null
    });
    call(handle, "browserViewReportResidency", report_visible.clone())
        .await
        .map_err(|error| format!("reportResidency failed: {error}"))?;
    log.pass(
        "browserViewReportResidency",
        "adopted tab-b1 as live-visible",
    );

    // 3. attachGuest creates the native WebView2 child webview.
    let attached = call(
        handle,
        "browserViewAttachGuest",
        json!({
            "key": TAB_ID,
            "webContentsId": 41,
            "active": true,
            "workspaceKey": WORKSPACE_KEY,
            "sessionId": SESSION_ID
        }),
    )
    .await
    .map_err(|error| format!("attachGuest failed: {error}"))?;
    if attached["ok"] != json!(true) || attached["guestGeneration"].as_u64() != Some(1) {
        return Err(format!("unexpected attachGuest result: {attached}"));
    }
    log.pass(
        "browserViewAttachGuest",
        format!("child webview created: {attached}"),
    );

    // 4. updateViewport (free-size viewport + placeholder rect) drives bounds/zoom/visibility
    //    and emits onBrowserViewViewportChanged.
    call(
        handle,
        "browserViewUpdateViewport",
        json!({
            "tabId": TAB_ID,
            "viewport": { "width": 640, "height": 400 },
            "rect": { "x": 40, "y": 30, "width": 480, "height": 300, "visible": true }
        }),
    )
    .await
    .map_err(|error| format!("updateViewport failed: {error}"))?;
    let viewport_event = wait_for_event(events, &viewport_sub, Duration::from_secs(3), |payload| {
        payload["tabId"] == json!(TAB_ID)
            && payload["viewport"] == json!({ "width": 640, "height": 400 })
    })
    .ok_or_else(|| "onBrowserViewViewportChanged was not received".to_owned())?;
    let viewport_payload = &viewport_event["payload"];
    if viewport_payload["workspaceKey"] != json!(WORKSPACE_KEY)
        || viewport_payload["sessionId"] != json!(SESSION_ID)
        || viewport_payload["browserId"] != json!("unclaimed-iab")
        || viewport_payload["browserGeneration"] != json!(1)
        || viewport_payload.get("remoteSessionId").is_some()
    {
        return Err(format!(
            "unexpected viewportChanged payload: {viewport_event}"
        ));
    }
    log.pass(
        "browserViewUpdateViewport+onBrowserViewViewportChanged",
        format!("viewport 640x400 at rect 40,30 480x300; event payload={viewport_payload}"),
    );

    // 5. Baseline screenshot (about:blank) for content-difference checks.
    let baseline = capture_until(handle, 41, None, Duration::from_secs(20), |bytes| {
        bytes.len() > 64
    })
    .await?;
    let baseline_dims = expect_png(&baseline, 480, 300)?;
    log.pass(
        "capture_baseline_about_blank",
        format!(
            "{}; dims {}x{}",
            png_detail(&baseline),
            baseline_dims.0,
            baseline_dims.1
        ),
    );
    let (full_width, full_height) = baseline_dims;
    let aspect = full_width as f64 / full_height as f64;
    if (aspect - 480.0 / 300.0).abs() > 0.05 {
        return Err(format!(
            "baseline PNG aspect {aspect:.3} does not match 480x300 rect aspect 1.6"
        ));
    }

    // 6. loadUrl page one and wait for a content-rich screenshot.
    call(
        handle,
        "browserViewLoadUrl",
        json!({ "webContentsId": 41, "url": page_one }),
    )
    .await
    .map_err(|error| format!("loadUrl(page1) failed: {error}"))?;
    let baseline_len = baseline.len();
    let page_one_png = capture_until(handle, 41, None, Duration::from_secs(25), move |bytes| {
        bytes.len() >= 4000 && bytes.len() > baseline_len.saturating_add(1500)
    })
    .await?;
    if page_one_png == baseline {
        return Err("page-one capture is identical to the about:blank baseline".to_owned());
    }
    let page_one_dims = expect_png(&page_one_png, 480, 300)?;
    save_artifact(artifacts, "capture-page1.png", &page_one_png);
    log.pass(
        "browserViewLoadUrl+capture_page1",
        format!(
            "{}; dims {}x{}",
            png_detail(&page_one_png),
            page_one_dims.0,
            page_one_dims.1
        ),
    );

    // 7. Navigate to page two: capture bytes must change.
    call(
        handle,
        "browserViewLoadUrl",
        json!({ "webContentsId": 41, "url": page_two }),
    )
    .await
    .map_err(|error| format!("loadUrl(page2) failed: {error}"))?;
    let page_one_len = page_one_png.len();
    let page_one_for_compare = page_one_png.clone();
    let page_two_png = capture_until(handle, 41, None, Duration::from_secs(25), move |bytes| {
        bytes != page_one_for_compare.as_slice()
            && bytes.len() >= 4000
            && bytes.len() > baseline_len.saturating_add(1500)
    })
    .await?;
    let page_two_dims = expect_png(&page_two_png, 480, 300)?;
    save_artifact(artifacts, "capture-page2.png", &page_two_png);
    log.pass(
        "loadUrl_page2_capture_changed",
        format!(
            "{} (page1 was {} bytes); dims {}x{}",
            png_detail(&page_two_png),
            page_one_len,
            page_two_dims.0,
            page_two_dims.1
        ),
    );

    // 8. Hide the guest through residency (selected/visible false) and capture anyway: the
    //    session shows the controller for the capture lease and hides it again.
    let report_hidden = json!({
        "tabId": TAB_ID,
        "workspaceKey": WORKSPACE_KEY,
        "sessionId": SESSION_ID,
        "selected": false,
        "visible": false,
        "currentTask": false,
        "loading": false,
        "restoreUrl": page_two,
        "title": "B1 Page Two",
        "faviconUrl": null
    });
    call(handle, "browserViewReportResidency", report_hidden)
        .await
        .map_err(|error| format!("reportResidency(hidden) failed: {error}"))?;
    thread::sleep(Duration::from_millis(250));
    let hidden_png = capture_until(handle, 41, None, Duration::from_secs(20), move |bytes| {
        bytes.len() >= 4000 && bytes.len() > baseline_len.saturating_add(1500)
    })
    .await?;
    let hidden_dims = expect_png(&hidden_png, 480, 300)?;
    save_artifact(artifacts, "capture-page2-hidden.png", &hidden_png);
    log.pass(
        "capture_while_guest_hidden",
        format!(
            "{}; dims {}x{} (controller hidden via residency, lease restored); matches page2 size closely: {}",
            png_detail(&hidden_png),
            hidden_dims.0,
            hidden_dims.1,
            hidden_png.len().abs_diff(page_two_png.len()) < 512
        ),
    );

    // Restore visibility for the remaining steps.
    call(handle, "browserViewReportResidency", report_visible)
        .await
        .map_err(|error| format!("reportResidency(visible) failed: {error}"))?;

    // 9. Clipped capture inside the reported 640x400 viewport + out-of-view rejection.
    let clip = json!({
        "x": 40, "y": 40, "width": 240, "height": 150,
        "viewportWidth": 640, "viewportHeight": 400
    });
    let clip_png = capture_until(
        handle,
        41,
        Some(clip.clone()),
        Duration::from_secs(20),
        |bytes| bytes.len() > 200,
    )
    .await?;
    let clip_dims = expect_png(&clip_png, 100, 60)?;
    if clip_dims.0 >= full_width || clip_dims.1 >= full_height {
        return Err(format!(
            "clipped capture {}x{} should be smaller than the full {}x{} capture",
            clip_dims.0, clip_dims.1, full_width, full_height
        ));
    }
    save_artifact(artifacts, "capture-page2-clip.png", &clip_png);
    log.pass(
        "capture_with_clip",
        format!(
            "clip 40,40 240x150 in 640x400 viewport -> {}; dims {}x{} (full {}x{})",
            png_detail(&clip_png),
            clip_dims.0,
            clip_dims.1,
            full_width,
            full_height
        ),
    );

    let out_of_view = call(
        handle,
        "captureBrowserGuestPage",
        json!({
            "webContentsId": 41,
            "clip": {
                "x": 600, "y": 0, "width": 200, "height": 100,
                "viewportWidth": 640, "viewportHeight": 400
            }
        }),
    )
    .await
    .map_err(|error| format!("capture(out of view) call failed: {error}"))?;
    if out_of_view != json!({ "success": false, "error": "clip_out_of_view" }) {
        return Err(format!("unexpected out-of-view clip result: {out_of_view}"));
    }
    let missing_guest = call(
        handle,
        "captureBrowserGuestPage",
        json!({ "webContentsId": 999 }),
    )
    .await
    .map_err(|error| format!("capture(missing guest) call failed: {error}"))?;
    if missing_guest != json!({ "success": false, "error": "guest_not_found" }) {
        return Err(format!("unexpected missing-guest result: {missing_guest}"));
    }
    log.pass(
        "capture_error_codes",
        format!("clip_out_of_view={out_of_view} guest_not_found={missing_guest}"),
    );

    // 10. Reset viewport to null (no echo event); guest zoom returns to 100%.
    call(
        handle,
        "browserViewUpdateViewport",
        json!({ "tabId": TAB_ID, "viewport": null }),
    )
    .await
    .map_err(|error| format!("updateViewport(null) failed: {error}"))?;
    let viewport_events = events
        .lock()
        .unwrap()
        .iter()
        .filter(|entry| {
            entry["subscriptionId"].as_str() == Some(viewport_sub.as_str())
                && entry["payload"]["tabId"] == json!(TAB_ID)
        })
        .count();
    if viewport_events != 1 {
        return Err(format!(
            "expected exactly 1 onBrowserViewViewportChanged after resetting viewport, got {viewport_events}"
        ));
    }
    log.pass(
        "browserViewUpdateViewport_null_no_echo",
        "viewport reset to natural; onBrowserViewViewportChanged count remains 1",
    );

    // 11. URL policy refusal through the real bridge.
    let refused = call(
        handle,
        "browserViewLoadUrl",
        json!({ "webContentsId": 41, "url": "file:///C:/Windows/win.ini" }),
    )
    .await
    .err()
    .unwrap_or_default();
    if !refused.contains("browser.address.file") {
        return Err(format!(
            "file:// URL was not refused with policy code: {refused:?}"
        ));
    }
    let refused_js = call(
        handle,
        "browserViewLoadUrl",
        json!({ "webContentsId": 41, "url": "javascript:alert(1)" }),
    )
    .await
    .err()
    .unwrap_or_default();
    if !refused_js.contains("navigation refused") {
        return Err(format!("javascript: URL was not refused: {refused_js:?}"));
    }
    log.pass(
        "browserViewLoadUrl_policy",
        format!("file -> {refused}; javascript -> {refused_js}"),
    );

    // 12. detachGuest destroys the native guest; capture then reports guest_not_found.
    let detached = call(
        handle,
        "browserViewDetachGuest",
        json!({ "key": TAB_ID, "webContentsId": 41 }),
    )
    .await
    .map_err(|error| format!("detachGuest failed: {error}"))?;
    if detached != json!(true) {
        return Err(format!("detachGuest returned {detached}, expected true"));
    }
    let detached_again = call(
        handle,
        "browserViewDetachGuest",
        json!({ "key": TAB_ID, "webContentsId": 41 }),
    )
    .await
    .map_err(|error| format!("detachGuest(second) failed: {error}"))?;
    if detached_again != json!(false) {
        return Err(format!(
            "second detachGuest returned {detached_again}, expected false"
        ));
    }
    let after_detach = capture_once(handle, 41, None).await?;
    if after_detach != Err("guest_not_found".to_owned()) {
        return Err(format!(
            "capture after detach should be guest_not_found, got {after_detach:?}"
        ));
    }
    log.pass(
        "browserViewDetachGuest",
        format!("detach=true, repeat=false, capture after detach={after_detach:?}"),
    );

    // 13. Re-attach with a new guest id: a fresh native webview loads the restore URL (page2).
    let reattached = call(
        handle,
        "browserViewAttachGuest",
        json!({
            "key": TAB_ID,
            "webContentsId": 42,
            "active": true,
            "workspaceKey": WORKSPACE_KEY,
            "sessionId": SESSION_ID
        }),
    )
    .await
    .map_err(|error| format!("re-attach failed: {error}"))?;
    if reattached["ok"] != json!(true) {
        return Err(format!("unexpected re-attach result: {reattached}"));
    }
    let reattached_png = capture_until(handle, 42, None, Duration::from_secs(25), move |bytes| {
        bytes.len() >= 4000 && bytes.len() > baseline_len.saturating_add(1500)
    })
    .await?;
    let reattached_dims = expect_png(&reattached_png, 480, 300)?;
    save_artifact(artifacts, "capture-reattached.png", &reattached_png);
    log.pass(
        "reattach_guest_42",
        format!(
            "{reattached}; {}; dims {}x{}",
            png_detail(&reattached_png),
            reattached_dims.0,
            reattached_dims.1
        ),
    );

    // 13b. Subframe guard: a normal http iframe loads, a credentialed iframe is cancelled by
    //      FrameNavigationStarting before any request reaches the server.
    call(
        handle,
        "browserViewLoadUrl",
        json!({ "webContentsId": 42, "url": server.url("/frames") }),
    )
    .await
    .map_err(|error| format!("loadUrl(frames) failed: {error}"))?;
    let frames_before = server.requests().len();
    if !wait_for_request_count(&server.requests, frames_before + 2, Duration::from_secs(20)) {
        return Err(format!(
            "expected frames page and allowed http iframe requests, got {:?}",
            server.requests()
        ));
    }
    let frames_deadline = Instant::now() + Duration::from_secs(2);
    loop {
        let requests = server.requests();
        if requests.iter().any(|entry| entry == "/blocked-frame") {
            return Err(format!(
                "credentialed subframe was not cancelled by the frame guard: {requests:?}"
            ));
        }
        if Instant::now() >= frames_deadline {
            break;
        }
        thread::sleep(Duration::from_millis(50));
    }
    log.pass(
        "subframe_frame_guard",
        "allowed frame requested; credentialed subframe blocked before request",
    );

    // 13c. Redirect policy: a redirect to a credentialed URL is rejected by the navigation policy
    //      and blocked at WebResourceRequested before the target request reaches the server.
    call(
        handle,
        "browserViewLoadUrl",
        json!({ "webContentsId": 42, "url": server.url("/redirect-credential") }),
    )
    .await
    .map_err(|error| format!("loadUrl(redirect-credential) failed: {error}"))?;
    let redirect_before = server.requests().len();
    if !wait_for_request_count(
        &server.requests,
        redirect_before + 1,
        Duration::from_secs(15),
    ) {
        return Err("redirect endpoint was never requested by the guest".to_owned());
    }
    let redirect_deadline = Instant::now() + Duration::from_secs(2);
    loop {
        let requests = server.requests();
        if requests.iter().any(|entry| entry == "/after-redirect") {
            return Err(format!(
                "credentialed redirect target was fetched instead of cancelled: {requests:?}"
            ));
        }
        if Instant::now() >= redirect_deadline {
            break;
        }
        thread::sleep(Duration::from_millis(50));
    }
    log.pass(
        "redirect_policy",
        "credentialed redirect target blocked before request",
    );

    // 14. closeTab destroys the guest and emits onBrowserViewCloseTab to the subscriber.
    call(
        handle,
        "browserViewCloseTab",
        json!({
            "tabId": TAB_ID,
            "workspaceKey": WORKSPACE_KEY,
            "sessionId": SESSION_ID
        }),
    )
    .await
    .map_err(|error| format!("closeTab failed: {error}"))?;
    let close_event = wait_for_event(events, &close_sub, Duration::from_secs(5), |payload| {
        payload["tabId"] == json!(TAB_ID)
    })
    .ok_or_else(|| "onBrowserViewCloseTab was not received".to_owned())?;
    let close_payload = &close_event["payload"];
    if close_payload["workspaceKey"] != json!(WORKSPACE_KEY)
        || close_payload["sessionId"] != json!(SESSION_ID)
        || close_payload.get("reason").is_some()
    {
        return Err(format!("unexpected closeTab payload: {close_event}"));
    }
    let after_close = capture_once(handle, 42, None).await?;
    if after_close != Err("guest_not_found".to_owned()) {
        return Err(format!(
            "capture after close should be guest_not_found, got {after_close:?}"
        ));
    }
    log.pass(
        "browserViewCloseTab+onBrowserViewCloseTab",
        format!("event={close_event}; capture after close={after_close:?}"),
    );

    // 15. Closing an already closed tab fails explicitly.
    let close_again = call(
        handle,
        "browserViewCloseTab",
        json!({
            "tabId": TAB_ID,
            "workspaceKey": WORKSPACE_KEY,
            "sessionId": SESSION_ID
        }),
    )
    .await
    .err()
    .unwrap_or_default();
    if !close_again.contains("closed") {
        return Err(format!(
            "second closeTab should fail with closed, got {close_again:?}"
        ));
    }
    log.pass(
        "browserViewCloseTab_twice",
        format!("second close error: {close_again}"),
    );

    Ok(())
}

fn panic_message(payload: Box<dyn std::any::Any + Send>) -> String {
    if let Some(text) = payload.downcast_ref::<&str>() {
        (*text).to_owned()
    } else if let Some(text) = payload.downcast_ref::<String>() {
        text.clone()
    } else {
        "non-string panic payload".to_owned()
    }
}

fn run_b1(
    handle: &AppHandle,
    server: &LocalServer,
    artifacts: &Path,
    log: &StepLog,
    events: &EventLog,
    subscriptions: &SubscriptionIds,
) -> Result<(), String> {
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .map_err(|error| format!("failed to build tokio runtime: {error}"))?;
    runtime.block_on(run_b1_async(
        handle,
        server,
        artifacts,
        log,
        events,
        subscriptions,
    ))
}

#[test]
#[ignore = "requires RUN_WEBVIEW2_TESTS=1 on a Windows desktop with WebView2 Runtime"]
fn browser_b1_end_to_end() {
    if std::env::var("RUN_WEBVIEW2_TESTS").as_deref() != Ok("1") {
        eprintln!("[B1] skipped: set RUN_WEBVIEW2_TESTS=1 to run");
        return;
    }

    let repo_root = Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("src-tauri should have a parent")
        .to_path_buf();
    let artifacts = repo_root
        .join("tmp")
        .join("phase1")
        .join("g8")
        .join("b1-artifacts");
    std::fs::create_dir_all(&artifacts).expect("create b1 artifacts dir");

    let stamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_millis())
        .unwrap_or(0);
    let data_root = std::env::temp_dir().join(format!("witcode-browser-b1-it-{stamp}"));
    std::fs::create_dir_all(&data_root).expect("create b1 data root");
    let tab_store_path = data_root.join("tabs.sqlite3");
    {
        let store = SqliteTabStore::open(&tab_store_path).expect("open sqlite tab store");
        store
            .save(&PersistedTab::new(
                TEST_WINDOW_LABEL,
                RestoredTabShell {
                    tab_id: witcode_browser::tabs::TabId::new("tab-restored").unwrap(),
                    workspace_key: WORKSPACE_KEY.to_owned(),
                    remote_session_id: None,
                    session_id: SESSION_ID.to_owned(),
                    browser_id: "unclaimed-iab".to_owned(),
                    browser_generation: 1,
                    origin: TabOrigin::User,
                    restore_url: Some("https://example.com/saved".to_owned()),
                    title: Some("Saved Page".to_owned()),
                    favicon_url: None,
                    opened_at: 100,
                    last_selected_at: Some(200),
                },
            ))
            .expect("seed persisted tab shell");
    }
    let tab_store = SqliteTabStore::open(&tab_store_path).expect("reopen sqlite tab store");

    let log = Arc::new(StepLog::default());
    let events: EventLog = Arc::new(Mutex::new(Vec::new()));
    let subscriptions: SubscriptionIds = Arc::new(Mutex::new((String::new(), String::new())));
    let outcome_slot: Arc<Mutex<Option<Result<(), String>>>> = Arc::new(Mutex::new(None));
    let finished = Arc::new(AtomicBool::new(false));
    let timed_out = Arc::new(AtomicBool::new(false));
    let spawned = Arc::new(AtomicBool::new(false));
    let server = Arc::new(LocalServer::start().expect("start local HTTP server"));

    let log_for_cb = Arc::clone(&log);
    let events_for_cb = Arc::clone(&events);
    let subscriptions_for_cb = Arc::clone(&subscriptions);
    let outcome_for_cb = Arc::clone(&outcome_slot);
    let finished_for_cb = Arc::clone(&finished);
    let timed_out_for_cb = Arc::clone(&timed_out);
    let spawned_for_cb = Arc::clone(&spawned);
    let artifacts_for_cb = artifacts.clone();
    let server_for_cb = Arc::clone(&server);

    let mut context = tauri::generate_context!();
    // Do not auto-create the production "main" window (devUrl is not running).
    context.config_mut().app.windows.clear();
    let app = tauri::Builder::default()
        .manage(platform::PlatformManager::new())
        .any_thread()
        .build(context)
        .expect("failed to build Tauri test app");

    let browser_config = BrowserConfig {
        data_root: data_root.clone(),
        window_label: Some(TEST_WINDOW_LABEL.to_owned()),
        tab_store: Some(Arc::new(tab_store)),
        session_config: SessionConfig::default(),
        tab_limit: platform::browser::DEFAULT_TAB_LIMIT,
        suspend_ack_timeout_ms: platform::browser::SUSPEND_ACK_TIMEOUT_MS,
        restore_attach_timeout_ms: platform::browser::RESTORE_ATTACH_TIMEOUT_MS,
        human_save_timeout_ms: platform::browser::HUMAN_SAVE_TIMEOUT_MS,
        permission_store_path: None,
        preview_signing_key_path: None,
        permission_prompt_timeout_ms: platform::browser::PERMISSION_PROMPT_TIMEOUT_MS,
        allow_insecure_certificates: false,
    };
    app.manage(BrowserManager::new(app.handle().clone(), browser_config));

    let exit_code = app.run_return(move |app_handle, event| {
        if let tauri::RunEvent::Ready = event {
            if spawned_for_cb.swap(true, Ordering::SeqCst) {
                return;
            }
            let handle = app_handle.clone();

            // Platform event listener (collects { subscriptionId, payload } envelopes).
            let events_listener = Arc::clone(&events_for_cb);
            handle.listen(PLATFORM_EVENT, move |event| {
                let parsed: Value =
                    serde_json::from_str(event.payload()).unwrap_or(Value::Null);
                events_listener.lock().unwrap().push(parsed);
            });
            // Register the two B1 browser event subscriptions before any command runs.
            let close_sub = platform::subscribe_platform_event(
                &handle,
                "onBrowserViewCloseTab",
                None,
            )
            .expect("subscribe onBrowserViewCloseTab");
            let viewport_sub = platform::subscribe_platform_event(
                &handle,
                "onBrowserViewViewportChanged",
                None,
            )
            .expect("subscribe onBrowserViewViewportChanged");
            *subscriptions_for_cb.lock().unwrap() = (close_sub.clone(), viewport_sub.clone());
            log_for_cb.pass(
                "platform_event_subscriptions",
                format!("close={close_sub} viewport={viewport_sub}"),
            );

            let log = Arc::clone(&log_for_cb);
            let events = Arc::clone(&events_for_cb);
            let subscriptions = Arc::clone(&subscriptions_for_cb);
            let outcome_slot = Arc::clone(&outcome_for_cb);
            let finished = Arc::clone(&finished_for_cb);
            let artifacts = artifacts_for_cb.clone();
            let server = Arc::clone(&server_for_cb);
            let worker_handle = handle.clone();
            thread::spawn(move || {
                let outcome = std::panic::catch_unwind(AssertUnwindSafe(|| {
                    // The hidden host window must exist before any child webview is added.
                    let window = WindowBuilder::new(&worker_handle, TEST_WINDOW_LABEL)
                        .title("WitCode B1 Browser Test")
                        .inner_size(720.0, 520.0)
                        .visible(false)
                        .build()
                        .map_err(|error| format!("failed to create hidden window: {error}"))?;
                    log.pass(
                        "create_hidden_window",
                        format!(
                            "WindowBuilder visible(false) 720x520 label={TEST_WINDOW_LABEL} scale={:.2}",
                            window.scale_factor().unwrap_or(0.0)
                        ),
                    );
                    let result =
                        run_b1(&worker_handle, &server, &artifacts, &log, &events, &subscriptions);
                    let _ = window.close();
                    result
                }))
                .unwrap_or_else(|payload| Err(format!("panic: {}", panic_message(payload))));
                *outcome_slot.lock().unwrap() = Some(outcome);
                finished.store(true, Ordering::SeqCst);
                worker_handle.exit(0);
            });

            let watchdog_handle = app_handle.clone();
            let watchdog_finished = Arc::clone(&finished_for_cb);
            let watchdog_timed_out = Arc::clone(&timed_out_for_cb);
            let watchdog_log = Arc::clone(&log_for_cb);
            thread::spawn(move || {
                thread::sleep(Duration::from_secs(240));
                if !watchdog_finished.load(Ordering::SeqCst) {
                    eprintln!("[B1] watchdog timeout after 240s; forcing app exit");
                    watchdog_log.record(
                        "watchdog_timeout",
                        false,
                        "b1 test exceeded 240s; forced exit",
                    );
                    watchdog_timed_out.store(true, Ordering::SeqCst);
                    watchdog_handle.exit(2);
                }
            });
        }
    });

    let steps = log.snapshot();
    let collected_events = events.lock().unwrap().clone();
    let outcome = outcome_slot.lock().unwrap().take();
    let summary = json!({
        "exit_code": exit_code,
        "timed_out": timed_out.load(Ordering::SeqCst),
        "outcome": match &outcome {
            Some(Ok(())) => json!({"ok": true}),
            Some(Err(error)) => json!({"ok": false, "error": error}),
            None => json!({"ok": false, "error": "worker did not run"}),
        },
        "steps": steps,
        "platform_events": collected_events,
    });
    save_artifact(
        &artifacts,
        "b1_results.json",
        serde_json::to_string_pretty(&summary)
            .unwrap_or_default()
            .as_bytes(),
    );

    let _ = std::fs::remove_dir_all(&data_root);

    assert!(
        !timed_out.load(Ordering::SeqCst),
        "b1 test timed out (see [B1] watchdog_timeout)"
    );
    match outcome {
        Some(Ok(())) => {}
        Some(Err(error)) => panic!("b1 test failed: {error}"),
        None => panic!("b1 worker never ran"),
    }
    let failed: Vec<String> = steps
        .iter()
        .filter(|step| step["ok"] == json!(false))
        .map(|step| format!("{}: {}", step["name"], step["detail"]))
        .collect();
    assert!(failed.is_empty(), "failed steps:\n{}", failed.join("\n"));
    println!(
        "[B1] ALL {} STEPS PASSED",
        steps
            .iter()
            .filter(|step| step["ok"] == json!(true))
            .count()
    );
}
