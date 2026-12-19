//! Minimal HTTP/1.1 request parser and response writer for the loopback server.
//!
//! Only one request per connection is supported (`Connection: close` on every non-upgrade
//! response). Request targets must be origin-form paths without query string or fragment; any
//! `?` is refused by [`read_request_head`] (this is stricter than refusing only ticket names, so
//! percent-encoding/case/separator tricks cannot smuggle a query ticket).

use std::fmt::Write as _;

use serde_json::{json, Value};
use tokio::io::AsyncBufReadExt;

use super::ws;

/// Maximum number of header lines accepted in a request.
pub(crate) const MAX_HEADER_COUNT: usize = 64;

/// JSON envelope error codes (non-zero, contract `httpError` shape `{code, msg, data:null}`).
pub(crate) const ERR_BAD_REQUEST: i64 = 1000;
pub(crate) const ERR_QUERY_NOT_ALLOWED: i64 = 1001;
pub(crate) const ERR_INVALID_HOST: i64 = 1002;
pub(crate) const ERR_ORIGIN_NOT_ALLOWED: i64 = 1003;
pub(crate) const ERR_NOT_FOUND: i64 = 1004;
pub(crate) const ERR_METHOD_NOT_ALLOWED: i64 = 1005;
pub(crate) const ERR_PAYLOAD_TOO_LARGE: i64 = 1006;
pub(crate) const ERR_UNSUPPORTED_MEDIA_TYPE: i64 = 1007;
pub(crate) const ERR_UPGRADE_REQUIRED: i64 = 1008;
pub(crate) const ERR_HEADER_TOO_LARGE: i64 = 1009;
pub(crate) const ERR_UNSUPPORTED_HTTP_VERSION: i64 = 1010;
pub(crate) const ERR_REQUEST_TIMEOUT: i64 = 1011;
pub(crate) const ERR_CONNECTION_LIMIT: i64 = 1020;
pub(crate) const ERR_INTERNAL: i64 = 1500;

/// Parsed HTTP/1.1 request head.
#[derive(Clone, Debug)]
pub(crate) struct HttpRequest {
    pub method: String,
    pub path: String,
    pub headers: Vec<(String, String)>,
}

impl HttpRequest {
    fn header_values(&self, name: &str) -> Vec<&str> {
        self.headers
            .iter()
            .filter(|(key, _)| key == name)
            .map(|(_, value)| value.as_str())
            .collect()
    }

    /// Returns the single value for `name`; duplicate headers are rejected as a bad request.
    pub(crate) fn single_header(&self, name: &str) -> Result<Option<&str>, HttpFailure> {
        let values = self.header_values(name);
        if values.len() > 1 {
            return Err(HttpFailure::new(
                400,
                ERR_BAD_REQUEST,
                format!("duplicate `{name}` header"),
            ));
        }
        Ok(values.first().copied())
    }

    /// True when any value of header `name` contains `token` in its comma-separated list.
    pub(crate) fn header_has_token(&self, name: &str, token: &str) -> bool {
        self.header_values(name).into_iter().any(|value| {
            value
                .split(',')
                .any(|part| part.trim().eq_ignore_ascii_case(token))
        })
    }
}

/// An HTTP failure ready to be rendered as a JSON error envelope.
#[derive(Clone, Debug)]
pub(crate) struct HttpFailure {
    pub status: u16,
    pub code: i64,
    pub msg: String,
    pub extra_headers: Vec<(String, String)>,
}

impl HttpFailure {
    pub(crate) fn new(status: u16, code: i64, msg: impl Into<String>) -> Self {
        Self {
            status,
            code,
            msg: msg.into(),
            extra_headers: Vec::new(),
        }
    }

    pub(crate) fn with_header(mut self, name: &str, value: &str) -> Self {
        self.extra_headers.push((name.to_owned(), value.to_owned()));
        self
    }
}

/// Complete HTTP response (either a JSON response or a 101 WebSocket upgrade).
#[derive(Clone, Debug)]
pub(crate) struct HttpResponse {
    pub status: u16,
    pub extra_headers: Vec<(String, String)>,
    pub body: Vec<u8>,
    pub upgrade: bool,
}

impl HttpResponse {
    pub(crate) fn ok_data(data: Value) -> Self {
        let envelope = json!({ "code": 0i64, "msg": "ok", "data": data });
        let body = serde_json::to_vec(&envelope).unwrap_or_else(|_| internal_error_body());
        Self {
            status: 200,
            extra_headers: Vec::new(),
            body,
            upgrade: false,
        }
    }

    pub(crate) fn error(failure: &HttpFailure) -> Self {
        let envelope = json!({
            "code": failure.code,
            "msg": failure.msg,
            "data": Value::Null,
        });
        let body = serde_json::to_vec(&envelope).unwrap_or_else(|_| internal_error_body());
        Self {
            status: failure.status,
            extra_headers: failure.extra_headers.clone(),
            body,
            upgrade: false,
        }
    }

    pub(crate) fn upgrade(accept: &str) -> Self {
        Self {
            status: 101,
            extra_headers: vec![
                ("Upgrade".to_owned(), "websocket".to_owned()),
                ("Connection".to_owned(), "Upgrade".to_owned()),
                ("Sec-WebSocket-Accept".to_owned(), accept.to_owned()),
            ],
            body: Vec::new(),
            upgrade: true,
        }
    }

    pub(crate) fn to_bytes(&self) -> Vec<u8> {
        let mut head = String::new();
        let _ = write!(
            head,
            "HTTP/1.1 {} {}\r\n",
            self.status,
            reason_phrase(self.status)
        );
        for (name, value) in &self.extra_headers {
            let _ = write!(head, "{name}: {value}\r\n");
        }
        head.push_str("Cache-Control: no-store\r\n");
        head.push_str("X-Content-Type-Options: nosniff\r\n");
        if self.upgrade {
            head.push_str("\r\n");
            return head.into_bytes();
        }
        let _ = write!(
            head,
            "Content-Type: application/json; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            self.body.len()
        );
        let mut bytes = head.into_bytes();
        bytes.extend_from_slice(&self.body);
        bytes
    }
}

fn internal_error_body() -> Vec<u8> {
    b"{\"code\":1500,\"msg\":\"internal error\",\"data\":null}".to_vec()
}

fn reason_phrase(status: u16) -> &'static str {
    match status {
        101 => "Switching Protocols",
        200 => "OK",
        400 => "Bad Request",
        401 => "Unauthorized",
        403 => "Forbidden",
        404 => "Not Found",
        405 => "Method Not Allowed",
        408 => "Request Timeout",
        409 => "Conflict",
        413 => "Payload Too Large",
        415 => "Unsupported Media Type",
        426 => "Upgrade Required",
        429 => "Too Many Requests",
        431 => "Request Header Fields Too Large",
        500 => "Internal Server Error",
        503 => "Service Unavailable",
        505 => "HTTP Version Not Supported",
        _ => "Error",
    }
}

fn is_token_char(byte: u8) -> bool {
    byte.is_ascii_alphanumeric()
        || matches!(
            byte,
            b'!' | b'#'
                | b'$'
                | b'%'
                | b'&'
                | b'\''
                | b'*'
                | b'+'
                | b'-'
                | b'.'
                | b'^'
                | b'_'
                | b'`'
                | b'|'
                | b'~'
        )
}

fn is_token(value: &str) -> bool {
    !value.is_empty() && value.bytes().all(is_token_char)
}

fn bad_request(msg: impl Into<String>) -> HttpFailure {
    HttpFailure::new(400, ERR_BAD_REQUEST, msg)
}

/// Reads and validates an HTTP/1.1 request head (request line + headers) from `reader`.
///
/// The caller enforces deadlines with `tokio::time::timeout`. A query string anywhere in the
/// request target is refused with `400` (`ERR_QUERY_NOT_ALLOWED`).
pub(crate) async fn read_request_head<R: AsyncBufReadExt + Unpin>(
    reader: &mut R,
    max_header_bytes: usize,
) -> Result<HttpRequest, HttpFailure> {
    let mut total = 0usize;
    let mut request_line: Option<String> = None;
    let mut headers: Vec<(String, String)> = Vec::new();

    loop {
        let mut line = Vec::new();
        let read = reader
            .read_until(b'\n', &mut line)
            .await
            .map_err(|_| bad_request("failed to read request"))?;
        if read == 0 {
            return Err(bad_request("unexpected end of request"));
        }
        total = total.saturating_add(read);
        if total > max_header_bytes {
            return Err(HttpFailure::new(
                431,
                ERR_HEADER_TOO_LARGE,
                "request headers too large",
            ));
        }
        if !line.ends_with(b"\r\n") {
            return Err(bad_request("request lines must end with CRLF"));
        }
        line.truncate(line.len() - 2);
        if line.is_empty() {
            if request_line.is_some() {
                break;
            }
            return Err(bad_request("missing request line"));
        }
        if request_line.is_none() {
            request_line = Some(
                String::from_utf8(line).map_err(|_| bad_request("request line must be ASCII"))?,
            );
            continue;
        }
        if headers.len() >= MAX_HEADER_COUNT {
            return Err(HttpFailure::new(
                431,
                ERR_HEADER_TOO_LARGE,
                "too many request headers",
            ));
        }
        if line.starts_with(b" ") || line.starts_with(b"\t") {
            return Err(bad_request("obsolete header line folding is not allowed"));
        }
        let line = String::from_utf8(line).map_err(|_| bad_request("headers must be ASCII"))?;
        let (name, value) = line
            .split_once(':')
            .ok_or_else(|| bad_request("malformed header line"))?;
        if !is_token(name) {
            return Err(bad_request("invalid header name"));
        }
        let value = value.trim_matches(|c| c == ' ' || c == '\t');
        if value
            .bytes()
            .any(|b| (b < 0x20 && b != b'\t') || b == 0x7f || b >= 0x80)
        {
            return Err(bad_request("invalid header value"));
        }
        headers.push((name.to_ascii_lowercase(), value.to_owned()));
    }

    let request_line = request_line.ok_or_else(|| bad_request("missing request line"))?;
    let mut parts = request_line.split(' ');
    let method = parts.next().unwrap_or_default();
    let target = parts.next().unwrap_or_default();
    let version = parts.next().unwrap_or_default();
    if parts.next().is_some()
        || method.is_empty()
        || target.is_empty()
        || version.is_empty()
        || !is_token(method)
    {
        return Err(bad_request("malformed request line"));
    }
    if !version.starts_with("HTTP/") {
        return Err(bad_request("malformed HTTP version"));
    }
    if version != "HTTP/1.1" {
        return Err(HttpFailure::new(
            505,
            ERR_UNSUPPORTED_HTTP_VERSION,
            "only HTTP/1.1 is supported",
        ));
    }
    if !target.starts_with('/') {
        return Err(bad_request("request target must be origin-form"));
    }
    if target
        .bytes()
        .any(|b| b.is_ascii_control() || b == b' ' || b == b'\\')
    {
        return Err(bad_request("invalid request target"));
    }
    if target.contains('?') {
        return Err(HttpFailure::new(
            400,
            ERR_QUERY_NOT_ALLOWED,
            "query strings are not allowed",
        ));
    }
    if target.contains('#') {
        return Err(bad_request("fragment in request target"));
    }

    Ok(HttpRequest {
        method: method.to_owned(),
        path: target.to_owned(),
        headers,
    })
}

/// Validates the `Host` header against the bound loopback `host:port` (DNS-rebinding guard).
///
/// Only `127.0.0.1:<port>` and `[::1]:<port>` are accepted (case-insensitive host, explicit port).
pub(crate) fn validate_host(req: &HttpRequest, port: u16) -> Result<(), HttpFailure> {
    let host = req
        .single_header("host")?
        .ok_or_else(|| HttpFailure::new(400, ERR_INVALID_HOST, "missing Host header"))?;
    let host = host.trim();
    let v4 = format!("127.0.0.1:{port}");
    let v6 = format!("[::1]:{port}");
    if host.eq_ignore_ascii_case(&v4) || host.eq_ignore_ascii_case(&v6) {
        Ok(())
    } else {
        Err(HttpFailure::new(
            400,
            ERR_INVALID_HOST,
            "Host header must be loopback host:port",
        ))
    }
}

/// Validates the WebSocket upgrade request headers and returns the `Sec-WebSocket-Accept` value.
pub(crate) fn validate_ws_upgrade(req: &HttpRequest) -> Result<String, HttpFailure> {
    if !req.header_has_token("upgrade", "websocket") {
        return Err(
            HttpFailure::new(426, ERR_UPGRADE_REQUIRED, "expected WebSocket upgrade")
                .with_header("Upgrade", "websocket")
                .with_header("Sec-WebSocket-Version", "13"),
        );
    }
    if !req.header_has_token("connection", "upgrade") {
        return Err(bad_request("Connection header must include Upgrade"));
    }
    match req.single_header("sec-websocket-version")?.map(str::trim) {
        Some("13") => {}
        Some(_) => {
            return Err(HttpFailure::new(
                426,
                ERR_UPGRADE_REQUIRED,
                "unsupported Sec-WebSocket-Version",
            )
            .with_header("Sec-WebSocket-Version", "13"));
        }
        None => return Err(bad_request("missing Sec-WebSocket-Version header")),
    }
    let key = req
        .single_header("sec-websocket-key")?
        .map(str::trim)
        .ok_or_else(|| bad_request("missing Sec-WebSocket-Key header"))?;
    if !ws::is_valid_ws_key(key) {
        return Err(bad_request("invalid Sec-WebSocket-Key header"));
    }
    Ok(ws::websocket_accept(key))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn req(headers: &[(&str, &str)]) -> HttpRequest {
        HttpRequest {
            method: "GET".to_owned(),
            path: "/api/v1/remote/ws2".to_owned(),
            headers: headers
                .iter()
                .map(|(k, v)| (k.to_ascii_lowercase(), (*v).to_owned()))
                .collect(),
        }
    }

    #[test]
    fn host_validation_accepts_only_exact_loopback_with_port() {
        assert!(validate_host(&req(&[("host", "127.0.0.1:4311")]), 4311).is_ok());
        assert!(validate_host(&req(&[("host", "[::1]:4311")]), 4311).is_ok());
        assert!(validate_host(&req(&[("host", "127.0.0.1:4312")]), 4311).is_err());
        assert!(validate_host(&req(&[("host", "127.0.0.1")]), 4311).is_err());
        assert!(validate_host(&req(&[("host", "localhost:4311")]), 4311).is_err());
        assert!(validate_host(&req(&[("host", "evil.example:4311")]), 4311).is_err());
        assert!(validate_host(&req(&[("host", "127.0.0.1:4311@evil")]), 4311).is_err());
        assert!(validate_host(&req(&[]), 4311).is_err());
        assert!(validate_host(
            &req(&[("host", "127.0.0.1:4311"), ("host", "127.0.0.1:4311")]),
            4311
        )
        .is_err());
    }

    #[test]
    fn response_includes_security_headers_and_envelope() {
        let ok = HttpResponse::ok_data(json!({"x": 1}));
        let bytes = ok.to_bytes();
        let split = bytes
            .windows(4)
            .position(|w| w == b"\r\n\r\n")
            .expect("header terminator");
        let text = String::from_utf8(bytes[..split].to_vec()).unwrap();
        let body: Value = serde_json::from_slice(&bytes[split + 4..]).unwrap();
        assert!(text.starts_with("HTTP/1.1 200 OK\r\n"));
        assert!(text.contains("Cache-Control: no-store\r\n"));
        assert!(text.contains("X-Content-Type-Options: nosniff\r\n"));
        assert!(text.contains("Content-Type: application/json; charset=utf-8\r\n"));
        assert!(text.contains("Connection: close"));
        assert_eq!(body, json!({"code": 0, "msg": "ok", "data": {"x": 1}}));

        let err = HttpResponse::error(&HttpFailure::new(403, ERR_ORIGIN_NOT_ALLOWED, "nope"));
        let bytes = err.to_bytes();
        let split = bytes
            .windows(4)
            .position(|w| w == b"\r\n\r\n")
            .expect("header terminator");
        let text = String::from_utf8(bytes[..split].to_vec()).unwrap();
        let body: Value = serde_json::from_slice(&bytes[split + 4..]).unwrap();
        assert!(text.starts_with("HTTP/1.1 403 Forbidden\r\n"));
        assert!(text.contains("Cache-Control: no-store\r\n"));
        assert_eq!(body, json!({"code": 1003, "msg": "nope", "data": null}));

        let upgrade = HttpResponse::upgrade("abc");
        let text = String::from_utf8(upgrade.to_bytes()).unwrap();
        assert!(text.starts_with("HTTP/1.1 101 Switching Protocols\r\n"));
        assert!(text.contains("Upgrade: websocket\r\n"));
        assert!(text.contains("Sec-WebSocket-Accept: abc\r\n"));
        assert!(text.contains("Cache-Control: no-store\r\n"));
        assert!(text.contains("X-Content-Type-Options: nosniff\r\n"));
        assert!(text.ends_with("\r\n\r\n"));
        assert!(!text.contains("Content-Length"));
    }

    fn header_contains_token_check() {
        let r = req(&[
            ("upgrade", "WebSocket"),
            ("connection", "keep-alive, Upgrade"),
        ]);
        assert!(r.header_has_token("upgrade", "websocket"));
        assert!(r.header_has_token("connection", "upgrade"));
        assert!(!r.header_has_token("connection", "close"));
    }

    #[test]
    fn header_token_matching_is_case_insensitive_and_list_aware() {
        header_contains_token_check();
    }
}
