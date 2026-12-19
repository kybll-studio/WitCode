//! Production ServerEndpointTransport for already-running WitCode Source Server endpoints.
//!
//! The transport performs a bounded plain-HTTP(S) GET /api/server-info request with the
//! transient bearer token and derives the server identity/capabilities from the validated
//! ServerInfo payload. No streaming connection is retained: handle is an opaque local lease
//! that close releases.
//!
//! This crate intentionally has no TLS/HTTP client dependency. http:// and ws:// endpoints are
//! served over a plain TCP connection with strict URL/response limits; https:// and wss://
//! fail closed with an explicit error instead of silently downgrading to plaintext.

use std::collections::HashSet;
use std::io::{Read, Write};
use std::net::{IpAddr, SocketAddr, TcpStream, ToSocketAddrs};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde_json::Value as Json;
use witcode_remote::codes::{
    REMOTE_AUTHENTICATION_FAILED, REMOTE_CONNECTION_CANCELED, REMOTE_CONNECTION_TIMEOUT,
    REMOTE_CONNECTION_UNKNOWN, REMOTE_HOST_NOT_FOUND, REMOTE_HOST_UNREACHABLE,
    REMOTE_PERMISSION_DENIED,
};
use witcode_remote::model::ServerInfo;
use witcode_remote::{BoxFuture, ServiceError, ServiceResult, TransportContext};

use crate::transport::{
    sanitize_error_message, ServerEndpointConnectRequest, ServerEndpointConnection,
    ServerEndpointTransport,
};
use crate::types::{parse_validated_server_url, ServerCapabilities};

/// Maximum number of /api/server-info response bytes accepted from an endpoint.
const MAX_SERVER_INFO_BYTES: usize = 256 * 1024;
/// Maximum concurrently leased endpoint handles per transport instance.
const MAX_ACTIVE_HANDLES: usize = 64;
/// Default connect timeout for the endpoint socket.
const DEFAULT_CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
/// Default per-read timeout for the endpoint socket.
const DEFAULT_READ_TIMEOUT: Duration = Duration::from_secs(15);
/// Default total deadline for one endpoint request.
const DEFAULT_TOTAL_TIMEOUT: Duration = Duration::from_secs(20);

const SANITIZED_ERROR_LIMIT: usize = 240;
const SERVER_INFO_PATH: &str = "/api/server-info";
/// Maximum accepted byte length of ServerInfo.version after trimming.
const MAX_SERVER_VERSION_BYTES: usize = 256;
/// Socket operation polling slice so blocking stages notice cancellation promptly.
const IO_POLL_INTERVAL: Duration = Duration::from_millis(100);
/// Polling slice while waiting for the bounded DNS resolution thread.
const DNS_POLL_INTERVAL: Duration = Duration::from_millis(25);

static NEXT_ENDPOINT_TRANSPORT_ID: AtomicU64 = AtomicU64::new(1);

fn sanitize_message(message: &str, secrets: &[String]) -> String {
    let sanitized = sanitize_error_message(message, secrets);
    let trimmed = sanitized.trim();
    let mut out: String = trimmed.chars().take(SANITIZED_ERROR_LIMIT).collect();
    if trimmed.chars().count() > SANITIZED_ERROR_LIMIT {
        out.push_str("...");
    }
    out
}

fn endpoint_error(message: &str, code: &str, retryable: bool, secrets: &[String]) -> ServiceError {
    ServiceError::new(sanitize_message(message, secrets))
        .with_code(code)
        .with_retryable(retryable)
}

fn cancellation_error() -> ServiceError {
    let mut error = ServiceError::new("Server endpoint connection was canceled")
        .with_code(REMOTE_CONNECTION_CANCELED)
        .with_retryable(true);
    error.name = "AbortError".to_owned();
    error
}

fn timeout_error() -> ServiceError {
    ServiceError::new("Server endpoint request timed out")
        .with_code(REMOTE_CONNECTION_TIMEOUT)
        .with_retryable(true)
}

fn size_limit_error() -> ServiceError {
    ServiceError::new("Server endpoint response exceeds the size limit")
        .with_code(REMOTE_CONNECTION_UNKNOWN)
        .with_retryable(false)
}

fn malformed_chunked_error() -> ServiceError {
    ServiceError::new("Server endpoint returned malformed chunked encoding")
        .with_code(REMOTE_CONNECTION_UNKNOWN)
        .with_retryable(false)
}

fn truncated_http_error() -> ServiceError {
    ServiceError::new("Server endpoint returned a truncated HTTP response")
        .with_code(REMOTE_CONNECTION_UNKNOWN)
        .with_retryable(false)
}

fn host_not_found_error() -> ServiceError {
    ServiceError::new("Server endpoint host could not be resolved")
        .with_code(REMOTE_HOST_NOT_FOUND)
        .with_retryable(false)
}

fn check_endpoint_canceled(signal: Option<&AtomicBool>) -> ServiceResult<()> {
    if signal.is_some_and(|signal| signal.load(Ordering::SeqCst)) {
        Err(cancellation_error())
    } else {
        Ok(())
    }
}

fn is_timeout_io_error(error: &std::io::Error) -> bool {
    matches!(
        error.kind(),
        std::io::ErrorKind::TimedOut | std::io::ErrorKind::WouldBlock
    )
}

/// One request's absolute deadline. Every blocking stage deducts from this budget instead of
/// granting each address or operation a fresh timeout.
struct RequestBudget {
    started: Instant,
    total: Duration,
}

impl RequestBudget {
    fn new(total: Duration) -> Self {
        Self {
            started: Instant::now(),
            total,
        }
    }

    fn remaining(&self) -> Option<Duration> {
        self.total.checked_sub(self.started.elapsed())
    }

    fn remaining_or_timeout(&self) -> ServiceResult<Duration> {
        match self.remaining() {
            Some(remaining) if !remaining.is_zero() => Ok(remaining),
            _ => Err(timeout_error()),
        }
    }
}

fn slice_timeout(cap: Duration, remaining: Duration) -> Duration {
    cap.min(remaining)
        .min(IO_POLL_INTERVAL)
        .max(Duration::from_millis(1))
}

/// Socket/request timeouts for ProductionServerEndpointTransport.
#[derive(Debug, Clone, Copy)]
pub struct EndpointTimeouts {
    pub connect: Duration,
    pub read: Duration,
    pub total: Duration,
}

impl Default for EndpointTimeouts {
    fn default() -> Self {
        Self {
            connect: DEFAULT_CONNECT_TIMEOUT,
            read: DEFAULT_READ_TIMEOUT,
            total: DEFAULT_TOTAL_TIMEOUT,
        }
    }
}

struct EndpointInner {
    transport_id: u64,
    next_handle: AtomicU64,
    active_handles: Mutex<HashSet<String>>,
    timeouts: EndpointTimeouts,
}

/// Production ServerEndpointTransport over plain HTTP(S) endpoints.
#[derive(Clone)]
pub struct ProductionServerEndpointTransport {
    inner: Arc<EndpointInner>,
}

impl Default for ProductionServerEndpointTransport {
    fn default() -> Self {
        Self::new()
    }
}

impl ProductionServerEndpointTransport {
    pub fn new() -> Self {
        Self {
            inner: Arc::new(EndpointInner {
                transport_id: NEXT_ENDPOINT_TRANSPORT_ID.fetch_add(1, Ordering::Relaxed),
                next_handle: AtomicU64::new(1),
                active_handles: Mutex::new(HashSet::new()),
                timeouts: EndpointTimeouts::default(),
            }),
        }
    }

    pub fn with_timeouts(timeouts: EndpointTimeouts) -> Self {
        Self {
            inner: Arc::new(EndpointInner {
                transport_id: NEXT_ENDPOINT_TRANSPORT_ID.fetch_add(1, Ordering::Relaxed),
                next_handle: AtomicU64::new(1),
                active_handles: Mutex::new(HashSet::new()),
                timeouts,
            }),
        }
    }

    /// Number of active endpoint leases (diagnostics/tests).
    pub fn active_handle_count(&self) -> usize {
        self.lock_active().len()
    }

    fn lock_active(&self) -> std::sync::MutexGuard<'_, HashSet<String>> {
        self.inner
            .active_handles
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn allocate_handle(&self) -> String {
        let seq = self.inner.next_handle.fetch_add(1, Ordering::Relaxed);
        format!("server-endpoint-{}-{seq}", self.inner.transport_id)
    }
}

impl ServerEndpointTransport for ProductionServerEndpointTransport {
    fn connect<'a>(
        &'a self,
        request: &'a ServerEndpointConnectRequest,
        context: TransportContext,
    ) -> BoxFuture<'a, ServiceResult<ServerEndpointConnection>> {
        Box::pin(async move {
            if context.is_aborted() {
                return Err(cancellation_error());
            }
            let secrets: Vec<String> = request
                .token
                .as_deref()
                .filter(|token| !token.is_empty())
                .map(|token| vec![token.to_owned()])
                .unwrap_or_default();

            let parsed = parse_validated_server_url(&request.url).map_err(|error| {
                endpoint_error(
                    &format!("Invalid server endpoint URL: {}", error.message),
                    REMOTE_CONNECTION_UNKNOWN,
                    false,
                    &secrets,
                )
            })?;
            let info_scheme = match parsed.scheme.as_str() {
                "http" | "ws" => "http",
                "https" | "wss" => "https",
                _ => {
                    return Err(endpoint_error(
                        "Unsupported server endpoint scheme",
                        REMOTE_CONNECTION_UNKNOWN,
                        false,
                        &secrets,
                    ))
                }
            };
            if info_scheme == "https" {
                return Err(endpoint_error(
                    "HTTPS server endpoint transport requires TLS support, which is unavailable in this build",
                    REMOTE_CONNECTION_UNKNOWN,
                    false,
                    &secrets,
                ));
            }
            if let Some(token) = request.token.as_deref() {
                if token.chars().any(char::is_control) {
                    return Err(endpoint_error(
                        "Server endpoint token contains invalid characters",
                        REMOTE_AUTHENTICATION_FAILED,
                        false,
                        &secrets,
                    ));
                }
            }
            if self.lock_active().len() >= MAX_ACTIVE_HANDLES {
                return Err(endpoint_error(
                    "Too many active server endpoint connections",
                    REMOTE_CONNECTION_UNKNOWN,
                    true,
                    &secrets,
                ));
            }

            let base_path = parsed.path.trim_end_matches('/');
            let request_path = format!("{base_path}{SERVER_INFO_PATH}");
            let host_header = parsed.authority.clone();
            let connect_host = parsed.host.clone();
            let port = parsed.port;
            let token = request.token.clone();
            let timeouts = self.inner.timeouts;
            let signal = context.signal.clone();

            let result = tokio::task::spawn_blocking(move || {
                fetch_server_info(
                    &connect_host,
                    port,
                    &host_header,
                    &request_path,
                    token.as_deref(),
                    timeouts,
                    signal.as_deref(),
                )
            })
            .await;

            let info = match result {
                Ok(Ok(info)) => info,
                Ok(Err(error)) => {
                    return Err(endpoint_error(
                        &error.message,
                        error.code.as_deref().unwrap_or(REMOTE_CONNECTION_UNKNOWN),
                        error.retryable.unwrap_or(false),
                        &secrets,
                    ))
                }
                Err(_) => {
                    return Err(endpoint_error(
                        "Server endpoint request task failed",
                        REMOTE_CONNECTION_UNKNOWN,
                        true,
                        &secrets,
                    ))
                }
            };
            if context.is_aborted() {
                return Err(cancellation_error());
            }

            let server_id = info.server_id.trim();
            if server_id.is_empty()
                || server_id.len() > 256
                || server_id.chars().any(char::is_control)
            {
                return Err(endpoint_error(
                    "Server endpoint did not report a valid serverId",
                    REMOTE_CONNECTION_UNKNOWN,
                    false,
                    &secrets,
                ));
            }
            let version = normalize_server_version(&info.version).map_err(|message| {
                endpoint_error(message, REMOTE_CONNECTION_UNKNOWN, false, &secrets)
            })?;
            let handle = self.allocate_handle();
            {
                let mut active = self.lock_active();
                if active.len() >= MAX_ACTIVE_HANDLES {
                    return Err(endpoint_error(
                        "Too many active server endpoint connections",
                        REMOTE_CONNECTION_UNKNOWN,
                        true,
                        &secrets,
                    ));
                }
                active.insert(handle.clone());
            }
            Ok(ServerEndpointConnection {
                handle,
                server_id: server_id.to_owned(),
                version,
                capabilities: ServerCapabilities::from_json(&info.capabilities),
            })
        })
    }

    fn close<'a>(&'a self, handle: &'a str) -> BoxFuture<'a, ServiceResult<()>> {
        Box::pin(async move {
            self.lock_active().remove(handle);
            Ok(())
        })
    }
}

fn fetch_server_info(
    host: &str,
    port: u16,
    host_header: &str,
    request_path: &str,
    token: Option<&str>,
    timeouts: EndpointTimeouts,
    signal: Option<&AtomicBool>,
) -> ServiceResult<ServerInfo> {
    let budget = RequestBudget::new(timeouts.total);
    check_endpoint_canceled(signal)?;
    let addresses = resolve_addresses(host, port, &budget, signal)?;
    let stream = connect_any(&addresses, &budget, timeouts.connect, signal)?;
    check_endpoint_canceled(signal)?;
    let mut request = format!(
        "GET {request_path} HTTP/1.1\r\nHost: {host_header}\r\nAccept: application/json\r\nUser-Agent: witcode-remote-host/{}\r\nConnection: close\r\n",
        env!("CARGO_PKG_VERSION")
    );
    if let Some(token) = token {
        if !token.is_empty() {
            request.push_str("Authorization: Bearer ");
            request.push_str(token);
            request.push_str("\r\n");
        }
    }
    request.push_str("\r\n");
    check_endpoint_canceled(signal)?;
    write_request(&stream, request.as_bytes(), &budget, signal)?;
    let raw = read_bounded_response(&stream, timeouts.read, &budget, signal)?;
    check_endpoint_canceled(signal)?;
    let (status, body) = parse_http_response(&raw)?;
    match status {
        200 => {}
        401 => {
            return Err(ServiceError::new("Server endpoint authentication failed")
                .with_code(REMOTE_AUTHENTICATION_FAILED)
                .with_retryable(false))
        }
        403 => {
            return Err(ServiceError::new("Server endpoint rejected the request")
                .with_code(REMOTE_PERMISSION_DENIED)
                .with_retryable(false))
        }
        status => {
            return Err(ServiceError::new(format!(
                "Server endpoint request failed with HTTP status {status}"
            ))
            .with_code(REMOTE_CONNECTION_UNKNOWN)
            .with_retryable(status >= 500))
        }
    }
    if body.len() > MAX_SERVER_INFO_BYTES {
        return Err(size_limit_error());
    }
    let value: Json = serde_json::from_slice(&body).map_err(|_| {
        ServiceError::new("Server endpoint returned invalid JSON")
            .with_code(REMOTE_CONNECTION_UNKNOWN)
            .with_retryable(false)
    })?;
    let info = ServerInfo::parse_json(&value).map_err(|error| {
        ServiceError::new(format!(
            "Server endpoint info was invalid: {}",
            error.message
        ))
        .with_code(REMOTE_CONNECTION_UNKNOWN)
        .with_retryable(false)
    })?;
    Ok(info)
}

/// `ServerInfo::parse_json` (like the upstream `serverRemoteInfoSchema`) accepts any string for
/// `version`, including empty. Trim it, reject control characters and values over 256 bytes, and
/// map an empty trimmed value to `None` (unknown version) instead of fabricating one.
fn normalize_server_version(raw: &str) -> Result<Option<String>, &'static str> {
    if raw.chars().any(char::is_control) {
        return Err("Server endpoint reported an invalid version");
    }
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Ok(None);
    }
    if trimmed.len() > MAX_SERVER_VERSION_BYTES {
        return Err("Server endpoint reported an invalid version");
    }
    Ok(Some(trimmed.to_owned()))
}

fn resolve_addresses(
    host: &str,
    port: u16,
    budget: &RequestBudget,
    signal: Option<&AtomicBool>,
) -> ServiceResult<Vec<SocketAddr>> {
    check_endpoint_canceled(signal)?;
    budget.remaining_or_timeout()?;
    if let Ok(ip) = host.parse::<IpAddr>() {
        return Ok(vec![SocketAddr::new(ip, port)]);
    }
    // std DNS resolution has no timeout. Run it on a helper thread and wait only within the
    // request budget while polling cancellation; the helper exits on its own on timeout/cancel.
    let (sender, receiver) = std::sync::mpsc::sync_channel(1);
    let host_owned = host.to_owned();
    std::thread::Builder::new()
        .name("witcode-endpoint-dns".to_owned())
        .spawn(move || {
            let result = (host_owned.as_str(), port)
                .to_socket_addrs()
                .map(|addresses| addresses.collect::<Vec<SocketAddr>>());
            let _ = sender.send(result);
        })
        .map_err(|_| host_not_found_error())?;
    loop {
        check_endpoint_canceled(signal)?;
        let remaining = budget.remaining_or_timeout()?;
        let wait = remaining
            .min(DNS_POLL_INTERVAL)
            .max(Duration::from_millis(1));
        match receiver.recv_timeout(wait) {
            Ok(Ok(mut addresses)) => {
                check_endpoint_canceled(signal)?;
                if addresses.is_empty() {
                    return Err(host_not_found_error());
                }
                addresses.truncate(8);
                return Ok(addresses);
            }
            Ok(Err(_)) => return Err(host_not_found_error()),
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => continue,
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
                return Err(host_not_found_error())
            }
        }
    }
}

fn connect_any(
    addresses: &[SocketAddr],
    budget: &RequestBudget,
    connect_cap: Duration,
    signal: Option<&AtomicBool>,
) -> ServiceResult<TcpStream> {
    connect_any_with(
        addresses,
        budget,
        connect_cap,
        signal,
        TcpStream::connect_timeout,
    )
}

fn connect_any_with<F>(
    addresses: &[SocketAddr],
    budget: &RequestBudget,
    connect_cap: Duration,
    signal: Option<&AtomicBool>,
    mut attempt: F,
) -> ServiceResult<TcpStream>
where
    F: FnMut(&SocketAddr, Duration) -> std::io::Result<TcpStream>,
{
    let mut last_timed_out = false;
    for address in addresses {
        check_endpoint_canceled(signal)?;
        let remaining_total = budget.remaining_or_timeout()?;
        let address_cap = connect_cap.min(remaining_total);
        if address_cap.is_zero() {
            return Err(timeout_error());
        }
        let address_started = Instant::now();
        loop {
            check_endpoint_canceled(signal)?;
            let remaining_total = budget.remaining_or_timeout()?;
            let address_remaining = match address_cap.checked_sub(address_started.elapsed()) {
                Some(remaining) if !remaining.is_zero() => remaining,
                _ => {
                    last_timed_out = true;
                    break;
                }
            };
            let timeout = slice_timeout(address_remaining, remaining_total);
            match attempt(address, timeout) {
                Ok(stream) => {
                    check_endpoint_canceled(signal)?;
                    return Ok(stream);
                }
                Err(error) if is_timeout_io_error(&error) => continue,
                Err(_) => break,
            }
        }
    }
    budget.remaining_or_timeout()?;
    let (message, code) = if last_timed_out {
        (
            "Server endpoint connection timed out",
            REMOTE_CONNECTION_TIMEOUT,
        )
    } else {
        ("Server endpoint is unreachable", REMOTE_HOST_UNREACHABLE)
    };
    Err(ServiceError::new(message)
        .with_code(code)
        .with_retryable(true))
}

fn map_io_error(error: &std::io::Error, message: &str) -> ServiceError {
    match error.kind() {
        std::io::ErrorKind::TimedOut | std::io::ErrorKind::WouldBlock => {
            ServiceError::new(format!("{message} (timed out)"))
                .with_code(REMOTE_CONNECTION_TIMEOUT)
                .with_retryable(true)
        }
        _ => ServiceError::new(message)
            .with_code(REMOTE_HOST_UNREACHABLE)
            .with_retryable(true),
    }
}

fn write_request(
    stream: &TcpStream,
    request: &[u8],
    budget: &RequestBudget,
    signal: Option<&AtomicBool>,
) -> ServiceResult<()> {
    let mut writer = stream;
    let mut written = 0usize;
    while written < request.len() {
        check_endpoint_canceled(signal)?;
        let remaining = budget.remaining_or_timeout()?;
        let timeout = slice_timeout(remaining, remaining);
        stream
            .set_write_timeout(Some(timeout))
            .map_err(|_| ServiceError::new("Server endpoint socket configuration failed"))?;
        match writer.write(&request[written..]) {
            Ok(0) => {
                return Err(ServiceError::new("Server endpoint request failed")
                    .with_code(REMOTE_HOST_UNREACHABLE)
                    .with_retryable(true))
            }
            Ok(count) => written = written.saturating_add(count),
            Err(error) if is_timeout_io_error(&error) => continue,
            Err(error) => return Err(map_io_error(&error, "Server endpoint request failed")),
        }
    }
    check_endpoint_canceled(signal)?;
    writer
        .flush()
        .map_err(|error| map_io_error(&error, "Server endpoint request failed"))?;
    Ok(())
}

fn read_bounded_response(
    stream: &TcpStream,
    read_cap: Duration,
    budget: &RequestBudget,
    signal: Option<&AtomicBool>,
) -> ServiceResult<Vec<u8>> {
    let mut reader = stream;
    let mut raw = Vec::new();
    let mut chunk = [0u8; 8192];
    let mut last_progress = Instant::now();
    loop {
        check_endpoint_canceled(signal)?;
        let remaining_total = budget.remaining_or_timeout()?;
        let idle_remaining = match read_cap.checked_sub(last_progress.elapsed()) {
            Some(remaining) if !remaining.is_zero() => remaining,
            _ => return Err(timeout_error()),
        };
        let timeout = slice_timeout(idle_remaining, remaining_total);
        stream
            .set_read_timeout(Some(timeout))
            .map_err(|_| ServiceError::new("Server endpoint socket configuration failed"))?;
        match reader.read(&mut chunk) {
            Ok(0) => break,
            Ok(read) => {
                let Some(new_len) = raw.len().checked_add(read) else {
                    return Err(size_limit_error());
                };
                if new_len > MAX_SERVER_INFO_BYTES + 8192 {
                    return Err(size_limit_error());
                }
                raw.extend_from_slice(&chunk[..read]);
                last_progress = Instant::now();
            }
            Err(error) if is_timeout_io_error(&error) => continue,
            Err(error) => return Err(map_io_error(&error, "Server endpoint response read failed")),
        }
    }
    Ok(raw)
}

fn parse_http_response(raw: &[u8]) -> ServiceResult<(u16, Vec<u8>)> {
    let header_end = raw
        .windows(4)
        .position(|window| window == b"\r\n\r\n")
        .ok_or_else(|| {
            ServiceError::new("Server endpoint returned an incomplete HTTP response")
                .with_code(REMOTE_CONNECTION_UNKNOWN)
                .with_retryable(false)
        })?;
    let header_text = std::str::from_utf8(&raw[..header_end]).map_err(|_| {
        ServiceError::new("Server endpoint returned malformed HTTP headers")
            .with_code(REMOTE_CONNECTION_UNKNOWN)
            .with_retryable(false)
    })?;
    let mut lines = header_text.split("\r\n");
    let status_line = lines.next().ok_or_else(|| {
        ServiceError::new("Server endpoint returned an incomplete HTTP response")
            .with_code(REMOTE_CONNECTION_UNKNOWN)
            .with_retryable(false)
    })?;
    let mut status_parts = status_line.split_whitespace();
    let version = status_parts.next().unwrap_or("");
    if !version.starts_with("HTTP/1.") {
        return Err(
            ServiceError::new("Server endpoint returned an unsupported HTTP response")
                .with_code(REMOTE_CONNECTION_UNKNOWN)
                .with_retryable(false),
        );
    }
    let status: u16 = status_parts
        .next()
        .and_then(|value| value.parse().ok())
        .ok_or_else(|| {
            ServiceError::new("Server endpoint returned an invalid HTTP status")
                .with_code(REMOTE_CONNECTION_UNKNOWN)
                .with_retryable(false)
        })?;
    let mut content_length: Option<usize> = None;
    let mut chunked = false;
    for line in lines {
        let Some((name, value)) = line.split_once(':') else {
            return Err(
                ServiceError::new("Server endpoint returned malformed HTTP headers")
                    .with_code(REMOTE_CONNECTION_UNKNOWN)
                    .with_retryable(false),
            );
        };
        let name = name.trim().to_ascii_lowercase();
        let value = value.trim();
        match name.as_str() {
            "content-length" => {
                let parsed = value.parse::<usize>().map_err(|_| {
                    ServiceError::new("Server endpoint returned an invalid Content-Length")
                        .with_code(REMOTE_CONNECTION_UNKNOWN)
                        .with_retryable(false)
                })?;
                if parsed > MAX_SERVER_INFO_BYTES {
                    return Err(ServiceError::new(
                        "Server endpoint response exceeds the size limit",
                    )
                    .with_code(REMOTE_CONNECTION_UNKNOWN)
                    .with_retryable(false));
                }
                content_length = Some(parsed);
            }
            "transfer-encoding" => {
                chunked = value
                    .split(',')
                    .any(|token| token.trim().eq_ignore_ascii_case("chunked"));
            }
            _ => {}
        }
    }
    let body_slice = &raw[header_end + 4..];
    let body = if chunked {
        decode_chunked_body(body_slice)?
    } else if let Some(length) = content_length {
        if body_slice.len() < length {
            return Err(
                ServiceError::new("Server endpoint returned a truncated HTTP response")
                    .with_code(REMOTE_CONNECTION_UNKNOWN)
                    .with_retryable(false),
            );
        }
        body_slice[..length].to_vec()
    } else {
        body_slice.to_vec()
    };
    Ok((status, body))
}

fn decode_chunked_body(mut remaining: &[u8]) -> ServiceResult<Vec<u8>> {
    let mut body = Vec::new();
    loop {
        let line_end = remaining
            .windows(2)
            .position(|window| window == b"\r\n")
            .ok_or_else(truncated_http_error)?;
        let line =
            std::str::from_utf8(&remaining[..line_end]).map_err(|_| malformed_chunked_error())?;
        let size_text = line.split(';').next().unwrap_or("").trim();
        if size_text.is_empty()
            || size_text.len() > (usize::BITS as usize) / 4
            || !size_text.bytes().all(|byte| byte.is_ascii_hexdigit())
        {
            return Err(malformed_chunked_error());
        }
        let size = usize::from_str_radix(size_text, 16).map_err(|_| malformed_chunked_error())?;
        remaining = &remaining[line_end + 2..];
        if size == 0 {
            if !remaining.starts_with(b"\r\n") {
                return Err(malformed_chunked_error());
            }
            return Ok(body);
        }
        // Reject oversized chunk sizes before any addition/slicing so values such as
        // 0xffffffffffffffff cannot overflow.
        if size > MAX_SERVER_INFO_BYTES {
            return Err(size_limit_error());
        }
        let new_len = body.len().checked_add(size).ok_or_else(size_limit_error)?;
        if new_len > MAX_SERVER_INFO_BYTES {
            return Err(size_limit_error());
        }
        let frame_len = size.checked_add(2).ok_or_else(truncated_http_error)?;
        if remaining.len() < frame_len {
            return Err(truncated_http_error());
        }
        body.extend_from_slice(&remaining[..size]);
        if &remaining[size..size + 2] != b"\r\n" {
            return Err(malformed_chunked_error());
        }
        remaining = &remaining[frame_len..];
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::TcpListener;
    use std::sync::mpsc;
    use std::thread;

    fn spawn_stub(response: &'static [u8]) -> (String, mpsc::Receiver<String>) {
        let listener = TcpListener::bind(("127.0.0.1", 0)).expect("bind stub");
        let port = listener.local_addr().unwrap().port();
        let (sender, receiver) = mpsc::channel();
        thread::spawn(move || {
            if let Ok((mut stream, _)) = listener.accept() {
                let mut request = Vec::new();
                let mut buffer = [0u8; 1024];
                stream
                    .set_read_timeout(Some(Duration::from_secs(2)))
                    .unwrap();
                loop {
                    match stream.read(&mut buffer) {
                        Ok(0) => break,
                        Ok(read) => {
                            request.extend_from_slice(&buffer[..read]);
                            if request.windows(4).any(|window| window == b"\r\n\r\n") {
                                break;
                            }
                        }
                        Err(_) => break,
                    }
                }
                let _ = sender.send(String::from_utf8_lossy(&request).into_owned());
                let _ = stream.write_all(response);
                let _ = stream.flush();
            }
        });
        (format!("http://127.0.0.1:{port}"), receiver)
    }

    fn server_info_body_with_version(
        server_id: &str,
        version: &str,
        capabilities: Json,
    ) -> Vec<u8> {
        serde_json::to_vec(&serde_json::json!({
            "serverId": server_id,
            "version": version,
            "protocolVersion": 1,
            "authRequired": true,
            "workspaces": [],
            "capabilities": capabilities
        }))
        .unwrap()
    }

    fn server_info_body(server_id: &str, capabilities: Json) -> Vec<u8> {
        server_info_body_with_version(server_id, "4.2.0", capabilities)
    }

    fn envelope(body: &[u8]) -> Vec<u8> {
        let mut response = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            body.len()
        )
        .into_bytes();
        response.extend_from_slice(body);
        response
    }

    #[tokio::test]
    async fn connects_to_plain_http_loopback_endpoint_and_closes() {
        let body = server_info_body(
            "srv-loopback",
            serde_json::json!({ "desktopContinuous": true, "websocketRpc": true }),
        );
        let response = Box::leak(envelope(&body).into_boxed_slice());
        let (url, requests) = spawn_stub(response);
        let transport = ProductionServerEndpointTransport::new();
        let request = ServerEndpointConnectRequest {
            url,
            token: Some("tok-loopback-secret".to_owned()),
            name: Some("Dev Box".to_owned()),
            server_id: None,
            workspace_path: None,
        };
        let connection = transport
            .connect(&request, TransportContext::new())
            .await
            .expect("plain http endpoint connects");
        assert_eq!(connection.server_id, "srv-loopback");
        assert_eq!(connection.version.as_deref(), Some("4.2.0"));
        assert!(connection
            .capabilities
            .supports_source_settings_attachment());
        assert!(connection.handle.starts_with("server-endpoint-"));
        assert_eq!(transport.active_handle_count(), 1);

        let raw_request = requests.recv_timeout(Duration::from_secs(2)).unwrap();
        assert!(raw_request.starts_with("GET /api/server-info HTTP/1.1\r\n"));
        assert!(raw_request.contains("Authorization: Bearer tok-loopback-secret\r\n"));
        assert!(!format!("{connection:?}").contains("tok-loopback-secret"));

        transport.close(&connection.handle).await.unwrap();
        assert_eq!(transport.active_handle_count(), 0);
        // Closing is idempotent.
        transport.close(&connection.handle).await.unwrap();
    }

    #[tokio::test]
    async fn decodes_chunked_server_info_response() {
        let body = server_info_body(
            "srv-chunked",
            serde_json::json!({ "desktopContinuous": true }),
        );
        let mid = body.len() / 2;
        let mut response =
            b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n".to_vec();
        response.extend_from_slice(format!("{:x}\r\n", mid).as_bytes());
        response.extend_from_slice(&body[..mid]);
        response.extend_from_slice(b"\r\n");
        response.extend_from_slice(format!("{:x}\r\n", body.len() - mid).as_bytes());
        response.extend_from_slice(&body[mid..]);
        response.extend_from_slice(b"\r\n0\r\n\r\n");
        let response = Box::leak(response.into_boxed_slice());
        let (url, _requests) = spawn_stub(response);
        let transport = ProductionServerEndpointTransport::new();
        let request = ServerEndpointConnectRequest {
            url,
            token: None,
            name: None,
            server_id: None,
            workspace_path: None,
        };
        let connection = transport
            .connect(&request, TransportContext::new())
            .await
            .unwrap();
        assert_eq!(connection.server_id, "srv-chunked");
    }

    #[tokio::test]
    async fn rejects_https_and_malformed_urls_without_leaking_tokens() {
        let transport = ProductionServerEndpointTransport::new();
        for (url, expected_fragment) in [
            ("https://device.example", "TLS"),
            ("wss://device.example/ws", "TLS"),
            (
                "http://user:pass@device.example",
                "Invalid server endpoint URL",
            ),
            ("ftp://device.example", "http"),
        ] {
            let request = ServerEndpointConnectRequest {
                url: url.to_owned(),
                token: Some("tok-secret-value".to_owned()),
                name: None,
                server_id: None,
                workspace_path: None,
            };
            let error = transport
                .connect(&request, TransportContext::new())
                .await
                .unwrap_err();
            assert!(
                error.message.contains(expected_fragment) || error.message.contains("URL"),
                "unexpected error for {url}: {}",
                error.message
            );
            assert!(!error.message.contains("tok-secret-value"));
            assert!(!error.message.contains("user:pass"));
        }
    }

    #[tokio::test]
    async fn maps_http_error_status_and_oversized_response_fail_closed() {
        let (url, _requests) = spawn_stub(
            b"HTTP/1.1 401 Unauthorized\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
        );
        let transport = ProductionServerEndpointTransport::new();
        let request = ServerEndpointConnectRequest {
            url,
            token: Some("tok-wrong".to_owned()),
            name: None,
            server_id: None,
            workspace_path: None,
        };
        let error = transport
            .connect(&request, TransportContext::new())
            .await
            .unwrap_err();
        assert_eq!(error.code.as_deref(), Some(REMOTE_AUTHENTICATION_FAILED));
        assert!(!error.message.contains("tok-wrong"));

        let body = vec![b'x'; MAX_SERVER_INFO_BYTES + 16];
        let mut response = format!(
            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            body.len()
        )
        .into_bytes();
        response.extend_from_slice(&body);
        let response = Box::leak(response.into_boxed_slice());
        let (url, _requests) = spawn_stub(response);
        let request = ServerEndpointConnectRequest {
            url,
            token: None,
            name: None,
            server_id: None,
            workspace_path: None,
        };
        let error = transport
            .connect(&request, TransportContext::new())
            .await
            .unwrap_err();
        assert!(error.message.contains("size limit"));
    }

    #[tokio::test]
    async fn cancellation_before_connect_is_reported() {
        let transport = ProductionServerEndpointTransport::new();
        let context = TransportContext {
            signal: Some(Arc::new(std::sync::atomic::AtomicBool::new(true))),
            on_log: None,
        };
        let request = ServerEndpointConnectRequest {
            url: "http://127.0.0.1:9".to_owned(),
            token: None,
            name: None,
            server_id: None,
            workspace_path: None,
        };
        let error = transport.connect(&request, context).await.unwrap_err();
        assert_eq!(error.code.as_deref(), Some(REMOTE_CONNECTION_CANCELED));
    }

    #[test]
    fn decode_chunked_body_rejects_oversized_and_malformed_frames() {
        // 64-bit sizes such as 0xffffffffffffffff must fail closed instead of overflowing or
        // panicking during addition/slicing.
        let error = decode_chunked_body(b"ffffffffffffffff\r\n").unwrap_err();
        assert_eq!(error.code.as_deref(), Some(REMOTE_CONNECTION_UNKNOWN));
        assert_eq!(error.retryable, Some(false));
        #[cfg(target_pointer_width = "64")]
        assert!(error.message.contains("size limit"));
        #[cfg(not(target_pointer_width = "64"))]
        assert!(error.message.contains("malformed chunked"));

        let oversized = format!("{:x}\r\n", MAX_SERVER_INFO_BYTES + 1).into_bytes();
        let error = decode_chunked_body(&oversized).unwrap_err();
        assert!(error.message.contains("size limit"));
        assert_eq!(error.retryable, Some(false));

        // Declared chunk larger than the received bytes is truncated.
        let error = decode_chunked_body(b"a\r\nshort").unwrap_err();
        assert!(error.message.contains("truncated HTTP response"));

        // Boundary: one chunk of exactly MAX_SERVER_INFO_BYTES is accepted.
        let payload = vec![b'a'; MAX_SERVER_INFO_BYTES];
        let mut exact = format!("{:x}\r\n", payload.len()).into_bytes();
        exact.extend_from_slice(&payload);
        exact.extend_from_slice(b"\r\n0\r\n\r\n");
        assert_eq!(decode_chunked_body(&exact).unwrap(), payload);

        // ...but a second chunk pushing the cumulative body over the limit is rejected.
        let mut cumulative = format!("{:x}\r\n", payload.len()).into_bytes();
        cumulative.extend_from_slice(&payload);
        cumulative.extend_from_slice(b"\r\n1\r\nb\r\n0\r\n\r\n");
        let error = decode_chunked_body(&cumulative).unwrap_err();
        assert!(error.message.contains("size limit"));

        for (label, frame) in [
            ("invalid hex digits", b"zz\r\n".as_slice()),
            ("empty chunk size", b"\r\n".as_slice()),
            ("signed chunk size", b"+1\r\nX\r\n".as_slice()),
            ("missing chunk CRLF", b"3\r\nabcXX".as_slice()),
            ("missing terminating CRLF", b"1\r\na\r\n0\r\n".as_slice()),
        ] {
            let error = decode_chunked_body(frame).unwrap_err();
            assert!(
                error.message.contains("malformed chunked"),
                "{label}: {}",
                error.message
            );
            assert_eq!(
                error.code.as_deref(),
                Some(REMOTE_CONNECTION_UNKNOWN),
                "{label}"
            );
            assert_eq!(error.retryable, Some(false), "{label}");
        }
    }

    fn unreachable_addresses(count: u8) -> Vec<SocketAddr> {
        (0..count)
            .map(|index| {
                SocketAddr::new(
                    IpAddr::V6(std::net::Ipv6Addr::new(
                        0x2001,
                        0x0db8,
                        0,
                        0,
                        0,
                        0,
                        0,
                        u16::from(index) + 1,
                    )),
                    9,
                )
            })
            .collect()
    }

    #[test]
    fn connect_budget_caps_total_time_across_multiple_addresses() {
        let addresses = unreachable_addresses(8);
        let budget = RequestBudget::new(Duration::from_millis(220));
        let mut attempts = 0usize;
        let mut observed = Vec::new();
        let started = Instant::now();
        let error = connect_any_with(
            &addresses,
            &budget,
            Duration::from_secs(10),
            None,
            |_address, timeout| {
                attempts += 1;
                observed.push(timeout);
                std::thread::sleep(timeout);
                Err(std::io::Error::new(
                    std::io::ErrorKind::TimedOut,
                    "simulated timeout",
                ))
            },
        )
        .unwrap_err();
        let elapsed = started.elapsed();
        assert_eq!(error.code.as_deref(), Some(REMOTE_CONNECTION_TIMEOUT));
        assert!(
            attempts <= 5 && attempts < addresses.len(),
            "total budget must stop retrying across addresses, attempts={attempts}"
        );
        assert!(
            elapsed >= Duration::from_millis(150) && elapsed < Duration::from_secs(1),
            "elapsed={elapsed:?}"
        );
        for timeout in &observed {
            assert!(!timeout.is_zero());
            assert!(*timeout <= IO_POLL_INTERVAL);
        }
    }

    #[test]
    fn connect_zero_budget_times_out_without_attempting() {
        let addresses = unreachable_addresses(8);
        let budget = RequestBudget::new(Duration::ZERO);
        let mut attempts = 0usize;
        let error = connect_any_with(
            &addresses,
            &budget,
            Duration::from_secs(10),
            None,
            |_address, _timeout| {
                attempts += 1;
                Err(std::io::Error::new(
                    std::io::ErrorKind::TimedOut,
                    "simulated timeout",
                ))
            },
        )
        .unwrap_err();
        assert_eq!(attempts, 0);
        assert_eq!(error.code.as_deref(), Some(REMOTE_CONNECTION_TIMEOUT));
    }

    #[test]
    fn connect_cancellation_stops_retrying_addresses() {
        let addresses = unreachable_addresses(8);
        let budget = RequestBudget::new(Duration::from_secs(10));
        let signal = Arc::new(AtomicBool::new(false));
        let attempt_signal = Arc::clone(&signal);
        let mut attempts = 0usize;
        let error = connect_any_with(
            &addresses,
            &budget,
            Duration::from_secs(10),
            Some(signal.as_ref()),
            |_address, _timeout| {
                attempts += 1;
                attempt_signal.store(true, Ordering::SeqCst);
                Err(std::io::Error::new(
                    std::io::ErrorKind::TimedOut,
                    "simulated timeout",
                ))
            },
        )
        .unwrap_err();
        assert_eq!(attempts, 1);
        assert_eq!(error.code.as_deref(), Some(REMOTE_CONNECTION_CANCELED));
    }

    #[test]
    fn resolve_addresses_zero_budget_and_cancel_fail_fast() {
        let error = resolve_addresses(
            "example.invalid",
            80,
            &RequestBudget::new(Duration::ZERO),
            None,
        )
        .unwrap_err();
        assert_eq!(error.code.as_deref(), Some(REMOTE_CONNECTION_TIMEOUT));

        let signal = AtomicBool::new(true);
        let error = resolve_addresses(
            "example.invalid",
            80,
            &RequestBudget::new(Duration::from_secs(1)),
            Some(&signal),
        )
        .unwrap_err();
        assert_eq!(error.code.as_deref(), Some(REMOTE_CONNECTION_CANCELED));
    }

    #[test]
    fn write_request_cancellation_sends_no_bytes() {
        let listener = TcpListener::bind(("127.0.0.1", 0)).expect("bind");
        let addr = listener.local_addr().unwrap();
        let (tx, rx) = mpsc::channel();
        let server = thread::spawn(move || {
            let (mut stream, _) = listener.accept().expect("accept");
            stream
                .set_read_timeout(Some(Duration::from_millis(300)))
                .unwrap();
            let mut buffer = [0u8; 256];
            let received = stream.read(&mut buffer).unwrap_or_default();
            let _ = tx.send(received);
        });
        let stream = TcpStream::connect(addr).expect("connect");
        let signal = AtomicBool::new(true);
        let budget = RequestBudget::new(Duration::from_secs(5));
        let error = write_request(
            &stream,
            b"GET /api/server-info HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n",
            &budget,
            Some(&signal),
        )
        .unwrap_err();
        assert_eq!(error.code.as_deref(), Some(REMOTE_CONNECTION_CANCELED));
        assert_eq!(rx.recv_timeout(Duration::from_secs(2)).unwrap(), 0);
        server.join().unwrap();
    }

    #[tokio::test]
    async fn cancellation_during_blocking_read_aborts_promptly() {
        let listener = TcpListener::bind(("127.0.0.1", 0)).expect("bind");
        let port = listener.local_addr().unwrap().port();
        let (release_tx, release_rx) = mpsc::channel::<()>();
        let server = thread::spawn(move || {
            if let Ok((mut stream, _)) = listener.accept() {
                // Accept the request but never send a response until the test releases us.
                let _ = release_rx.recv_timeout(Duration::from_secs(5));
                let _ = stream.flush();
            }
        });
        let transport = ProductionServerEndpointTransport::with_timeouts(EndpointTimeouts {
            connect: Duration::from_secs(2),
            read: Duration::from_secs(5),
            total: Duration::from_secs(5),
        });
        let signal = Arc::new(AtomicBool::new(false));
        let task_signal = Arc::clone(&signal);
        let cancel = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(150)).await;
            task_signal.store(true, Ordering::SeqCst);
        });
        let request = ServerEndpointConnectRequest {
            url: format!("http://127.0.0.1:{port}"),
            token: None,
            name: None,
            server_id: None,
            workspace_path: None,
        };
        let started = Instant::now();
        let result = tokio::time::timeout(
            Duration::from_secs(2),
            transport.connect(
                &request,
                TransportContext {
                    signal: Some(Arc::clone(&signal)),
                    on_log: None,
                },
            ),
        )
        .await;
        let elapsed = started.elapsed();
        cancel.await.unwrap();
        let error = result
            .expect("blocking read must observe cancellation promptly")
            .unwrap_err();
        assert_eq!(error.code.as_deref(), Some(REMOTE_CONNECTION_CANCELED));
        assert!(
            elapsed < Duration::from_secs(2),
            "cancellation took {elapsed:?}"
        );
        let _ = release_tx.send(());
        server.join().unwrap();
    }

    #[tokio::test]
    async fn zero_total_budget_times_out_before_connecting() {
        let transport = ProductionServerEndpointTransport::with_timeouts(EndpointTimeouts {
            connect: Duration::from_secs(2),
            read: Duration::from_secs(5),
            total: Duration::ZERO,
        });
        let request = ServerEndpointConnectRequest {
            url: "http://127.0.0.1:9".to_owned(),
            token: None,
            name: None,
            server_id: None,
            workspace_path: None,
        };
        let started = Instant::now();
        let error = transport
            .connect(&request, TransportContext::new())
            .await
            .unwrap_err();
        assert_eq!(error.code.as_deref(), Some(REMOTE_CONNECTION_TIMEOUT));
        assert_eq!(error.retryable, Some(true));
        assert!(started.elapsed() < Duration::from_secs(1));
    }

    #[tokio::test]
    async fn normalizes_accepts_empty_and_rejects_invalid_server_versions() {
        async fn connect_with_version(
            version: &str,
            token: Option<&str>,
        ) -> ServiceResult<ServerEndpointConnection> {
            let body = server_info_body_with_version(
                "srv-version",
                version,
                serde_json::json!({ "desktopContinuous": true }),
            );
            let response = Box::leak(envelope(&body).into_boxed_slice());
            let (url, _requests) = spawn_stub(response);
            let transport = ProductionServerEndpointTransport::new();
            let request = ServerEndpointConnectRequest {
                url,
                token: token.map(str::to_owned),
                name: None,
                server_id: None,
                workspace_path: None,
            };
            transport.connect(&request, TransportContext::new()).await
        }

        let trimmed = connect_with_version(" 4.2.0 ", None).await.unwrap();
        assert_eq!(trimmed.version.as_deref(), Some("4.2.0"));

        let empty = connect_with_version("", None).await.unwrap();
        assert_eq!(empty.version, None);

        let whitespace = connect_with_version("   ", None).await.unwrap();
        assert_eq!(whitespace.version, None);

        let expected_boundary = "v".repeat(MAX_SERVER_VERSION_BYTES);
        let boundary = connect_with_version(&expected_boundary, None)
            .await
            .unwrap();
        assert_eq!(
            boundary.version.as_deref(),
            Some(expected_boundary.as_str())
        );

        for version in [
            "4.2\n0".to_owned(),
            "v".repeat(MAX_SERVER_VERSION_BYTES + 1),
        ] {
            let error = connect_with_version(&version, Some("tok-version-secret"))
                .await
                .unwrap_err();
            assert_eq!(error.code.as_deref(), Some(REMOTE_CONNECTION_UNKNOWN));
            assert_eq!(error.retryable, Some(false));
            assert!(error.message.contains("version"), "{}", error.message);
            assert!(!error.message.contains("tok-version-secret"));
        }
    }
}
