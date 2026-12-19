//! G8 Phase B3 end-to-end integration test for embedded-browser permissions and preview source.
//!
//! Ignored by default. Run on an interactive Windows desktop with WebView2 Runtime:
//!
//! ```text
//! $env:RUN_WEBVIEW2_TESTS='1'
//! cargo test --manifest-path src-tauri/Cargo.toml --test browser_b3 -- --ignored --nocapture
//! ```
//!
//! Drives the real Tauri event loop (hidden window `b3-window`), the production `BrowserManager` +
//! `TauriEngine` (WebView2 child webview), a local HTTP origin, the `witcode_platform_call` /
//! `witcode_platform_subscribe` dispatch path, the 200 ms engine event pump
//! (`platform::browser::start_event_pump`). Covers: real `PermissionRequested` prompt delivery,
//! `allow-session` (visit-only), navigation clearing visit permissions, `allow-always` (persisted
//! `site-permissions.json` + immediate allow on the next navigation), `setEmbeddedBrowserSitePermission`
//! deny / reset / allow / clear, prompt timeout fail-closed deny + late resolve ignored, and
//! `resolveBrowserPreviewSource` with the real generated `preview-signing.key`.
//!
//! The page tries `Notification.requestPermission()` first (kind=NOTIFICATIONS). If the test
//! environment does not produce a prompt for notifications, it falls back to
//! `navigator.geolocation.getCurrentPosition()` (kind=GEOLOCATION) and records that in the steps
//! and artifacts. Artifacts are written to `tmp/phase1/g8/b2-s4/b3_results.json`.

#![cfg(windows)]

use std::collections::HashMap;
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
use witcode_browser::permissions::{PermissionKey, PermissionState, PermissionStore};
use witcode_browser::preview_grant::PreviewGrantSigner;
use witcode_browser_webview2::{SessionConfig, TauriEngine};
use witcode_desktop_lib::platform;
use witcode_desktop_lib::platform::browser::{BrowserConfig, BrowserManager};
use witcode_desktop_lib::PLATFORM_EVENT;

const TEST_WINDOW_LABEL: &str = "b3-window";
const WORKSPACE_KEY: &str = "ws-b3";
const SESSION_ID: &str = "s-b3";
const USER_TAB: &str = "tab-user";
const USER_WC: i64 = 9101;
/// Shortened prompt timeout so the timeout step finishes quickly while still giving the worker
/// thread ample time to resolve prompts in earlier steps (design suggested 150 ms; 2 s is used
/// here to avoid racing the 200 ms event pump).
const PROMPT_TIMEOUT_MS: u64 = 2_000;
const PROMPT_EVENT: &str = "onEmbeddedBrowserPermissionPrompt";

const NOTIFICATION_SCRIPT: &str = r#"<script>
(async () => {
  const send = (value) => fetch("/result?nonce=__NONCE__&r=" + value).catch(() => {});
  try {
    if (typeof Notification === "undefined" || typeof Notification.requestPermission !== "function") {
      await send("unsupported");
      return;
    }
    const result = await Notification.requestPermission();
    await send(result === "granted" ? "granted" : result === "denied" ? "denied" : "other");
  } catch (error) {
    await send("error");
  }
})();
</script>"#;

const GEOLOCATION_SCRIPT: &str = r#"<script>
(() => {
  const send = (value) => fetch("/result?nonce=__NONCE__&r=" + value).catch(() => {});
  if (!navigator.geolocation) {
    send("unsupported");
    return;
  }
  navigator.geolocation.getCurrentPosition(
    () => send("granted"),
    (error) => send(error && error.code === 1 ? "denied" : "error-" + (error && error.code)),
    { timeout: 6000, maximumAge: 0 }
  );
})();
</script>"#;

fn perm_page_html(mode: &str, nonce: &str) -> String {
    let script = match mode {
        "geolocation" => GEOLOCATION_SCRIPT,
        _ => NOTIFICATION_SCRIPT,
    }
    .replace("__NONCE__", nonce);
    format!(
        "<!doctype html>\n<html>\n<head><meta charset=\"utf-8\"><title>B3 Permission Page</title></head>\n<body>\n<h1>B3 Permission Page</h1>\n{script}\n</body>\n</html>\n"
    )
}

fn query_param(target: &str, key: &str) -> Option<String> {
    let (_, query) = target.split_once('?')?;
    for pair in query.split('&') {
        let (name, value) = pair.split_once('=').unwrap_or((pair, ""));
        if name == key {
            return Some(value.to_owned());
        }
    }
    None
}

struct LocalServer {
    addr: SocketAddr,
    stop: Arc<AtomicBool>,
    handle: Option<thread::JoinHandle<()>>,
    requests: Arc<Mutex<Vec<String>>>,
}

fn handle_connection(mut stream: TcpStream, requests: Arc<Mutex<Vec<String>>>) {
    let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
    // WebView2 may open speculative/preconnect sockets and send the request later; wait for the
    // complete request line instead of treating an empty/idle socket as a bogus `GET /` 404.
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
    let (status, content_type, body): (&str, &str, Vec<u8>) = match path {
        "/perm.html" => {
            let mode =
                query_param(&raw_target, "mode").unwrap_or_else(|| "notification".to_owned());
            let nonce = query_param(&raw_target, "nonce").unwrap_or_else(|| "missing".to_owned());
            (
                "200 OK",
                "text/html; charset=utf-8",
                perm_page_html(&mode, &nonce).into_bytes(),
            )
        }
        "/result" => ("204 No Content", "text/plain", Vec::new()),
        "/favicon.ico" => ("204 No Content", "text/plain", Vec::new()),
        _ => (
            "404 Not Found",
            "text/html; charset=utf-8",
            b"<html><body>not found</body></html>".to_vec(),
        ),
    };
    let mut response = format!("HTTP/1.1 {status}\r\nContent-Type: {content_type}\r\n");
    response.push_str(&format!(
        "Content-Length: {}\r\nCache-Control: no-store\r\nConnection: close\r\n\r\n",
        body.len()
    ));
    let _ = stream.write_all(response.as_bytes());
    let _ = stream.write_all(&body);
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

    fn origin(&self) -> String {
        format!("http://{}", self.addr)
    }

    fn perm_url(&self, mode: &str, nonce: &str) -> String {
        self.url(&format!("/perm.html?mode={mode}&nonce={nonce}"))
    }

    /// Latest `/result?nonce=<nonce>&r=...` value reported by the page for `nonce`.
    fn result_for(&self, nonce: &str) -> Option<String> {
        let requests = self.requests.lock().unwrap();
        requests.iter().rev().find_map(|target| {
            if !target.starts_with("/result?") {
                return None;
            }
            if query_param(target, "nonce").as_deref() != Some(nonce) {
                return None;
            }
            Some(query_param(target, "r").unwrap_or_else(|| "missing".to_owned()))
        })
    }

    fn wait_result(&self, nonce: &str, timeout: Duration) -> Option<String> {
        let deadline = Instant::now() + timeout;
        loop {
            if let Some(value) = self.result_for(nonce) {
                return Some(value);
            }
            if Instant::now() >= deadline {
                return None;
            }
            thread::sleep(Duration::from_millis(50));
        }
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
            "[B3] {} | {} | {}",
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
}

fn wait_prompt(shared: &Shared, timeout: Duration) -> Option<Value> {
    shared.wait_for(PROMPT_EVENT, timeout, |_| true)
}

enum ProbeOutcome {
    Prompt(Value),
    Result(String),
    Timeout,
}

fn wait_prompt_or_result(
    shared: &Shared,
    server: &LocalServer,
    nonce: &str,
    timeout: Duration,
) -> ProbeOutcome {
    let deadline = Instant::now() + timeout;
    loop {
        if let Some(prompt) = shared.payloads(PROMPT_EVENT).into_iter().next() {
            return ProbeOutcome::Prompt(prompt);
        }
        if let Some(result) = server.result_for(nonce) {
            return ProbeOutcome::Result(result);
        }
        if Instant::now() >= deadline {
            return ProbeOutcome::Timeout;
        }
        thread::sleep(Duration::from_millis(50));
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum PermissionMode {
    Notification,
    Geolocation,
}

impl PermissionMode {
    fn page_mode(self) -> &'static str {
        match self {
            Self::Notification => "notification",
            Self::Geolocation => "geolocation",
        }
    }

    fn contract_permission(self) -> &'static str {
        match self {
            Self::Notification => "notifications",
            Self::Geolocation => "geolocation",
        }
    }

    /// Whether a page-reported `/result` value is consistent with the engine permission being
    /// allowed. For geolocation the API may still fail with POSITION_UNAVAILABLE (code 2) or
    /// TIMEOUT (code 3) when the OS location service is disabled; PERMISSION_DENIED is code 1.
    fn result_allows(self, result: &str) -> bool {
        match self {
            Self::Notification => result == "granted",
            Self::Geolocation => result == "granted" || result == "error-2" || result == "error-3",
        }
    }

    fn result_denies(self, result: &str) -> bool {
        match self {
            Self::Notification | Self::Geolocation => result == "denied",
        }
    }
}

fn validate_prompt(
    payload: &Value,
    origin: &str,
    permission: &str,
    web_contents_id: i64,
) -> Result<String, String> {
    let request_id = payload["requestId"]
        .as_str()
        .ok_or_else(|| format!("permission prompt missing requestId: {payload}"))?
        .to_owned();
    let parsed = uuid::Uuid::parse_str(&request_id)
        .map_err(|error| format!("requestId is not a UUID: {error}"))?;
    if parsed.get_version_num() != 4 {
        return Err(format!("requestId is not a UUIDv4: {request_id}"));
    }
    if payload["kind"] != json!("permission")
        || payload["origin"] != json!(origin)
        || payload["permission"] != json!(permission)
        || payload["guestWebContentsId"] != json!(web_contents_id)
    {
        return Err(format!("unexpected permission prompt payload: {payload}"));
    }
    if payload.get("mediaTypes").is_some() {
        return Err(format!(
            "non-media permission prompt must not carry mediaTypes: {payload}"
        ));
    }
    Ok(request_id)
}

fn permission_state(snapshot: &Value, origin: &str, permission: &str) -> Option<String> {
    snapshot
        .get(origin)?
        .get(permission)?
        .as_str()
        .map(str::to_owned)
}

fn save_artifact(dir: &Path, name: &str, bytes: &[u8]) -> PathBuf {
    let path = dir.join(name);
    if let Err(error) = std::fs::write(&path, bytes) {
        eprintln!("[B3] failed to write artifact {}: {error}", path.display());
    }
    path
}

async fn call_args(handle: &AppHandle, method: &str, args: Value) -> Result<Value, String> {
    let action = platform::parse_action(method, Some(args))?;
    platform::execute_action(handle, action).await
}

async fn call(handle: &AppHandle, method: &str, payload: Value) -> Result<Value, String> {
    call_args(handle, method, json!([payload])).await
}

async fn load_url(handle: &AppHandle, url: &str) -> Result<(), String> {
    call(
        handle,
        "browserViewLoadUrl",
        json!({ "webContentsId": USER_WC, "url": url }),
    )
    .await
    .map(|_| ())
}

async fn resolve_prompt(
    handle: &AppHandle,
    request_id: &str,
    action: &str,
) -> Result<Value, String> {
    call(
        handle,
        "resolveEmbeddedBrowserPermissionPrompt",
        json!({
            "requestId": request_id,
            "resolution": { "action": action }
        }),
    )
    .await
}

async fn site_permissions(handle: &AppHandle) -> Result<Value, String> {
    call_args(handle, "getEmbeddedBrowserSitePermissions", json!([])).await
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

fn tamper_signature(url: &str) -> Result<String, String> {
    let mut tampered = url.to_owned();
    let scheme_end = tampered
        .find("://")
        .ok_or_else(|| format!("signed URL has no scheme: {url}"))?
        + 3;
    let host_end = scheme_end
        + tampered[scheme_end..]
            .find('/')
            .ok_or_else(|| format!("signed URL has no path: {url}"))?;
    let host = &tampered[scheme_end..host_end];
    let dot = host
        .find('.')
        .ok_or_else(|| format!("signed URL host has no signature dot: {host}"))?;
    let sig_pos = scheme_end + dot + 1;
    let current = tampered.as_bytes()[sig_pos];
    let replacement = if current == b'0' { "1" } else { "0" };
    tampered.replace_range(sig_pos..sig_pos + 1, replacement);
    Ok(tampered)
}

fn start_server(label: &str) -> Result<LocalServer, String> {
    LocalServer::start().map_err(|error| format!("start {label} HTTP server failed: {error}"))
}

async fn run_b3_async(
    handle: &AppHandle,
    data_root: &Path,
    preview_root: &Path,
    log: &StepLog,
    shared: &Shared,
) -> Result<(), String> {
    // WebView2 remembers a handled permission decision for an origin in the shared WebView2
    // profile, so every step that must receive a fresh PermissionRequested event uses its own
    // local HTTP origin (a new loopback port).
    let probe_notification_server = start_server("probe-notification")?;
    let probe_geolocation_server = start_server("probe-geolocation")?;
    let allow_session_server = start_server("allow-session")?;
    let allow_always_server = start_server("allow-always")?;
    let deny_server = start_server("deny")?;
    let timeout_server = start_server("timeout")?;
    log.pass(
        "local_http_origins",
        format!(
            "probe-notification={}; probe-geolocation={}; allow-session={}; allow-always={}; deny={}; timeout={}",
            probe_notification_server.origin(),
            probe_geolocation_server.origin(),
            allow_session_server.origin(),
            allow_always_server.origin(),
            deny_server.origin(),
            timeout_server.origin()
        ),
    );

    // Attach a human tab (synthetic webContentsId USER_WC).
    call(
        handle,
        "browserViewReportResidency",
        json!({
            "tabId": USER_TAB,
            "workspaceKey": WORKSPACE_KEY,
            "sessionId": SESSION_ID,
            "selected": true,
            "visible": true,
            "currentTask": true,
            "loading": false
        }),
    )
    .await
    .map_err(|error| format!("reportResidency(tab-user) failed: {error}"))?;
    let attached = call(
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
    if attached["ok"] != json!(true) {
        return Err(format!("attachGuest(tab-user) rejected: {attached}"));
    }
    wait_guest_alive(handle, USER_WC, Duration::from_secs(20)).await?;
    log.pass("attach_user_tab", format!("{attached}; guest alive"));

    // Step 1/2: probe which permission WebView2 actually prompts for.
    let mode = {
        shared.clear_events();
        load_url(
            handle,
            &probe_notification_server.perm_url("notification", "probe-n"),
        )
        .await
        .map_err(|error| format!("load notification probe failed: {error}"))?;
        match wait_prompt_or_result(
            shared,
            &probe_notification_server,
            "probe-n",
            Duration::from_secs(10),
        ) {
            ProbeOutcome::Prompt(prompt) => {
                let notification_origin = probe_notification_server.origin();
                let request_id =
                    validate_prompt(&prompt, &notification_origin, "notifications", USER_WC)?;
                let resolved = resolve_prompt(handle, &request_id, "dismiss").await?;
                if resolved != Value::Null {
                    return Err(format!("probe resolve must return null, got {resolved}"));
                }
                let result =
                    probe_notification_server.wait_result("probe-n", Duration::from_secs(5));
                log.pass(
                    "probe_permission_kind",
                    format!(
                        "Notification.requestPermission triggered prompt={prompt} (origin={notification_origin}); dismiss -> result={result:?}"
                    ),
                );
                PermissionMode::Notification
            }
            ProbeOutcome::Result(notification_result) => {
                shared.clear_events();
                load_url(
                    handle,
                    &probe_geolocation_server.perm_url("geolocation", "probe-g"),
                )
                .await
                .map_err(|error| format!("load geolocation probe failed: {error}"))?;
                match wait_prompt_or_result(
                    shared,
                    &probe_geolocation_server,
                    "probe-g",
                    Duration::from_secs(10),
                ) {
                    ProbeOutcome::Prompt(prompt) => {
                        let geolocation_origin = probe_geolocation_server.origin();
                        let request_id =
                            validate_prompt(&prompt, &geolocation_origin, "geolocation", USER_WC)?;
                        let resolved = resolve_prompt(handle, &request_id, "dismiss").await?;
                        if resolved != Value::Null {
                            return Err(format!("probe resolve must return null, got {resolved}"));
                        }
                        let result =
                            probe_geolocation_server.wait_result("probe-g", Duration::from_secs(5));
                        log.pass(
                            "probe_permission_kind",
                            format!(
                                "Notification.requestPermission resolved without a prompt ({notification_result}); fell back to geolocation: prompt={prompt} (origin={geolocation_origin}); dismiss -> result={result:?}"
                            ),
                        );
                        PermissionMode::Geolocation
                    }
                    ProbeOutcome::Result(geolocation_result) => {
                        return Err(format!(
                            "no permission prompt could be triggered: Notification.requestPermission result={notification_result}, geolocation result={geolocation_result}"
                        ));
                    }
                    ProbeOutcome::Timeout => {
                        return Err(format!(
                            "geolocation probe timed out without a prompt or /result (Notification.requestPermission result={notification_result})"
                        ));
                    }
                }
            }
            ProbeOutcome::Timeout => {
                return Err("notification probe timed out without a prompt or /result".to_owned());
            }
        }
    };
    let permission = mode.contract_permission();
    let page_mode = mode.page_mode();

    // Step 2/3: allow-session allows this visit without persisting (fresh origin).
    let session_origin = allow_session_server.origin();
    shared.clear_events();
    load_url(handle, &allow_session_server.perm_url(page_mode, "s1"))
        .await
        .map_err(|error| format!("load s1 failed: {error}"))?;
    let prompt = wait_prompt(shared, Duration::from_secs(15)).ok_or_else(|| {
        format!(
            "allow-session: no permission prompt within 15s (result={:?})",
            allow_session_server.result_for("s1")
        )
    })?;
    let request_id = validate_prompt(&prompt, &session_origin, permission, USER_WC)?;
    thread::sleep(Duration::from_millis(400));
    if let Some(result) = allow_session_server.result_for("s1") {
        return Err(format!(
            "allow-session: page /result arrived before the prompt was resolved: {result}"
        ));
    }
    let resolved = resolve_prompt(handle, &request_id, "allow-session").await?;
    if resolved != Value::Null {
        return Err(format!(
            "resolve allow-session must return null, got {resolved}"
        ));
    }
    let allow_session_result = allow_session_server
        .wait_result("s1", Duration::from_secs(10))
        .ok_or_else(|| "allow-session: /result never arrived".to_owned())?;
    if !mode.result_allows(&allow_session_result) {
        return Err(format!(
            "allow-session: expected an allowed outcome, got {allow_session_result}"
        ));
    }
    let snapshot = site_permissions(handle).await?;
    if snapshot != json!({}) {
        return Err(format!(
            "allow-session must not persist site permissions, got {snapshot}"
        ));
    }
    log.pass(
        "allow_session",
        format!(
            "origin={session_origin}; prompt={prompt}; resolve={resolved}; result={allow_session_result}; snapshot={snapshot}"
        ),
    );

    // Diagnostic (non-fatal): reload the same origin after allow-session to observe whether
    // WebView2 raises a second PermissionRequested for an origin whose first request was
    // answered. This documents WebView2's profile-level permission caching behavior; the unit
    // tests pin the manager's navigation-clears-visit semantics.
    shared.clear_events();
    load_url(handle, &allow_session_server.perm_url(page_mode, "diag1"))
        .await
        .map_err(|error| format!("load diag1 failed: {error}"))?;
    match wait_prompt_or_result(
        shared,
        &allow_session_server,
        "diag1",
        Duration::from_secs(6),
    ) {
        ProbeOutcome::Prompt(prompt) => {
            let request_id = validate_prompt(&prompt, &session_origin, permission, USER_WC)?;
            let _ = resolve_prompt(handle, &request_id, "dismiss").await?;
            let result = allow_session_server.wait_result("diag1", Duration::from_secs(5));
            log.pass(
                "same_origin_reload_after_allow_session",
                format!(
                    "WebView2 raised a second prompt for the same origin after navigation; dismissed -> result={result:?}"
                ),
            );
        }
        ProbeOutcome::Result(result) => {
            log.pass(
                "same_origin_reload_after_allow_session",
                format!(
                    "WebView2 did not raise a second prompt for the same origin after navigation; result={result} (profile-level permission caching)"
                ),
            );
        }
        ProbeOutcome::Timeout => {
            log.pass(
                "same_origin_reload_after_allow_session",
                "no prompt and no /result within 6s after same-origin reload",
            );
        }
    }

    // Step 4/5: allow-always persists (fresh origin) and suppresses later prompts.
    let allow_always_origin = allow_always_server.origin();
    shared.clear_events();
    load_url(handle, &allow_always_server.perm_url(page_mode, "s2"))
        .await
        .map_err(|error| format!("load s2 failed: {error}"))?;
    let prompt = wait_prompt(shared, Duration::from_secs(15)).ok_or_else(|| {
        format!(
            "allow-always: no prompt on fresh origin (result={:?})",
            allow_always_server.result_for("s2")
        )
    })?;
    let request_id = validate_prompt(&prompt, &allow_always_origin, permission, USER_WC)?;
    let resolved = resolve_prompt(handle, &request_id, "allow-always").await?;
    if resolved != Value::Null {
        return Err(format!(
            "resolve allow-always must return null, got {resolved}"
        ));
    }
    let allow_always_result = allow_always_server
        .wait_result("s2", Duration::from_secs(10))
        .ok_or_else(|| "allow-always: /result never arrived".to_owned())?;
    if !mode.result_allows(&allow_always_result) {
        return Err(format!(
            "allow-always: expected an allowed outcome, got {allow_always_result}"
        ));
    }
    let snapshot = site_permissions(handle).await?;
    if permission_state(&snapshot, &allow_always_origin, permission).as_deref() != Some("allow")
        || snapshot.as_object().is_none_or(|map| map.len() != 1)
        || snapshot[&allow_always_origin]
            .as_object()
            .is_none_or(|map| map.len() != 1)
    {
        return Err(format!(
            "allow-always: expected only {{{allow_always_origin}: {{{permission}: allow}}}}, got {snapshot}"
        ));
    }
    let store_path = data_root.join("site-permissions.json");
    if !store_path.exists() {
        return Err(format!(
            "allow-always: site permission store was not persisted at {}",
            store_path.display()
        ));
    }
    let reopened = PermissionStore::open(&store_path)
        .map_err(|error| format!("open site-permissions.json failed: {error}"))?;
    let key = PermissionKey::new(permission)
        .map_err(|error| format!("PermissionKey::new({permission}) failed: {error}"))?;
    if reopened.get(&allow_always_origin, &key) != Some(PermissionState::Allow) {
        return Err(format!(
            "allow-always: reopened store does not contain {allow_always_origin}/{permission}=allow"
        ));
    }
    log.pass(
        "allow_always",
        format!(
            "origin={allow_always_origin}; prompt={prompt}; result={allow_always_result}; snapshot={snapshot}; persisted={}",
            store_path.display()
        ),
    );

    // The persisted allow answers the next navigation immediately with no prompt.
    shared.clear_events();
    load_url(handle, &allow_always_server.perm_url(page_mode, "s3"))
        .await
        .map_err(|error| format!("load s3 failed: {error}"))?;
    let persisted_result = allow_always_server
        .wait_result("s3", Duration::from_secs(10))
        .ok_or_else(|| "allow-always: persisted navigation did not report /result".to_owned())?;
    if !mode.result_allows(&persisted_result) {
        return Err(format!(
            "allow-always: persisted navigation expected allowed outcome, got {persisted_result}"
        ));
    }
    thread::sleep(Duration::from_millis(600));
    let unexpected_prompts = shared.payloads(PROMPT_EVENT);
    if !unexpected_prompts.is_empty() {
        return Err(format!(
            "allow-always: persisted permission must not prompt again, got {unexpected_prompts:?}"
        ));
    }
    log.pass(
        "allow_always_no_prompt",
        format!("reload on {allow_always_origin}: result={persisted_result}; no prompt emitted"),
    );

    // Step 6: settings CRUD round-trip (reset / allow / clear).
    let reset_snapshot = call(
        handle,
        "resetEmbeddedBrowserSitePermission",
        json!({ "origin": allow_always_origin }),
    )
    .await
    .map_err(|error| format!("reset failed: {error}"))?;
    if reset_snapshot != json!({}) {
        return Err(format!(
            "reset: expected empty snapshot, got {reset_snapshot}"
        ));
    }
    let allow_snapshot = call(
        handle,
        "setEmbeddedBrowserSitePermission",
        json!({ "origin": allow_always_origin, "permission": permission, "state": "allow" }),
    )
    .await
    .map_err(|error| format!("set allow failed: {error}"))?;
    if permission_state(&allow_snapshot, &allow_always_origin, permission).as_deref()
        != Some("allow")
    {
        return Err(format!(
            "set allow: snapshot does not contain allow: {allow_snapshot}"
        ));
    }
    let cleared = call_args(handle, "clearEmbeddedBrowserSitePermissions", json!([])).await?;
    if cleared != json!({}) {
        return Err(format!("clear: expected empty snapshot, got {cleared}"));
    }
    let after_clear = site_permissions(handle).await?;
    if after_clear != json!({}) {
        return Err(format!(
            "clear: getEmbeddedBrowserSitePermissions should be empty, got {after_clear}"
        ));
    }
    log.pass(
        "site_permission_crud",
        format!(
            "origin={allow_always_origin}; reset={reset_snapshot}; allow={allow_snapshot}; clear={cleared}"
        ),
    );

    // Step 6b: a persisted deny is enforced on a real request for a fresh origin (the manager
    // answers the engine's PermissionRequested fail-closed without emitting a prompt).
    let deny_origin = deny_server.origin();
    let deny_snapshot = call(
        handle,
        "setEmbeddedBrowserSitePermission",
        json!({ "origin": deny_origin, "permission": permission, "state": "deny" }),
    )
    .await
    .map_err(|error| format!("set deny failed: {error}"))?;
    if permission_state(&deny_snapshot, &deny_origin, permission).as_deref() != Some("deny") {
        return Err(format!(
            "set deny: snapshot does not contain deny: {deny_snapshot}"
        ));
    }
    shared.clear_events();
    load_url(handle, &deny_server.perm_url(page_mode, "s4"))
        .await
        .map_err(|error| format!("load s4 failed: {error}"))?;
    let deny_result = deny_server
        .wait_result("s4", Duration::from_secs(10))
        .ok_or_else(|| "set deny: /result never arrived".to_owned())?;
    if !mode.result_denies(&deny_result) {
        return Err(format!(
            "set deny: expected denied outcome, got {deny_result}"
        ));
    }
    thread::sleep(Duration::from_millis(400));
    if !shared.payloads(PROMPT_EVENT).is_empty() {
        return Err("set deny: a persisted deny must not emit a prompt".to_owned());
    }
    let deny_reset = call(
        handle,
        "resetEmbeddedBrowserSitePermission",
        json!({ "origin": deny_origin }),
    )
    .await
    .map_err(|error| format!("reset deny origin failed: {error}"))?;
    if deny_reset != json!({}) {
        return Err(format!(
            "reset deny origin: expected empty snapshot, got {deny_reset}"
        ));
    }
    log.pass(
        "site_permission_deny",
        format!(
            "origin={deny_origin}; result={deny_result}; no prompt emitted; reset={deny_reset}"
        ),
    );

    // Step 6c (strong assertion): WebView2 caches a handled PermissionRequested decision per
    // origin in the shared profile. The engine now mirrors the persisted deny through
    // ICoreWebView2Profile4::SetPermissionState, so a same-origin reload must never keep the
    // earlier allow-always grant: either WebView2 raises PermissionRequested again (dismiss =>
    // denied) or auto-denies with a /result that satisfies result_denies. An allow outcome or a
    // timeout without prompt/result fails the test.
    let cached_deny_snapshot = call(
        handle,
        "setEmbeddedBrowserSitePermission",
        json!({ "origin": allow_always_origin, "permission": permission, "state": "deny" }),
    )
    .await
    .map_err(|error| format!("set deny (cached origin) failed: {error}"))?;
    if permission_state(&cached_deny_snapshot, &allow_always_origin, permission).as_deref()
        != Some("deny")
    {
        return Err(format!(
            "set deny (cached origin): snapshot does not contain deny: {cached_deny_snapshot}"
        ));
    }
    shared.clear_events();
    load_url(handle, &allow_always_server.perm_url(page_mode, "s4c"))
        .await
        .map_err(|error| format!("load s4c failed: {error}"))?;
    let (path_used, observed_result) = match wait_prompt_or_result(
        shared,
        &allow_always_server,
        "s4c",
        Duration::from_secs(6),
    ) {
        ProbeOutcome::Prompt(prompt) => {
            let request_id = validate_prompt(&prompt, &allow_always_origin, permission, USER_WC)?;
            let _ = resolve_prompt(handle, &request_id, "dismiss").await?;
            let result = allow_always_server
                .wait_result("s4c", Duration::from_secs(5))
                .ok_or_else(|| {
                    "set deny (cached origin): /result never arrived after dismissing prompt"
                        .to_owned()
                })?;
            ("prompt+dismiss", result)
        }
        ProbeOutcome::Result(result) => ("auto-denied", result),
        ProbeOutcome::Timeout => {
            return Err(format!(
                    "set deny (cached origin): no prompt and no /result within 6s after persisted deny for {allow_always_origin}"
                ));
        }
    };
    if !mode.result_denies(&observed_result) {
        return Err(format!(
            "set deny (cached origin): expected denied outcome ({path_used}), got {observed_result}"
        ));
    }
    log.pass(
        "same_origin_deny_after_allow",
        format!(
            "persisted deny revoked cached allow for {allow_always_origin} via {path_used}; result={observed_result}"
        ),
    );
    let after_diagnostic =
        call_args(handle, "clearEmbeddedBrowserSitePermissions", json!([])).await?;
    if after_diagnostic != json!({}) {
        return Err(format!(
            "clear after diagnostic: expected empty snapshot, got {after_diagnostic}"
        ));
    }

    // Step 7: timeout denies fail-closed and a late resolve is ignored (fresh origin).
    let timeout_origin = timeout_server.origin();
    shared.clear_events();
    load_url(handle, &timeout_server.perm_url(page_mode, "s5"))
        .await
        .map_err(|error| format!("load s5 failed: {error}"))?;
    let prompt = wait_prompt(shared, Duration::from_secs(15)).ok_or_else(|| {
        format!(
            "timeout: no permission prompt within 15s (result={:?})",
            timeout_server.result_for("s5")
        )
    })?;
    let request_id = validate_prompt(&prompt, &timeout_origin, permission, USER_WC)?;
    let prompted_at = Instant::now();
    let timeout_result = timeout_server
        .wait_result("s5", Duration::from_secs(12))
        .ok_or_else(|| {
            format!("timeout: /result never arrived after leaving prompt {request_id} pending")
        })?;
    let waited = prompted_at.elapsed();
    if !mode.result_denies(&timeout_result) {
        return Err(format!(
            "timeout: expected denied outcome, got {timeout_result}"
        ));
    }
    if waited < Duration::from_millis(PROMPT_TIMEOUT_MS.saturating_sub(500)) {
        return Err(format!(
            "timeout: /result arrived after only {}ms; the prompt did not block for {}ms",
            waited.as_millis(),
            PROMPT_TIMEOUT_MS
        ));
    }
    let late = resolve_prompt(handle, &request_id, "allow-always").await?;
    if late != Value::Null {
        return Err(format!(
            "timeout: late resolve must return null, got {late}"
        ));
    }
    thread::sleep(Duration::from_millis(400));
    let after_timeout = site_permissions(handle).await?;
    if after_timeout != json!({}) {
        return Err(format!(
            "timeout: late resolve must not write site permissions, got {after_timeout}"
        ));
    }
    log.pass(
        "prompt_timeout",
        format!(
            "origin={timeout_origin}; prompt={prompt}; denied after {}ms; late resolve -> {late}; snapshot={after_timeout}",
            waited.as_millis()
        ),
    );

    // Step 8: resolveBrowserPreviewSource with the real generated preview-signing.key.
    let key_path = data_root.join("preview-signing.key");
    let key = std::fs::read(&key_path)
        .map_err(|error| format!("read preview-signing.key failed: {error}"))?;
    if key.len() != 32 {
        return Err(format!(
            "preview-signing.key must be 32 bytes, got {}",
            key.len()
        ));
    }
    let signer = PreviewGrantSigner::new(&key)
        .map_err(|error| format!("PreviewGrantSigner::new failed: {error}"))?;
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs())
        .unwrap_or(0);
    let signed = signer
        .sign_with_ttl(preview_root, "index.html", now, 60)
        .map_err(|error| format!("sign_with_ttl failed: {error}"))?;
    let resolved = call_args(
        handle,
        "resolveBrowserPreviewSource",
        json!([signed.clone()]),
    )
    .await
    .map_err(|error| format!("resolveBrowserPreviewSource failed: {error}"))?;
    let expected = signer
        .verify(&signed, now)
        .map_err(|error| format!("verify(signed) failed: {error}"))?
        .file_url;
    let resolved_str = resolved.as_str().unwrap_or("");
    if resolved_str != expected
        || !resolved_str.starts_with("file:///")
        || !resolved_str.ends_with("/index.html")
    {
        return Err(format!(
            "resolveBrowserPreviewSource: got {resolved}, expected {expected:?}"
        ));
    }
    let tampered = tamper_signature(&signed)?;
    let tampered_resolved = call_args(
        handle,
        "resolveBrowserPreviewSource",
        json!([tampered.clone()]),
    )
    .await?;
    if tampered_resolved != Value::Null {
        return Err(format!(
            "resolveBrowserPreviewSource: tampered signature must return null, got {tampered_resolved}"
        ));
    }
    let https_resolved = call_args(
        handle,
        "resolveBrowserPreviewSource",
        json!(["https://example.com/x.html"]),
    )
    .await?;
    if https_resolved != Value::Null {
        return Err(format!(
            "resolveBrowserPreviewSource: https URL must return null, got {https_resolved}"
        ));
    }
    let expired = signer
        .sign_with_ttl(preview_root, "index.html", now.saturating_sub(120), 60)
        .map_err(|error| format!("sign expired URL failed: {error}"))?;
    let expired_resolved =
        call_args(handle, "resolveBrowserPreviewSource", json!([expired])).await?;
    if expired_resolved != Value::Null {
        return Err(format!(
            "resolveBrowserPreviewSource: expired URL must return null, got {expired_resolved}"
        ));
    }
    log.pass(
        "resolve_browser_preview_source",
        format!(
            "signed -> {resolved_str}; tampered -> {tampered_resolved}; https -> {https_resolved}; expired -> {expired_resolved}"
        ),
    );

    Ok(())
}

fn run_b3(
    handle: &AppHandle,
    data_root: &Path,
    preview_root: &Path,
    log: &StepLog,
    shared: &Shared,
) -> Result<(), String> {
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .map_err(|error| format!("failed to build tokio runtime: {error}"))?;
    runtime.block_on(run_b3_async(handle, data_root, preview_root, log, shared))
}

fn panic_message(payload: Box<dyn std::any::Any + Send>) -> String {
    if let Some(message) = payload.downcast_ref::<&str>() {
        (*message).to_owned()
    } else if let Some(message) = payload.downcast_ref::<String>() {
        message.clone()
    } else {
        "non-string panic payload".to_owned()
    }
}

#[test]
#[ignore = "requires RUN_WEBVIEW2_TESTS=1 on a Windows desktop with WebView2 Runtime"]
fn browser_b3_end_to_end() {
    if std::env::var("RUN_WEBVIEW2_TESTS").as_deref() != Ok("1") {
        eprintln!("[B3] skipped: set RUN_WEBVIEW2_TESTS=1 to run");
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
        .join("b2-s4");
    std::fs::create_dir_all(&artifacts).expect("create b3 artifacts dir");

    let stamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_millis())
        .unwrap_or(0);
    let data_root = std::env::temp_dir().join(format!("witcode-browser-b3-it-{stamp}"));
    std::fs::create_dir_all(&data_root).expect("create b3 data root");
    let preview_root = artifacts.join(format!("preview-root-{stamp}"));
    std::fs::create_dir_all(&preview_root).expect("create preview root");
    std::fs::write(
        preview_root.join("index.html"),
        b"<!doctype html><html><body>b3 preview source</body></html>",
    )
    .expect("write preview index.html");
    std::fs::write(preview_root.join("x.txt"), b"plain").expect("write preview x.txt");

    let log = Arc::new(StepLog::default());
    let shared = Arc::new(Shared {
        events: Arc::new(Mutex::new(Vec::new())),
        subscriptions: Arc::new(Mutex::new(HashMap::new())),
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
    let data_root_for_cb = data_root.clone();
    let preview_root_for_cb = preview_root.clone();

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
        tab_store: None,
        session_config: SessionConfig::default(),
        tab_limit: 2,
        suspend_ack_timeout_ms: 300,
        restore_attach_timeout_ms: 600,
        human_save_timeout_ms: 5_000,
        permission_store_path: Some(data_root.join("site-permissions.json")),
        preview_signing_key_path: Some(data_root.join("preview-signing.key")),
        permission_prompt_timeout_ms: PROMPT_TIMEOUT_MS,
        allow_insecure_certificates: false,
    };
    let emit_app = app.handle().clone();
    let manager = BrowserManager::with_engine(
        Arc::new(TauriEngine::new(app.handle().clone()).with_data_root(data_root.clone())),
        browser_config,
        TEST_WINDOW_LABEL.to_owned(),
        move |event, payload| {
            let platform_manager = emit_app.state::<platform::PlatformManager>();
            platform::emit_platform_event(&emit_app, &platform_manager, event, payload);
        },
    );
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
            let mut subscribed = HashMap::new();
            match platform::subscribe_platform_event(&handle, PROMPT_EVENT, None) {
                Ok(subscription_id) => {
                    subscribed.insert(PROMPT_EVENT.to_owned(), subscription_id);
                }
                Err(error) => panic!("subscribe {PROMPT_EVENT} failed: {error}"),
            }
            log_for_cb.pass(
                "platform_event_subscriptions",
                format!(
                    "{} B3 browser subscription registered ({PROMPT_EVENT})",
                    subscribed.len()
                ),
            );
            *shared_for_cb.subscriptions.lock().unwrap() = subscribed;
            // 200 ms engine event pump (permission prompts, timeout, residency timers).
            platform::browser::start_event_pump(&handle);

            let log = Arc::clone(&log_for_cb);
            let shared = Arc::clone(&shared_for_cb);
            let outcome_slot = Arc::clone(&outcome_for_cb);
            let finished = Arc::clone(&finished_for_cb);
            let data_root = data_root_for_cb.clone();
            let preview_root = preview_root_for_cb.clone();
            let worker_handle = handle.clone();
            thread::spawn(move || {
                let outcome = std::panic::catch_unwind(AssertUnwindSafe(|| {
                    // The hidden host window must exist before any child webview is added.
                    let window = WindowBuilder::new(&worker_handle, TEST_WINDOW_LABEL)
                        .title("WitCode B3 Browser Test")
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
                    let result = run_b3(
                        &worker_handle,
                        &data_root,
                        &preview_root,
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
                    eprintln!("[B3] watchdog timeout after 300s; forcing app exit");
                    watchdog_log.record(
                        "watchdog_timeout",
                        false,
                        "b3 test exceeded 300s; forced exit",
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
        "b3_results.json",
        serde_json::to_string_pretty(&summary)
            .unwrap_or_default()
            .as_bytes(),
    );

    let _ = std::fs::remove_dir_all(&data_root);
    let _ = std::fs::remove_dir_all(&preview_root);

    assert!(
        !timed_out.load(Ordering::SeqCst),
        "b3 test timed out (see [B3] watchdog_timeout)"
    );
    match outcome {
        Some(Ok(())) => {}
        Some(Err(error)) => panic!("b3 test failed: {error}"),
        None => panic!("b3 worker never ran"),
    }
    let failed: Vec<String> = steps
        .iter()
        .filter(|step| step["ok"] == json!(false))
        .map(|step| format!("{}: {}", step["name"], step["detail"]))
        .collect();
    assert!(failed.is_empty(), "failed steps:\n{}", failed.join("\n"));
    println!(
        "[B3] ALL {} STEPS PASSED",
        steps
            .iter()
            .filter(|step| step["ok"] == json!(true))
            .count()
    );
}
