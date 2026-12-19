//! Streamable HTTP transport for MCP (2025-03-26 spec and later).
//!
//! Each JSON-RPC message is POSTed with `Accept: application/json, text/event-stream`.
//! Responses may be a single JSON body or an SSE stream carrying progress notifications and
//! the final response. `mcp-session-id` returned on initialize is echoed on every subsequent
//! request and used to DELETE the session on close. `MCP-Protocol-Version` is sent after
//! protocol negotiation. 404 with a session id, or 400 with a known session-expired body, is
//! normalized to [`McpError::SessionExpired`].

use crate::error::McpError;
use crate::protocol::{outgoing_message_id, RequestId};
use crate::proxy::{build_http_client, load_proxy_settings_from_env, ProxyConfigError};
use crate::sse::SseParser;
use crate::transport::{BoxFuture, Transport, TransportEvent, TransportKind};
use futures_util::StreamExt;
use reqwest::header::{HeaderMap, HeaderName, HeaderValue, ACCEPT, CONTENT_TYPE};
use reqwest::StatusCode;
use serde_json::Value;
use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, RwLock};
use std::time::Duration;
use tokio::sync::mpsc;
use tokio::task::JoinHandle;
use tracing::warn;
use url::Url;

pub use crate::proxy::{ProxyConfigErrorKind, ProxySettings};

const EVENT_CHANNEL_CAPACITY: usize = 256;
const ERROR_BODY_EXCERPT_BYTES: usize = 4096;
const DELETE_TIMEOUT: Duration = Duration::from_secs(2);
const HEADER_MCP_SESSION_ID: &str = "mcp-session-id";
const HEADER_MCP_PROTOCOL_VERSION: &str = "mcp-protocol-version";

#[derive(Debug, Clone)]
pub struct HttpTransportConfig {
    pub url: Url,
    pub headers: BTreeMap<String, String>,
}

impl HttpTransportConfig {
    pub fn new(url: &str, headers: BTreeMap<String, String>) -> Result<Self, McpError> {
        let parsed = Url::parse(url)
            .map_err(|error| McpError::Config(format!("invalid MCP URL `{url}`: {error}")))?;
        if parsed.scheme() != "http" && parsed.scheme() != "https" {
            return Err(McpError::Config(format!(
                "unsupported MCP URL scheme `{}`: only http and https are supported",
                parsed.scheme()
            )));
        }
        Ok(Self {
            url: parsed,
            headers,
        })
    }
}

pub struct StreamableHttpTransport {
    url: Url,
    client: reqwest::Client,
    custom_headers: HeaderMap,
    events_tx: mpsc::Sender<TransportEvent>,
    events_rx: Mutex<Option<mpsc::Receiver<TransportEvent>>>,
    session_id: RwLock<Option<String>>,
    protocol_version: RwLock<Option<String>>,
    pumps: Mutex<Vec<JoinHandle<()>>>,
    closed: AtomicBool,
    started: AtomicBool,
}

impl StreamableHttpTransport {
    /// Builds a transport using persisted proxy settings (`httpProxy`,
    /// `httpProxyNoProxy`, `httpProxyCaCertPath`) resolved from the desktop
    /// settings files.
    pub fn new(config: HttpTransportConfig) -> Result<Self, McpError> {
        let settings = load_proxy_settings_from_env().map_err(proxy_config_error)?;
        Self::new_with_proxy_settings(config, &settings)
    }

    /// Builds a transport using explicit proxy settings (test / host injection).
    pub fn new_with_proxy_settings(
        config: HttpTransportConfig,
        settings: &ProxySettings,
    ) -> Result<Self, McpError> {
        let mut custom_headers = HeaderMap::new();
        for (name, value) in &config.headers {
            let header_name = HeaderName::from_bytes(name.as_bytes()).map_err(|error| {
                McpError::Config(format!("invalid MCP HTTP header name `{name}`: {error}"))
            })?;
            let header_value = HeaderValue::from_str(value).map_err(|error| {
                McpError::Config(format!(
                    "invalid MCP HTTP header value for `{name}`: {error}"
                ))
            })?;
            custom_headers.insert(header_name, header_value);
        }
        let client = build_http_client(settings, true, |builder| {
            builder.user_agent(format!("witcode-mcp/{}", env!("CARGO_PKG_VERSION")))
        })
        .map_err(proxy_config_error)?;
        let (events_tx, events_rx) = mpsc::channel(EVENT_CHANNEL_CAPACITY);
        Ok(Self {
            url: config.url,
            client,
            custom_headers,
            events_tx,
            events_rx: Mutex::new(Some(events_rx)),
            session_id: RwLock::new(None),
            protocol_version: RwLock::new(None),
            pumps: Mutex::new(Vec::new()),
            closed: AtomicBool::new(false),
            started: AtomicBool::new(false),
        })
    }

    fn build_headers(&self, include_content_type: bool) -> HeaderMap {
        let mut headers = self.custom_headers.clone();
        if include_content_type {
            headers.insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
        }
        headers.insert(
            ACCEPT,
            HeaderValue::from_static("application/json, text/event-stream"),
        );
        let session = self.session_id();
        if let Some(session) = session {
            if let Ok(value) = HeaderValue::from_str(&session) {
                headers.insert(HeaderName::from_static(HEADER_MCP_SESSION_ID), value);
            }
        }
        let version = self.protocol_version();
        if let Some(version) = version {
            if let Ok(value) = HeaderValue::from_str(&version) {
                headers.insert(HeaderName::from_static(HEADER_MCP_PROTOCOL_VERSION), value);
            }
        }
        headers
    }

    fn set_session_id(&self, session: String) {
        if let Ok(mut guard) = self.session_id.write() {
            *guard = Some(session);
        }
    }

    fn clear_session_id(&self) {
        if let Ok(mut guard) = self.session_id.write() {
            *guard = None;
        }
    }

    fn track_pump(&self, handle: JoinHandle<()>) {
        let mut pumps = self
            .pumps
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if self.closed.load(Ordering::SeqCst) {
            handle.abort();
            return;
        }
        pumps.retain(|pump| !pump.is_finished());
        pumps.push(handle);
    }

    async fn send_inner(&self, message: Value) -> Result<(), McpError> {
        if self.closed.load(Ordering::SeqCst) {
            return Err(McpError::ConnectionClosed(
                "Streamable HTTP transport is closed".to_string(),
            ));
        }
        let expected_id = outgoing_message_id(&message);
        let body = serde_json::to_vec(&message)?;
        let had_session_id = self.session_id();
        let headers = self.build_headers(true);
        let request = self
            .client
            .post(self.url.clone())
            .headers(headers)
            .body(body);
        let response = request.send().await.map_err(map_reqwest_error)?;
        let status = response.status();

        if let Some(session) = response
            .headers()
            .get(HEADER_MCP_SESSION_ID)
            .and_then(|value| value.to_str().ok())
            .map(str::trim)
            .filter(|session| !session.is_empty())
        {
            self.set_session_id(session.to_string());
        }

        if status.is_success() {
            if status == StatusCode::ACCEPTED || status == StatusCode::NO_CONTENT {
                if let Some(id) = expected_id {
                    return Err(McpError::Protocol(format!(
                        "MCP server answered HTTP {} for JSON-RPC request {id} without a response body",
                        status.as_u16()
                    )));
                }
                return Ok(());
            }

            let content_type = response
                .headers()
                .get(CONTENT_TYPE)
                .and_then(|value| value.to_str().ok())
                .unwrap_or("")
                .to_ascii_lowercase();

            if content_type.contains("text/event-stream") {
                let tx = self.events_tx.clone();
                let handle = tokio::spawn(async move {
                    pump_sse_response(response, tx, expected_id).await;
                });
                self.track_pump(handle);
                return Ok(());
            }

            let bytes = response.bytes().await.map_err(map_reqwest_error)?;
            if bytes.is_empty() {
                if let Some(id) = expected_id {
                    return Err(McpError::Protocol(format!(
                        "MCP server returned an empty HTTP {} response for request {id}",
                        status.as_u16()
                    )));
                }
                return Ok(());
            }
            let value: Value = serde_json::from_slice(&bytes).map_err(|error| {
                McpError::Protocol(format!(
                    "invalid JSON from MCP HTTP server (status {}): {error}",
                    status.as_u16()
                ))
            })?;
            match value {
                Value::Array(items) => {
                    for item in items {
                        if self
                            .events_tx
                            .send(TransportEvent::Message(item))
                            .await
                            .is_err()
                        {
                            return Ok(());
                        }
                    }
                }
                other => {
                    let _ = self.events_tx.send(TransportEvent::Message(other)).await;
                }
            }
            return Ok(());
        }

        let body_text = read_body_excerpt(response, ERROR_BODY_EXCERPT_BYTES).await;
        if status == StatusCode::NOT_FOUND && had_session_id.is_some() {
            self.clear_session_id();
            return Err(McpError::SessionExpired {
                status: status.as_u16(),
                body: body_text,
            });
        }
        if status == StatusCode::BAD_REQUEST && is_session_expired_body(&body_text) {
            self.clear_session_id();
            return Err(McpError::SessionExpired {
                status: status.as_u16(),
                body: body_text,
            });
        }
        Err(McpError::HttpStatus {
            status: status.as_u16(),
            body: body_text,
        })
    }

    async fn close_inner(&self) -> Result<(), McpError> {
        if self.closed.swap(true, Ordering::SeqCst) {
            return Ok(());
        }
        {
            let mut pumps = self
                .pumps
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            for pump in pumps.drain(..) {
                pump.abort();
            }
        }
        let session = self.session_id();
        if session.is_some() {
            let headers = self.build_headers(false);
            let future = self.client.delete(self.url.clone()).headers(headers).send();
            let _ = tokio::time::timeout(DELETE_TIMEOUT, future).await;
            self.clear_session_id();
        }
        let _ = self.events_tx.try_send(TransportEvent::Closed {
            reason: "MCP Streamable HTTP transport closed".to_string(),
            exit_code: None,
        });
        Ok(())
    }
}

impl Drop for StreamableHttpTransport {
    fn drop(&mut self) {
        self.closed.store(true, Ordering::SeqCst);
        if let Ok(mut pumps) = self.pumps.lock() {
            for pump in pumps.drain(..) {
                pump.abort();
            }
        }
    }
}

impl Transport for StreamableHttpTransport {
    fn transport_type(&self) -> TransportKind {
        TransportKind::Http
    }

    fn start(&self) -> BoxFuture<'_, Result<(), McpError>> {
        Box::pin(async move {
            if self.closed.load(Ordering::SeqCst) {
                return Err(McpError::ConnectionClosed(
                    "Streamable HTTP transport is closed".to_string(),
                ));
            }
            self.started.store(true, Ordering::SeqCst);
            Ok(())
        })
    }

    fn send(&self, message: Value) -> BoxFuture<'_, Result<(), McpError>> {
        Box::pin(self.send_inner(message))
    }

    fn close(&self) -> BoxFuture<'_, Result<(), McpError>> {
        Box::pin(self.close_inner())
    }

    fn take_events(&self) -> Option<mpsc::Receiver<TransportEvent>> {
        self.events_rx
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .take()
    }

    fn set_protocol_version(&self, version: &str) {
        if let Ok(mut guard) = self.protocol_version.write() {
            *guard = Some(version.to_string());
        }
    }

    fn protocol_version(&self) -> Option<String> {
        self.protocol_version
            .read()
            .ok()
            .and_then(|guard| guard.clone())
    }

    fn session_id(&self) -> Option<String> {
        self.session_id.read().ok().and_then(|guard| guard.clone())
    }

    fn is_closed(&self) -> bool {
        self.closed.load(Ordering::SeqCst)
    }
}

async fn pump_sse_response(
    response: reqwest::Response,
    tx: mpsc::Sender<TransportEvent>,
    expected_id: Option<RequestId>,
) {
    let mut stream = response.bytes_stream();
    let mut parser = SseParser::new();
    let mut seen_expected = expected_id.is_none();

    while let Some(chunk) = stream.next().await {
        match chunk {
            Ok(bytes) => {
                for event in parser.feed(&bytes) {
                    if !matches!(event.event.as_deref(), None | Some("message")) {
                        continue;
                    }
                    if !dispatch_sse_payload(&event.data, &tx, &expected_id, &mut seen_expected)
                        .await
                    {
                        return;
                    }
                }
            }
            Err(error) => {
                if let Some(id) = expected_id {
                    if !seen_expected {
                        let _ = tx
                            .send(TransportEvent::RequestFailed {
                                id,
                                error: McpError::Network(format!(
                                    "SSE response stream failed: {}",
                                    error.without_url()
                                )),
                            })
                            .await;
                    }
                }
                return;
            }
        }
    }

    if let Some(event) = parser.finish() {
        if matches!(event.event.as_deref(), None | Some("message"))
            && !dispatch_sse_payload(&event.data, &tx, &expected_id, &mut seen_expected).await
        {
            return;
        }
    }
    if let Some(id) = expected_id {
        if !seen_expected {
            let _ = tx
                .send(TransportEvent::RequestFailed {
                    id,
                    error: McpError::ConnectionClosed(
                        "SSE stream ended before delivering the JSON-RPC response".to_string(),
                    ),
                })
                .await;
        }
    }
}

async fn dispatch_sse_payload(
    data: &str,
    tx: &mpsc::Sender<TransportEvent>,
    expected_id: &Option<RequestId>,
    seen_expected: &mut bool,
) -> bool {
    let value: Value = match serde_json::from_str(data) {
        Ok(value) => value,
        Err(error) => {
            warn!(target: "witcode_mcp::http", %error, "ignoring malformed JSON in SSE event");
            return true;
        }
    };
    let items: Vec<Value> = match value {
        Value::Array(items) => items,
        other => vec![other],
    };
    for item in items {
        if let Some(expected) = expected_id {
            if is_response_for(&item, expected) {
                *seen_expected = true;
            }
        }
        if tx.send(TransportEvent::Message(item)).await.is_err() {
            return false;
        }
    }
    true
}

fn is_response_for(value: &Value, expected: &RequestId) -> bool {
    let Some(object) = value.as_object() else {
        return false;
    };
    if object.contains_key("method") {
        return false;
    }
    if !object.contains_key("result") && !object.contains_key("error") {
        return false;
    }
    match object.get("id") {
        Some(id) if !id.is_null() => crate::protocol::parse_request_id(id)
            .map(|parsed| parsed == *expected)
            .unwrap_or(false),
        _ => false,
    }
}

fn map_reqwest_error(error: reqwest::Error) -> McpError {
    let is_timeout = error.is_timeout();
    let message = error.without_url().to_string();
    if is_timeout {
        McpError::Network(format!("HTTP request timed out: {message}"))
    } else {
        McpError::Network(message)
    }
}

fn proxy_config_error(error: ProxyConfigError) -> McpError {
    McpError::Config(format!("invalid MCP HTTP proxy configuration: {error}"))
}

async fn read_body_excerpt(response: reqwest::Response, max_bytes: usize) -> String {
    let mut stream = response.bytes_stream();
    let mut buffer = Vec::new();
    while let Some(chunk) = stream.next().await {
        let Ok(bytes) = chunk else {
            break;
        };
        let remaining = max_bytes.saturating_sub(buffer.len());
        if bytes.len() > remaining {
            buffer.extend_from_slice(&bytes[..remaining]);
        } else {
            buffer.extend_from_slice(&bytes);
        }
        if buffer.len() >= max_bytes {
            break;
        }
    }
    String::from_utf8_lossy(&buffer).into_owned()
}

pub fn is_session_expired_body(body: &str) -> bool {
    let lower = body.to_ascii_lowercase();
    lower.contains("server not initialized")
        || lower.contains("no valid session id")
        || lower.contains("mcp-session-id header is required")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn session_expired_body_matches_upstream_phrases() {
        assert!(is_session_expired_body("Server not initialized"));
        assert!(is_session_expired_body(
            "{\"error\":\"No valid session ID\"}"
        ));
        assert!(is_session_expired_body("Mcp-Session-Id header is required"));
        assert!(!is_session_expired_body("invalid params"));
    }

    #[test]
    fn config_rejects_non_http_schemes_and_bad_headers() {
        assert!(HttpTransportConfig::new("ftp://example.test/mcp", BTreeMap::new()).is_err());
        assert!(HttpTransportConfig::new("not a url", BTreeMap::new()).is_err());
        let mut headers = BTreeMap::new();
        headers.insert("bad name".to_string(), "value".to_string());
        let config = HttpTransportConfig::new("https://example.test/mcp", headers).unwrap();
        assert!(StreamableHttpTransport::new(config).is_err());
    }
}
