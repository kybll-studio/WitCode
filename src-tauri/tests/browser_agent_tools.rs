//! G8 Q5-B end-to-end integration test for the agent browser tool port.
//!
//! Ignored by default. Run on an interactive Windows desktop with WebView2 Runtime:
//!
//! ```text
//! $env:RUN_WEBVIEW2_TESTS='1'
//! cargo test --manifest-path src-tauri/Cargo.toml --test browser_agent_tools -- --ignored --nocapture
//! ```
//!
//! Drives the real Tauri event loop (hidden window `agent-tools-window`), the production
//! `BrowserManager` + `TauriEngine` (WebView2 child webview), a local HTTP origin, and the
//! production `browser_tool_port` / `TauriBrowserToolPort` implementation over the real
//! `BrowserToolPort` contract (the same entry point `witcode-tools` uses). A renderer-simulator
//! thread reacts to `onBrowserViewReady` and attaches a native guest (the production UI does this
//! from the side pane). Covers: tabs list/state, blocked URL/route/cancel refusal, open with
//! attach + initial navigation, snapshot (AX tree, bounds, password masking, text), screenshot
//! (viewport + full-page + clip + limits), navigate, back/forward/reload, snapshot truncation, close, and the
//! emitted ready/operation/visibility/close events. Artifacts are written to
//! `tmp/phase1/g8/q5/artifacts/`.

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
use tauri::{AppHandle, Manager, WindowBuilder};
use witcode_browser_webview2::{SessionConfig, TauriEngine};
use witcode_desktop_lib::platform;
use witcode_desktop_lib::platform::browser::{browser_tool_port, BrowserConfig, BrowserManager};
use witcode_host::{
    BrowserNavigationStatus, BrowserScreenshotClip, BrowserTabsAction, BrowserTabsResult,
    BrowserToolAction, BrowserToolError, BrowserToolPort, BrowserToolRequest, BrowserToolResponse,
    BrowserToolRoute, ToolContext,
};

const TEST_WINDOW_LABEL: &str = "agent-tools-window";
const WORKSPACE_KEY: &str = "ws-agent";
const SESSION_ID: &str = "s-agent";
const AGENT_WC: i64 = 9301;
const PAGE_ONE_TITLE: &str = "Agent Tools Page One";
const PAGE_TWO_TITLE: &str = "Agent Tools Page Two";

const PAGE_ONE_HTML: &str = r#"<!doctype html>
<html>
<head>
<meta charset="utf-8">
<title>Agent Tools Page One</title>
<style>
  html, body { margin: 0; padding: 16px; font-family: "Segoe UI", sans-serif; }
  h1 { font-size: 28px; margin: 0 0 8px; }
  p { font-size: 16px; margin: 0 0 12px; }
  a, button, input { display: block; margin: 8px 0; font-size: 16px; }
</style>
</head>
<body>
<h1>Agent Tools Page One</h1>
<p>First page paragraph for the browser agent tool real runtime test.</p>
<a id="next" href="/page2">Second page link</a>
<label for="name">Name field</label>
<input id="name" aria-label="Name field" value="Alice">
<label for="pw">Password field</label>
<input id="pw" type="password" aria-label="Password field" value="super-secret-agent-pw">
<label for="pin">PIN</label>
<input id="pin" type="password" aria-label="PIN" value="pin-secret-123">
<button id="btn" type="button">Do Action</button>
</body>
</html>
"#;

const PAGE_TWO_HTML: &str = r#"<!doctype html>
<html>
<head>
<meta charset="utf-8">
<title>Agent Tools Page Two</title>
<style>
  html, body { margin: 0; padding: 16px; font-family: "Segoe UI", sans-serif; }
  h1 { font-size: 28px; margin: 0 0 8px; }
  p { font-size: 16px; margin: 0 0 12px; }
  a, button, input { display: block; margin: 8px 0; font-size: 16px; }
</style>
</head>
<body>
<h1>Agent Tools Page Two</h1>
<p>Second page content for agent navigation.</p>
<a id="self" href="/page2">Second page self link</a>
<a id="third" href="/page1">Back to first page link</a>
<button id="btn2" type="button">Second Button</button>
<input id="search" type="search" aria-label="Search box" placeholder="Search">
<div role="status">Second page status message</div>
</body>
</html>
"#;

struct LocalServer {
    addr: SocketAddr,
    stop: Arc<AtomicBool>,
    handle: Option<thread::JoinHandle<()>>,
    requests: Arc<Mutex<Vec<String>>>,
}

fn handle_connection(mut stream: TcpStream, requests: Arc<Mutex<Vec<String>>>) {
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
            Err(_) => break,
        }
    }
    if buf.is_empty() {
        return;
    }
    let request = String::from_utf8_lossy(&buf);
    let Some(raw_target) = request
        .lines()
        .next()
        .and_then(|line| line.split_whitespace().nth(1))
        .map(str::to_owned)
    else {
        return;
    };
    requests.lock().unwrap().push(raw_target.clone());
    let path = raw_target.split('?').next().unwrap_or("/");
    let (status, body): (&str, String) = match path {
        "/page1" => ("200 OK", PAGE_ONE_HTML.to_owned()),
        "/page2" => ("200 OK", PAGE_TWO_HTML.to_owned()),
        "/favicon.ico" => ("204 No Content", String::new()),
        _ => (
            "404 Not Found",
            "<html><body>not found</body></html>".to_owned(),
        ),
    };
    let response = format!(
        "HTTP/1.1 {status}\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nCache-Control: no-store\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    let _ = stream.write_all(response.as_bytes());
    let _ = stream.flush();
}

impl LocalServer {
    fn start() -> std::io::Result<Self> {
        let listener = TcpListener::bind(("127.0.0.1", 0))?;
        listener.set_nonblocking(true)?;
        let addr = listener.local_addr()?;
        let stop = Arc::new(AtomicBool::new(false));
        let requests = Arc::new(Mutex::new(Vec::new()));
        let stop_thread = Arc::clone(&stop);
        let requests_thread = Arc::clone(&requests);
        let handle = thread::spawn(move || {
            while !stop_thread.load(Ordering::Relaxed) {
                match listener.accept() {
                    Ok((stream, _)) => {
                        let requests_conn = Arc::clone(&requests_thread);
                        thread::spawn(move || handle_connection(stream, requests_conn));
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

    fn count_requests(&self, path: &str) -> usize {
        self.requests
            .lock()
            .unwrap()
            .iter()
            .filter(|entry| entry.split('?').next() == Some(path))
            .count()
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
            "[Q5] {} | {} | {}",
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

fn ensure(log: &StepLog, name: &str, ok: bool, detail: impl Into<String>) -> Result<(), String> {
    let detail = detail.into();
    log.record(name, ok, detail.clone());
    if ok {
        Ok(())
    } else {
        Err(format!("{name}: {detail}"))
    }
}

type EmittedEvents = Arc<Mutex<Vec<(String, Value)>>>;

fn named_events(events: &EmittedEvents, name: &str) -> Vec<Value> {
    events
        .lock()
        .unwrap()
        .iter()
        .filter(|(event, _)| event == name)
        .map(|(_, payload)| payload.clone())
        .collect()
}

fn events_for_tab(events: &EmittedEvents, name: &str, tab_id: &str) -> Vec<Value> {
    named_events(events, name)
        .into_iter()
        .filter(|payload| payload.get("tabId").and_then(Value::as_str) == Some(tab_id))
        .collect()
}

fn events_json(events: &EmittedEvents) -> Value {
    Value::Array(
        events
            .lock()
            .unwrap()
            .iter()
            .map(|(event, payload)| json!({ "event": event, "payload": payload }))
            .collect(),
    )
}

struct AutoAttachState {
    stop: AtomicBool,
    attached: Mutex<Vec<String>>,
    errors: Mutex<Vec<String>>,
}

fn spawn_auto_attach(
    handle: AppHandle,
    events: EmittedEvents,
    log: Arc<StepLog>,
    wc: i64,
) -> (Arc<AutoAttachState>, thread::JoinHandle<()>) {
    let state = Arc::new(AutoAttachState {
        stop: AtomicBool::new(false),
        attached: Mutex::new(Vec::new()),
        errors: Mutex::new(Vec::new()),
    });
    let shared = Arc::clone(&state);
    let join = thread::spawn(move || {
        let deadline = Instant::now() + Duration::from_secs(120);
        while !shared.stop.load(Ordering::SeqCst) {
            let ready_tabs: Vec<String> = named_events(&events, "onBrowserViewReady")
                .into_iter()
                .filter_map(|payload| {
                    payload
                        .get("tabId")
                        .and_then(Value::as_str)
                        .map(str::to_owned)
                })
                .collect();
            for tab_id in ready_tabs {
                if shared
                    .attached
                    .lock()
                    .unwrap()
                    .iter()
                    .any(|existing| existing == &tab_id)
                {
                    continue;
                }
                let parsed = platform::browser::parse_browser_action(
                    "browserViewAttachGuest",
                    &[json!({
                        "key": tab_id,
                        "webContentsId": wc,
                        "active": false,
                        "workspaceKey": WORKSPACE_KEY,
                        "sessionId": SESSION_ID,
                    })],
                );
                let action = match parsed {
                    Some(Ok(action)) => action,
                    other => {
                        let message = format!("attach {tab_id}: parse failed: {other:?}");
                        shared.errors.lock().unwrap().push(message.clone());
                        log.record("auto_attach_guest", false, message);
                        shared.attached.lock().unwrap().push(tab_id);
                        continue;
                    }
                };
                match handle.state::<BrowserManager>().execute(action) {
                    Ok(value) if value.get("ok").and_then(Value::as_bool) == Some(true) => {
                        log.pass(
                            "auto_attach_guest",
                            format!(
                                "renderer-simulator attached guest {wc} to tab {tab_id}: {value}"
                            ),
                        );
                        shared.attached.lock().unwrap().push(tab_id);
                    }
                    Ok(value) => {
                        let message = format!("attach {tab_id} rejected: {value}");
                        shared.errors.lock().unwrap().push(message.clone());
                        log.record("auto_attach_guest", false, message);
                        shared.attached.lock().unwrap().push(tab_id);
                    }
                    Err(error) => {
                        let message = format!("attach {tab_id} failed: {error}");
                        shared.errors.lock().unwrap().push(message.clone());
                        log.record("auto_attach_guest", false, message);
                        shared.attached.lock().unwrap().push(tab_id);
                    }
                }
            }
            if Instant::now() >= deadline {
                break;
            }
            thread::sleep(Duration::from_millis(5));
        }
    });
    (state, join)
}

fn save_artifact(dir: &Path, name: &str, bytes: &[u8]) -> PathBuf {
    let path = dir.join(name);
    if let Err(error) = std::fs::write(&path, bytes) {
        eprintln!("[Q5] failed to write artifact {}: {error}", path.display());
    }
    path
}

fn agent_route() -> BrowserToolRoute {
    BrowserToolRoute {
        session_id: SESSION_ID.to_owned(),
        workspace_root: "C:\\workspace".to_owned(),
        workspace_key: Some(WORKSPACE_KEY.to_owned()),
        remote_session_id: None,
        trusted_window_label: Some(TEST_WINDOW_LABEL.to_owned()),
        turn_id: None,
        tool_call_id: "call-agent-1".to_owned(),
        trace_id: "trace-agent-1".to_owned(),
    }
}

fn agent_context() -> ToolContext {
    ToolContext::new("C:\\workspace", "C:\\workspace", SESSION_ID)
        .with_browser_route(WORKSPACE_KEY, None)
        .with_browser_trusted_window_label(TEST_WINDOW_LABEL)
}

fn error_detail(error: &BrowserToolError) -> String {
    format!(
        "code={} message={} retryable={:?} recoverable={:?}",
        error.code, error.message, error.retryable, error.recoverable
    )
}

async fn call_tool(
    port: &dyn BrowserToolPort,
    route: &BrowserToolRoute,
    context: &ToolContext,
    action: BrowserToolAction,
) -> Result<BrowserToolResponse, BrowserToolError> {
    port.execute(
        BrowserToolRequest {
            route: route.clone(),
            action,
        },
        context,
    )
    .await
}

async fn tabs_list(
    port: &dyn BrowserToolPort,
    route: &BrowserToolRoute,
    context: &ToolContext,
) -> Result<BrowserTabsResult, String> {
    match call_tool(
        port,
        route,
        context,
        BrowserToolAction::Tabs {
            action: BrowserTabsAction::List,
            tab_id: None,
        },
    )
    .await
    {
        Ok(BrowserToolResponse::Tabs(result)) => Ok(result),
        Ok(other) => Err(format!("tabs list returned unexpected response: {other:?}")),
        Err(error) => Err(format!("tabs list failed: {}", error_detail(&error))),
    }
}

async fn wait_for_state(
    port: &dyn BrowserToolPort,
    route: &BrowserToolRoute,
    context: &ToolContext,
    tab_id: &str,
    timeout: Duration,
    what: &str,
    predicate: impl Fn(&BrowserTabsResult) -> bool,
) -> Result<BrowserTabsResult, String> {
    let deadline = Instant::now() + timeout;
    loop {
        let result = match call_tool(
            port,
            route,
            context,
            BrowserToolAction::Tabs {
                action: BrowserTabsAction::State,
                tab_id: Some(tab_id.to_owned()),
            },
        )
        .await
        {
            Ok(BrowserToolResponse::Tabs(result)) => result,
            Ok(other) => return Err(format!("{what}: unexpected response: {other:?}")),
            Err(error) => return Err(format!("{what}: {}", error_detail(&error))),
        };
        if predicate(&result) {
            return Ok(result);
        }
        if Instant::now() >= deadline {
            return Err(format!("{what}: timed out; last state={result:?}"));
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

fn test_png_dimensions(bytes: &[u8]) -> Result<(u32, u32), String> {
    if bytes.len() < 24 {
        return Err(format!("PNG too short: {} bytes", bytes.len()));
    }
    const SIGNATURE: [u8; 8] = [0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a];
    if bytes[..8] != SIGNATURE {
        return Err("bad PNG signature".to_owned());
    }
    if &bytes[12..16] != b"IHDR" {
        return Err("missing IHDR chunk".to_owned());
    }
    let width = u32::from_be_bytes([bytes[16], bytes[17], bytes[18], bytes[19]]);
    let height = u32::from_be_bytes([bytes[20], bytes[21], bytes[22], bytes[23]]);
    Ok((width, height))
}

struct ScreenshotCheck {
    width: u32,
    height: u32,
    size: u64,
    bytes: Vec<u8>,
}

fn check_screenshot_png(
    result: Value,
    expected_tab: &str,
    label: &str,
    expect_scaled_ref: bool,
) -> Result<ScreenshotCheck, String> {
    let mime = result["mimeType"].as_str().unwrap_or("");
    let width = result["width"].as_u64().unwrap_or(0) as u32;
    let height = result["height"].as_u64().unwrap_or(0) as u32;
    let size = result["size"].as_u64().unwrap_or(0);
    let encoded = result["dataBase64"]
        .as_str()
        .ok_or_else(|| format!("{label}: missing dataBase64: {result}"))?;
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(encoded)
        .map_err(|error| format!("{label}: base64 decode failed: {error}"))?;
    let (png_width, png_height) = test_png_dimensions(&bytes)?;
    if mime != "image/png" {
        return Err(format!("{label}: unexpected mime type: {mime}"));
    }
    if result["tabId"].as_str() != Some(expected_tab) {
        return Err(format!("{label}: unexpected tabId: {result}"));
    }
    if width == 0 || height == 0 || width > 1920 || height > 1080 {
        return Err(format!(
            "{label}: dimensions out of bounds: {width}x{height}"
        ));
    }
    if width != png_width || height != png_height {
        return Err(format!(
            "{label}: result dimensions {width}x{height} != PNG IHDR {png_width}x{png_height}"
        ));
    }
    if size != bytes.len() as u64 || size == 0 {
        return Err(format!(
            "{label}: result size {size} != decoded bytes {}",
            bytes.len()
        ));
    }
    let image_ref = result["imageRef"].as_str();
    let truncated = result["truncated"].as_bool();
    if expect_scaled_ref {
        let Some(image_ref) = image_ref else {
            return Err(format!(
                "{label}: full-page capture missing imageRef: {result}"
            ));
        };
        let Some(rest) = image_ref.strip_prefix("downscaled_") else {
            return Err(format!(
                "{label}: full-page imageRef is not a safe downscale token: {image_ref}"
            ));
        };
        let Some((source_size, permille)) = rest.rsplit_once("_p") else {
            return Err(format!(
                "{label}: full-page imageRef missing scale suffix: {image_ref}"
            ));
        };
        let scale = permille
            .parse::<u32>()
            .map_err(|error| format!("{label}: invalid scale suffix: {error}"))?;
        if !(1..=1000).contains(&scale) {
            return Err(format!("{label}: invalid scale suffix: {image_ref}"));
        }
        let dimensions: Vec<_> = source_size.split('x').collect();
        if dimensions.len() != 2
            || dimensions.iter().any(|raw| {
                raw.parse::<u32>().is_ok_and(|value| value == 0) || raw.parse::<u32>().is_err()
            })
        {
            return Err(format!(
                "{label}: full-page imageRef missing source dimensions: {image_ref}"
            ));
        }
        // The token is emitted for every full-page capture. `truncated` is true only when the
        // browser had to downsample (permille < 1000); an unsized small page stays at p1000.
        if scale == 1000 && truncated == Some(true) {
            return Err(format!(
                "{label}: full-page capture at native scale must not report truncation: {result}"
            ));
        }
        if scale < 1000 && truncated != Some(true) {
            return Err(format!(
                "{label}: full-page capture below native scale must report truncation: {result}"
            ));
        }
    } else if !result["imageRef"].is_null() || !result["truncated"].is_null() {
        return Err(format!(
            "{label}: expected imageRef/truncated null: {result}"
        ));
    }
    Ok(ScreenshotCheck {
        width,
        height,
        size,
        bytes,
    })
}

async fn run_agent_steps(
    port: &dyn BrowserToolPort,
    server: &LocalServer,
    artifacts: &Path,
    log: &StepLog,
    events: &EmittedEvents,
) -> Result<(), String> {
    let route = agent_route();
    let context = agent_context();
    let page1_url = server.url("/page1");
    let page2_url = server.url("/page2");
    log.pass(
        "local_http_origin",
        format!(
            "listening on {} (page1={page1_url}, page2={page2_url})",
            server.addr
        ),
    );

    // 1. Empty tabs list before any open.
    let initial = tabs_list(port, &route, &context).await?;
    ensure(
        log,
        "tabs_list_initial_empty",
        initial.tabs.is_empty()
            && initial.active_tab_id.is_none()
            && initial.tab_id.is_none()
            && initial.state.is_none(),
        format!("{initial:?}"),
    )?;

    // 2. Remote route is rejected fail-closed and never leaks the remote session id.
    let remote_route = BrowserToolRoute {
        remote_session_id: Some("remote-secret-1".to_owned()),
        ..route.clone()
    };
    let remote_context = ToolContext::new("C:\\workspace", "C:\\workspace", SESSION_ID)
        .with_browser_route(WORKSPACE_KEY, Some("remote-secret-1".to_owned()))
        .with_browser_trusted_window_label(TEST_WINDOW_LABEL);
    let remote_error = call_tool(
        port,
        &remote_route,
        &remote_context,
        BrowserToolAction::Tabs {
            action: BrowserTabsAction::List,
            tab_id: None,
        },
    )
    .await
    .err()
    .ok_or_else(|| "remote route unexpectedly succeeded".to_owned())?;
    ensure(
        log,
        "remote_route_rejected",
        remote_error.code == BrowserToolError::UNSUPPORTED
            && remote_error.recoverable == Some(false)
            && !remote_error.message.contains("remote-secret-1"),
        error_detail(&remote_error),
    )?;

    // 3. Blocked URLs are refused before any tab or guest is created.
    for blocked in [
        "file:///C:/Windows/win.ini",
        "https://user:pass@example.com/private",
        "javascript:alert(1)",
        "witcode-html://1.aaaa.bbbb/index.html",
        "",
    ] {
        let error = call_tool(
            port,
            &route,
            &context,
            BrowserToolAction::Open {
                url: blocked.to_owned(),
                activate: true,
            },
        )
        .await
        .err()
        .ok_or_else(|| format!("blocked URL unexpectedly opened: {blocked:?}"))?;
        if error.code != BrowserToolError::URL_BLOCKED
            || error.message.contains("win.ini")
            || error.message.contains("pass@")
            || error.message.contains("alert(1)")
        {
            return Err(format!(
                "blocked URL {blocked:?} produced unexpected error: {}",
                error_detail(&error)
            ));
        }
    }
    let after_blocked = tabs_list(port, &route, &context).await?;
    ensure(
        log,
        "blocked_urls_rejected",
        after_blocked.tabs.is_empty(),
        format!(
            "file/credential/javascript/preview/empty URLs refused; tabs={}",
            after_blocked.tabs.len()
        ),
    )?;

    // 4. Cancellation is honored before doing work.
    let cancelled_context = agent_context();
    cancelled_context.cancel.cancel();
    let cancelled_error = call_tool(
        port,
        &route,
        &cancelled_context,
        BrowserToolAction::Open {
            url: page1_url.clone(),
            activate: true,
        },
    )
    .await
    .err()
    .ok_or_else(|| "cancelled open unexpectedly succeeded".to_owned())?;
    ensure(
        log,
        "cancelled_request_rejected",
        cancelled_error.code == BrowserToolError::CANCELLED
            && cancelled_error.recoverable == Some(false),
        error_detail(&cancelled_error),
    )?;
    let after_cancel = tabs_list(port, &route, &context).await?;
    ensure(
        log,
        "cancelled_open_created_no_tab",
        after_cancel.tabs.is_empty(),
        format!("tabs={}", after_cancel.tabs.len()),
    )?;

    // 5. Open page1: emits ready, renderer-simulator attaches, waits for initial navigation.
    let open_started = Instant::now();
    let open_response = call_tool(
        port,
        &route,
        &context,
        BrowserToolAction::Open {
            url: page1_url.clone(),
            activate: true,
        },
    )
    .await
    .map_err(|error| format!("open page1 failed: {}", error_detail(&error)))?;
    let BrowserToolResponse::Open(open_result) = open_response else {
        return Err(format!(
            "open returned unexpected response: {open_response:?}"
        ));
    };
    let elapsed = open_started.elapsed();
    let tab_id = open_result.tab_id.clone();
    if tab_id.trim().is_empty() {
        return Err(format!("open returned empty tab id: {open_result:?}"));
    }
    ensure(
        log,
        "open_page1_navigation_completed",
        open_result.navigation == Some(BrowserNavigationStatus::Completed)
            && !open_result.state.loading,
        format!(
            "elapsed={}ms tab={tab_id} navigation={:?} state={:?}",
            elapsed.as_millis(),
            open_result.navigation,
            open_result.state
        ),
    )?;
    ensure(
        log,
        "open_page1_result",
        open_result.visible == Some(true)
            && open_result.state.url.ends_with("/page1")
            && open_result.state.residency.is_some(),
        format!("{open_result:?}"),
    )?;
    let ready_for_tab = events_for_tab(events, "onBrowserViewReady", &tab_id);
    ensure(
        log,
        "open_ready_event_once",
        ready_for_tab.len() == 1
            && ready_for_tab[0]["workspaceKey"] == json!(WORKSPACE_KEY)
            && ready_for_tab[0]["sessionId"] == json!(SESSION_ID)
            && ready_for_tab[0]["browserId"]
                .as_str()
                .is_some_and(|value| !value.is_empty())
            && ready_for_tab[0]["browserGeneration"].as_u64().unwrap_or(0) >= 1,
        format!("ready={ready_for_tab:?}"),
    )?;
    let operations_after_open = events_for_tab(events, "onBrowserViewOperation", &tab_id);
    ensure(
        log,
        "open_operation_event",
        operations_after_open.len() == 1
            && operations_after_open[0]["workspaceKey"] == json!(WORKSPACE_KEY)
            && operations_after_open[0]["sessionId"] == json!(SESSION_ID)
            && operations_after_open[0]["resetsResizeBaseline"] == json!(true),
        format!("operations={operations_after_open:?}"),
    )?;
    let visibility_after_open = events_for_tab(events, "onBrowserViewVisibility", &tab_id);
    ensure(
        log,
        "open_visibility_event",
        visibility_after_open.len() == 1
            && visibility_after_open[0]["visible"] == json!(true)
            && visibility_after_open[0]["workspaceKey"] == json!(WORKSPACE_KEY)
            && visibility_after_open[0]["sessionId"] == json!(SESSION_ID),
        format!("visibility={visibility_after_open:?}"),
    )?;

    // Poll for the title/state propagated by the engine event pump.
    let page_one_state = wait_for_state(
        port,
        &route,
        &context,
        &tab_id,
        Duration::from_secs(8),
        "wait page1 title/url",
        |result| {
            let state = result.state.as_ref();
            state
                .is_some_and(|state| state.title == PAGE_ONE_TITLE && state.url.ends_with("/page1"))
        },
    )
    .await?;
    ensure(
        log,
        "page1_title_and_url",
        page_one_state.tab_id.as_deref() == Some(tab_id.as_str()),
        format!("{page_one_state:?}"),
    )?;

    // 6. Tabs list reports the owned agent tab as active.
    let listed = tabs_list(port, &route, &context).await?;
    ensure(
        log,
        "tabs_list_reports_agent_tab",
        listed.tabs.len() == 1
            && listed.tabs[0].tab_id == tab_id
            && listed.tabs[0].title == PAGE_ONE_TITLE
            && listed.tabs[0].url.ends_with("/page1")
            && listed.tabs[0].selected
            && listed.tabs[0].active
            && listed.tabs[0].residency.as_deref() == Some("live-visible")
            && listed.active_tab_id.as_deref() == Some(tab_id.as_str()),
        format!("{listed:?}"),
    )?;

    // 7. Snapshot: accessibility tree, bounds, text, password masking.
    let snapshot_response = call_tool(
        port,
        &route,
        &context,
        BrowserToolAction::Snapshot {
            tab_id: Some(tab_id.clone()),
            max_elements: 100,
            include_text: true,
            max_text_chars: 4000,
        },
    )
    .await
    .map_err(|error| format!("snapshot page1 failed: {}", error_detail(&error)))?;
    let BrowserToolResponse::Snapshot(snapshot) = snapshot_response else {
        return Err(format!(
            "snapshot returned unexpected response: {snapshot_response:?}"
        ));
    };
    save_artifact(
        artifacts,
        "agent-snapshot-page1.json",
        serde_json::to_string_pretty(&snapshot)
            .unwrap_or_default()
            .as_bytes(),
    );
    let snapshot_json = serde_json::to_string(&snapshot)
        .map_err(|error| format!("serialize snapshot failed: {error}"))?;
    let refs_sequential = snapshot
        .elements
        .iter()
        .enumerate()
        .all(|(index, element)| element.ref_id == format!("e{}", index + 1));
    let all_roles_nonempty = snapshot
        .elements
        .iter()
        .all(|element| !element.role.trim().is_empty());
    let bounds_count = snapshot
        .elements
        .iter()
        .filter(|element| element.bounds.is_some())
        .count();
    let bounds_valid = snapshot
        .elements
        .iter()
        .filter_map(|e| e.bounds)
        .all(|rect| {
            rect.x.is_finite()
                && rect.y.is_finite()
                && rect.width.is_finite()
                && rect.height.is_finite()
                && rect.width > 0.0
                && rect.height > 0.0
        });
    let password_element = snapshot
        .elements
        .iter()
        .find(|element| element.role == "textbox" && element.name == "Password field");
    let pin_element = snapshot
        .elements
        .iter()
        .find(|element| element.role == "textbox" && element.name == "PIN");
    let name_element = snapshot
        .elements
        .iter()
        .find(|element| element.role == "textbox" && element.name == "Name field");
    let password_leaked = snapshot_json.contains("super-secret-agent-pw")
        || snapshot_json.contains("pin-secret-123")
        || snapshot.text.contains("super-secret-agent-pw")
        || snapshot.text.contains("pin-secret-123")
        || snapshot.elements.iter().any(|element| {
            (element.name.to_lowercase().contains("password")
                || element.role.to_lowercase().contains("password")
                || element.name == "PIN")
                && element.value.is_some()
        });
    ensure(
        log,
        "snapshot_page1_ax_tree",
        snapshot.tab_id == tab_id
            && snapshot.snapshot_id.starts_with("snap-")
            && snapshot.url.ends_with("/page1")
            && snapshot.title == PAGE_ONE_TITLE
            && !snapshot.elements.is_empty()
            && refs_sequential
            && all_roles_nonempty
            && snapshot.text.contains("Agent Tools Page One")
            && snapshot
                .text
                .contains("First page paragraph for the browser agent tool"),
        format!(
            "snapshot_id={} elements={} text_chars={} truncated={} sample={:?}",
            snapshot.snapshot_id,
            snapshot.elements.len(),
            snapshot.text.len(),
            snapshot.truncated,
            snapshot.elements.iter().take(8).collect::<Vec<_>>()
        ),
    )?;
    ensure(
        log,
        "snapshot_page1_bounds",
        bounds_count > 0 && bounds_valid,
        format!(
            "bounds_present={bounds_count}/{} elements; first={:?}",
            snapshot.elements.len(),
            snapshot.elements.first()
        ),
    )?;
    ensure(
        log,
        "snapshot_page1_masks_password",
        !password_leaked
            && !snapshot.text.contains("super-secret-agent-pw")
            && password_element.is_some_and(|element| element.value.is_none()),
        format!(
            "password_elements={:?}",
            snapshot
                .elements
                .iter()
                .filter(|element| { element.role == "textbox" && element.name == "Password field" })
                .collect::<Vec<_>>()
        ),
    )?;
    ensure(
        log,
        "snapshot_page1_masks_password_without_keyword_name",
        pin_element.is_some_and(|element| element.value.is_none())
            && !snapshot_json.contains("pin-secret-123")
            && !snapshot.text.contains("pin-secret-123"),
        format!(
            "pin_element={:?}",
            pin_element.map(|element| (
                element.role.clone(),
                element.name.clone(),
                element.value.clone()
            ))
        ),
    )?;
    ensure(
        log,
        "snapshot_page1_preserves_textbox_value",
        name_element.and_then(|element| element.value.as_deref()) == Some("Alice"),
        format!(
            "name_element={:?}",
            name_element.map(|element| (
                element.role.clone(),
                element.name.clone(),
                element.value.clone()
            ))
        ),
    )?;
    ensure(
        log,
        "snapshot_page1_not_truncated",
        !snapshot.truncated,
        format!(
            "truncated={} elements={}",
            snapshot.truncated,
            snapshot.elements.len()
        ),
    )?;

    // 8. Screenshots: viewport, clip, out-of-view clip, full-page capture.
    let viewport_response = call_tool(
        port,
        &route,
        &context,
        BrowserToolAction::Screenshot {
            tab_id: Some(tab_id.clone()),
            clip: None,
            full_page: false,
        },
    )
    .await
    .map_err(|error| format!("screenshot viewport failed: {}", error_detail(&error)))?;
    let BrowserToolResponse::Screenshot(viewport_value) = viewport_response else {
        return Err(format!(
            "screenshot returned unexpected response: {viewport_response:?}"
        ));
    };
    let viewport_value = serde_json::to_value(&viewport_value)
        .map_err(|error| format!("serialize screenshot failed: {error}"))?;
    let viewport = check_screenshot_png(viewport_value, &tab_id, "viewport screenshot", false)?;
    save_artifact(artifacts, "agent-page1-viewport.png", &viewport.bytes);
    log.pass(
        "screenshot_viewport_png",
        format!(
            "{}x{} size={} bytes saved to tmp/phase1/g8/q5/artifacts/agent-page1-viewport.png",
            viewport.width, viewport.height, viewport.size
        ),
    );

    let clip_response = call_tool(
        port,
        &route,
        &context,
        BrowserToolAction::Screenshot {
            tab_id: Some(tab_id.clone()),
            clip: Some(BrowserScreenshotClip {
                x: 0.0,
                y: 0.0,
                width: 240.0,
                height: 160.0,
            }),
            full_page: false,
        },
    )
    .await
    .map_err(|error| format!("screenshot clip failed: {}", error_detail(&error)))?;
    let BrowserToolResponse::Screenshot(clip_value) = clip_response else {
        return Err(format!(
            "clip screenshot returned unexpected response: {clip_response:?}"
        ));
    };
    let clip_value = serde_json::to_value(&clip_value)
        .map_err(|error| format!("serialize clip screenshot failed: {error}"))?;
    let clip = check_screenshot_png(clip_value, &tab_id, "clip screenshot", false)?;
    save_artifact(artifacts, "agent-page1-clip.png", &clip.bytes);
    ensure(
        log,
        "screenshot_clip_png",
        clip.width < viewport.width && clip.height < viewport.height,
        format!(
            "clip={}x{} size={} bytes (viewport={}x{}) saved to tmp/phase1/g8/q5/artifacts/agent-page1-clip.png",
            clip.width, clip.height, clip.size, viewport.width, viewport.height
        ),
    )?;

    let out_of_view_error = call_tool(
        port,
        &route,
        &context,
        BrowserToolAction::Screenshot {
            tab_id: Some(tab_id.clone()),
            clip: Some(BrowserScreenshotClip {
                x: 10_000.0,
                y: 10_000.0,
                width: 100.0,
                height: 100.0,
            }),
            full_page: false,
        },
    )
    .await
    .err()
    .ok_or_else(|| "out-of-view clip unexpectedly succeeded".to_owned())?;
    ensure(
        log,
        "screenshot_clip_out_of_view_rejected",
        out_of_view_error.code == "clip_out_of_view",
        error_detail(&out_of_view_error),
    )?;

    let full_page_response = call_tool(
        port,
        &route,
        &context,
        BrowserToolAction::Screenshot {
            tab_id: Some(tab_id.clone()),
            clip: None,
            full_page: true,
        },
    )
    .await
    .map_err(|error| format!("full-page screenshot failed: {}", error_detail(&error)))?;
    let BrowserToolResponse::Screenshot(full_page_value) = full_page_response else {
        return Err(format!(
            "full-page screenshot returned unexpected response: {full_page_response:?}"
        ));
    };
    let full_page_value = serde_json::to_value(&full_page_value)
        .map_err(|error| format!("serialize full-page screenshot failed: {error}"))?;
    let full_page = check_screenshot_png(full_page_value, &tab_id, "full-page screenshot", true)?;
    ensure(
        log,
        "screenshot_full_page_captured",
        full_page.width > 0
            && full_page.height > 0
            && full_page.width <= 1920
            && full_page.height <= 1080
            && full_page.size <= 5 * 1024 * 1024,
        format!(
            "full_page={}x{} size={} bytes",
            full_page.width, full_page.height, full_page.size
        ),
    )?;
    save_artifact(artifacts, "agent-page1-full-page.png", &full_page.bytes);

    // 9. Navigate to page2 (activate=false must not emit another visibility event).
    let visibility_before_navigate =
        events_for_tab(events, "onBrowserViewVisibility", &tab_id).len();
    let navigate_response = call_tool(
        port,
        &route,
        &context,
        BrowserToolAction::Navigate {
            tab_id: Some(tab_id.clone()),
            url: page2_url.clone(),
            activate: false,
        },
    )
    .await
    .map_err(|error| format!("navigate page2 failed: {}", error_detail(&error)))?;
    let BrowserToolResponse::Navigate(navigate_result) = navigate_response else {
        return Err(format!(
            "navigate returned unexpected response: {navigate_response:?}"
        ));
    };
    ensure(
        log,
        "navigate_page2_completed",
        navigate_result.navigation == Some(BrowserNavigationStatus::Completed)
            && navigate_result.visible == Some(false),
        format!("{navigate_result:?}"),
    )?;
    let page_two_state = wait_for_state(
        port,
        &route,
        &context,
        &tab_id,
        Duration::from_secs(8),
        "wait page2 title/url",
        |result| {
            let state = result.state.as_ref();
            state
                .is_some_and(|state| state.title == PAGE_TWO_TITLE && state.url.ends_with("/page2"))
        },
    )
    .await?;
    let visibility_after_navigate =
        events_for_tab(events, "onBrowserViewVisibility", &tab_id).len();
    ensure(
        log,
        "navigate_page2_state_and_events",
        page_two_state
            .state
            .as_ref()
            .is_some_and(|state| state.url.ends_with("/page2"))
            && visibility_after_navigate == visibility_before_navigate
            && events_for_tab(events, "onBrowserViewOperation", &tab_id).len() == 2,
        format!(
            "state={page_two_state:?} visibility_events={visibility_after_navigate} operations={}",
            events_for_tab(events, "onBrowserViewOperation", &tab_id).len()
        ),
    )?;

    // 10. Back -> page1.
    let back_response = call_tool(
        port,
        &route,
        &context,
        BrowserToolAction::Back {
            tab_id: Some(tab_id.clone()),
        },
    )
    .await
    .map_err(|error| format!("back failed: {}", error_detail(&error)))?;
    let BrowserToolResponse::Back(back_result) = back_response else {
        return Err(format!(
            "back returned unexpected response: {back_response:?}"
        ));
    };
    ensure(
        log,
        "back_completed",
        back_result.navigation == Some(BrowserNavigationStatus::Completed),
        format!("{back_result:?}"),
    )?;
    let after_back = wait_for_state(
        port,
        &route,
        &context,
        &tab_id,
        Duration::from_secs(8),
        "wait back page1 title/url",
        |result| {
            let state = result.state.as_ref();
            state
                .is_some_and(|state| state.title == PAGE_ONE_TITLE && state.url.ends_with("/page1"))
        },
    )
    .await?;
    ensure(
        log,
        "back_page1_state",
        events_for_tab(events, "onBrowserViewOperation", &tab_id).len() == 3,
        format!("state={after_back:?}"),
    )?;

    // 11. Forward -> page2.
    let forward_response = call_tool(
        port,
        &route,
        &context,
        BrowserToolAction::Forward {
            tab_id: Some(tab_id.clone()),
        },
    )
    .await
    .map_err(|error| format!("forward failed: {}", error_detail(&error)))?;
    let BrowserToolResponse::Forward(forward_result) = forward_response else {
        return Err(format!(
            "forward returned unexpected response: {forward_response:?}"
        ));
    };
    ensure(
        log,
        "forward_completed",
        forward_result.navigation == Some(BrowserNavigationStatus::Completed),
        format!("{forward_result:?}"),
    )?;
    let after_forward = wait_for_state(
        port,
        &route,
        &context,
        &tab_id,
        Duration::from_secs(8),
        "wait forward page2 title/url",
        |result| {
            let state = result.state.as_ref();
            state
                .is_some_and(|state| state.title == PAGE_TWO_TITLE && state.url.ends_with("/page2"))
        },
    )
    .await?;
    ensure(
        log,
        "forward_page2_state",
        events_for_tab(events, "onBrowserViewOperation", &tab_id).len() == 4,
        format!("state={after_forward:?}"),
    )?;

    // 12. Reload -> page2 refetched from the local server.
    let requests_before_reload = server.count_requests("/page2");
    let reload_response = call_tool(
        port,
        &route,
        &context,
        BrowserToolAction::Reload {
            tab_id: Some(tab_id.clone()),
        },
    )
    .await
    .map_err(|error| format!("reload failed: {}", error_detail(&error)))?;
    let BrowserToolResponse::Reload(reload_result) = reload_response else {
        return Err(format!(
            "reload returned unexpected response: {reload_response:?}"
        ));
    };
    ensure(
        log,
        "reload_completed",
        reload_result.navigation == Some(BrowserNavigationStatus::Completed),
        format!("{reload_result:?}"),
    )?;
    let after_reload = wait_for_state(
        port,
        &route,
        &context,
        &tab_id,
        Duration::from_secs(8),
        "wait reload page2 title/url",
        |result| {
            let state = result.state.as_ref();
            state
                .is_some_and(|state| state.title == PAGE_TWO_TITLE && state.url.ends_with("/page2"))
        },
    )
    .await?;
    let request_deadline = Instant::now() + Duration::from_secs(8);
    while server.count_requests("/page2") <= requests_before_reload
        && Instant::now() < request_deadline
    {
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    let requests_after_reload = server.count_requests("/page2");
    ensure(
        log,
        "reload_refetched_page2",
        requests_after_reload > requests_before_reload
            && events_for_tab(events, "onBrowserViewOperation", &tab_id).len() == 5,
        format!(
            "page2 requests {requests_before_reload} -> {requests_after_reload}; state={after_reload:?}"
        ),
    )?;

    // 13. Snapshot page2 with truncation limits.
    let truncated_response = call_tool(
        port,
        &route,
        &context,
        BrowserToolAction::Snapshot {
            tab_id: Some(tab_id.clone()),
            max_elements: 2,
            include_text: true,
            max_text_chars: 40,
        },
    )
    .await
    .map_err(|error| format!("snapshot page2 failed: {}", error_detail(&error)))?;
    let BrowserToolResponse::Snapshot(truncated) = truncated_response else {
        return Err(format!(
            "truncated snapshot returned unexpected response: {truncated_response:?}"
        ));
    };
    save_artifact(
        artifacts,
        "agent-snapshot-page2.json",
        serde_json::to_string_pretty(&truncated)
            .unwrap_or_default()
            .as_bytes(),
    );
    ensure(
        log,
        "snapshot_page2_truncation",
        truncated.tab_id == tab_id
            && truncated.url.ends_with("/page2")
            && truncated.title == PAGE_TWO_TITLE
            && truncated.elements.len() <= 2
            && !truncated.elements.is_empty()
            && truncated.truncated
            && truncated.text.chars().count() <= 40
            && !truncated.text.contains('\r')
            && truncated.snapshot_id != snapshot.snapshot_id
            && truncated.text.contains("Agent Tools Page Two"),
        format!(
            "snapshot_id={} elements={} text_chars={} truncated={} text={:?}",
            truncated.snapshot_id,
            truncated.elements.len(),
            truncated.text.chars().count(),
            truncated.truncated,
            truncated.text
        ),
    )?;

    // 14. Close: emits close event, removes the tab, destroys the guest.
    let close_response = call_tool(
        port,
        &route,
        &context,
        BrowserToolAction::Close {
            tab_id: tab_id.clone(),
        },
    )
    .await
    .map_err(|error| format!("close failed: {}", error_detail(&error)))?;
    let BrowserToolResponse::Close(close_result) = close_response else {
        return Err(format!(
            "close returned unexpected response: {close_response:?}"
        ));
    };
    ensure(
        log,
        "close_tab_result",
        close_result.closed && close_result.tab_id == tab_id,
        format!("{close_result:?}"),
    )?;
    let close_events = events_for_tab(events, "onBrowserViewCloseTab", &tab_id);
    ensure(
        log,
        "close_event_emitted",
        close_events.len() == 1
            && close_events[0]["workspaceKey"] == json!(WORKSPACE_KEY)
            && close_events[0]["sessionId"] == json!(SESSION_ID)
            && close_events[0].get("reason").is_none(),
        format!("close_events={close_events:?}"),
    )?;
    let after_close = tabs_list(port, &route, &context).await?;
    ensure(
        log,
        "tabs_list_empty_after_close",
        after_close.tabs.is_empty() && after_close.active_tab_id.is_none(),
        format!("{after_close:?}"),
    )?;
    let close_again_error = call_tool(
        port,
        &route,
        &context,
        BrowserToolAction::Close {
            tab_id: tab_id.clone(),
        },
    )
    .await
    .err()
    .ok_or_else(|| "closing a closed tab unexpectedly succeeded".to_owned())?;
    ensure(
        log,
        "close_again_not_found",
        close_again_error.code == BrowserToolError::TAB_NOT_FOUND,
        error_detail(&close_again_error),
    )?;
    ensure(
        log,
        "ready_event_still_once_after_close",
        events_for_tab(events, "onBrowserViewReady", &tab_id).len() == 1,
        format!(
            "ready_events={}",
            events_for_tab(events, "onBrowserViewReady", &tab_id).len()
        ),
    )?;

    // 15. Event contract summary for the whole flow.
    let operations = events_for_tab(events, "onBrowserViewOperation", &tab_id);
    ensure(
        log,
        "operation_events_contract",
        operations.len() == 6
            && operations[0]["resetsResizeBaseline"] == json!(true)
            && operations[1..]
                .iter()
                .all(|payload| payload["resetsResizeBaseline"] == json!(false))
            && operations.iter().all(|payload| {
                payload["workspaceKey"] == json!(WORKSPACE_KEY)
                    && payload["sessionId"] == json!(SESSION_ID)
                    && payload["tabId"] == json!(tab_id)
            }),
        format!("operations={operations:?}"),
    )?;
    let visibility = events_for_tab(events, "onBrowserViewVisibility", &tab_id);
    ensure(
        log,
        "visibility_events_contract",
        visibility.len() == 1
            && visibility[0]["visible"] == json!(true)
            && visibility[0]["tabId"] == json!(tab_id)
            && visibility[0]["workspaceKey"] == json!(WORKSPACE_KEY)
            && visibility[0]["sessionId"] == json!(SESSION_ID),
        format!("visibility={visibility:?}"),
    )?;

    Ok(())
}

async fn run_agent_tests_async(
    handle: &AppHandle,
    port: &dyn BrowserToolPort,
    server: &LocalServer,
    artifacts: &Path,
    log: Arc<StepLog>,
    events: &EmittedEvents,
) -> Result<(), String> {
    let (auto_state, auto_join) = spawn_auto_attach(
        handle.clone(),
        Arc::clone(events),
        Arc::clone(&log),
        AGENT_WC,
    );
    let result = run_agent_steps(port, server, artifacts, &log, events).await;
    auto_state.stop.store(true, Ordering::SeqCst);
    let _ = auto_join.join();
    let auto_errors = auto_state.errors.lock().unwrap().clone();
    match result {
        Ok(()) if auto_errors.is_empty() => Ok(()),
        Ok(()) => Err(format!(
            "renderer-simulator auto-attach reported errors: {}",
            auto_errors.join(" | ")
        )),
        Err(error) => {
            if auto_errors.is_empty() {
                Err(error)
            } else {
                Err(format!(
                    "{error}; renderer-simulator auto-attach errors: {}",
                    auto_errors.join(" | ")
                ))
            }
        }
    }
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

fn run_agent_tests(
    handle: &AppHandle,
    server: &LocalServer,
    artifacts: &Path,
    log: Arc<StepLog>,
    events: &EmittedEvents,
) -> Result<(), String> {
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .map_err(|error| format!("failed to build tokio runtime: {error}"))?;
    let port = browser_tool_port(handle);
    runtime.block_on(run_agent_tests_async(
        handle,
        port.as_ref(),
        server,
        artifacts,
        log,
        events,
    ))
}

#[test]
#[ignore = "requires RUN_WEBVIEW2_TESTS=1 on a Windows desktop with WebView2 Runtime"]
fn browser_agent_tools_end_to_end() {
    if std::env::var("RUN_WEBVIEW2_TESTS").as_deref() != Ok("1") {
        eprintln!("[Q5] skipped: set RUN_WEBVIEW2_TESTS=1 to run");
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
        .join("q5")
        .join("artifacts");
    std::fs::create_dir_all(&artifacts).expect("create q5 artifacts dir");

    let stamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_millis())
        .unwrap_or(0);
    let data_root = std::env::temp_dir().join(format!("witcode-browser-agent-tools-it-{stamp}"));
    std::fs::create_dir_all(&data_root).expect("create agent tools data root");

    let log = Arc::new(StepLog::default());
    let events: EmittedEvents = Arc::new(Mutex::new(Vec::new()));
    let outcome_slot: Arc<Mutex<Option<Result<(), String>>>> = Arc::new(Mutex::new(None));
    let finished = Arc::new(AtomicBool::new(false));
    let timed_out = Arc::new(AtomicBool::new(false));
    let spawned = Arc::new(AtomicBool::new(false));
    let server = Arc::new(LocalServer::start().expect("start local HTTP server"));

    let log_for_cb = Arc::clone(&log);
    let events_for_cb = Arc::clone(&events);
    let outcome_for_cb = Arc::clone(&outcome_slot);
    let finished_for_cb = Arc::clone(&finished);
    let timed_out_for_cb = Arc::clone(&timed_out);
    let spawned_for_cb = Arc::clone(&spawned);
    let artifacts_for_cb = artifacts.clone();
    let server_for_cb = Arc::clone(&server);
    let data_root_for_cb = data_root.clone();

    let mut context = tauri::generate_context!();
    // Do not auto-create the production "main" window (devUrl is not running).
    context.config_mut().app.windows.clear();
    let app = tauri::Builder::default()
        .any_thread()
        .build(context)
        .expect("failed to build Tauri test app");

    let browser_config = BrowserConfig {
        data_root: data_root.clone(),
        window_label: Some(TEST_WINDOW_LABEL.to_owned()),
        tab_store: None,
        session_config: SessionConfig::default(),
        tab_limit: 4,
        suspend_ack_timeout_ms: 300,
        restore_attach_timeout_ms: 600,
        human_save_timeout_ms: 5_000,
        permission_store_path: None,
        preview_signing_key_path: None,
        permission_prompt_timeout_ms: platform::browser::PERMISSION_PROMPT_TIMEOUT_MS,
        allow_insecure_certificates: false,
    };
    let events_for_emit = Arc::clone(&events);
    let manager = BrowserManager::with_engine(
        Arc::new(TauriEngine::new(app.handle().clone()).with_data_root(data_root.clone())),
        browser_config,
        TEST_WINDOW_LABEL.to_owned(),
        move |event, payload| {
            events_for_emit
                .lock()
                .unwrap()
                .push((event.to_owned(), payload));
        },
    );
    app.manage(manager);

    let exit_code = app.run_return(move |app_handle, event| {
        if let tauri::RunEvent::Ready = event {
            if spawned_for_cb.swap(true, Ordering::SeqCst) {
                return;
            }
            let handle = app_handle.clone();
            platform::browser::start_event_pump(&handle);

            let log = Arc::clone(&log_for_cb);
            let events = Arc::clone(&events_for_cb);
            let outcome_slot = Arc::clone(&outcome_for_cb);
            let finished = Arc::clone(&finished_for_cb);
            let artifacts = artifacts_for_cb.clone();
            let server = Arc::clone(&server_for_cb);
            let data_root = data_root_for_cb.clone();
            let worker_handle = handle.clone();
            thread::spawn(move || {
                let outcome = std::panic::catch_unwind(AssertUnwindSafe(|| {
                    // The hidden host window must exist before any child webview is added.
                    let window = WindowBuilder::new(&worker_handle, TEST_WINDOW_LABEL)
                        .title("WitCode Agent Browser Tools Test")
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
                    let result = run_agent_tests(
                        &worker_handle,
                        &server,
                        &artifacts,
                        Arc::clone(&log),
                        &events,
                    );
                    let _ = window.close();
                    let _ = data_root;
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
                thread::sleep(Duration::from_secs(300));
                if !watchdog_finished.load(Ordering::SeqCst) {
                    eprintln!("[Q5] watchdog timeout after 300s; forcing app exit");
                    watchdog_log.record(
                        "watchdog_timeout",
                        false,
                        "agent browser tools test exceeded 300s; forced exit",
                    );
                    watchdog_timed_out.store(true, Ordering::SeqCst);
                    watchdog_handle.exit(2);
                }
            });
        }
    });

    let steps = log.snapshot();
    let collected_events = events_json(&events);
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
        "agent_tool_results.json",
        serde_json::to_string_pretty(&summary)
            .unwrap_or_default()
            .as_bytes(),
    );

    let _ = std::fs::remove_dir_all(&data_root);

    assert!(
        !timed_out.load(Ordering::SeqCst),
        "agent browser tools test timed out (see [Q5] watchdog_timeout)"
    );
    match outcome {
        Some(Ok(())) => {}
        Some(Err(error)) => panic!("agent browser tools test failed: {error}"),
        None => panic!("agent browser tools worker never ran"),
    }
    let failed: Vec<String> = steps
        .iter()
        .filter(|step| step["ok"] == json!(false))
        .map(|step| format!("{}: {}", step["name"], step["detail"]))
        .collect();
    assert!(failed.is_empty(), "failed steps:\n{}", failed.join("\n"));
    println!(
        "[Q5] ALL {} STEPS PASSED",
        steps
            .iter()
            .filter(|step| step["ok"] == json!(true))
            .count()
    );
}
