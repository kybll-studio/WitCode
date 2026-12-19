//! G8 Phase B2 end-to-end integration test for the embedded-browser residency/download bridge.
//!
//! Ignored by default. Run on an interactive Windows desktop with WebView2 Runtime:
//!
//! ```text
//! $env:RUN_WEBVIEW2_TESTS='1'
//! cargo test --manifest-path src-tauri/Cargo.toml --test browser_b2 -- --ignored --nocapture
//! ```
//!
//! Drives the real Tauri event loop (hidden window `b2-window`), the production
//! `BrowserManager` + `TauriEngine` (WebView2 child webview), a local HTTP origin, the
//! `witcode_platform_call` / `witcode_platform_subscribe` dispatch path, the 200 ms engine event pump
//! (`platform::browser::start_event_pump`) and an injected `save_dialog` seam (no modal UI).
//! Covers: restoreTabs -> ensureResident -> attach (residencyGeneration) -> onBrowserViewRestore /
//! onBrowserViewReady, agent download AllowToPath + file content, agent dangerous download reject,
//! human download through the injected save dialog (allow + cancel), suspend timeout destroy,
//! restore + re-attach, budget durable close (`onBrowserViewCloseTab`, never suspend), explicit
//! `suspendReady`, restore-attach timeout + retry, `browserViewPromoteDraftTabs`, and platform
//! delivery of `onBrowserViewOperation` / `onBrowserViewVisibility`. Artifacts are written to
//! `tmp/phase1/g8/b2-artifacts/`.

#![cfg(windows)]

use std::collections::{HashMap, VecDeque};
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::panic::AssertUnwindSafe;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde_json::{json, Value};
use tauri::{AppHandle, Listener, Manager, WindowBuilder};
use witcode_browser::persistence::{PersistedTab, SqliteTabStore, TabStore};
use witcode_browser::tabs::{OwnerScope, RestoredTabShell, TabId, TabOrigin};
use witcode_browser_webview2::{SessionConfig, TauriEngine};
use witcode_desktop_lib::platform;
use witcode_desktop_lib::platform::browser::{
    BrowserConfig, BrowserManager, BrowserViewOperationPayload,
};
use witcode_desktop_lib::PLATFORM_EVENT;

const TEST_WINDOW_LABEL: &str = "b2-window";
const WORKSPACE_KEY: &str = "ws-b2";
const SESSION_ID: &str = "s-b2";
const AGENT_TAB: &str = "tab-agent";
const USER_TAB: &str = "tab-user";
const BUDGET_TAB: &str = "tab-budget";
const DRAFT_TAB: &str = "tab-draft";

const AGENT_WC: i64 = 9001;
const USER_WC: i64 = 9002;
const RESTORED_USER_WC: i64 = 9003;
const BUDGET_WC: i64 = 9004;
const RETRIED_BUDGET_WC: i64 = 9005;

const EVIL_BODY: &[u8] = b"MZ-fake-evil-executable-payload-b2";

fn page_html() -> String {
    r#"<!doctype html>
<html>
<head><meta charset="utf-8"><title>B2 Download Page</title></head>
<body>
<h1>B2 Download Page</h1>
<a id="dl" href="/file.txt" download>dl</a>
<a id="evil" href="/evil.exe" download>evil</a>
</body>
</html>
"#
    .to_owned()
}

fn file_body() -> String {
    let mut body = String::new();
    for index in 0..24 {
        body.push_str(&format!(
            "line {index:02}: b2 download payload 0123456789abcdef\n"
        ));
    }
    body
}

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
        let stop = Arc::new(AtomicBool::new(false));
        let requests = Arc::new(Mutex::new(Vec::new()));
        let stop_thread = Arc::clone(&stop);
        let requests_thread = Arc::clone(&requests);
        let handle = thread::spawn(move || {
            while !stop_thread.load(Ordering::Relaxed) {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        let requests_conn = Arc::clone(&requests_thread);
                        thread::spawn(move || {
                            let Some(request) = read_http_request(&mut stream) else {
                                return;
                            };
                            let raw_path = record_request(&requests_conn, &request);
                            let path = raw_path.split('?').next().unwrap_or("/");
                            let (status, content_type, disposition, body): (
                                &str,
                                &str,
                                Option<&str>,
                                Vec<u8>,
                            ) = match path {
                                "/page.html" => (
                                    "200 OK",
                                    "text/html; charset=utf-8",
                                    None,
                                    page_html().into_bytes(),
                                ),
                                "/file.txt" => (
                                    "200 OK",
                                    "text/plain",
                                    Some("attachment; filename=\"file.txt\""),
                                    file_body().into_bytes(),
                                ),
                                "/evil.exe" => (
                                    "200 OK",
                                    "application/octet-stream",
                                    Some("attachment; filename=\"evil.exe\""),
                                    EVIL_BODY.to_vec(),
                                ),
                                "/favicon.ico" => {
                                    ("204 No Content", "text/plain", None, Vec::new())
                                }
                                _ => (
                                    "404 Not Found",
                                    "text/html; charset=utf-8",
                                    None,
                                    b"<html><body>not found</body></html>".to_vec(),
                                ),
                            };
                            let mut response =
                                format!("HTTP/1.1 {status}\r\nContent-Type: {content_type}\r\n");
                            if let Some(disposition) = disposition {
                                response
                                    .push_str(&format!("Content-Disposition: {disposition}\r\n"));
                            }
                            response.push_str(&format!(
                            "Content-Length: {}\r\nCache-Control: no-store\r\nConnection: close\r\n\r\n",
                            body.len()
                        ));
                            let _ = stream.write_all(response.as_bytes());
                            let _ = stream.write_all(&body);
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
            "[B2] {} | {} | {}",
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
type SubscriptionMap = Arc<Mutex<HashMap<String, String>>>;

struct Shared {
    events: EventLog,
    subscriptions: SubscriptionMap,
    dialog_answers: Arc<Mutex<VecDeque<Option<PathBuf>>>>,
    dialog_calls: Arc<Mutex<Vec<String>>>,
}

impl Shared {
    fn clear_events(&self) {
        self.events.lock().unwrap().clear();
    }

    fn payloads(&self, event: &str) -> Vec<Value> {
        let Some(subscription_id) = self.subscriptions.lock().unwrap().get(event).cloned() else {
            return Vec::new();
        };
        self.events
            .lock()
            .unwrap()
            .iter()
            .filter(|entry| entry["subscriptionId"].as_str() == Some(subscription_id.as_str()))
            .map(|entry| entry["payload"].clone())
            .collect()
    }

    fn wait_for(
        &self,
        event: &str,
        timeout: Duration,
        predicate: impl Fn(&Value) -> bool,
    ) -> Option<Value> {
        let deadline = Instant::now() + timeout;
        loop {
            if let Some(payload) = self.payloads(event).into_iter().find(|p| predicate(p)) {
                return Some(payload);
            }
            if Instant::now() >= deadline {
                return None;
            }
            thread::sleep(Duration::from_millis(50));
        }
    }

    fn require(
        &self,
        event: &str,
        timeout: Duration,
        what: &str,
        predicate: impl Fn(&Value) -> bool,
    ) -> Result<Value, String> {
        self.wait_for(event, timeout, predicate)
            .ok_or_else(|| format!("{what}: {event} was not received"))
    }
}

fn save_artifact(dir: &Path, name: &str, bytes: &[u8]) -> PathBuf {
    let path = dir.join(name);
    if let Err(error) = std::fs::write(&path, bytes) {
        eprintln!("[B2] failed to write artifact {}: {error}", path.display());
    }
    path
}

async fn call(handle: &AppHandle, method: &str, payload: Value) -> Result<Value, String> {
    let action = platform::parse_action(method, Some(json!([payload])))?;
    platform::execute_action(handle, action).await
}

async fn probe_capture(handle: &AppHandle, web_contents_id: i64) -> Result<Value, String> {
    call(
        handle,
        "captureBrowserGuestPage",
        json!({ "webContentsId": web_contents_id }),
    )
    .await
}

async fn wait_guest_alive(
    handle: &AppHandle,
    web_contents_id: i64,
    timeout: Duration,
) -> Result<(), String> {
    let deadline = Instant::now() + timeout;
    loop {
        let last = match probe_capture(handle, web_contents_id).await {
            Ok(value) if value["success"] == json!(true) => return Ok(()),
            Ok(value) => format!("capture result: {value}"),
            Err(error) => format!("call error: {error}"),
        };
        if Instant::now() >= deadline {
            return Err(format!(
                "guest {web_contents_id} was not alive within {}s: {last}",
                timeout.as_secs()
            ));
        }
        thread::sleep(Duration::from_millis(200));
    }
}

async fn wait_guest_gone(
    handle: &AppHandle,
    web_contents_id: i64,
    timeout: Duration,
) -> Result<(), String> {
    let deadline = Instant::now() + timeout;
    loop {
        let last = match probe_capture(handle, web_contents_id).await {
            Ok(value)
                if value["success"] == json!(false)
                    && value["error"].as_str() == Some("guest_not_found") =>
            {
                return Ok(());
            }
            Ok(value) => format!("capture result: {value}"),
            Err(error) => format!("call error: {error}"),
        };
        if Instant::now() >= deadline {
            return Err(format!(
                "guest {web_contents_id} was not destroyed within {}s: {last}",
                timeout.as_secs()
            ));
        }
        thread::sleep(Duration::from_millis(200));
    }
}

fn wait_for_file(path: &Path, timeout: Duration) -> Option<Vec<u8>> {
    let deadline = Instant::now() + timeout;
    loop {
        if let Ok(bytes) = std::fs::read(path) {
            if !bytes.is_empty() {
                return Some(bytes);
            }
        }
        if Instant::now() >= deadline {
            return None;
        }
        thread::sleep(Duration::from_millis(100));
    }
}

fn residency_payload(
    tab_id: &str,
    selected: bool,
    visible: bool,
    current_task: bool,
    session_id: &str,
) -> Value {
    json!({
        "tabId": tab_id,
        "workspaceKey": WORKSPACE_KEY,
        "sessionId": session_id,
        "selected": selected,
        "visible": visible,
        "currentTask": current_task,
        "loading": false
    })
}

fn check_transition(
    payload: &Value,
    tab_id: &str,
    browser_id: &str,
    browser_generation: u64,
    generation: u64,
    residency: &str,
) -> Result<(), String> {
    let expected = json!({
        "tabId": tab_id,
        "workspaceKey": WORKSPACE_KEY,
        "sessionId": SESSION_ID,
        "browserId": browser_id,
        "browserGeneration": browser_generation,
        "generation": generation,
        "residency": residency
    });
    if payload != &expected {
        return Err(format!(
            "unexpected residency transition payload: got {payload}, expected {expected}"
        ));
    }
    Ok(())
}

fn urls_match(payload: &Value, url: &str) -> bool {
    payload["urls"]
        .as_array()
        .is_some_and(|urls| urls.len() == 1 && urls[0].as_str() == Some(url))
}

async fn run_b2_async(
    handle: &AppHandle,
    server: &LocalServer,
    data_root: &Path,
    save_root: &Path,
    log: &StepLog,
    shared: &Shared,
) -> Result<(), String> {
    let page_url = server.url("/page.html");
    let file_url = server.url("/file.txt");
    let evil_url = server.url("/evil.exe");
    log.pass(
        "local_http_origin",
        format!(
            "listening on {} (page={page_url}, file={file_url}, evil={evil_url})",
            server.addr
        ),
    );

    // 1. restoreTabs returns the persisted agent shell (suspended, shell only).
    let restored = call(
        handle,
        "browserViewRestoreTabs",
        json!({ "workspaceKey": WORKSPACE_KEY, "sessionId": SESSION_ID }),
    )
    .await
    .map_err(|error| format!("restoreTabs failed: {error}"))?;
    let shells = restored.as_array().cloned().unwrap_or_default();
    if shells.len() != 1
        || shells[0]["tabId"] != json!(AGENT_TAB)
        || shells[0]["origin"] != json!("agent")
        || shells[0]["browserId"] != json!("iab:1")
        || shells[0]["browserGeneration"] != json!(1)
    {
        return Err(format!("unexpected restoreTabs result: {restored}"));
    }
    log.pass(
        "browserViewRestoreTabs",
        format!("restored agent shell as suspended: {restored}"),
    );

    // 2. Agent tab: report awake while suspended -> ensureResident -> attach with generation.
    shared.clear_events();
    call(
        handle,
        "browserViewReportResidency",
        residency_payload(AGENT_TAB, true, true, true, SESSION_ID),
    )
    .await
    .map_err(|error| format!("reportResidency(tab-agent) failed: {error}"))?;
    call(
        handle,
        "browserViewEnsureResident",
        json!({ "tabId": AGENT_TAB, "workspaceKey": WORKSPACE_KEY, "sessionId": SESSION_ID }),
    )
    .await
    .map_err(|error| format!("ensureResident(tab-agent) failed: {error}"))?;
    let restoring = shared.require(
        "onBrowserViewRestore",
        Duration::from_secs(5),
        "agent ensureResident",
        |payload| {
            payload["tabId"] == json!(AGENT_TAB)
                && payload["residency"] == json!("restoring")
                && payload["generation"] == json!(1)
        },
    )?;
    check_transition(&restoring, AGENT_TAB, "iab:1", 1, 1, "restoring")?;

    shared.clear_events();
    let attached = call(
        handle,
        "browserViewAttachGuest",
        json!({
            "key": AGENT_TAB,
            "webContentsId": AGENT_WC,
            "active": true,
            "workspaceKey": WORKSPACE_KEY,
            "sessionId": SESSION_ID,
            "residencyGeneration": 1
        }),
    )
    .await
    .map_err(|error| format!("attachGuest(tab-agent) failed: {error}"))?;
    if attached["ok"] != json!(true) {
        return Err(format!("attachGuest(tab-agent) rejected: {attached}"));
    }
    let live = shared.require(
        "onBrowserViewRestore",
        Duration::from_secs(5),
        "agent attach",
        |payload| {
            payload["tabId"] == json!(AGENT_TAB)
                && payload["residency"] == json!("live-visible")
                && payload["generation"] == json!(1)
        },
    )?;
    check_transition(&live, AGENT_TAB, "iab:1", 1, 1, "live-visible")?;
    let ready = shared.require(
        "onBrowserViewReady",
        Duration::from_secs(5),
        "agent first attach ready",
        |payload| payload["tabId"] == json!(AGENT_TAB),
    )?;
    let expected_ready = json!({
        "workspaceKey": WORKSPACE_KEY,
        "sessionId": SESSION_ID,
        "tabId": AGENT_TAB,
        "browserId": "iab:1",
        "browserGeneration": 1,
        // M-7: the ready event is now the authoritative page-state snapshot for agent tabs.
        "url": page_url,
        "title": "Agent Tab",
        "loading": false
    });
    if ready != expected_ready {
        return Err(format!(
            "unexpected onBrowserViewReady payload: got {ready}, expected {expected_ready}"
        ));
    }
    let page_requests_before = server.requests().len();
    if !wait_for_request_count(
        &server.requests,
        page_requests_before + 1,
        Duration::from_secs(20),
    ) {
        return Err(format!(
            "agent guest never requested its restored page.html: {:?}",
            server.requests()
        ));
    }
    log.pass(
        "ensure_resident+attach+ready",
        format!("restoring={restoring}; attached={attached}; live={live}; ready={ready}"),
    );

    // 3. Agent download: /file.txt is allowed under {data_root}/downloads/tab-agent/.
    let agent_dir = data_root.join("downloads").join(AGENT_TAB);
    let agent_file = agent_dir.join("file.txt");
    shared.clear_events();
    call(
        handle,
        "browserViewLoadUrl",
        json!({ "webContentsId": AGENT_WC, "url": file_url.clone() }),
    )
    .await
    .map_err(|error| format!("loadUrl(agent file.txt) failed: {error}"))?;
    let started = shared.require(
        "onBrowserViewDownloadStarted",
        Duration::from_secs(20),
        "agent downloadStarted",
        |payload| payload["webContentsId"] == json!(AGENT_WC) && urls_match(payload, &file_url),
    )?;
    if started != json!({ "webContentsId": AGENT_WC, "urls": [file_url.clone()] }) {
        return Err(format!(
            "unexpected agent downloadStarted payload: {started}"
        ));
    }
    let agent_bytes = wait_for_file(&agent_file, Duration::from_secs(15)).ok_or_else(|| {
        format!(
            "agent download file did not appear at {}",
            agent_file.display()
        )
    })?;
    let expected_body = file_body().into_bytes();
    if agent_bytes != expected_body {
        return Err(format!(
            "agent download content mismatch ({} bytes vs expected {})",
            agent_bytes.len(),
            expected_body.len()
        ));
    }
    log.pass(
        "agent_download_allow",
        format!(
            "event={started}; file={} ({} bytes, content verified)",
            agent_file.display(),
            agent_bytes.len()
        ),
    );

    // 4. Agent dangerous download (/evil.exe) is rejected: Cancel, no event, no file.
    let agent_evil = agent_dir.join("evil.exe");
    shared.clear_events();
    call(
        handle,
        "browserViewLoadUrl",
        json!({ "webContentsId": AGENT_WC, "url": evil_url.clone() }),
    )
    .await
    .map_err(|error| format!("loadUrl(agent evil.exe) failed: {error}"))?;
    let evil_before = server.requests().len();
    if !wait_for_request_count(&server.requests, evil_before + 1, Duration::from_secs(20)) {
        return Err(format!(
            "agent evil.exe URL was never requested: {:?}",
            server.requests()
        ));
    }
    let evil_deadline = Instant::now() + Duration::from_secs(2);
    loop {
        let evil_events = shared.payloads("onBrowserViewDownloadStarted");
        if !evil_events.is_empty() {
            return Err(format!(
                "agent dangerous download must not emit onBrowserViewDownloadStarted: {evil_events:?}"
            ));
        }
        if Instant::now() >= evil_deadline {
            break;
        }
        thread::sleep(Duration::from_millis(50));
    }
    let evil_events = shared.payloads("onBrowserViewDownloadStarted");
    if !evil_events.is_empty() {
        return Err(format!(
            "agent dangerous download must not emit onBrowserViewDownloadStarted: {evil_events:?}"
        ));
    }
    if agent_evil.exists() {
        return Err(format!(
            "agent dangerous download wrote a file: {}",
            agent_evil.display()
        ));
    }
    log.pass(
        "agent_download_rejected_dangerous",
        "/evil.exe requested -> Cancel; no onBrowserViewDownloadStarted; no file written",
    );

    // 5. Human tab: adopt as live-visible, attach, and download /file.txt via save dialog.
    shared.clear_events();
    call(
        handle,
        "browserViewReportResidency",
        residency_payload(USER_TAB, true, true, true, SESSION_ID),
    )
    .await
    .map_err(|error| format!("reportResidency(tab-user) failed: {error}"))?;
    let attached_user = call(
        handle,
        "browserViewAttachGuest",
        json!({
            "key": USER_TAB,
            "webContentsId": USER_WC,
            "active": true,
            "workspaceKey": WORKSPACE_KEY,
            "sessionId": SESSION_ID
        }),
    )
    .await
    .map_err(|error| format!("attachGuest(tab-user) failed: {error}"))?;
    if attached_user["ok"] != json!(true) {
        return Err(format!("attachGuest(tab-user) rejected: {attached_user}"));
    }
    wait_guest_alive(handle, USER_WC, Duration::from_secs(15)).await?;
    if shared
        .payloads("onBrowserViewReady")
        .iter()
        .any(|payload| payload["tabId"] == json!(USER_TAB))
    {
        return Err("human tab must not emit onBrowserViewReady".to_owned());
    }
    log.pass(
        "user_tab_attach",
        format!("{attached_user}; no onBrowserViewReady for human tab"),
    );

    let human_dir = save_root.join("human");
    std::fs::create_dir_all(&human_dir)
        .map_err(|error| format!("create human save dir failed: {error}"))?;
    let human_file = human_dir.join("dl-file.txt");
    let _ = std::fs::remove_file(&human_file);
    shared
        .dialog_answers
        .lock()
        .unwrap()
        .push_back(Some(human_file.clone()));
    let dialog_before = shared.dialog_calls.lock().unwrap().len();
    shared.clear_events();
    call(
        handle,
        "browserViewLoadUrl",
        json!({ "webContentsId": USER_WC, "url": file_url.clone() }),
    )
    .await
    .map_err(|error| format!("loadUrl(human file.txt) failed: {error}"))?;
    let human_started = shared.require(
        "onBrowserViewDownloadStarted",
        Duration::from_secs(20),
        "human downloadStarted",
        |payload| payload["webContentsId"] == json!(USER_WC) && urls_match(payload, &file_url),
    )?;
    if human_started != json!({ "webContentsId": USER_WC, "urls": [file_url.clone()] }) {
        return Err(format!(
            "unexpected human downloadStarted payload: {human_started}"
        ));
    }
    let human_bytes = wait_for_file(&human_file, Duration::from_secs(15)).ok_or_else(|| {
        format!(
            "human save-dialog download did not appear at {}",
            human_file.display()
        )
    })?;
    if human_bytes != expected_body {
        return Err(format!(
            "human download content mismatch ({} bytes vs expected {})",
            human_bytes.len(),
            expected_body.len()
        ));
    }
    if shared.dialog_calls.lock().unwrap().len() <= dialog_before {
        return Err("injected save dialog was not invoked for the human download".to_owned());
    }
    log.pass(
        "human_download_save_dialog_allow",
        format!(
            "event={human_started}; file={} ({} bytes, content verified); dialog calls={:?}",
            human_file.display(),
            human_bytes.len(),
            shared.dialog_calls.lock().unwrap().clone()
        ),
    );

    // 6. Human dangerous download with a cancel answer: dialog invoked, no file written.
    let human_evil = human_dir.join("evil.exe");
    let _ = std::fs::remove_file(&human_evil);
    shared.dialog_answers.lock().unwrap().push_back(None);
    let dialog_before = shared.dialog_calls.lock().unwrap().len();
    shared.clear_events();
    call(
        handle,
        "browserViewLoadUrl",
        json!({ "webContentsId": USER_WC, "url": evil_url.clone() }),
    )
    .await
    .map_err(|error| format!("loadUrl(human evil.exe) failed: {error}"))?;
    let dialog_deadline = Instant::now() + Duration::from_secs(20);
    while shared.dialog_calls.lock().unwrap().len() <= dialog_before {
        if Instant::now() >= dialog_deadline {
            return Err("human evil.exe save dialog was never invoked".to_owned());
        }
        thread::sleep(Duration::from_millis(100));
    }
    thread::sleep(Duration::from_millis(1000));
    if human_evil.exists() {
        return Err(format!(
            "cancelled human dangerous download wrote a file: {}",
            human_evil.display()
        ));
    }
    let human_evil_event = shared.require(
        "onBrowserViewDownloadStarted",
        Duration::from_secs(2),
        "human dangerous HumanSaveRequired event",
        |payload| payload["webContentsId"] == json!(USER_WC) && urls_match(payload, &evil_url),
    )?;
    log.pass(
        "human_download_dangerous_cancelled",
        format!(
            "event={human_evil_event} (HumanSaveRequired per D6②); dialog answered cancel; no file at {}",
            human_evil.display()
        ),
    );

    // 7. Suspend timeout: background -> request_suspend -> no suspendReady -> timeout destroys guest.
    shared.clear_events();
    call(
        handle,
        "browserViewReportResidency",
        residency_payload(USER_TAB, false, false, false, SESSION_ID),
    )
    .await
    .map_err(|error| format!("reportResidency(tab-user hidden) failed: {error}"))?;
    let background = shared.require(
        "onBrowserViewSuspend",
        Duration::from_secs(5),
        "tab-user live-background",
        |payload| {
            payload["tabId"] == json!(USER_TAB) && payload["residency"] == json!("live-background")
        },
    )?;
    check_transition(
        &background,
        USER_TAB,
        "unclaimed-iab",
        1,
        0,
        "live-background",
    )?;

    shared.clear_events();
    {
        let manager = handle.state::<BrowserManager>();
        manager
            .request_suspend(USER_TAB)
            .map_err(|error| format!("request_suspend(tab-user) failed: {error}"))?;
    }
    let suspended = shared.require(
        "onBrowserViewSuspend",
        Duration::from_secs(5),
        "tab-user suspended",
        |payload| payload["tabId"] == json!(USER_TAB) && payload["residency"] == json!("suspended"),
    )?;
    check_transition(&suspended, USER_TAB, "unclaimed-iab", 1, 1, "suspended")?;
    // No browserViewSuspendReady is sent: the 150 ms suspend-ack timeout must destroy the guest.
    wait_guest_gone(handle, USER_WC, Duration::from_secs(8)).await?;
    log.pass(
        "suspend_timeout_destroys_guest",
        format!("{background} -> {suspended}; guest {USER_WC} destroyed after suspend_ack_timeout without ack"),
    );

    // 8. ensureResident -> restoring gen2; attach with residencyGeneration 2 -> live-visible.
    shared.clear_events();
    call(
        handle,
        "browserViewReportResidency",
        residency_payload(USER_TAB, true, true, true, SESSION_ID),
    )
    .await
    .map_err(|error| format!("reportResidency(tab-user awake) failed: {error}"))?;
    call(
        handle,
        "browserViewEnsureResident",
        json!({ "tabId": USER_TAB, "workspaceKey": WORKSPACE_KEY, "sessionId": SESSION_ID }),
    )
    .await
    .map_err(|error| format!("ensureResident(tab-user) failed: {error}"))?;
    let restoring_user = shared.require(
        "onBrowserViewRestore",
        Duration::from_secs(5),
        "tab-user restoring",
        |payload| {
            payload["tabId"] == json!(USER_TAB)
                && payload["residency"] == json!("restoring")
                && payload["generation"] == json!(2)
        },
    )?;
    check_transition(
        &restoring_user,
        USER_TAB,
        "unclaimed-iab",
        1,
        2,
        "restoring",
    )?;

    shared.clear_events();
    let reattached_user = call(
        handle,
        "browserViewAttachGuest",
        json!({
            "key": USER_TAB,
            "webContentsId": RESTORED_USER_WC,
            "active": true,
            "workspaceKey": WORKSPACE_KEY,
            "sessionId": SESSION_ID,
            "residencyGeneration": 2
        }),
    )
    .await
    .map_err(|error| format!("re-attachGuest(tab-user) failed: {error}"))?;
    if reattached_user["ok"] != json!(true) {
        return Err(format!(
            "re-attachGuest(tab-user) rejected: {reattached_user}"
        ));
    }
    let live_user = shared.require(
        "onBrowserViewRestore",
        Duration::from_secs(5),
        "tab-user live-visible",
        |payload| {
            payload["tabId"] == json!(USER_TAB)
                && payload["residency"] == json!("live-visible")
                && payload["generation"] == json!(2)
        },
    )?;
    check_transition(&live_user, USER_TAB, "unclaimed-iab", 1, 2, "live-visible")?;
    wait_guest_alive(handle, RESTORED_USER_WC, Duration::from_secs(15)).await?;
    log.pass(
        "ensure_resident+reattach",
        format!("restoring={restoring_user}; attached={reattached_user}; live={live_user}"),
    );

    // 9. Budget durable close: background tab-user is closed (not suspended) when tab-budget opens.
    shared.clear_events();
    call(
        handle,
        "browserViewReportResidency",
        residency_payload(USER_TAB, false, false, false, SESSION_ID),
    )
    .await
    .map_err(|error| format!("reportResidency(tab-user background again) failed: {error}"))?;
    let background_again = shared.require(
        "onBrowserViewSuspend",
        Duration::from_secs(5),
        "tab-user live-background gen2",
        |payload| {
            payload["tabId"] == json!(USER_TAB)
                && payload["residency"] == json!("live-background")
                && payload["generation"] == json!(2)
        },
    )?;
    check_transition(
        &background_again,
        USER_TAB,
        "unclaimed-iab",
        1,
        2,
        "live-background",
    )?;

    shared.clear_events();
    call(
        handle,
        "browserViewReportResidency",
        residency_payload(BUDGET_TAB, true, true, true, SESSION_ID),
    )
    .await
    .map_err(|error| format!("reportResidency(tab-budget) failed: {error}"))?;
    let closed = shared.require(
        "onBrowserViewCloseTab",
        Duration::from_secs(5),
        "budget durable close tab-user",
        |payload| payload["tabId"] == json!(USER_TAB),
    )?;
    let expected_close = json!({
        "tabId": USER_TAB,
        "workspaceKey": WORKSPACE_KEY,
        "sessionId": SESSION_ID
    });
    if closed != expected_close {
        return Err(format!(
            "unexpected onBrowserViewCloseTab payload: got {closed}, expected {expected_close}"
        ));
    }
    wait_guest_gone(handle, RESTORED_USER_WC, Duration::from_secs(8)).await?;
    let suspended_after_close: Vec<Value> = shared
        .payloads("onBrowserViewSuspend")
        .into_iter()
        .filter(|payload| {
            payload["tabId"] == json!(USER_TAB) && payload["residency"] == json!("suspended")
        })
        .collect();
    if !suspended_after_close.is_empty() {
        return Err(format!(
            "budget eviction must durable-close (never emit suspended): {suspended_after_close:?}"
        ));
    }
    wait_guest_alive(handle, AGENT_WC, Duration::from_secs(8)).await?;
    log.pass(
        "budget_limit_durable_close",
        format!(
            "closed={closed}; guest {RESTORED_USER_WC} destroyed; tab-agent guest {AGENT_WC} alive; no suspended event"
        ),
    );

    // 10. tab-budget: attach -> background -> request_suspend -> suspendReady -> destroyed.
    let attached_budget = call(
        handle,
        "browserViewAttachGuest",
        json!({
            "key": BUDGET_TAB,
            "webContentsId": BUDGET_WC,
            "active": true,
            "workspaceKey": WORKSPACE_KEY,
            "sessionId": SESSION_ID
        }),
    )
    .await
    .map_err(|error| format!("attachGuest(tab-budget) failed: {error}"))?;
    if attached_budget["ok"] != json!(true) {
        return Err(format!(
            "attachGuest(tab-budget) rejected: {attached_budget}"
        ));
    }
    wait_guest_alive(handle, BUDGET_WC, Duration::from_secs(15)).await?;

    shared.clear_events();
    call(
        handle,
        "browserViewReportResidency",
        residency_payload(BUDGET_TAB, false, false, false, SESSION_ID),
    )
    .await
    .map_err(|error| format!("reportResidency(tab-budget hidden) failed: {error}"))?;
    let budget_background = shared.require(
        "onBrowserViewSuspend",
        Duration::from_secs(5),
        "tab-budget live-background",
        |payload| {
            payload["tabId"] == json!(BUDGET_TAB)
                && payload["residency"] == json!("live-background")
        },
    )?;
    check_transition(
        &budget_background,
        BUDGET_TAB,
        "unclaimed-iab",
        1,
        0,
        "live-background",
    )?;

    shared.clear_events();
    {
        let manager = handle.state::<BrowserManager>();
        manager
            .request_suspend(BUDGET_TAB)
            .map_err(|error| format!("request_suspend(tab-budget) failed: {error}"))?;
    }
    let budget_suspended = shared.require(
        "onBrowserViewSuspend",
        Duration::from_secs(5),
        "tab-budget suspended",
        |payload| {
            payload["tabId"] == json!(BUDGET_TAB) && payload["residency"] == json!("suspended")
        },
    )?;
    check_transition(
        &budget_suspended,
        BUDGET_TAB,
        "unclaimed-iab",
        1,
        1,
        "suspended",
    )?;
    call(
        handle,
        "browserViewSuspendReady",
        json!({ "tabId": BUDGET_TAB, "generation": 1 }),
    )
    .await
    .map_err(|error| format!("suspendReady(tab-budget) failed: {error}"))?;
    wait_guest_gone(handle, BUDGET_WC, Duration::from_secs(8)).await?;
    log.pass(
        "suspend_ready_destroys_guest",
        format!(
            "{budget_background} -> {budget_suspended}; suspendReady gen1 acknowledged; guest {BUDGET_WC} destroyed"
        ),
    );

    // 11. Restore-attach timeout: ensureResident gen2 without attach -> suspended gen2; retry gen3.
    shared.clear_events();
    call(
        handle,
        "browserViewReportResidency",
        residency_payload(BUDGET_TAB, true, true, true, SESSION_ID),
    )
    .await
    .map_err(|error| format!("reportResidency(tab-budget awake) failed: {error}"))?;
    call(
        handle,
        "browserViewEnsureResident",
        json!({ "tabId": BUDGET_TAB, "workspaceKey": WORKSPACE_KEY, "sessionId": SESSION_ID }),
    )
    .await
    .map_err(|error| format!("ensureResident(tab-budget gen2) failed: {error}"))?;
    let budget_restoring = shared.require(
        "onBrowserViewRestore",
        Duration::from_secs(5),
        "tab-budget restoring gen2",
        |payload| {
            payload["tabId"] == json!(BUDGET_TAB)
                && payload["residency"] == json!("restoring")
                && payload["generation"] == json!(2)
        },
    )?;
    check_transition(
        &budget_restoring,
        BUDGET_TAB,
        "unclaimed-iab",
        1,
        2,
        "restoring",
    )?;
    let budget_timed_out = shared.require(
        "onBrowserViewRestore",
        Duration::from_secs(10),
        "tab-budget restore timeout",
        |payload| {
            payload["tabId"] == json!(BUDGET_TAB)
                && payload["residency"] == json!("suspended")
                && payload["generation"] == json!(2)
        },
    )?;
    check_transition(
        &budget_timed_out,
        BUDGET_TAB,
        "unclaimed-iab",
        1,
        2,
        "suspended",
    )?;
    log.pass(
        "restore_attach_timeout",
        format!("restoring={budget_restoring}; no attach -> {budget_timed_out}"),
    );

    shared.clear_events();
    call(
        handle,
        "browserViewEnsureResident",
        json!({ "tabId": BUDGET_TAB, "workspaceKey": WORKSPACE_KEY, "sessionId": SESSION_ID }),
    )
    .await
    .map_err(|error| format!("ensureResident(tab-budget gen3) failed: {error}"))?;
    let budget_restoring3 = shared.require(
        "onBrowserViewRestore",
        Duration::from_secs(5),
        "tab-budget restoring gen3",
        |payload| {
            payload["tabId"] == json!(BUDGET_TAB)
                && payload["residency"] == json!("restoring")
                && payload["generation"] == json!(3)
        },
    )?;
    check_transition(
        &budget_restoring3,
        BUDGET_TAB,
        "unclaimed-iab",
        1,
        3,
        "restoring",
    )?;
    let retried_attach = call(
        handle,
        "browserViewAttachGuest",
        json!({
            "key": BUDGET_TAB,
            "webContentsId": RETRIED_BUDGET_WC,
            "active": true,
            "workspaceKey": WORKSPACE_KEY,
            "sessionId": SESSION_ID,
            "residencyGeneration": 3
        }),
    )
    .await
    .map_err(|error| format!("retry attachGuest(tab-budget) failed: {error}"))?;
    if retried_attach["ok"] != json!(true) {
        return Err(format!(
            "retry attachGuest(tab-budget) rejected: {retried_attach}"
        ));
    }
    let budget_live3 = shared.require(
        "onBrowserViewRestore",
        Duration::from_secs(5),
        "tab-budget live-visible gen3",
        |payload| {
            payload["tabId"] == json!(BUDGET_TAB)
                && payload["residency"] == json!("live-visible")
                && payload["generation"] == json!(3)
        },
    )?;
    check_transition(
        &budget_live3,
        BUDGET_TAB,
        "unclaimed-iab",
        1,
        3,
        "live-visible",
    )?;
    wait_guest_alive(handle, RETRIED_BUDGET_WC, Duration::from_secs(15)).await?;
    log.pass(
        "restore_retry_after_timeout",
        format!("restoring={budget_restoring3}; attached={retried_attach}; live={budget_live3}"),
    );

    // 12. promoteDraftTabs: unscoped draft -> session; same session no-op; other session rejected.
    shared.clear_events();
    call(
        handle,
        "browserViewReportResidency",
        residency_payload(DRAFT_TAB, true, true, true, "unscoped"),
    )
    .await
    .map_err(|error| format!("reportResidency(tab-draft) failed: {error}"))?;
    let promoted = call(
        handle,
        "browserViewPromoteDraftTabs",
        json!({
            "tabIds": [DRAFT_TAB],
            "workspaceKey": WORKSPACE_KEY,
            "sessionId": SESSION_ID
        }),
    )
    .await
    .map_err(|error| format!("promoteDraftTabs failed: {error}"))?;
    if promoted != json!([DRAFT_TAB]) {
        return Err(format!(
            "unexpected promoteDraftTabs result: {promoted}, expected [\"{DRAFT_TAB}\"]"
        ));
    }
    let promote_again = call(
        handle,
        "browserViewPromoteDraftTabs",
        json!({
            "tabIds": [DRAFT_TAB],
            "workspaceKey": WORKSPACE_KEY,
            "sessionId": SESSION_ID
        }),
    )
    .await
    .map_err(|error| format!("second promoteDraftTabs failed: {error}"))?;
    if promote_again != json!([]) {
        return Err(format!(
            "same-session promoteDraftTabs should be a no-op, got {promote_again}"
        ));
    }
    let promote_other = call(
        handle,
        "browserViewPromoteDraftTabs",
        json!({
            "tabIds": [DRAFT_TAB],
            "workspaceKey": WORKSPACE_KEY,
            "sessionId": "s-other"
        }),
    )
    .await
    .err()
    .unwrap_or_default();
    if !promote_other.contains("session mismatch") {
        return Err(format!(
            "promoting a non-draft tab to another session must fail with session mismatch, got {promote_other:?}"
        ));
    }
    log.pass(
        "browserViewPromoteDraftTabs",
        format!(
            "promoted={promoted}; same-session={promote_again}; other-session error={promote_other}"
        ),
    );

    // 13. Platform delivery of onBrowserViewOperation / onBrowserViewVisibility (API-level, Q5).
    shared.clear_events();
    {
        let manager = handle.state::<BrowserManager>();
        manager.emit_browser_operation(BrowserViewOperationPayload {
            workspace_key: WORKSPACE_KEY.to_owned(),
            remote_session_id: None,
            session_id: SESSION_ID.to_owned(),
            tab_id: BUDGET_TAB.to_owned(),
            browser_id: "unclaimed-iab".to_owned(),
            browser_generation: 1,
            resets_resize_baseline: true,
        });
        let owner = OwnerScope::new(TEST_WINDOW_LABEL, WORKSPACE_KEY, None, SESSION_ID)
            .map_err(|error| format!("owner scope failed: {error}"))?;
        manager
            .emit_browser_visibility(false, &owner, Some(BUDGET_TAB))
            .map_err(|error| format!("emit_browser_visibility failed: {error}"))?;
    }
    let operation_event = shared.require(
        "onBrowserViewOperation",
        Duration::from_secs(5),
        "operation event delivery",
        |payload| payload["tabId"] == json!(BUDGET_TAB),
    )?;
    let expected_operation = json!({
        "workspaceKey": WORKSPACE_KEY,
        "sessionId": SESSION_ID,
        "tabId": BUDGET_TAB,
        "browserId": "unclaimed-iab",
        "browserGeneration": 1,
        "resetsResizeBaseline": true
    });
    if operation_event != expected_operation {
        return Err(format!(
            "unexpected onBrowserViewOperation payload: got {operation_event}, expected {expected_operation}"
        ));
    }
    let visibility_event = shared.require(
        "onBrowserViewVisibility",
        Duration::from_secs(5),
        "visibility event delivery",
        |payload| payload["tabId"] == json!(BUDGET_TAB),
    )?;
    let expected_visibility = json!({
        "visible": false,
        "workspaceKey": WORKSPACE_KEY,
        "sessionId": SESSION_ID,
        "tabId": BUDGET_TAB,
        "browserId": "unclaimed-iab",
        "browserGeneration": 1
    });
    if visibility_event != expected_visibility {
        return Err(format!(
            "unexpected onBrowserViewVisibility payload: got {visibility_event}, expected {expected_visibility}"
        ));
    }
    log.pass(
        "operation_visibility_event_delivery",
        format!("operation={operation_event}; visibility={visibility_event}"),
    );

    // Best-effort cleanup so WebView2 guests are torn down before the hidden window closes.
    for tab_id in [AGENT_TAB, BUDGET_TAB, DRAFT_TAB] {
        let _ = call(
            handle,
            "browserViewCloseTab",
            json!({ "tabId": tab_id, "workspaceKey": WORKSPACE_KEY, "sessionId": SESSION_ID }),
        )
        .await;
    }
    thread::sleep(Duration::from_millis(300));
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

fn run_b2(
    handle: &AppHandle,
    server: &LocalServer,
    data_root: &Path,
    save_root: &Path,
    log: &StepLog,
    shared: &Shared,
) -> Result<(), String> {
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .map_err(|error| format!("failed to build tokio runtime: {error}"))?;
    runtime.block_on(run_b2_async(
        handle, server, data_root, save_root, log, shared,
    ))
}

#[test]
#[ignore = "requires RUN_WEBVIEW2_TESTS=1 on a Windows desktop with WebView2 Runtime"]
fn browser_b2_end_to_end() {
    if std::env::var("RUN_WEBVIEW2_TESTS").as_deref() != Ok("1") {
        eprintln!("[B2] skipped: set RUN_WEBVIEW2_TESTS=1 to run");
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
        .join("b2-artifacts");
    std::fs::create_dir_all(&artifacts).expect("create b2 artifacts dir");

    let stamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_millis())
        .unwrap_or(0);
    let data_root = std::env::temp_dir().join(format!("witcode-browser-b2-it-{stamp}"));
    std::fs::create_dir_all(&data_root).expect("create b2 data root");
    let save_root = std::env::temp_dir().join(format!("witcode-browser-b2-save-{stamp}"));
    std::fs::create_dir_all(&save_root).expect("create b2 save root");

    let server = Arc::new(LocalServer::start().expect("start local HTTP server"));
    let page_url = server.url("/page.html");

    let tab_store_path = data_root.join("tabs.sqlite3");
    {
        let store = SqliteTabStore::open(&tab_store_path).expect("open sqlite tab store");
        store
            .save(&PersistedTab::new(
                TEST_WINDOW_LABEL,
                RestoredTabShell {
                    tab_id: TabId::new(AGENT_TAB).unwrap(),
                    workspace_key: WORKSPACE_KEY.to_owned(),
                    remote_session_id: None,
                    session_id: SESSION_ID.to_owned(),
                    browser_id: "iab:1".to_owned(),
                    browser_generation: 1,
                    origin: TabOrigin::Agent,
                    restore_url: Some(page_url.clone()),
                    title: Some("Agent Tab".to_owned()),
                    favicon_url: None,
                    opened_at: 100,
                    last_selected_at: Some(200),
                },
            ))
            .expect("seed persisted tab-agent shell");
    }
    let tab_store = SqliteTabStore::open(&tab_store_path).expect("reopen sqlite tab store");

    let log = Arc::new(StepLog::default());
    let shared = Arc::new(Shared {
        events: Arc::new(Mutex::new(Vec::new())),
        subscriptions: Arc::new(Mutex::new(HashMap::new())),
        dialog_answers: Arc::new(Mutex::new(VecDeque::new())),
        dialog_calls: Arc::new(Mutex::new(Vec::new())),
    });
    let outcome_slot: Arc<Mutex<Option<Result<(), String>>>> = Arc::new(Mutex::new(None));
    let finished = Arc::new(AtomicBool::new(false));
    let timed_out = Arc::new(AtomicBool::new(false));
    let spawned = Arc::new(AtomicBool::new(false));

    let log_for_cb = Arc::clone(&log);
    let shared_for_cb = Arc::clone(&shared);
    let outcome_for_cb = Arc::clone(&outcome_slot);
    let finished_for_cb = Arc::clone(&finished);
    let timed_out_for_cb = Arc::clone(&timed_out);
    let spawned_for_cb = Arc::clone(&spawned);
    let server_for_cb = Arc::clone(&server);
    let data_root_for_cb = data_root.clone();
    let save_root_for_cb = save_root.clone();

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
        tab_limit: 2,
        suspend_ack_timeout_ms: 150,
        restore_attach_timeout_ms: 300,
        human_save_timeout_ms: 5_000,
        permission_store_path: None,
        preview_signing_key_path: None,
        permission_prompt_timeout_ms: platform::browser::PERMISSION_PROMPT_TIMEOUT_MS,
        allow_insecure_certificates: false,
    };
    let emit_app = app.handle().clone();
    let shared_for_dialog = Arc::clone(&shared);
    let manager = BrowserManager::with_engine(
        Arc::new(TauriEngine::new(app.handle().clone()).with_data_root(data_root.clone())),
        browser_config,
        TEST_WINDOW_LABEL.to_owned(),
        move |event, payload| {
            let platform_manager = emit_app.state::<platform::PlatformManager>();
            platform::emit_platform_event(&emit_app, &platform_manager, event, payload);
        },
    )
    .with_save_dialog(move |name, respond| {
        shared_for_dialog.dialog_calls.lock().unwrap().push(name);
        let answer = shared_for_dialog
            .dialog_answers
            .lock()
            .unwrap()
            .pop_front()
            .flatten();
        respond(answer);
    });
    app.manage(manager);

    let exit_code = app.run_return(move |app_handle, event| {
        if let tauri::RunEvent::Ready = event {
            if spawned_for_cb.swap(true, Ordering::SeqCst) {
                return;
            }
            let handle = app_handle.clone();

            // Platform event listener (collects { subscriptionId, payload } envelopes).
            let events_listener = Arc::clone(&shared_for_cb.events);
            handle.listen(PLATFORM_EVENT, move |event| {
                let parsed: Value =
                    serde_json::from_str(event.payload()).unwrap_or(Value::Null);
                events_listener.lock().unwrap().push(parsed);
            });
            // Register the B2 browser event subscriptions before any command runs.
            let mut subscribed = HashMap::new();
            for name in [
                "onBrowserViewCloseTab",
                "onBrowserViewSuspend",
                "onBrowserViewRestore",
                "onBrowserViewReady",
                "onBrowserViewOperation",
                "onBrowserViewVisibility",
                "onBrowserViewDownloadStarted",
            ] {
                match platform::subscribe_platform_event(&handle, name, None) {
                    Ok(subscription_id) => {
                        subscribed.insert(name.to_owned(), subscription_id);
                    }
                    Err(error) => panic!("subscribe {name} failed: {error}"),
                }
            }
            log_for_cb.pass(
                "platform_event_subscriptions",
                format!("{} B2 browser subscriptions registered", subscribed.len()),
            );
            *shared_for_cb.subscriptions.lock().unwrap() = subscribed;
            // 200 ms engine event pump (downloads, progress, residency timers, destroys).
            platform::browser::start_event_pump(&handle);

            let log = Arc::clone(&log_for_cb);
            let shared = Arc::clone(&shared_for_cb);
            let outcome_slot = Arc::clone(&outcome_for_cb);
            let finished = Arc::clone(&finished_for_cb);
            let server = Arc::clone(&server_for_cb);
            let data_root = data_root_for_cb.clone();
            let save_root = save_root_for_cb.clone();
            let worker_handle = handle.clone();
            thread::spawn(move || {
                let outcome = std::panic::catch_unwind(AssertUnwindSafe(|| {
                    // The hidden host window must exist before any child webview is added.
                    let window = WindowBuilder::new(&worker_handle, TEST_WINDOW_LABEL)
                        .title("WitCode B2 Browser Test")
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
                    let result = run_b2(
                        &worker_handle,
                        &server,
                        &data_root,
                        &save_root,
                        &log,
                        &shared,
                    );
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
                thread::sleep(Duration::from_secs(300));
                if !watchdog_finished.load(Ordering::SeqCst) {
                    eprintln!("[B2] watchdog timeout after 300s; forcing app exit");
                    watchdog_log.record(
                        "watchdog_timeout",
                        false,
                        "b2 test exceeded 300s; forced exit",
                    );
                    watchdog_timed_out.store(true, Ordering::SeqCst);
                    watchdog_handle.exit(2);
                }
            });
        }
    });

    let steps = log.snapshot();
    let collected_events = shared.events.lock().unwrap().clone();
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
        "b2_results.json",
        serde_json::to_string_pretty(&summary)
            .unwrap_or_default()
            .as_bytes(),
    );

    let _ = std::fs::remove_dir_all(&data_root);
    let _ = std::fs::remove_dir_all(&save_root);

    assert!(
        !timed_out.load(Ordering::SeqCst),
        "b2 test timed out (see [B2] watchdog_timeout)"
    );
    match outcome {
        Some(Ok(())) => {}
        Some(Err(error)) => panic!("b2 test failed: {error}"),
        None => panic!("b2 worker never ran"),
    }
    let failed: Vec<String> = steps
        .iter()
        .filter(|step| step["ok"] == json!(false))
        .map(|step| format!("{}: {}", step["name"], step["detail"]))
        .collect();
    assert!(failed.is_empty(), "failed steps:\n{}", failed.join("\n"));
    println!(
        "[B2] ALL {} STEPS PASSED",
        steps
            .iter()
            .filter(|step| step["ok"] == json!(true))
            .count()
    );
}
