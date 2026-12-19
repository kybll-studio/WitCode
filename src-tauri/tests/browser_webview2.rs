//! G8 Phase B0 spike: Tauri 2.13 multi-webview (`unstable`) + raw WebView2 COM.
//!
//! Ignored by default. Run on an interactive Windows desktop with WebView2 Runtime:
//!
//! ```text
//! $env:RUN_WEBVIEW2_TESTS='1'
//! cargo test --manifest-path src-tauri/Cargo.toml -p witcode-desktop --test browser_webview2 -- --ignored --nocapture
//! ```
//!
//! The test drives a real `tauri::Builder` event loop on the test thread
//! (`Builder::any_thread`), creates a hidden window plus a child webview with
//! `Window::add_child`, and probes `ICoreWebView2` COM capabilities:
//! CDP `Runtime.evaluate` / `Page.captureScreenshot`, `CapturePreview`,
//! `PrintToPdf`, `SetBounds` / `SetIsVisible`, navigation, focus and IME input.
//! Results are printed as `[SPIKE] ...` lines and written to
//! `tmp/phase1/g8/spike/artifacts/`.

#![cfg(windows)]

use std::io::{Read, Write};
use std::net::{SocketAddr, TcpListener};
use std::panic::AssertUnwindSafe;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use base64::Engine as _;
use serde_json::{json, Value};
use tauri::{AppHandle, LogicalPosition, LogicalSize, Manager, WebviewUrl, WindowBuilder};
use webview2_com::{
    CallDevToolsProtocolMethodCompletedHandler, CapturePreviewCompletedHandler,
    Microsoft::Web::WebView2::Win32::{
        GetAvailableCoreWebView2BrowserVersionString, ICoreWebView2Controller,
        ICoreWebView2PermissionRequestedEventArgs2, ICoreWebView2PrintSettings, ICoreWebView2_7,
        COREWEBVIEW2_CAPTURE_PREVIEW_IMAGE_FORMAT_PNG, COREWEBVIEW2_MOVE_FOCUS_REASON_PROGRAMMATIC,
        COREWEBVIEW2_PERMISSION_KIND, COREWEBVIEW2_PERMISSION_KIND_GEOLOCATION,
        COREWEBVIEW2_PERMISSION_STATE_DENY,
    },
    PermissionRequestedEventHandler, PrintToPdfCompletedHandler,
};
use windows::Win32::Foundation::{HGLOBAL, RECT};
use windows::Win32::System::Com::{
    CoTaskMemFree, IStream, StructuredStorage::CreateStreamOnHGlobal, STREAM_SEEK_SET,
};
use windows_core::{Interface, BOOL, PCWSTR, PWSTR};

const TEST_WINDOW_LABEL: &str = "spike-window";
const TEST_WEBVIEW_LABEL: &str = "spike-child";

const PAGE_ONE_HTML: &str = r#"<!doctype html>
<html>
<head>
<meta charset="utf-8">
<title>Spike Page One</title>
<style>
  html, body { margin: 0; height: 100%; font-family: "Segoe UI", sans-serif; }
  body { background: linear-gradient(135deg, #0f172a 0%, #1d4ed8 55%, #38bdf8 100%); color: #f8fafc; padding: 24px; box-sizing: border-box; }
  h1 { margin: 0 0 12px; font-size: 28px; }
  #name { width: 260px; padding: 8px 10px; font-size: 16px; border-radius: 6px; border: 0; }
  #box { margin-top: 16px; padding: 14px; width: 220px; border-radius: 10px; background: rgba(255,255,255,.18); }
</style>
</head>
<body>
<h1 id="heading">WebView2 Spike</h1>
<input id="name" placeholder="ime input" autocomplete="off">
<div id="box">ready</div>
<script>window.__spikeReady = true;</script>
</body>
</html>
"#;

const PAGE_TWO_HTML: &str = r#"<!doctype html>
<html>
<head><meta charset="utf-8"><title>Spike Page Two</title></head>
<body style="margin:0;background:#065f46;color:#ecfdf5;font-family:'Segoe UI',sans-serif;padding:24px">
<h1 id="heading">Page Two</h1>
</body>
</html>
"#;

fn wide(value: &str) -> Vec<u16> {
    value.encode_utf16().chain(std::iter::once(0)).collect()
}

struct LocalServer {
    addr: SocketAddr,
    stop: Arc<AtomicBool>,
    handle: Option<thread::JoinHandle<()>>,
}

impl LocalServer {
    fn start() -> std::io::Result<Self> {
        let listener = TcpListener::bind(("127.0.0.1", 0))?;
        listener.set_nonblocking(true)?;
        let addr = listener.local_addr()?;
        let stop = Arc::new(AtomicBool::new(false));
        let stop_thread = Arc::clone(&stop);
        let handle = thread::spawn(move || {
            while !stop_thread.load(Ordering::Relaxed) {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        let _ = stream.set_read_timeout(Some(Duration::from_millis(500)));
                        let mut buf = [0u8; 4096];
                        let n = stream.read(&mut buf).unwrap_or(0);
                        let request = String::from_utf8_lossy(&buf[..n]);
                        let path = request
                            .lines()
                            .next()
                            .and_then(|line| line.split_whitespace().nth(1))
                            .unwrap_or("/");
                        let path = path.split('?').next().unwrap_or("/");
                        let (status, body) = match path {
                            "/" => ("200 OK", PAGE_ONE_HTML),
                            "/page2" => ("200 OK", PAGE_TWO_HTML),
                            "/favicon.ico" => ("204 No Content", ""),
                            _ => ("404 Not Found", "<html><body>not found</body></html>"),
                        };
                        let response = format!(
                            "HTTP/1.1 {status}\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nCache-Control: no-store\r\nConnection: close\r\n\r\n{body}",
                            body.len()
                        );
                        let _ = stream.write_all(response.as_bytes());
                        let _ = stream.flush();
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
        })
    }

    fn url(&self, path: &str) -> String {
        format!("http://{}{}", self.addr, path)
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

#[derive(Debug, Clone)]
struct ProbeResult {
    name: String,
    ok: bool,
    elapsed_ms: u128,
    detail: String,
}

#[derive(Default)]
struct ProbeLog {
    results: Mutex<Vec<ProbeResult>>,
}

impl ProbeLog {
    fn record(&self, name: &str, ok: bool, elapsed: Duration, detail: impl Into<String>) {
        let detail = detail.into();
        println!(
            "[SPIKE] {} | {} | {} ms | {}",
            if ok { "PASS" } else { "FAIL" },
            name,
            elapsed.as_millis(),
            detail
        );
        self.results.lock().unwrap().push(ProbeResult {
            name: name.to_owned(),
            ok,
            elapsed_ms: elapsed.as_millis(),
            detail,
        });
    }
}

fn controller_state(webview: &tauri::Webview) -> Result<(bool, RECT), String> {
    with_controller(webview, "controller_state", |controller| unsafe {
        let mut visible = BOOL::default();
        controller
            .IsVisible(&mut visible)
            .map_err(|error| format!("IsVisible failed: {error}"))?;
        let mut rect = RECT::default();
        controller
            .Bounds(&mut rect)
            .map_err(|error| format!("Bounds failed: {error}"))?;
        Ok((visible.as_bool(), rect))
    })
}

fn format_rect(rect: &RECT) -> String {
    format!(
        "[{},{},{},{}] ({}x{})",
        rect.left,
        rect.top,
        rect.right,
        rect.bottom,
        rect.right - rect.left,
        rect.bottom - rect.top
    )
}

/// Runs a closure on the Tauri UI thread through `Webview::with_webview` and
/// waits (from the worker thread) for its result. The closure must not block
/// on WebView2 callbacks, because those are dispatched on the same UI thread.
fn with_controller<T, F>(webview: &tauri::Webview, label: &str, f: F) -> Result<T, String>
where
    T: Send + 'static,
    F: FnOnce(ICoreWebView2Controller) -> Result<T, String> + Send + 'static,
{
    let (tx, rx) = mpsc::channel::<Result<T, String>>();
    let label_owned = label.to_owned();
    webview
        .with_webview(move |platform_webview| {
            let result = f(platform_webview.controller());
            let _ = tx.send(result);
        })
        .map_err(|error| format!("with_webview({label}) failed: {error}"))?;
    match rx.recv_timeout(Duration::from_secs(15)) {
        Ok(result) => result,
        Err(RecvTimeoutError::Timeout) => Err(format!(
            "with_controller({label_owned}) timed out after 15s"
        )),
        Err(RecvTimeoutError::Disconnected) => Err(format!(
            "with_controller({label_owned}) channel disconnected"
        )),
    }
}

fn cdp_call(
    webview: &tauri::Webview,
    method: &str,
    params: &str,
    timeout: Duration,
) -> Result<String, String> {
    let (tx, rx) = mpsc::channel::<Result<String, String>>();
    let tx_invoke_error = tx.clone();
    let method_label = method.to_owned();
    let method_wide = wide(method);
    let params_wide = wide(params);
    webview
        .with_webview(move |platform_webview| {
            let controller = platform_webview.controller();
            let core = match unsafe { controller.CoreWebView2() } {
                Ok(core) => core,
                Err(error) => {
                    let _ = tx.send(Err(format!("CoreWebView2() failed: {error}")));
                    return;
                }
            };
            let handler = CallDevToolsProtocolMethodCompletedHandler::create(Box::new(
                move |result: windows_core::Result<()>, json: String| {
                    let outcome = match result {
                        Ok(()) => Ok(json),
                        Err(error) => Err(format!("CDP completed with HRESULT error: {error}")),
                    };
                    let _ = tx.send(outcome);
                    Ok(())
                },
            ));
            let result = unsafe {
                core.CallDevToolsProtocolMethod(
                    PCWSTR::from_raw(method_wide.as_ptr()),
                    PCWSTR::from_raw(params_wide.as_ptr()),
                    &handler,
                )
            };
            if let Err(error) = result {
                let _ = tx_invoke_error.send(Err(format!(
                    "CallDevToolsProtocolMethod({method_label}) invocation failed: {error}"
                )));
            }
        })
        .map_err(|error| format!("with_webview failed: {error}"))?;
    match rx.recv_timeout(timeout) {
        Ok(result) => result,
        Err(RecvTimeoutError::Timeout) => Err(format!(
            "CDP `{method}` timed out after {} ms",
            timeout.as_millis()
        )),
        Err(RecvTimeoutError::Disconnected) => {
            Err(format!("CDP `{method}` completion channel disconnected"))
        }
    }
}

fn eval_value(value: &Value) -> Value {
    value
        .pointer("/result/result/value")
        .or_else(|| value.pointer("/result/value"))
        .cloned()
        .unwrap_or(Value::Null)
}

fn cdp_eval(
    webview: &tauri::Webview,
    expression: &str,
    timeout: Duration,
) -> Result<(String, Value), String> {
    let params = json!({
        "expression": expression,
        "returnByValue": true,
    })
    .to_string();
    let raw = cdp_call(webview, "Runtime.evaluate", &params, timeout)?;
    let value: Value = serde_json::from_str(&raw)
        .map_err(|error| format!("Runtime.evaluate returned invalid JSON `{raw}`: {error}"))?;
    if let Some(details) = value
        .pointer("/result/exceptionDetails")
        .or_else(|| value.pointer("/exceptionDetails"))
    {
        return Err(format!("Runtime.evaluate exception: {details} raw={raw}"));
    }
    if let Some(error) = value.get("error") {
        return Err(format!("Runtime.evaluate CDP error: {error} raw={raw}"));
    }
    Ok((raw, value))
}

fn cdp_eval_value(
    webview: &tauri::Webview,
    expression: &str,
    timeout: Duration,
) -> Result<Value, String> {
    cdp_eval(webview, expression, timeout).map(|(_, value)| eval_value(&value))
}

fn cdp_capture_screenshot(webview: &tauri::Webview, timeout: Duration) -> Result<Vec<u8>, String> {
    let raw = cdp_call(
        webview,
        "Page.captureScreenshot",
        r#"{"format":"png"}"#,
        timeout,
    )?;
    let value: Value = serde_json::from_str(&raw).map_err(|error| {
        format!("Page.captureScreenshot returned invalid JSON `{raw}`: {error}")
    })?;
    if let Some(error) = value.get("error") {
        return Err(format!(
            "Page.captureScreenshot CDP error: {error} raw={raw}"
        ));
    }
    let data = value
        .pointer("/result/data")
        .or_else(|| value.pointer("/data"))
        .and_then(Value::as_str)
        .ok_or_else(|| format!("Page.captureScreenshot response has no data field: {raw}"))?;
    base64::engine::general_purpose::STANDARD
        .decode(data)
        .map_err(|error| format!("Page.captureScreenshot base64 decode failed: {error}"))
}

unsafe fn read_com_stream(stream: &IStream) -> Result<Vec<u8>, String> {
    stream
        .Seek(0, STREAM_SEEK_SET, None)
        .map_err(|error| format!("IStream::Seek failed: {error}"))?;
    let mut bytes = Vec::new();
    let mut buffer = vec![0u8; 64 * 1024];
    loop {
        let mut read = 0u32;
        let hr = unsafe {
            stream.Read(
                buffer.as_mut_ptr().cast(),
                buffer.len() as u32,
                Some(&mut read),
            )
        };
        if hr.is_err() {
            return Err(format!(
                "IStream::Read failed: {}",
                windows_core::Error::from(hr)
            ));
        }
        if read == 0 {
            break;
        }
        bytes.extend_from_slice(&buffer[..read as usize]);
    }
    Ok(bytes)
}

fn capture_preview_png(webview: &tauri::Webview, timeout: Duration) -> Result<Vec<u8>, String> {
    let (tx, rx) = mpsc::channel::<Result<Vec<u8>, String>>();
    let tx_invoke_error = tx.clone();
    webview
        .with_webview(move |platform_webview| {
            let controller = platform_webview.controller();
            let core = match unsafe { controller.CoreWebView2() } {
                Ok(core) => core,
                Err(error) => {
                    let _ = tx.send(Err(format!("CoreWebView2() failed: {error}")));
                    return;
                }
            };
            let stream = match unsafe { CreateStreamOnHGlobal(HGLOBAL(std::ptr::null_mut()), true) }
            {
                Ok(stream) => stream,
                Err(error) => {
                    let _ = tx.send(Err(format!("CreateStreamOnHGlobal failed: {error}")));
                    return;
                }
            };
            let stream_for_handler = stream.clone();
            let handler = CapturePreviewCompletedHandler::create(Box::new(
                move |result: windows_core::Result<()>| {
                    let outcome = match result {
                        Ok(()) => unsafe { read_com_stream(&stream_for_handler) },
                        Err(error) => Err(format!(
                            "CapturePreview completed with HRESULT error: {error}"
                        )),
                    };
                    let _ = tx.send(outcome);
                    Ok(())
                },
            ));
            let result = unsafe {
                core.CapturePreview(
                    COREWEBVIEW2_CAPTURE_PREVIEW_IMAGE_FORMAT_PNG,
                    &stream,
                    &handler,
                )
            };
            if let Err(error) = result {
                let _ =
                    tx_invoke_error.send(Err(format!("CapturePreview invocation failed: {error}")));
            }
        })
        .map_err(|error| format!("with_webview failed: {error}"))?;
    match rx.recv_timeout(timeout) {
        Ok(result) => result,
        Err(RecvTimeoutError::Timeout) => Err(format!(
            "CapturePreview timed out after {} ms",
            timeout.as_millis()
        )),
        Err(RecvTimeoutError::Disconnected) => {
            Err("CapturePreview completion channel disconnected".to_owned())
        }
    }
}

fn print_to_pdf(webview: &tauri::Webview, path: &Path, timeout: Duration) -> Result<bool, String> {
    let (tx, rx) = mpsc::channel::<Result<bool, String>>();
    let tx_invoke_error = tx.clone();
    let path_wide = wide(path.to_string_lossy().as_ref());
    webview
        .with_webview(move |platform_webview| {
            let controller = platform_webview.controller();
            let core = match unsafe { controller.CoreWebView2() } {
                Ok(core) => core,
                Err(error) => {
                    let _ = tx.send(Err(format!("CoreWebView2() failed: {error}")));
                    return;
                }
            };
            let webview7: ICoreWebView2_7 = match core.cast::<ICoreWebView2_7>() {
                Ok(webview7) => webview7,
                Err(error) => {
                    let _ = tx.send(Err(format!(
                        "QueryInterface(ICoreWebView2_7) failed: {error}"
                    )));
                    return;
                }
            };
            let handler = PrintToPdfCompletedHandler::create(Box::new(
                move |result: windows_core::Result<()>, succeeded: bool| {
                    let outcome = match result {
                        Ok(()) => Ok(succeeded),
                        Err(error) => {
                            Err(format!("PrintToPdf completed with HRESULT error: {error}"))
                        }
                    };
                    let _ = tx.send(outcome);
                    Ok(())
                },
            ));
            let result = unsafe {
                webview7.PrintToPdf(
                    PCWSTR::from_raw(path_wide.as_ptr()),
                    None::<&ICoreWebView2PrintSettings>,
                    &handler,
                )
            };
            if let Err(error) = result {
                let _ = tx_invoke_error.send(Err(format!("PrintToPdf invocation failed: {error}")));
            }
        })
        .map_err(|error| format!("with_webview failed: {error}"))?;
    match rx.recv_timeout(timeout) {
        Ok(result) => result,
        Err(RecvTimeoutError::Timeout) => Err(format!(
            "PrintToPdf timed out after {} ms",
            timeout.as_millis()
        )),
        Err(RecvTimeoutError::Disconnected) => {
            Err("PrintToPdf completion channel disconnected".to_owned())
        }
    }
}

fn set_controller_bounds(webview: &tauri::Webview, rect: RECT) -> Result<RECT, String> {
    with_controller(webview, "set_bounds", move |controller| unsafe {
        controller
            .SetBounds(rect)
            .map_err(|error| format!("SetBounds failed: {error}"))?;
        let mut readback = RECT::default();
        controller
            .Bounds(&mut readback)
            .map_err(|error| format!("Bounds readback failed: {error}"))?;
        Ok(readback)
    })
}

fn set_controller_visible(webview: &tauri::Webview, visible: bool) -> Result<bool, String> {
    with_controller(webview, "set_visible", move |controller| unsafe {
        controller
            .SetIsVisible(visible)
            .map_err(|error| format!("SetIsVisible failed: {error}"))?;
        let mut readback = BOOL::default();
        controller
            .IsVisible(&mut readback)
            .map_err(|error| format!("IsVisible readback failed: {error}"))?;
        Ok(readback.as_bool())
    })
}

fn move_focus_programmatic(webview: &tauri::Webview) -> Result<(), String> {
    with_controller(webview, "move_focus", |controller| unsafe {
        controller
            .MoveFocus(COREWEBVIEW2_MOVE_FOCUS_REASON_PROGRAMMATIC)
            .map_err(|error| format!("MoveFocus failed: {error}"))
    })
}

fn parse_png_dimensions(bytes: &[u8]) -> Result<(u32, u32), String> {
    const SIGNATURE: [u8; 8] = [0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a];
    if bytes.len() < 24 || bytes[..8] != SIGNATURE {
        let head_len = bytes.len().min(16);
        return Err(format!(
            "not a PNG (len={}, head={:02x?})",
            bytes.len(),
            &bytes[..head_len]
        ));
    }
    if &bytes[12..16] != b"IHDR" {
        return Err("PNG missing IHDR chunk".to_owned());
    }
    let width = u32::from_be_bytes(bytes[16..20].try_into().unwrap());
    let height = u32::from_be_bytes(bytes[20..24].try_into().unwrap());
    if width == 0 || height == 0 {
        return Err(format!("PNG has zero dimension {width}x{height}"));
    }
    Ok((width, height))
}

fn save_artifact(dir: &Path, name: &str, bytes: &[u8]) -> PathBuf {
    let path = dir.join(name);
    if let Err(error) = std::fs::write(&path, bytes) {
        eprintln!(
            "[SPIKE] failed to write artifact {}: {error}",
            path.display()
        );
    }
    path
}

fn save_text_artifact(dir: &Path, name: &str, text: &str) -> PathBuf {
    save_artifact(dir, name, text.as_bytes())
}

fn probe_webview2_version() -> Result<String, String> {
    let mut version = PWSTR::null();
    unsafe {
        GetAvailableCoreWebView2BrowserVersionString(PCWSTR::null(), &mut version).map_err(
            |error| format!("GetAvailableCoreWebView2BrowserVersionString failed: {error}"),
        )?;
    }
    if version.is_null() {
        return Err("WebView2 Runtime not found (version pointer is null)".to_owned());
    }
    let text =
        unsafe { version.to_string() }.map_err(|error| format!("version utf16 error: {error}"));
    unsafe {
        CoTaskMemFree(Some(version.0 as _));
    }
    text
}

fn wait_for_page_ready(webview: &tauri::Webview, timeout: Duration) -> Result<String, String> {
    let started = Instant::now();
    let mut last = String::from("<no probe>");
    while started.elapsed() < timeout {
        match cdp_eval_value(webview, "document.readyState", Duration::from_secs(5)) {
            Ok(value) => {
                last = value.to_string();
                if value == json!("complete") {
                    return Ok(last);
                }
            }
            Err(error) => last = error,
        }
        thread::sleep(Duration::from_millis(200));
    }
    Err(format!(
        "page did not reach readyState=complete: last={last}"
    ))
}

fn run_spike(handle: &AppHandle, artifacts: &Path, log: &ProbeLog) -> Result<(), String> {
    // 1. WebView2 Runtime version.
    let started = Instant::now();
    match probe_webview2_version() {
        Ok(version) => {
            save_text_artifact(artifacts, "webview2_runtime_version.txt", &version);
            log.record(
                "webview2_runtime_version",
                true,
                started.elapsed(),
                format!("version={version}"),
            );
        }
        Err(error) => log.record("webview2_runtime_version", false, started.elapsed(), error),
    }

    // 2. Local HTTP origin (WebviewUrl::External only accepts http/https).
    let started = Instant::now();
    let server = LocalServer::start().map_err(|error| format!("start local server: {error}"))?;
    log.record(
        "local_http_test_server",
        true,
        started.elapsed(),
        format!("listening on http://{}", server.addr),
    );
    let page_url = server.url("/");
    let page2_url = server.url("/page2");

    let data_dir = std::env::temp_dir().join(format!(
        "witcode-webview2-spike-data-{}",
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|duration| duration.as_millis())
            .unwrap_or(0)
    ));

    // 3. Hidden window (no webview attached via config; we add our own child).
    let started = Instant::now();
    let window = match WindowBuilder::new(handle, TEST_WINDOW_LABEL)
        .title("WebView2 Spike")
        .inner_size(720.0, 520.0)
        .visible(false)
        .build()
    {
        Ok(window) => {
            log.record(
                "create_window_hidden",
                true,
                started.elapsed(),
                "WindowBuilder visible(false) 720x520",
            );
            window
        }
        Err(error) => {
            log.record(
                "create_window_hidden",
                false,
                started.elapsed(),
                error.to_string(),
            );
            return Err(format!("failed to create test window: {error}"));
        }
    };

    // 4. Child webview via Window::add_child.
    let started = Instant::now();
    let url = tauri::Url::parse(&page_url).map_err(|error| format!("parse page url: {error}"))?;
    let webview_builder = tauri::WebviewBuilder::new(TEST_WEBVIEW_LABEL, WebviewUrl::External(url))
        .data_directory(data_dir.clone());
    let webview = match window.add_child(
        webview_builder,
        LogicalPosition::new(0.0, 0.0),
        LogicalSize::new(600.0, 400.0),
    ) {
        Ok(webview) => {
            log.record(
                "add_child_webview",
                true,
                started.elapsed(),
                format!(
                    "label={TEST_WEBVIEW_LABEL} url={page_url} data_dir={}",
                    data_dir.display()
                ),
            );
            webview
        }
        Err(error) => {
            log.record(
                "add_child_webview",
                false,
                started.elapsed(),
                error.to_string(),
            );
            let _ = window.close();
            let _ = std::fs::remove_dir_all(&data_dir);
            return Err(format!("Window::add_child failed: {error}"));
        }
    };

    let result = run_probes(&webview, handle, &server, &page2_url, artifacts, log);

    let _ = webview.close();
    let _ = window.close();
    let _ = std::fs::remove_dir_all(&data_dir);
    result
}

fn run_probes(
    webview: &tauri::Webview,
    handle: &AppHandle,
    server: &LocalServer,
    page2_url: &str,
    artifacts: &Path,
    log: &ProbeLog,
) -> Result<(), String> {
    // 5. Wait for the initial page to finish loading (CDP executes even while the
    // window and child webview are hidden).
    let started = Instant::now();
    match wait_for_page_ready(webview, Duration::from_secs(20)) {
        Ok(ready) => log.record(
            "page_ready_hidden_window",
            true,
            started.elapsed(),
            format!("document.readyState={ready}"),
        ),
        Err(error) => log.record("page_ready_hidden_window", false, started.elapsed(), error),
    }

    // 6. CDP Runtime.evaluate "1+1".
    let started = Instant::now();
    let eval_result = (|| {
        let (raw, value) = cdp_eval(webview, "1+1", Duration::from_secs(10))?;
        let evaluated = eval_value(&value);
        save_text_artifact(
            artifacts,
            "cdp_runtime_evaluate_1plus1.json",
            &format!("raw={raw}\nvalue={evaluated}\n"),
        );
        if evaluated.as_f64() == Some(2.0) {
            Ok(format!("value={evaluated} raw={raw}"))
        } else {
            Err(format!("expected 2, got value={evaluated} raw={raw}"))
        }
    })();
    match eval_result {
        Ok(detail) => log.record(
            "cdp_runtime_evaluate_1plus1",
            true,
            started.elapsed(),
            detail,
        ),
        Err(error) => log.record(
            "cdp_runtime_evaluate_1plus1",
            false,
            started.elapsed(),
            error,
        ),
    }

    // 7. Controller state before showing the window (hidden window, hidden? child).
    let started = Instant::now();
    match controller_state(webview) {
        Ok((visible, rect)) => log.record(
            "controller_state_hidden_window",
            true,
            started.elapsed(),
            format!("IsVisible={visible} Bounds={}", format_rect(&rect)),
        ),
        Err(error) => log.record(
            "controller_state_hidden_window",
            false,
            started.elapsed(),
            error,
        ),
    }

    // 8. CapturePreview while the OS window is hidden.
    let started = Instant::now();
    match capture_preview_png(webview, Duration::from_secs(15)) {
        Ok(bytes) => {
            save_artifact(artifacts, "capture_preview_hidden_window.png", &bytes);
            match parse_png_dimensions(&bytes) {
                Ok((width, height)) => log.record(
                    "capture_preview_hidden_window",
                    true,
                    started.elapsed(),
                    format!("{} bytes, PNG {}x{}", bytes.len(), width, height),
                ),
                Err(error) => log.record(
                    "capture_preview_hidden_window",
                    false,
                    started.elapsed(),
                    format!("{} bytes, invalid PNG: {error}", bytes.len()),
                ),
            }
        }
        Err(error) => log.record(
            "capture_preview_hidden_window",
            false,
            started.elapsed(),
            error,
        ),
    }

    // 9. Show the window.
    let started = Instant::now();
    let show_result = handle
        .get_window(TEST_WINDOW_LABEL)
        .ok_or_else(|| "test window missing".to_owned())
        .and_then(|window| window.show().map_err(|error| error.to_string()));
    match show_result {
        Ok(()) => log.record("show_window", true, started.elapsed(), "window.show()"),
        Err(error) => log.record("show_window", false, started.elapsed(), error),
    }
    thread::sleep(Duration::from_millis(1200));

    // 10. CapturePreview on visible window/child.
    let started = Instant::now();
    match capture_preview_png(webview, Duration::from_secs(15)) {
        Ok(bytes) => {
            save_artifact(artifacts, "capture_preview_visible.png", &bytes);
            match parse_png_dimensions(&bytes) {
                Ok((width, height)) => log.record(
                    "capture_preview_visible",
                    true,
                    started.elapsed(),
                    format!("{} bytes, PNG {}x{}", bytes.len(), width, height),
                ),
                Err(error) => log.record(
                    "capture_preview_visible",
                    false,
                    started.elapsed(),
                    format!("{} bytes, invalid PNG: {error}", bytes.len()),
                ),
            }
        }
        Err(error) => log.record("capture_preview_visible", false, started.elapsed(), error),
    }

    // 11. CDP Page.captureScreenshot while visible.
    let started = Instant::now();
    match cdp_capture_screenshot(webview, Duration::from_secs(15)) {
        Ok(bytes) => {
            save_artifact(artifacts, "cdp_page_capture_screenshot_visible.png", &bytes);
            match parse_png_dimensions(&bytes) {
                Ok((width, height)) => log.record(
                    "cdp_page_capture_screenshot_visible",
                    true,
                    started.elapsed(),
                    format!("{} bytes, PNG {}x{}", bytes.len(), width, height),
                ),
                Err(error) => log.record(
                    "cdp_page_capture_screenshot_visible",
                    false,
                    started.elapsed(),
                    format!("{} bytes, invalid PNG: {error}", bytes.len()),
                ),
            }
        }
        Err(error) => log.record(
            "cdp_page_capture_screenshot_visible",
            false,
            started.elapsed(),
            error,
        ),
    }

    // 12. PrintToPdf via ICoreWebView2_7.
    let started = Instant::now();
    let pdf_path = artifacts.join("print_to_pdf.pdf");
    let _ = std::fs::remove_file(&pdf_path);
    match print_to_pdf(webview, &pdf_path, Duration::from_secs(20)) {
        Ok(succeeded) => match std::fs::read(&pdf_path) {
            Ok(bytes) => {
                let is_pdf = bytes.starts_with(b"%PDF-");
                let head = String::from_utf8_lossy(&bytes[..bytes.len().min(16)]);
                let detail = format!(
                    "handler_success={succeeded} {} bytes head={head:?} path={}",
                    bytes.len(),
                    pdf_path.display()
                );
                if is_pdf && !bytes.is_empty() {
                    log.record("print_to_pdf", true, started.elapsed(), detail);
                } else {
                    log.record(
                        "print_to_pdf",
                        false,
                        started.elapsed(),
                        format!("missing %PDF header: {detail}"),
                    );
                }
            }
            Err(error) => log.record(
                "print_to_pdf",
                false,
                started.elapsed(),
                format!("handler_success={succeeded} but reading PDF failed: {error}"),
            ),
        },
        Err(error) => log.record("print_to_pdf", false, started.elapsed(), error),
    }

    // 13. COM SetBounds + readback, then verify the DOM viewport changed.
    let started = Instant::now();
    let rect_probe = set_controller_bounds(
        webview,
        RECT {
            left: 40,
            top: 30,
            right: 440,
            bottom: 330,
        },
    );
    match rect_probe {
        Ok(readback) => {
            let viewport = probe_inner_width_height(webview);
            let matches = readback.left == 40
                && readback.top == 30
                && readback.right == 440
                && readback.bottom == 330;
            let detail = format!(
                "SetBounds(40,30,440,330) readback={} innerWidth/Height={viewport}",
                format_rect(&readback)
            );
            log.record(
                "com_set_bounds_readback",
                matches,
                started.elapsed(),
                detail,
            );
        }
        Err(error) => log.record("com_set_bounds_readback", false, started.elapsed(), error),
    }

    // 14. Tauri Webview::set_bounds -> COM readback.
    let started = Instant::now();
    let tauri_bounds = tauri::Rect {
        position: tauri::Position::Physical(tauri::PhysicalPosition::new(20, 15)),
        size: tauri::Size::Physical(tauri::PhysicalSize::new(500, 350)),
    };
    match webview.set_bounds(tauri_bounds) {
        Ok(()) => {
            thread::sleep(Duration::from_millis(250));
            match controller_state(webview) {
                Ok((visible, rect)) => log.record(
                    "tauri_webview_set_bounds",
                    true,
                    started.elapsed(),
                    format!(
                        "webview.set_bounds(20,15 500x350) readback={} IsVisible={visible}",
                        format_rect(&rect)
                    ),
                ),
                Err(error) => {
                    log.record("tauri_webview_set_bounds", false, started.elapsed(), error)
                }
            }
        }
        Err(error) => log.record(
            "tauri_webview_set_bounds",
            false,
            started.elapsed(),
            format!("webview.set_bounds failed: {error}"),
        ),
    }

    // 15. COM SetIsVisible(false) + readback.
    let started = Instant::now();
    match set_controller_visible(webview, false) {
        Ok(readback) => {
            let ok = !readback;
            log.record(
                "com_set_is_visible_false",
                ok,
                started.elapsed(),
                format!("SetIsVisible(false) readback={readback}"),
            );
        }
        Err(error) => log.record("com_set_is_visible_false", false, started.elapsed(), error),
    }
    thread::sleep(Duration::from_millis(300));

    // 16. CapturePreview while controller hidden.
    let started = Instant::now();
    match capture_preview_png(webview, Duration::from_secs(15)) {
        Ok(bytes) => {
            save_artifact(artifacts, "capture_preview_hidden_controller.png", &bytes);
            match parse_png_dimensions(&bytes) {
                Ok((width, height)) => log.record(
                    "capture_preview_hidden_controller",
                    true,
                    started.elapsed(),
                    format!("{} bytes, PNG {}x{}", bytes.len(), width, height),
                ),
                Err(error) => log.record(
                    "capture_preview_hidden_controller",
                    false,
                    started.elapsed(),
                    format!("{} bytes, invalid PNG: {error}", bytes.len()),
                ),
            }
        }
        Err(error) => log.record(
            "capture_preview_hidden_controller",
            false,
            started.elapsed(),
            error,
        ),
    }

    // 17. CDP Page.captureScreenshot while controller hidden (alternative to CapturePreview).
    let started = Instant::now();
    match cdp_capture_screenshot(webview, Duration::from_secs(15)) {
        Ok(bytes) => {
            save_artifact(
                artifacts,
                "cdp_capture_screenshot_hidden_controller.png",
                &bytes,
            );
            match parse_png_dimensions(&bytes) {
                Ok((width, height)) => log.record(
                    "cdp_capture_screenshot_hidden_controller",
                    true,
                    started.elapsed(),
                    format!("{} bytes, PNG {}x{}", bytes.len(), width, height),
                ),
                Err(error) => log.record(
                    "cdp_capture_screenshot_hidden_controller",
                    false,
                    started.elapsed(),
                    format!("{} bytes, invalid PNG: {error}", bytes.len()),
                ),
            }
        }
        Err(error) => log.record(
            "cdp_capture_screenshot_hidden_controller",
            false,
            started.elapsed(),
            error,
        ),
    }

    // 18. Tauri webview.show()/hide()/show() visibility readback.
    let started = Instant::now();
    let visibility_roundtrip = (|| {
        webview
            .show()
            .map_err(|error| format!("webview.show: {error}"))?;
        thread::sleep(Duration::from_millis(150));
        let after_show = controller_state(webview)?;
        webview
            .hide()
            .map_err(|error| format!("webview.hide: {error}"))?;
        thread::sleep(Duration::from_millis(150));
        let after_hide = controller_state(webview)?;
        webview
            .show()
            .map_err(|error| format!("webview.show(2): {error}"))?;
        thread::sleep(Duration::from_millis(150));
        let after_show2 = controller_state(webview)?;
        Ok::<String, String>(format!(
            "show->visible={} hide->visible={} show->visible={}",
            after_show.0, after_hide.0, after_show2.0
        ))
    })();
    match visibility_roundtrip {
        Ok(detail) => log.record(
            "tauri_webview_show_hide_visibility",
            true,
            started.elapsed(),
            detail,
        ),
        Err(error) => log.record(
            "tauri_webview_show_hide_visibility",
            false,
            started.elapsed(),
            error,
        ),
    }
    thread::sleep(Duration::from_millis(300));

    // 19. Navigation via Tauri Webview::navigate to a second local page.
    let started = Instant::now();
    let navigation = (|| {
        let url =
            tauri::Url::parse(page2_url).map_err(|error| format!("parse page2 url: {error}"))?;
        webview
            .navigate(url)
            .map_err(|error| format!("webview.navigate failed: {error}"))?;
        let deadline = Instant::now() + Duration::from_secs(15);
        let mut last = String::from("<no probe>");
        while Instant::now() < deadline {
            match cdp_eval_value(
                webview,
                "location.pathname + '|' + document.title",
                Duration::from_secs(5),
            ) {
                Ok(value) => {
                    last = value.to_string();
                    if value
                        .as_str()
                        .is_some_and(|text| text.starts_with("/page2|"))
                    {
                        return Ok::<String, String>(format!("location/title={value}"));
                    }
                }
                Err(error) => last = error,
            }
            thread::sleep(Duration::from_millis(200));
        }
        Err(format!("navigation did not reach /page2: last={last}"))
    })();
    match navigation {
        Ok(detail) => log.record(
            "navigation_tauri_navigate_page2",
            true,
            started.elapsed(),
            detail,
        ),
        Err(error) => log.record(
            "navigation_tauri_navigate_page2",
            false,
            started.elapsed(),
            error,
        ),
    }

    // 19b. Navigate back to page 1 so focus/IME probes target the real input element.
    let started = Instant::now();
    let back_navigation = (|| {
        let url = tauri::Url::parse(&server.url("/"))
            .map_err(|error| format!("parse page1 url: {error}"))?;
        webview
            .navigate(url)
            .map_err(|error| format!("webview.navigate(page1) failed: {error}"))?;
        let deadline = Instant::now() + Duration::from_secs(15);
        let mut last = String::from("<no probe>");
        while Instant::now() < deadline {
            match cdp_eval_value(
                webview,
                "location.pathname + '|' + document.readyState",
                Duration::from_secs(5),
            ) {
                Ok(value) => {
                    last = value.to_string();
                    if value.as_str() == Some("/|complete") {
                        return Ok::<String, String>(format!("location/readyState={value}"));
                    }
                }
                Err(error) => last = error,
            }
            thread::sleep(Duration::from_millis(200));
        }
        Err(format!("navigation did not return to page1: last={last}"))
    })();
    match back_navigation {
        Ok(detail) => log.record("navigation_back_to_page1", true, started.elapsed(), detail),
        Err(error) => log.record("navigation_back_to_page1", false, started.elapsed(), error),
    }

    // 20. Focus: MoveFocus(PROGRAMMATIC) + document.hasFocus().
    let started = Instant::now();
    let focus = (|| {
        let _ = handle
            .get_window(TEST_WINDOW_LABEL)
            .ok_or_else(|| "test window missing".to_owned())?
            .set_focus();
        move_focus_programmatic(webview)?;
        thread::sleep(Duration::from_millis(150));
        let before = cdp_eval_value(webview, "document.hasFocus()", Duration::from_secs(5))?;
        let _ = cdp_eval_value(
            webview,
            "(document.getElementById('name') || {}).focus ? (document.getElementById('name').focus(), 'focused') : 'no-input'",
            Duration::from_secs(5),
        )?;
        let active = cdp_eval_value(
            webview,
            "document.activeElement ? document.activeElement.id || document.activeElement.tagName : 'none'",
            Duration::from_secs(5),
        )?;
        Ok::<String, String>(format!(
            "MoveFocus(PROGRAMMATIC) ok; document.hasFocus={before}; activeElement={active}"
        ))
    })();
    match focus {
        Ok(detail) => log.record("focus_move_focus", true, started.elapsed(), detail),
        Err(error) => log.record("focus_move_focus", false, started.elapsed(), error),
    }

    // 21. IME / text input through CDP Input domain.
    let started = Instant::now();
    let ime = (|| {
        let _ = cdp_eval_value(
            webview,
            "document.getElementById('name') ? document.getElementById('name').value = '' : ''",
            Duration::from_secs(5),
        )?;
        let insert = cdp_call(
            webview,
            "Input.insertText",
            &json!({ "text": "你好" }).to_string(),
            Duration::from_secs(10),
        )?;
        let after_insert = cdp_eval_value(
            webview,
            "document.getElementById('name') ? document.getElementById('name').value : '<no input>'",
            Duration::from_secs(5),
        )?;
        let composition = cdp_call(
            webview,
            "Input.imeSetComposition",
            &json!({ "text": "ni", "selectionStart": 2, "selectionEnd": 2 }).to_string(),
            Duration::from_secs(10),
        );
        let after_composition = cdp_eval_value(
            webview,
            "document.getElementById('name') ? document.getElementById('name').value : '<no input>'",
            Duration::from_secs(5),
        )?;
        let commit = cdp_call(
            webview,
            "Input.insertText",
            &json!({ "text": "你" }).to_string(),
            Duration::from_secs(10),
        );
        let after_commit = cdp_eval_value(
            webview,
            "document.getElementById('name') ? document.getElementById('name').value : '<no input>'",
            Duration::from_secs(5),
        )?;
        let detail = format!(
            "insertText(你好) raw={insert} value={after_insert}; imeSetComposition={composition:?} value={after_composition}; commit={commit:?} value={after_commit}"
        );
        save_text_artifact(artifacts, "cdp_ime_input.txt", &detail);
        if after_insert == json!("你好") {
            Ok::<String, String>(detail)
        } else {
            Err(format!(
                "Input.insertText did not reach the input value: {detail}"
            ))
        }
    })();
    match ime {
        Ok(detail) => log.record("ime_cdp_input", true, started.elapsed(), detail),
        Err(error) => log.record("ime_cdp_input", false, started.elapsed(), error),
    }

    // 22. PermissionRequested event bridge (geolocation on localhost) + deny.
    let started = Instant::now();
    let permission = (|| {
        let (perm_tx, perm_rx) = mpsc::channel::<String>();
        with_controller(
            webview,
            "install_permission_handler",
            move |controller| unsafe {
                let core = controller
                    .CoreWebView2()
                    .map_err(|error| format!("CoreWebView2: {error}"))?;
                let handler =
                    PermissionRequestedEventHandler::create(Box::new(move |_sender, args| {
                        let Some(args) = args else {
                            return Ok(());
                        };
                        let (kind, uri_text, handled) = {
                            let mut kind = COREWEBVIEW2_PERMISSION_KIND::default();
                            args.PermissionKind(&mut kind)?;
                            let mut uri = PWSTR::null();
                            args.Uri(&mut uri)?;
                            let uri_text = if uri.is_null() {
                                String::new()
                            } else {
                                let text = uri.to_string().unwrap_or_default();
                                CoTaskMemFree(Some(uri.0 as _));
                                text
                            };
                            args.SetState(COREWEBVIEW2_PERMISSION_STATE_DENY)?;
                            let handled =
                                match args.cast::<ICoreWebView2PermissionRequestedEventArgs2>() {
                                    Ok(args2) => args2.SetHandled(true).is_ok(),
                                    Err(_) => false,
                                };
                            (kind, uri_text, handled)
                        };
                        let kind_name = if kind == COREWEBVIEW2_PERMISSION_KIND_GEOLOCATION {
                            "geolocation"
                        } else {
                            "other"
                        };
                        let _ = perm_tx.send(format!(
                            "kind={}({kind_name}) uri={uri_text} handled={handled}",
                            kind.0
                        ));
                        Ok(())
                    }));
                let mut token = 0i64;
                core.add_PermissionRequested(&handler, &mut token)
                    .map_err(|error| format!("add_PermissionRequested failed: {error}"))?;
                Ok(())
            },
        )?;
        let _ = cdp_eval_value(
            webview,
            "navigator.geolocation.getCurrentPosition(() => {}, () => {}); 'requested'",
            Duration::from_secs(5),
        )?;
        match perm_rx.recv_timeout(Duration::from_secs(8)) {
            Ok(event) => Ok::<String, String>(format!("PermissionRequested event: {event}")),
            Err(error) => Err(format!("no PermissionRequested event within 8s: {error}")),
        }
    })();
    match permission {
        Ok(detail) => log.record(
            "permission_requested_event",
            true,
            started.elapsed(),
            detail,
        ),
        Err(error) => log.record(
            "permission_requested_event",
            false,
            started.elapsed(),
            error,
        ),
    }

    // 23. Window hidden CDP screenshot observation (residency / background tab).
    let started = Instant::now();
    let window_hidden = (|| {
        let win = handle
            .get_window(TEST_WINDOW_LABEL)
            .ok_or_else(|| "test window missing".to_owned())?;
        win.hide()
            .map_err(|error| format!("window.hide: {error}"))?;
        thread::sleep(Duration::from_millis(400));
        let shot = cdp_capture_screenshot(webview, Duration::from_secs(15));
        let state = controller_state(webview);
        win.show()
            .map_err(|error| format!("window.show: {error}"))?;
        let detail = match (shot, state) {
            (Ok(bytes), Ok((visible, rect))) => {
                let dims = parse_png_dimensions(&bytes)
                    .map(|(w, h)| format!("PNG {w}x{h}"))
                    .unwrap_or_else(|error| format!("invalid PNG: {error}"));
                save_artifact(
                    artifacts,
                    "cdp_capture_screenshot_hidden_window.png",
                    &bytes,
                );
                format!(
                    "window.hide -> CDP capture OK ({} bytes, {dims}); controller IsVisible={visible} Bounds={}",
                    bytes.len(),
                    format_rect(&rect)
                )
            }
            (Err(error), _) => format!("window.hide -> CDP capture failed: {error}"),
            (_, Err(error)) => format!("controller_state failed: {error}"),
        };
        Ok::<String, String>(detail)
    })();
    match window_hidden {
        Ok(detail) => log.record(
            "window_hidden_cdp_screenshot",
            true,
            started.elapsed(),
            detail,
        ),
        Err(error) => log.record(
            "window_hidden_cdp_screenshot",
            false,
            started.elapsed(),
            error,
        ),
    }

    // Used only to keep the server binding alive until the end of the probes.
    let _ = server;
    Ok(())
}

fn probe_inner_width_height(webview: &tauri::Webview) -> String {
    match cdp_eval_value(
        webview,
        "[window.innerWidth, window.innerHeight].join('x')",
        Duration::from_secs(5),
    ) {
        Ok(value) => value.to_string(),
        Err(error) => format!("<probe failed: {error}>"),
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

#[test]
#[ignore = "requires RUN_WEBVIEW2_TESTS=1 on a Windows desktop with WebView2 Runtime"]
fn webview2_child_webview_spike() {
    if std::env::var("RUN_WEBVIEW2_TESTS").as_deref() != Ok("1") {
        eprintln!("[SPIKE] skipped: set RUN_WEBVIEW2_TESTS=1 to run");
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
        .join("spike")
        .join("artifacts");
    std::fs::create_dir_all(&artifacts).expect("create spike artifacts dir");

    let log = Arc::new(ProbeLog::default());
    let outcome_slot: Arc<Mutex<Option<Result<(), String>>>> = Arc::new(Mutex::new(None));
    let finished = Arc::new(AtomicBool::new(false));
    let timed_out = Arc::new(AtomicBool::new(false));
    let spawned = Arc::new(AtomicBool::new(false));

    let log_for_cb = Arc::clone(&log);
    let outcome_for_cb = Arc::clone(&outcome_slot);
    let finished_for_cb = Arc::clone(&finished);
    let timed_out_for_cb = Arc::clone(&timed_out);
    let spawned_for_cb = Arc::clone(&spawned);
    let artifacts_for_cb = artifacts.clone();

    let mut context = tauri::generate_context!();
    // Do not auto-create the production "main" window (devUrl is not running).
    context.config_mut().app.windows.clear();
    let app = tauri::Builder::default()
        .any_thread()
        .build(context)
        .expect("failed to build Tauri test app");

    let exit_code = app.run_return(move |app_handle, event| {
        if let tauri::RunEvent::Ready = event {
            if spawned_for_cb.swap(true, Ordering::SeqCst) {
                return;
            }
            let handle = app_handle.clone();
            let log = Arc::clone(&log_for_cb);
            let outcome_slot = Arc::clone(&outcome_for_cb);
            let finished = Arc::clone(&finished_for_cb);
            let artifacts = artifacts_for_cb.clone();
            thread::spawn(move || {
                let outcome = std::panic::catch_unwind(AssertUnwindSafe(|| {
                    run_spike(&handle, &artifacts, &log)
                }))
                .unwrap_or_else(|payload| Err(format!("panic: {}", panic_message(payload))));
                *outcome_slot.lock().unwrap() = Some(outcome);
                finished.store(true, Ordering::SeqCst);
                handle.exit(0);
            });

            let watchdog_handle = app_handle.clone();
            let watchdog_finished = Arc::clone(&finished_for_cb);
            let watchdog_timed_out = Arc::clone(&timed_out_for_cb);
            let watchdog_log = Arc::clone(&log_for_cb);
            thread::spawn(move || {
                thread::sleep(Duration::from_secs(180));
                if !watchdog_finished.load(Ordering::SeqCst) {
                    eprintln!("[SPIKE] watchdog timeout after 180s; forcing app exit");
                    watchdog_log.record(
                        "watchdog_timeout",
                        false,
                        Duration::from_secs(180),
                        "spike exceeded 180s; forced exit",
                    );
                    watchdog_timed_out.store(true, Ordering::SeqCst);
                    watchdog_handle.exit(2);
                }
            });
        }
    });

    let results = log.results.lock().unwrap().clone();
    let outcome = outcome_slot.lock().unwrap().take();
    let summary = json!({
        "exit_code": exit_code,
        "timed_out": timed_out.load(Ordering::SeqCst),
        "outcome": match &outcome {
            Some(Ok(())) => json!({"ok": true}),
            Some(Err(error)) => json!({"ok": false, "error": error}),
            None => json!({"ok": false, "error": "worker did not run"}),
        },
        "probes": results.iter().map(|probe| json!({
            "name": probe.name,
            "ok": probe.ok,
            "elapsed_ms": probe.elapsed_ms,
            "detail": probe.detail,
        })).collect::<Vec<_>>(),
    });
    save_text_artifact(
        &artifacts,
        "spike_results.json",
        &serde_json::to_string_pretty(&summary).unwrap(),
    );

    assert!(
        !timed_out.load(Ordering::SeqCst),
        "spike timed out (see [SPIKE] watchdog_timeout)"
    );
    match outcome {
        Some(Ok(())) => {}
        Some(Err(error)) => panic!("spike aborted: {error}"),
        None => panic!("spike worker never ran"),
    }

    let required = [
        "webview2_runtime_version",
        "add_child_webview",
        "cdp_runtime_evaluate_1plus1",
        "capture_preview_visible",
        "print_to_pdf",
        "navigation_tauri_navigate_page2",
    ];
    let failed: Vec<String> = required
        .iter()
        .filter_map(|name| results.iter().find(|probe| probe.name == *name))
        .filter(|probe| !probe.ok)
        .map(|probe| format!("{}: {}", probe.name, probe.detail))
        .collect();
    let missing: Vec<&str> = required
        .iter()
        .copied()
        .filter(|name| !results.iter().any(|probe| probe.name == *name))
        .collect();
    assert!(
        missing.is_empty(),
        "required probes were not recorded: {missing:?}"
    );
    assert!(
        failed.is_empty(),
        "required probes failed:\n{}",
        failed.join("\n")
    );
    println!(
        "[SPIKE] CORE PROBES PASSED ({}/{})",
        required.len(),
        required.len()
    );
}
