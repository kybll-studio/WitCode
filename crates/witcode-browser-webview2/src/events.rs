//! Pure mappings from WebView2 numeric event enums to stable, testable names.
//!
//! The numeric values come from `webview2-com-sys 0.39.1` (`COREWEBVIEW2_PERMISSION_KIND`,
//! `COREWEBVIEW2_PROCESS_FAILED_KIND`, `COREWEBVIEW2_PROCESS_FAILED_REASON`).

use witcode_browser::url_policy::{frame_guard, subresource_allowed, NavigationVerdict, UrlPolicy};

/// Decision for a main-frame `NavigationStarting` event.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MainFrameNavigationDecision {
    pub url: String,
    pub is_redirect: bool,
    pub cancelled: bool,
    /// Read failure (fail-closed: the navigation is cancelled and the error is reported).
    pub error: Option<String>,
}

/// Decision for a subframe `FrameNavigationStarting` event.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FrameNavigationDecision {
    pub url: String,
    pub cancelled: bool,
    /// Read failure (fail-closed: the frame navigation is cancelled and the error is reported).
    pub error: Option<String>,
}

/// Whether a main-frame URL is admitted by both the frame guard and the tab URL policy. Signed
/// preview grants are refused here because the B1 embedded browser does not host previews.
pub fn main_frame_navigation_allowed(policy: &UrlPolicy, uri: &str, now_unix_secs: u64) -> bool {
    if uri.trim().eq_ignore_ascii_case("about:blank") {
        return true;
    }
    if frame_guard(uri, true).is_some() {
        return false;
    }
    matches!(
        policy.check_navigation(uri, now_unix_secs),
        Ok(NavigationVerdict::Web { .. })
    )
}

/// Evaluates a main-frame `NavigationStarting` event fail-closed: any argument read failure
/// cancels the navigation and reports the reason while preserving the (possibly empty) URL.
pub fn evaluate_main_frame_navigation(
    uri: Result<String, String>,
    is_redirect: Result<bool, String>,
    policy: &UrlPolicy,
    now_unix_secs: u64,
) -> MainFrameNavigationDecision {
    let uri = match uri {
        Ok(uri) => uri,
        Err(error) => {
            return MainFrameNavigationDecision {
                url: String::new(),
                is_redirect: false,
                cancelled: true,
                error: Some(format!("read NavigationStarting Uri failed: {error}")),
            }
        }
    };
    let is_redirect = match is_redirect {
        Ok(flag) => flag,
        Err(error) => {
            return MainFrameNavigationDecision {
                url: uri,
                is_redirect: false,
                cancelled: true,
                error: Some(format!(
                    "read NavigationStarting IsRedirected failed: {error}"
                )),
            }
        }
    };
    let cancelled = !main_frame_navigation_allowed(policy, &uri, now_unix_secs);
    MainFrameNavigationDecision {
        url: uri,
        is_redirect,
        cancelled,
        error: None,
    }
}

/// Evaluates a subframe `FrameNavigationStarting` event with the library's frame guard.
pub fn evaluate_frame_navigation(uri: Result<String, String>) -> FrameNavigationDecision {
    match uri {
        Ok(url) => {
            let cancelled = frame_guard(&url, false).is_some();
            FrameNavigationDecision {
                url,
                cancelled,
                error: None,
            }
        }
        Err(error) => FrameNavigationDecision {
            url: String::new(),
            cancelled: true,
            error: Some(format!("read FrameNavigationStarting Uri failed: {error}")),
        },
    }
}

/// Applies the fail-closed cancel flag and surfaces any COM setter failure.
pub fn enforce_cancel<F>(cancelled: bool, set_cancel: F) -> Result<(), String>
where
    F: FnOnce(bool) -> Result<(), String>,
{
    if !cancelled {
        return Ok(());
    }
    set_cancel(true).map_err(|error| format!("SetCancel(true) failed: {error}"))
}

/// Decides whether a `WebResourceRequested` network request must be blocked (fail-closed).
///
/// Returns `Some(reason)` when the request must be answered with a local 403 response, or `None`
/// when WebView2 may continue with the network request. Read failures block the request. Every
/// request first passes the sub-resource allow-list ([`subresource_allowed`]): credential-free
/// `http:`/`https:`, `data:`, valid `blob:` URLs, `about:blank`/`about:srcdoc`, and
/// credential-free `ws:`/`wss:` WebSocket endpoints (WebView2 reports WebSocket handshakes as
/// `COREWEBVIEW2_WEB_RESOURCE_CONTEXT_WEBSOCKET`). Requests reported in the `DOCUMENT` resource
/// context are then restricted to the subframe navigation guard ([`frame_guard`] with
/// `is_main_frame = false`), so WebView2 may report subframe navigations (including `data:`,
/// `blob:` and `about:srcdoc` frames) as `DOCUMENT` without them being mis-blocked, while
/// WebSocket URLs can never be loaded as documents. Main-frame navigation is enforced fail-closed
/// by `NavigationStarting` ([`evaluate_main_frame_navigation`], where `SetCancel` failures are
/// fatal), which rejects `data:`, `blob:`, `about:srcdoc`, credentialed URLs, `file:` and every
/// non-http(s) scheme; `policy` and `now_unix_secs` are retained only for signature compatibility.
pub fn resource_request_refusal(
    uri: Result<String, String>,
    is_document: Result<bool, String>,
    _policy: &UrlPolicy,
    _now_unix_secs: u64,
) -> Option<String> {
    let uri = match uri {
        Ok(uri) => uri,
        Err(error) => return Some(format!("read WebResourceRequested Uri failed: {error}")),
    };
    let is_document = match is_document {
        Ok(is_document) => is_document,
        Err(error) => {
            return Some(format!(
                "read WebResourceRequested ResourceContext failed: {error}"
            ))
        }
    };
    if !subresource_allowed(&uri) {
        return Some("subresource URL refused by browser URL policy".to_owned());
    }
    if is_document && frame_guard(&uri, false).is_some() {
        return Some("document URL refused by browser URL policy".to_owned());
    }
    None
}

/// Human-readable/contract permission key for a `COREWEBVIEW2_PERMISSION_KIND` value.
pub fn permission_kind_name(kind: i32) -> &'static str {
    match kind {
        0 => "unknown",
        1 => "microphone",
        2 => "camera",
        3 => "geolocation",
        4 => "notifications",
        5 => "other-sensors",
        6 => "clipboard-read",
        7 => "multiple-automatic-downloads",
        8 => "file-read-write",
        9 => "autoplay",
        10 => "local-fonts",
        11 => "midi-sysex",
        12 => "window-management",
        _ => "unknown",
    }
}

/// Mapping from a WebView2 permission kind to the contract's site permission name and optional
/// media type hint.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ContractPermission {
    pub permission: &'static str,
    pub media_type: Option<&'static str>,
}

/// Single source of truth for `COREWEBVIEW2_PERMISSION_KIND` → contract `permission`.
///
/// Camera and microphone both map to `media` (with `media_type` audio/video) because the site
/// permission settings page and `PermissionStore` use the `media` key for both. Kinds the
/// contract cannot represent (other sensors, automatic downloads, file read/write, autoplay,
/// local fonts, MIDI sysex, window management, unknown) return `None` and are denied
/// synchronously without a prompt.
pub fn contract_permission_for_kind(kind: i32) -> Option<ContractPermission> {
    match kind {
        1 => Some(ContractPermission {
            permission: "media",
            media_type: Some("audio"),
        }),
        2 => Some(ContractPermission {
            permission: "media",
            media_type: Some("video"),
        }),
        3 => Some(ContractPermission {
            permission: "geolocation",
            media_type: None,
        }),
        4 => Some(ContractPermission {
            permission: "notifications",
            media_type: None,
        }),
        6 => Some(ContractPermission {
            permission: "clipboard-read",
            media_type: None,
        }),
        _ => None,
    }
}

/// Whether the permission kind is one the contract can represent as a site permission.
pub fn permission_kind_is_supported(kind: i32) -> bool {
    contract_permission_for_kind(kind).is_some()
}

/// Decision for a `PermissionRequested` COM event before any deferral is taken.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PermissionRequestPlan {
    /// Supported kind: hold a deferral and emit `PermissionRequested` with an engine request id.
    Deferral {
        kind: i32,
        permission: &'static str,
        uri: String,
        is_user_initiated: bool,
    },
    /// Deny immediately without holding a deferral. `failure` is `Some` when a COM argument read
    /// failed (reported as an interception failure); unsupported kinds have no failure.
    DenyImmediate {
        kind: i32,
        permission: &'static str,
        uri: String,
        is_user_initiated: bool,
        failure: Option<String>,
    },
}

/// Plans a permission request fail-closed: any kind that cannot be read or mapped, or any failed
/// URI read, is denied synchronously. `is_user_initiated` read failures default to `false`
/// (audit-only; never used to relax policy).
pub fn plan_permission_request(
    kind: Result<i32, String>,
    uri: Result<String, String>,
    is_user_initiated: Result<bool, String>,
) -> PermissionRequestPlan {
    let kind = match kind {
        Ok(kind) => kind,
        Err(error) => {
            return PermissionRequestPlan::DenyImmediate {
                kind: 0,
                permission: "unknown",
                uri: uri.unwrap_or_default(),
                is_user_initiated: is_user_initiated.unwrap_or(false),
                failure: Some(format!("read PermissionKind failed: {error}")),
            }
        }
    };
    let permission = permission_kind_name(kind);
    let uri = match uri {
        Ok(uri) => uri,
        Err(error) => {
            return PermissionRequestPlan::DenyImmediate {
                kind,
                permission,
                uri: String::new(),
                is_user_initiated: is_user_initiated.unwrap_or(false),
                failure: Some(format!("read PermissionRequested Uri failed: {error}")),
            }
        }
    };
    let is_user_initiated = is_user_initiated.unwrap_or(false);
    if contract_permission_for_kind(kind).is_some() {
        PermissionRequestPlan::Deferral {
            kind,
            permission,
            uri,
            is_user_initiated,
        }
    } else {
        PermissionRequestPlan::DenyImmediate {
            kind,
            permission,
            uri,
            is_user_initiated,
            failure: None,
        }
    }
}

pub const DOWNLOAD_STATE_IN_PROGRESS: i32 = 0;
pub const DOWNLOAD_STATE_INTERRUPTED: i32 = 1;
pub const DOWNLOAD_STATE_COMPLETED: i32 = 2;
pub const DOWNLOAD_INTERRUPT_REASON_USER_CANCELED: i32 = 26;
/// Minimum interval between throttled byte-progress events.
pub const DOWNLOAD_PROGRESS_MIN_INTERVAL_MS: u64 = 200;

/// Name of a `COREWEBVIEW2_DOWNLOAD_INTERRUPT_REASON_*` value (logs / `DownloadProgress`).
pub fn download_interrupt_reason_name(reason: i32) -> &'static str {
    match reason {
        0 => "none",
        1 => "file-failed",
        2 => "file-access-denied",
        3 => "file-no-space",
        4 => "file-name-too-long",
        5 => "file-too-large",
        6 => "file-malicious",
        7 => "file-transient-error",
        8 => "file-blocked-by-policy",
        9 => "file-security-check-failed",
        10 => "file-too-short",
        11 => "file-hash-mismatch",
        12 => "network-failed",
        13 => "network-timeout",
        14 => "network-disconnected",
        15 => "network-server-down",
        16 => "network-invalid-request",
        17 => "server-failed",
        18 => "server-no-range",
        19 => "server-bad-content",
        20 => "server-unauthorized",
        21 => "server-certificate-problem",
        22 => "server-forbidden",
        23 => "server-unexpected-response",
        24 => "server-content-length-mismatch",
        25 => "server-cross-origin-redirect",
        26 => "user-canceled",
        27 => "user-shutdown",
        28 => "user-paused",
        29 => "download-process-crashed",
        _ => "unknown",
    }
}

/// Terminal/progress flags derived from a WebView2 download state and interrupt reason.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DownloadProgressStatus {
    pub complete: bool,
    pub canceled: bool,
    pub interrupted: Option<String>,
}

impl DownloadProgressStatus {
    pub fn is_terminal(&self) -> bool {
        self.complete || self.canceled || self.interrupted.is_some()
    }
}

/// Maps WebView2 download state/interrupt reason (plus whether this engine requested
/// cancellation) to `DownloadProgress` flags. A cancelled download is reported as `canceled`
/// when WebView2 reports `INTERRUPTED` with `USER_CANCELED` or after our own `Cancel()`.
pub fn download_progress_status(
    state: i32,
    interrupt_reason: i32,
    cancel_requested: bool,
) -> DownloadProgressStatus {
    match state {
        DOWNLOAD_STATE_COMPLETED => DownloadProgressStatus {
            complete: true,
            canceled: false,
            interrupted: None,
        },
        DOWNLOAD_STATE_INTERRUPTED => {
            if cancel_requested || interrupt_reason == DOWNLOAD_INTERRUPT_REASON_USER_CANCELED {
                DownloadProgressStatus {
                    complete: false,
                    canceled: true,
                    interrupted: None,
                }
            } else {
                DownloadProgressStatus {
                    complete: false,
                    canceled: false,
                    interrupted: Some(download_interrupt_reason_name(interrupt_reason).to_owned()),
                }
            }
        }
        _ => DownloadProgressStatus {
            complete: false,
            canceled: false,
            interrupted: None,
        },
    }
}

/// Whether a byte-progress event should be pushed: terminal states always emit; otherwise the
/// first event emits and subsequent ones are throttled to one per `DOWNLOAD_PROGRESS_MIN_INTERVAL_MS`.
pub fn should_emit_download_progress(
    last_emit_ms: Option<u64>,
    now_ms: u64,
    terminal: bool,
) -> bool {
    terminal
        || last_emit_ms
            .is_none_or(|last| now_ms.saturating_sub(last) >= DOWNLOAD_PROGRESS_MIN_INTERVAL_MS)
}

/// Derives a suggested download filename from WebView2's default `ResultFilePath` or the
/// `Content-Disposition` header. Only the filename component is returned; sanitization still
/// happens in `DownloadManager`.
pub fn suggested_download_name(result_path: &str, content_disposition: &str) -> String {
    if let Some(name) = file_name_from_path(result_path) {
        return name;
    }
    if let Some(name) = file_name_from_content_disposition(content_disposition) {
        return name;
    }
    "download".to_owned()
}

fn file_name_from_path(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let segment = trimmed
        .rsplit(['/', '\\'])
        .next()
        .unwrap_or_default()
        .trim();
    if segment.is_empty() || segment == "." || segment == ".." {
        None
    } else {
        Some(segment.to_owned())
    }
}

fn file_name_from_content_disposition(raw: &str) -> Option<String> {
    let mut plain = None;
    let mut extended = None;
    for part in raw.split(';') {
        let part = part.trim();
        let Some((key, value)) = part.split_once('=') else {
            continue;
        };
        let key = key.trim();
        if key.eq_ignore_ascii_case("filename*") {
            if let Some(decoded) = decode_rfc5987(value) {
                extended = Some(decoded);
            }
        } else if key.eq_ignore_ascii_case("filename") {
            let value = unquote(value.trim());
            if !value.is_empty() {
                plain = Some(value.to_owned());
            }
        }
    }
    extended.or(plain)
}

fn unquote(value: &str) -> &str {
    if value.len() >= 2 {
        let bytes = value.as_bytes();
        let first = bytes[0];
        let last = bytes[bytes.len() - 1];
        if (first == b'"' && last == b'"') || (first == b'\'' && last == b'\'') {
            return &value[1..value.len() - 1];
        }
    }
    value
}

fn decode_rfc5987(value: &str) -> Option<String> {
    let value = value.trim();
    let encoded = match value.split_once('\'') {
        Some((charset, rest)) => {
            let (_language, encoded) = rest.split_once('\'')?;
            if !charset.eq_ignore_ascii_case("utf-8") && !charset.eq_ignore_ascii_case("utf8") {
                return None;
            }
            encoded
        }
        None => value,
    };
    let bytes = encoded.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'%' {
            if index + 2 >= bytes.len() {
                return None;
            }
            let high = hex_value(bytes[index + 1])?;
            let low = hex_value(bytes[index + 2])?;
            out.push((high << 4) | low);
            index += 3;
        } else {
            out.push(bytes[index]);
            index += 1;
        }
    }
    let decoded = String::from_utf8(out).ok()?;
    let trimmed = decoded.trim();
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed.to_owned())
    }
}

fn hex_value(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

pub fn process_failed_kind_name(kind: i32) -> &'static str {
    match kind {
        0 => "unknown",
        1 => "render-process-exited",
        2 => "render-process-unresponsive",
        3 => "frame-render-process-exited",
        4 => "utility-process-exited",
        5 => "sandbox-helper-process-exited",
        6 => "gpu-process-exited",
        7 => "ppapi-plugin-process-exited",
        8 => "ppapi-plugin-process-unresponsive",
        9 => "render-process-exited-abnormally",
        _ => "unknown",
    }
}

/// Normalized outcome of `NavigationCompleted`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct NavigationOutcome {
    pub success: bool,
    pub http_status: Option<u16>,
    pub web_error_status: i32,
}

impl NavigationOutcome {
    pub fn failure_name(&self) -> Option<&'static str> {
        if self.success {
            return None;
        }
        Some(match self.web_error_status {
            0 => "unknown",
            2 => "certificate-expired",
            4 => "certificate-revoked",
            5 => "certificate-invalid",
            6 => "server-unreachable",
            7 => "timeout",
            9 => "connection-aborted",
            10 => "connection-reset",
            11 => "disconnected",
            12 => "cannot-connect",
            13 => "host-name-not-resolved",
            14 => "operation-canceled",
            15 => "redirect-failed",
            16 => "unexpected-error",
            _ => "unknown",
        })
    }
}

pub fn navigation_outcome(
    success: bool,
    http_status: i32,
    web_error_status: i32,
) -> NavigationOutcome {
    NavigationOutcome {
        success,
        http_status: u16::try_from(http_status).ok().filter(|s| *s > 0),
        web_error_status,
    }
}

/// Combines `NavigationCompleted` argument reads. Required reads (`IsSuccess`, `WebErrorStatus`)
/// failing yield `None` plus an error description; an unreadable optional `HttpStatusCode` is
/// reported but still yields the outcome with an unknown HTTP status (0). Errors are meant to be
/// surfaced as non-fatal `InterceptionFailed` events.
pub fn navigation_outcome_from_reads(
    is_success: Result<bool, String>,
    web_error_status: Result<i32, String>,
    http_status: Result<i32, String>,
) -> (Option<NavigationOutcome>, Vec<String>) {
    let mut errors = Vec::new();
    let success = match is_success {
        Ok(value) => value,
        Err(error) => {
            errors.push(format!(
                "read NavigationCompleted IsSuccess failed: {error}"
            ));
            return (None, errors);
        }
    };
    let web_error_status = match web_error_status {
        Ok(value) => value,
        Err(error) => {
            errors.push(format!(
                "read NavigationCompleted WebErrorStatus failed: {error}"
            ));
            return (None, errors);
        }
    };
    let http_status = match http_status {
        Ok(value) => value,
        Err(error) => {
            errors.push(format!(
                "read NavigationCompleted HttpStatusCode failed: {error}"
            ));
            0
        }
    };
    (
        Some(navigation_outcome(success, http_status, web_error_status)),
        errors,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn permission_kind_names_match_binding_values() {
        assert_eq!(permission_kind_name(0), "unknown");
        assert_eq!(permission_kind_name(1), "microphone");
        assert_eq!(permission_kind_name(2), "camera");
        assert_eq!(permission_kind_name(3), "geolocation");
        assert_eq!(permission_kind_name(4), "notifications");
        assert_eq!(permission_kind_name(5), "other-sensors");
        assert_eq!(permission_kind_name(6), "clipboard-read");
        assert_eq!(permission_kind_name(8), "file-read-write");
        assert_eq!(permission_kind_name(99), "unknown");
        assert!(permission_kind_is_supported(3));
        assert!(permission_kind_is_supported(6));
        assert!(!permission_kind_is_supported(8));
        assert!(!permission_kind_is_supported(0));
    }

    #[test]
    fn process_failed_kinds_map_to_stable_names() {
        assert_eq!(process_failed_kind_name(1), "render-process-exited");
        assert_eq!(process_failed_kind_name(6), "gpu-process-exited");
        assert_eq!(process_failed_kind_name(42), "unknown");
    }

    #[test]
    fn navigation_outcome_reports_failure_names() {
        let ok = navigation_outcome(true, 200, 0);
        assert!(ok.success);
        assert_eq!(ok.http_status, Some(200));
        assert_eq!(ok.failure_name(), None);

        let cancelled = navigation_outcome(false, 0, 14);
        assert!(!cancelled.success);
        assert_eq!(cancelled.http_status, None);
        assert_eq!(cancelled.failure_name(), Some("operation-canceled"));

        let negative_status = navigation_outcome(false, -1, 7);
        assert_eq!(negative_status.http_status, None);
        assert_eq!(negative_status.failure_name(), Some("timeout"));
    }

    #[test]
    fn navigation_completed_read_failures_are_classified_without_dropping_http_status() {
        let (outcome, errors) = navigation_outcome_from_reads(Ok(true), Ok(0), Ok(204));
        assert_eq!(errors, Vec::<String>::new());
        assert_eq!(
            outcome,
            Some(NavigationOutcome {
                success: true,
                http_status: Some(204),
                web_error_status: 0,
            })
        );

        let (outcome, errors) =
            navigation_outcome_from_reads(Ok(false), Ok(7), Err("E_FAIL".to_owned()));
        assert!(errors
            .iter()
            .any(|error| error.contains("HttpStatusCode") && error.contains("E_FAIL")));
        assert_eq!(
            outcome,
            Some(NavigationOutcome {
                success: false,
                http_status: None,
                web_error_status: 7,
            })
        );

        let (outcome, errors) =
            navigation_outcome_from_reads(Err("E_FAIL".to_owned()), Ok(0), Ok(200));
        assert!(outcome.is_none());
        assert!(errors
            .iter()
            .any(|error| error.contains("IsSuccess") && error.contains("E_FAIL")));

        let (outcome, errors) =
            navigation_outcome_from_reads(Ok(true), Err("E_FAIL".to_owned()), Ok(200));
        assert!(outcome.is_none());
        assert!(errors
            .iter()
            .any(|error| error.contains("WebErrorStatus") && error.contains("E_FAIL")));
    }

    #[test]
    fn main_frame_navigation_read_failures_cancel_and_report_error() {
        let policy = UrlPolicy::default();
        let uri_failed =
            evaluate_main_frame_navigation(Err("COM error".to_owned()), Ok(false), &policy, 0);
        assert!(uri_failed.cancelled);
        assert_eq!(uri_failed.url, "");
        assert!(uri_failed
            .error
            .as_deref()
            .unwrap_or_default()
            .contains("Uri failed"));

        let redirect_failed = evaluate_main_frame_navigation(
            Ok("https://example.com/".to_owned()),
            Err("COM error".to_owned()),
            &policy,
            0,
        );
        assert!(redirect_failed.cancelled);
        assert_eq!(redirect_failed.url, "https://example.com/");
        assert!(redirect_failed
            .error
            .as_deref()
            .unwrap_or_default()
            .contains("IsRedirected failed"));

        let allowed = evaluate_main_frame_navigation(
            Ok("https://example.com/".to_owned()),
            Ok(true),
            &policy,
            0,
        );
        assert!(!allowed.cancelled);
        assert_eq!(allowed.error, None);
        assert!(allowed.is_redirect);

        for refused in [
            "file:///C:/Windows/win.ini",
            "witcode-html://1.aa.bb/x",
            "https://user:pass@example.com/",
            "javascript:alert(1)",
            "chrome://settings",
            "about:srcdoc",
            "data:text/html,hi",
            "blob:https://example.com/1234",
            "wss://example.com/socket",
        ] {
            let decision =
                evaluate_main_frame_navigation(Ok(refused.to_owned()), Ok(false), &policy, 0);
            assert!(decision.cancelled, "{refused} should be cancelled");
            assert_eq!(decision.error, None);
        }
        assert!(
            !evaluate_main_frame_navigation(Ok("about:blank".to_owned()), Ok(false), &policy, 0)
                .cancelled
        );
    }

    #[test]
    fn frame_navigation_uses_frame_guard_and_cancels_on_read_failure() {
        let read_failed = evaluate_frame_navigation(Err("COM error".to_owned()));
        assert!(read_failed.cancelled);
        assert!(read_failed.error.is_some());

        for allowed in [
            "https://example.com/frame",
            "http://127.0.0.1:8080/frame",
            "about:blank",
            "about:srcdoc",
            "ABOUT:SRCDOC",
            "data:text/html,hi",
            "blob:https://example.com/1234",
            "blob:null/1234",
        ] {
            let decision = evaluate_frame_navigation(Ok(allowed.to_owned()));
            assert!(!decision.cancelled, "{allowed} should be allowed");
            assert_eq!(decision.error, None);
        }
        for refused in [
            "file:///C:/Windows/win.ini",
            "witcode-html://1.aa.bb/x",
            "https://user:pass@example.com/",
            "chrome://settings",
            "chrome-extension://abcdef/popup.html",
            "chrome-untrusted://x/frame",
            "devtools://devtools/bundled/inspector.html",
            "view-source:https://example.com/",
            "custom-scheme://host/frame",
            "javascript:alert(1)",
            "blob:https://user:pass@example.com/1234",
            "blob:chrome-extension://id/1234",
            "ws://127.0.0.1:8080/socket",
            "wss://example.com/socket",
            "about:srcdoc/extra",
            "about:blank#fragment",
        ] {
            let decision = evaluate_frame_navigation(Ok(refused.to_owned()));
            assert!(decision.cancelled, "{refused} should be cancelled");
            assert_eq!(decision.error, None);
        }
    }

    #[test]
    fn resource_requests_use_subresource_and_frame_guards_and_fail_closed() {
        let policy = UrlPolicy::default();
        for allowed in [
            "https://example.com/app.js",
            "http://127.0.0.1:8080/style.css",
            "data:text/plain,hello",
            "blob:https://example.com/1234",
            "blob:null/1234",
            "about:srcdoc",
            "ws://127.0.0.1:8080/socket",
            "wss://example.com/socket",
        ] {
            assert_eq!(
                resource_request_refusal(Ok(allowed.to_owned()), Ok(false), &policy, 0),
                None,
                "{allowed} should be allowed as a sub-resource"
            );
        }
        for allowed in [
            "https://example.com/",
            "http://127.0.0.1:8080/page",
            "about:blank",
            "about:srcdoc",
            "data:text/html,hello",
            "blob:https://example.com/1234",
        ] {
            assert_eq!(
                resource_request_refusal(Ok(allowed.to_owned()), Ok(true), &policy, 0),
                None,
                "{allowed} should be allowed as a document"
            );
        }
        for refused in [
            "file:///C:/Windows/win.ini",
            "witcode-html://1.aa.bb/x",
            "blob:file:///C:/secret.png",
            "chrome://settings",
            "chrome-extension://abcdef/x.js",
            "chrome-untrusted://x/y.js",
            "devtools://devtools/bundled/inspector.html",
            "custom-scheme://host/x.js",
            "javascript:alert(1)",
            "https://user:pass@example.com/",
            "https://user:pass@example.com/app.js",
            "blob:https://user:pass@example.com/1234",
            "blob:chrome-extension://id/x",
            "wss://user:pass@example.com/socket",
            "ws://example.com%40evil.example/socket",
            "ws:///socket",
            "blob:ws://example.com/socket",
        ] {
            assert!(
                resource_request_refusal(Ok(refused.to_owned()), Ok(false), &policy, 0).is_some(),
                "{refused} should be refused as a sub-resource"
            );
        }
        for refused in [
            "file:///C:/Windows/win.ini",
            "witcode-html://1.aa.bb/x",
            "https://user:pass@example.com/",
            "javascript:alert(1)",
            "chrome://settings",
            "chrome-extension://abcdef/popup.html",
            "chrome-untrusted://x/page",
            "custom-scheme://host/page",
            "blob:file:///C:/secret.png",
            "blob:https://user:pass@example.com/1234",
            "blob:chrome-extension://id/1234",
            "ws://127.0.0.1:8080/socket",
            "wss://example.com/socket",
            "about:srcdoc/extra",
        ] {
            assert!(
                resource_request_refusal(Ok(refused.to_owned()), Ok(true), &policy, 0).is_some(),
                "{refused} should be refused as a document"
            );
        }
        assert!(
            resource_request_refusal(Err("COM error".to_owned()), Ok(false), &policy, 0)
                .is_some_and(|reason| reason.contains("Uri failed"))
        );
        assert!(resource_request_refusal(
            Ok("https://example.com/".to_owned()),
            Err("COM error".to_owned()),
            &policy,
            0
        )
        .is_some_and(|reason| reason.contains("ResourceContext failed")));
    }

    #[test]
    fn enforce_cancel_invokes_setter_only_when_cancelled_and_propagates_failure() {
        let mut called = Vec::new();
        enforce_cancel(false, |value| {
            called.push(value);
            Ok(())
        })
        .unwrap();
        assert!(called.is_empty());

        enforce_cancel(true, |value| {
            called.push(value);
            Ok(())
        })
        .unwrap();
        assert_eq!(called, vec![true]);

        let error = enforce_cancel(true, |_| Err("E_FAIL".to_owned())).unwrap_err();
        assert!(error.contains("SetCancel"));
    }

    #[test]
    fn contract_permission_mapping_merges_media_and_rejects_unmapped_kinds() {
        assert_eq!(
            contract_permission_for_kind(1),
            Some(ContractPermission {
                permission: "media",
                media_type: Some("audio"),
            })
        );
        assert_eq!(
            contract_permission_for_kind(2),
            Some(ContractPermission {
                permission: "media",
                media_type: Some("video"),
            })
        );
        for (kind, permission) in [
            (3, "geolocation"),
            (4, "notifications"),
            (6, "clipboard-read"),
        ] {
            assert_eq!(
                contract_permission_for_kind(kind),
                Some(ContractPermission {
                    permission,
                    media_type: None,
                })
            );
            assert!(permission_kind_is_supported(kind));
        }
        for kind in [0, 5, 7, 8, 9, 10, 11, 12, 99, -1] {
            assert_eq!(contract_permission_for_kind(kind), None, "kind {kind}");
            assert!(!permission_kind_is_supported(kind), "kind {kind}");
        }
        assert_eq!(permission_kind_name(11), "midi-sysex");
    }

    #[test]
    fn permission_plan_defers_supported_kinds_and_denies_failures_synchronously() {
        assert_eq!(
            plan_permission_request(Ok(4), Ok("http://127.0.0.1:8080/".to_owned()), Ok(true)),
            PermissionRequestPlan::Deferral {
                kind: 4,
                permission: "notifications",
                uri: "http://127.0.0.1:8080/".to_owned(),
                is_user_initiated: true,
            }
        );
        // Audit-only read failure defaults to false without blocking a supported request.
        assert_eq!(
            plan_permission_request(
                Ok(3),
                Ok("https://example.com/".to_owned()),
                Err("E_FAIL".to_owned())
            ),
            PermissionRequestPlan::Deferral {
                kind: 3,
                permission: "geolocation",
                uri: "https://example.com/".to_owned(),
                is_user_initiated: false,
            }
        );
        assert_eq!(
            plan_permission_request(Ok(9), Ok("https://example.com/".to_owned()), Ok(false)),
            PermissionRequestPlan::DenyImmediate {
                kind: 9,
                permission: "autoplay",
                uri: "https://example.com/".to_owned(),
                is_user_initiated: false,
                failure: None,
            }
        );
        match plan_permission_request(Ok(4), Err("uri read failed".to_owned()), Ok(true)) {
            PermissionRequestPlan::DenyImmediate {
                kind,
                permission,
                uri,
                failure,
                ..
            } => {
                assert_eq!(kind, 4);
                assert_eq!(permission, "notifications");
                assert!(uri.is_empty());
                assert!(failure
                    .as_deref()
                    .is_some_and(|message| message.contains("Uri failed")));
            }
            other => panic!("expected immediate deny, got {other:?}"),
        }
        match plan_permission_request(
            Err("kind read failed".to_owned()),
            Ok("https://example.com/".to_owned()),
            Ok(false),
        ) {
            PermissionRequestPlan::DenyImmediate {
                kind,
                permission,
                failure,
                ..
            } => {
                assert_eq!(kind, 0);
                assert_eq!(permission, "unknown");
                assert!(failure
                    .as_deref()
                    .is_some_and(|message| message.contains("PermissionKind failed")));
            }
            other => panic!("expected immediate deny, got {other:?}"),
        }
    }

    #[test]
    fn download_interrupt_reason_names_and_progress_status_map_states() {
        assert_eq!(download_interrupt_reason_name(0), "none");
        assert_eq!(download_interrupt_reason_name(2), "file-access-denied");
        assert_eq!(download_interrupt_reason_name(13), "network-timeout");
        assert_eq!(download_interrupt_reason_name(26), "user-canceled");
        assert_eq!(
            download_interrupt_reason_name(29),
            "download-process-crashed"
        );
        assert_eq!(download_interrupt_reason_name(1234), "unknown");

        let in_progress = download_progress_status(0, 0, false);
        assert!(!in_progress.is_terminal());
        assert!(
            !in_progress.complete && !in_progress.canceled && in_progress.interrupted.is_none()
        );

        let completed = download_progress_status(2, 0, false);
        assert!(completed.is_terminal());
        assert!(completed.complete);
        assert!(!completed.canceled);
        assert_eq!(completed.interrupted, None);

        let user_canceled = download_progress_status(1, 26, false);
        assert!(user_canceled.is_terminal());
        assert!(user_canceled.canceled);
        assert!(!user_canceled.complete);
        assert_eq!(user_canceled.interrupted, None);

        let our_cancel = download_progress_status(1, 0, true);
        assert!(our_cancel.canceled);
        assert_eq!(our_cancel.interrupted, None);

        let interrupted = download_progress_status(1, 13, false);
        assert!(interrupted.is_terminal());
        assert!(!interrupted.canceled);
        assert_eq!(interrupted.interrupted.as_deref(), Some("network-timeout"));
    }

    #[test]
    fn download_progress_throttle_emits_first_terminal_and_after_interval() {
        assert!(should_emit_download_progress(None, 0, false));
        assert!(!should_emit_download_progress(Some(1000), 1199, false));
        assert!(!should_emit_download_progress(Some(1000), 1000, false));
        assert!(should_emit_download_progress(Some(1000), 1200, false));
        assert!(should_emit_download_progress(Some(1000), 2000, false));
        assert!(should_emit_download_progress(Some(1000), 1001, true));
        assert!(!should_emit_download_progress(Some(u64::MAX), 0, false));
    }

    #[test]
    fn suggested_download_name_prefers_result_path_then_content_disposition() {
        assert_eq!(
            suggested_download_name("C:\\Users\\a\\Downloads\\report.pdf", ""),
            "report.pdf"
        );
        assert_eq!(
            suggested_download_name("/tmp/dir/file.txt", "attachment; filename=other.bin"),
            "file.txt"
        );
        assert_eq!(
            suggested_download_name("", "attachment; filename=\"plan 2026.txt\""),
            "plan 2026.txt"
        );
        assert_eq!(
            suggested_download_name(
                "",
                "attachment; filename=\"fallback.txt\"; filename*=UTF-8''%E6%8A%A5%E5%91%8A.txt"
            ),
            "报告.txt"
        );
        assert_eq!(
            suggested_download_name("", "attachment; filename=plain.csv"),
            "plain.csv"
        );
        assert_eq!(suggested_download_name("", ""), "download");
        assert_eq!(suggested_download_name("C:\\dir\\", ""), "download");
        assert_eq!(suggested_download_name("..", ""), "download");
        assert_eq!(
            suggested_download_name("", "attachment; filename*=ISO-8859-1''bad%ZZ"),
            "download"
        );
    }
}
