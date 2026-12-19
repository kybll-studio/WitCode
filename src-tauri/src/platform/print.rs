//! `printPageToPdf`: renders the main webview's print layout to PDF through WebView2 CDP
//! (`Page.printToPDF`, `preferCSSPageSize: true` so `@page` CSS from the renderer defines pages).
//!
//! The Tauri JSON IPC cannot carry raw bytes, so the Rust side returns
//! `{ success: true, dataBase64, mimeType, size }`; `ui/shell/tauriPlatform.ts` decodes it into
//! the contract's `{ success: true, data: ArrayBuffer }`. Failures map to the contract error codes
//! `print_in_progress` / `print_failed` (never a fabricated PDF). Non-Windows builds have no
//! WebView2 CDP print implementation and report the explicit `print_unsupported` error instead of
//! a generic failure.

use std::sync::atomic::{AtomicBool, Ordering};

use base64::engine::general_purpose::STANDARD;
use base64::Engine as _;
use serde_json::{json, Value};
use tauri::AppHandle;

pub const PRINT_IN_PROGRESS: &str = "print_in_progress";
pub const PRINT_FAILED: &str = "print_failed";
/// Explicit result code for builds without a PDF printing implementation (non-Windows).
pub const PRINT_UNSUPPORTED: &str = "print_unsupported";
pub const PDF_MIME_TYPE: &str = "application/pdf";
/// Page size comes from renderer `@page` CSS; backgrounds are included like Electron printToPDF.
pub const PRINT_TO_PDF_PARAMS: &str = r#"{"printBackground":true,"preferCSSPageSize":true}"#;

#[cfg(target_os = "windows")]
const PRINT_CDP_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(20);

/// Cancellation flag shared between the caller and a queued `with_webview` closure / WebView2
/// completion handler.
///
/// In `tauri-runtime-wry`, `with_webview` does not block the dispatch thread until the UI thread
/// runs the closure: it enqueues a user message through the event proxy and returns. A timeout
/// therefore cannot "unqueue" the closure. Cancelling this flag on every exit path lets a late
/// closure skip starting `Page.printToPDF` and lets a late completion callback drop its result.
#[cfg(any(target_os = "windows", test))]
#[derive(Clone, Default)]
struct PrintCancel {
    cancelled: std::sync::Arc<AtomicBool>,
}

#[cfg(any(target_os = "windows", test))]
impl PrintCancel {
    fn cancel(&self) {
        self.cancelled.store(true, Ordering::Release);
    }

    fn is_cancelled(&self) -> bool {
        self.cancelled.load(Ordering::Acquire)
    }
}

/// Completion channel plus cancellation state for one WebView2 CDP print request. Clones may be
/// retained by a queued `with_webview` closure and by the WebView2 completion handler after the
/// dispatch call returns or the caller times out.
#[cfg(any(target_os = "windows", test))]
#[derive(Clone)]
struct PrintRequest {
    sender: std::sync::mpsc::Sender<Result<String, String>>,
    cancel: PrintCancel,
}

#[cfg(any(target_os = "windows", test))]
impl PrintRequest {
    fn is_cancelled(&self) -> bool {
        self.cancel.is_cancelled()
    }

    fn send(&self, result: Result<String, String>) {
        if !self.is_cancelled() {
            let _ = self.sender.send(result);
        }
    }
}

/// Tracks an actual WebView2 `Page.printToPDF` call that is still in flight, including one whose
/// caller already timed out. The outer [`PrintPermit`] is released on timeout so the caller can
/// return promptly, but a retry must not start a second CDP print against the same WebView2 while
/// the timed-out call is still running.
#[cfg(any(target_os = "windows", test))]
static CDP_PRINT_IN_FLIGHT: AtomicBool = AtomicBool::new(false);

#[cfg(any(target_os = "windows", test))]
fn cdp_print_in_flight() -> bool {
    CDP_PRINT_IN_FLIGHT.load(Ordering::Acquire)
}

/// Releases [`CDP_PRINT_IN_FLIGHT`] when the in-flight CDP call completes (or fails to start).
#[cfg(any(target_os = "windows", test))]
struct CdpPrintGuard;

#[cfg(any(target_os = "windows", test))]
impl CdpPrintGuard {
    fn try_acquire() -> Option<Self> {
        CDP_PRINT_IN_FLIGHT
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .ok()
            .map(|_| Self)
    }
}

#[cfg(any(target_os = "windows", test))]
impl Drop for CdpPrintGuard {
    fn drop(&mut self) {
        CDP_PRINT_IN_FLIGHT.store(false, Ordering::Release);
    }
}

/// Serializes concurrent print requests so the second caller gets `print_in_progress`.
#[derive(Debug, Default)]
pub struct PrintGate {
    active: AtomicBool,
}

impl PrintGate {
    pub const fn new() -> Self {
        Self {
            active: AtomicBool::new(false),
        }
    }

    pub fn try_acquire(&self) -> Option<PrintPermit<'_>> {
        self.active
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .ok()
            .map(|_| PrintPermit { gate: self })
    }
}

pub struct PrintPermit<'a> {
    gate: &'a PrintGate,
}

impl Drop for PrintPermit<'_> {
    fn drop(&mut self) {
        self.gate.active.store(false, Ordering::Release);
    }
}

#[cfg(any(target_os = "windows", test))]
static GLOBAL_PRINT_GATE: PrintGate = PrintGate::new();

pub fn print_error(code: &str) -> Value {
    json!({ "success": false, "error": code })
}

/// Decodes the CDP `Page.printToPDF` response JSON into PDF bytes, validating the `%PDF-` magic.
pub fn decode_print_to_pdf_cdp_response(raw: &str) -> Result<Vec<u8>, String> {
    let value: Value = serde_json::from_str(raw)
        .map_err(|error| format!("Page.printToPDF returned invalid JSON: {error}"))?;
    if let Some(error) = value.get("error") {
        return Err(format!("Page.printToPDF CDP error: {error}"));
    }
    let data = value
        .pointer("/result/data")
        .or_else(|| value.pointer("/data"))
        .and_then(Value::as_str)
        .ok_or_else(|| "Page.printToPDF response has no data field".to_owned())?;
    let bytes = STANDARD
        .decode(data.as_bytes())
        .map_err(|error| format!("Page.printToPDF base64 decode failed: {error}"))?;
    if !bytes.starts_with(b"%PDF-") {
        return Err("Page.printToPDF returned data without a PDF header".to_owned());
    }
    Ok(bytes)
}

/// Builds the contract-shaped base64 payload for a successful PDF render.
pub fn pdf_success_result(bytes: &[u8]) -> Value {
    json!({
        "success": true,
        "dataBase64": STANDARD.encode(bytes),
        "mimeType": PDF_MIME_TYPE,
        "size": bytes.len(),
    })
}

/// Runs `printPageToPdf` off the async worker threads (WebView2 CDP waits on the UI thread).
pub async fn print_page_to_pdf(app: &AppHandle) -> Result<Value, String> {
    let app = app.clone();
    tauri::async_runtime::spawn_blocking(move || print_page_to_pdf_blocking(&app))
        .await
        .map_err(|error| format!("printPageToPdf task failed: {error}"))?
}

#[cfg(target_os = "windows")]
fn print_page_to_pdf_blocking(app: &AppHandle) -> Result<Value, String> {
    let app = app.clone();
    Ok(print_page_to_pdf_with_dispatch(
        PRINT_CDP_TIMEOUT,
        move |request| dispatch_main_webview_print(&app, PRINT_TO_PDF_PARAMS, request),
    ))
}

#[cfg(not(target_os = "windows"))]
fn print_page_to_pdf_blocking(_app: &AppHandle) -> Result<Value, String> {
    // No WebView2/CDP implementation exists for this target; fail explicitly instead of
    // reporting a generic `print_failed` that makes a platform limitation look like a render bug.
    Ok(print_error(PRINT_UNSUPPORTED))
}

/// Runs one print under the global single-flight gate with a total timeout budget covering both
/// the WebView2 dispatch enqueue and the CDP completion wait. The dispatch is injected so
/// timeout, cancellation and gate-release behavior can be tested without WebView2.
#[cfg(any(target_os = "windows", test))]
fn print_page_to_pdf_with_dispatch<F>(timeout: std::time::Duration, dispatch: F) -> Value
where
    F: FnOnce(PrintRequest) -> Result<(), String> + Send + 'static,
{
    if cdp_print_in_flight() {
        return print_error(PRINT_IN_PROGRESS);
    }
    let Some(_permit) = GLOBAL_PRINT_GATE.try_acquire() else {
        return print_error(PRINT_IN_PROGRESS);
    };
    match print_with_timeout_budget(timeout, dispatch) {
        Ok(raw) => match decode_print_to_pdf_cdp_response(&raw) {
            Ok(bytes) => pdf_success_result(&bytes),
            Err(error) => {
                eprintln!("witcode: printPageToPdf failed to decode CDP response: {error}");
                print_error(PRINT_FAILED)
            }
        },
        Err(error) => {
            eprintln!("witcode: printPageToPdf failed: {error}");
            print_error(PRINT_FAILED)
        }
    }
}

/// Dispatches the print request on a dedicated thread and waits for completion within `timeout`.
///
/// `AppHandle::with_webview` in `tauri-runtime-wry` enqueues a message for the UI thread
/// (`send_user_message` → proxy event) and returns without waiting for the closure. The detached
/// worker therefore usually exits immediately while the closure (or the WebView2 completion
/// callback) can still run after this function's timeout has expired. On every exit path the
/// shared [`PrintCancel`] flag is set before returning:
///
/// - a queued `with_webview` closure checks `PrintRequest::is_cancelled()` before touching
///   `CoreWebView2`/`CallDevToolsProtocolMethod`, so a late closure does not print against
///   whatever DOM is current;
/// - `PrintRequest::send` drops results once cancelled, so a late completion callback cannot
///   affect a newer call.
///
/// A CDP call that had already started before cancellation cannot be aborted; its completion is
/// ignored and `CDP_PRINT_IN_FLIGHT` makes retries return `print_in_progress` until that call
/// finishes. The timeout budget covers the dispatch enqueue + completion handshake.
#[cfg(any(target_os = "windows", test))]
fn print_with_timeout_budget<F>(timeout: std::time::Duration, dispatch: F) -> Result<String, String>
where
    F: FnOnce(PrintRequest) -> Result<(), String> + Send + 'static,
{
    use std::sync::mpsc::{self, RecvTimeoutError};

    let deadline = std::time::Instant::now() + timeout;
    let (tx, rx) = mpsc::channel::<Result<String, String>>();
    let cancel = PrintCancel::default();
    let request = PrintRequest {
        sender: tx,
        cancel: cancel.clone(),
    };
    let dispatch_request = request.clone();
    let _worker = std::thread::Builder::new()
        .name("witcode-print-dispatch".to_owned())
        .spawn(move || {
            if let Err(error) = dispatch(dispatch_request.clone()) {
                dispatch_request.send(Err(error));
            }
        })
        .map_err(|error| format!("printPageToPdf dispatch thread failed: {error}"))?;
    // Keep only dispatch-side handles alive so a dropped/panicking dispatch surfaces as a
    // disconnected channel instead of waiting for the full timeout.
    drop(request);
    let remaining = deadline.saturating_duration_since(std::time::Instant::now());
    let outcome = match rx.recv_timeout(remaining) {
        Ok(result) => result,
        Err(RecvTimeoutError::Timeout) => Err(format!(
            "Page.printToPDF timed out after {} ms",
            timeout.as_millis()
        )),
        Err(RecvTimeoutError::Disconnected) => {
            Err("Page.printToPDF completion channel disconnected".to_owned())
        }
    };
    // Cancel before returning so any still-queued closure or late completion callback is ignored.
    cancel.cancel();
    outcome
}

#[cfg(target_os = "windows")]
fn dispatch_main_webview_print(
    app: &AppHandle,
    params_json: &str,
    request: PrintRequest,
) -> Result<(), String> {
    use tauri::Manager;
    use webview2_com::CallDevToolsProtocolMethodCompletedHandler;
    use windows_core::PCWSTR;

    fn wide(value: &str) -> Vec<u16> {
        value.encode_utf16().chain(std::iter::once(0)).collect()
    }

    let window = app
        .get_webview_window("main")
        .ok_or_else(|| "main window not found".to_owned())?;
    let request_invoke = request.clone();
    let request_completed = request.clone();
    let method_wide = wide("Page.printToPDF");
    let params_wide = wide(params_json);
    window
        .with_webview(move |platform_webview| {
            if request_invoke.is_cancelled() {
                // The caller already timed out before the queued closure ran; do not start a
                // fresh CDP print against the current DOM.
                return;
            }
            let cdp_guard = match CdpPrintGuard::try_acquire() {
                Some(guard) => guard,
                None => {
                    request_invoke.send(Err(
                        "a previous Page.printToPDF is still in flight".to_owned()
                    ));
                    return;
                }
            };
            let controller = platform_webview.controller();
            let core = match unsafe { controller.CoreWebView2() } {
                Ok(core) => core,
                Err(error) => {
                    drop(cdp_guard);
                    request_invoke.send(Err(format!("CoreWebView2() failed: {error}")));
                    return;
                }
            };
            let handler = CallDevToolsProtocolMethodCompletedHandler::create(Box::new(
                move |result: windows_core::Result<()>, json: String| {
                    let outcome = match result {
                        Ok(()) => Ok(json),
                        Err(error) => Err(format!(
                            "Page.printToPDF completed with HRESULT error: {error}"
                        )),
                    };
                    drop(cdp_guard);
                    request_completed.send(outcome);
                    Ok(())
                },
            ));
            let invocation = unsafe {
                core.CallDevToolsProtocolMethod(
                    PCWSTR::from_raw(method_wide.as_ptr()),
                    PCWSTR::from_raw(params_wide.as_ptr()),
                    &handler,
                )
            };
            if let Err(error) = invocation {
                // The handler was never retained by WebView2; dropping it releases the CDP guard.
                drop(handler);
                request_invoke.send(Err(format!(
                    "CallDevToolsProtocolMethod invocation failed: {error}"
                )));
            }
        })
        .map_err(|error| format!("with_webview failed: {error}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    static PRINT_GLOBAL_TEST_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    fn lock_print_globals() -> std::sync::MutexGuard<'static, ()> {
        PRINT_GLOBAL_TEST_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn encode_pdf(bytes: &[u8]) -> String {
        STANDARD.encode(bytes)
    }

    #[test]
    fn decodes_cdp_result_data_and_top_level_data() {
        let pdf = b"%PDF-1.4\n%fake\n";
        let nested = json!({ "result": { "data": encode_pdf(pdf) } }).to_string();
        assert_eq!(decode_print_to_pdf_cdp_response(&nested).unwrap(), pdf);
        let top_level = json!({ "data": encode_pdf(pdf) }).to_string();
        assert_eq!(decode_print_to_pdf_cdp_response(&top_level).unwrap(), pdf);
    }

    #[test]
    fn rejects_cdp_errors_invalid_json_missing_data_and_non_pdf_bytes() {
        assert!(decode_print_to_pdf_cdp_response(r#"{"error":{"message":"nope"}}"#).is_err());
        assert!(decode_print_to_pdf_cdp_response("not json").is_err());
        assert!(decode_print_to_pdf_cdp_response(r#"{"result":{}}"#).is_err());
        assert!(decode_print_to_pdf_cdp_response(
            &json!({ "result": { "data": "!!not-base64!!" } }).to_string()
        )
        .is_err());
        let not_pdf = json!({ "result": { "data": encode_pdf(b"hello") } }).to_string();
        assert!(decode_print_to_pdf_cdp_response(&not_pdf).is_err());
    }

    #[test]
    fn success_result_carries_base64_mime_and_size() {
        let bytes = b"%PDF-1.7\n";
        let result = pdf_success_result(bytes);
        assert_eq!(result["success"], json!(true));
        assert_eq!(result["mimeType"], json!(PDF_MIME_TYPE));
        assert_eq!(result["size"], json!(bytes.len()));
        assert_eq!(result["dataBase64"], json!(STANDARD.encode(bytes)));
        assert_eq!(
            print_error(PRINT_IN_PROGRESS)["error"],
            json!("print_in_progress")
        );
        assert_eq!(print_error(PRINT_FAILED)["error"], json!("print_failed"));
        assert_eq!(
            print_error(PRINT_UNSUPPORTED)["error"],
            json!("print_unsupported")
        );
        let params: Value = serde_json::from_str(PRINT_TO_PDF_PARAMS).unwrap();
        assert_eq!(
            params,
            json!({ "printBackground": true, "preferCSSPageSize": true })
        );
    }

    #[test]
    fn print_gate_allows_only_one_in_flight_render() {
        let gate = PrintGate::new();
        let first = gate.try_acquire().unwrap();
        assert!(gate.try_acquire().is_none());
        drop(first);
        let second = gate.try_acquire().unwrap();
        assert!(gate.try_acquire().is_none());
        drop(second);
        assert!(gate.try_acquire().is_some());
    }

    #[test]
    fn dispatch_timeout_releases_print_gate_and_next_call_succeeds() {
        use std::sync::mpsc;
        use std::time::{Duration, Instant};

        let _globals = lock_print_globals();

        // 1) A stalled dispatch consumes the timeout budget and returns print_failed; the global
        // single-flight permit is released even though the detached dispatch thread is stuck.
        let (release_tx, release_rx) = mpsc::channel::<()>();
        let (started_tx, started_rx) = mpsc::channel::<()>();
        let started = Instant::now();
        let timed_out =
            print_page_to_pdf_with_dispatch(Duration::from_millis(40), move |_request| {
                let _ = started_tx.send(());
                let _ = release_rx.recv();
                Ok(())
            });
        assert!(started.elapsed() < Duration::from_secs(2));
        assert_eq!(timed_out, print_error(PRINT_FAILED));
        started_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("dispatch must have started");
        let permit = GLOBAL_PRINT_GATE
            .try_acquire()
            .expect("print gate must be released after a dispatch timeout");
        drop(permit);

        // 2) The next call acquires the gate again and succeeds (never `print_in_progress`).
        let pdf = b"%PDF-1.4\n";
        let response = json!({ "result": { "data": STANDARD.encode(pdf) } }).to_string();
        let succeeded =
            print_page_to_pdf_with_dispatch(Duration::from_millis(500), move |request| {
                request.send(Ok(response));
                Ok(())
            });
        assert_eq!(succeeded["success"], json!(true));
        assert_eq!(succeeded["mimeType"], json!(PDF_MIME_TYPE));
        assert_eq!(succeeded["size"], json!(pdf.len()));
        assert_eq!(succeeded["dataBase64"], json!(STANDARD.encode(pdf)));

        // 3) A dispatch error surfaces promptly and releases the gate.
        let failed = print_page_to_pdf_with_dispatch(Duration::from_millis(500), |_request| {
            Err("dispatch failed".to_owned())
        });
        assert_eq!(failed, print_error(PRINT_FAILED));
        assert!(GLOBAL_PRINT_GATE.try_acquire().is_some());

        // 4) Single-flight still holds while a dispatch is in flight, and the gate is released
        // once it completes.
        let (release_tx2, release_rx2) = mpsc::channel::<()>();
        let (started_tx2, started_rx2) = mpsc::channel::<()>();
        let in_flight = std::thread::spawn(move || {
            print_page_to_pdf_with_dispatch(Duration::from_secs(2), move |_request| {
                let _ = started_tx2.send(());
                let _ = release_rx2.recv();
                Ok(())
            })
        });
        started_rx2
            .recv_timeout(Duration::from_secs(2))
            .expect("in-flight dispatch started");
        let concurrent =
            print_page_to_pdf_with_dispatch(Duration::from_millis(50), move |request| {
                request.send(Ok("{}".to_owned()));
                Ok(())
            });
        assert_eq!(concurrent, print_error(PRINT_IN_PROGRESS));
        release_tx2.send(()).unwrap();
        let in_flight_result = in_flight.join().expect("in-flight thread");
        assert_eq!(in_flight_result, print_error(PRINT_FAILED));
        assert!(GLOBAL_PRINT_GATE.try_acquire().is_some());

        // Drain the detached dispatch thread from step 1.
        release_tx.send(()).unwrap();
    }

    #[test]
    fn late_queued_dispatch_after_timeout_is_cancelled_and_ignored() {
        use std::sync::mpsc;
        use std::time::Duration;

        let _globals = lock_print_globals();
        // `with_webview` merely enqueues the closure; model it by retaining the request and
        // running it only after the caller's timeout expired.
        let (queued_tx, queued_rx) = mpsc::channel::<PrintRequest>();
        let timed_out =
            print_page_to_pdf_with_dispatch(Duration::from_millis(40), move |request| {
                queued_tx.send(request).expect("queue request");
                Ok(())
            });
        assert_eq!(timed_out, print_error(PRINT_FAILED));

        let late = queued_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("queued request");
        assert!(late.is_cancelled());
        // A late completion callback can no longer deliver a stale PDF.
        let stale_pdf = b"%PDF-1.4\nstale";
        late.send(Ok(
            json!({ "result": { "data": STANDARD.encode(stale_pdf) } }).to_string(),
        ));

        // A new print succeeds and is never overwritten/corrupted by the stale request.
        let fresh_pdf = b"%PDF-1.7\nfresh";
        let response = json!({ "result": { "data": STANDARD.encode(fresh_pdf) } }).to_string();
        let succeeded =
            print_page_to_pdf_with_dispatch(Duration::from_millis(500), move |request| {
                request.send(Ok(response));
                Ok(())
            });
        assert_eq!(succeeded["success"], json!(true));
        assert_eq!(
            STANDARD
                .decode(succeeded["dataBase64"].as_str().unwrap())
                .unwrap(),
            fresh_pdf
        );
        late.send(Ok(
            json!({ "result": { "data": STANDARD.encode(b"%PDF-1.4\nlate") } }).to_string(),
        ));
        assert_eq!(
            STANDARD
                .decode(succeeded["dataBase64"].as_str().unwrap())
                .unwrap(),
            fresh_pdf
        );
    }

    #[test]
    fn in_flight_cdp_print_blocks_retry_until_completion() {
        use std::time::Duration;

        let _globals = lock_print_globals();
        let in_flight = CdpPrintGuard::try_acquire().expect("cdp guard available");
        let busy = print_page_to_pdf_with_dispatch(Duration::from_millis(100), |_request| Ok(()));
        assert_eq!(busy, print_error(PRINT_IN_PROGRESS));
        assert!(
            GLOBAL_PRINT_GATE.try_acquire().is_some(),
            "gate must not be consumed while CDP is still in flight"
        );
        drop(in_flight);

        let pdf = b"%PDF-1.5\n";
        let response = json!({ "result": { "data": STANDARD.encode(pdf) } }).to_string();
        let succeeded =
            print_page_to_pdf_with_dispatch(Duration::from_millis(500), move |request| {
                request.send(Ok(response));
                Ok(())
            });
        assert_eq!(succeeded["success"], json!(true));
        assert_eq!(succeeded["size"], json!(pdf.len()));
    }
}
