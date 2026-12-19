//! Relay V2 wire contract codec, ported from
//! `ui/vendor/witcode/shared/src/web-remote-relay/contract.ts`.
//!
//! Request and WebSocket frames are validated strictly (`z.strictObject`: unknown keys and
//! wrong types are rejected); HTTP responses tolerate unknown instead of rejecting them
//! (`z.object` behaviour), while still enforcing the declared fields, identifier shapes, the
//! 16-byte base64url token regex and Unix-second bounds.

use serde_json::{Map, Value};

/// Relay V2 HTTP paths (contract.ts `WEB_REMOTE_CONTROL_RELAY_V2_HTTP`).
pub const HTTP_REGISTER_PATH: &str = "/api/v1/remote/device";
pub const HTTP_LIST_PATH: &str = "/api/v1/remote/device";
pub const HTTP_DELETE_PATH: &str = "/api/v1/remote/device/delete";
pub const HTTP_TOKEN_PATH: &str = "/api/v1/remote/token";
/// Relay V2 WebSocket path (`WEB_REMOTE_CONTROL_RELAY_V2_WS_PATH`).
pub const WS_PATH: &str = "/api/v1/remote/ws2";

/// Maximum Unix timestamp accepted by the contract (`unixSeconds`).
pub const MAX_UNIX_SECONDS: u64 = 253_402_300_799;

/// Errors from Relay V2 frame/request/response parsing and encoding.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum FrameError {
    #[error("frame exceeds the maximum size of {max_bytes} bytes")]
    FrameTooLarge { max_bytes: usize },
    #[error("invalid JSON: {0}")]
    InvalidJson(String),
    #[error("invalid Relay V2 WebSocket frame: {0}")]
    InvalidFrame(String),
    #[error("invalid Relay V2 HTTP request: {0}")]
    InvalidRequest(String),
    #[error("invalid Relay V2 HTTP response: {0}")]
    InvalidResponse(String),
}

/// Connection role used by the Relay V2 `token` request.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum RelayRole {
    Device,
    Terminal,
}

/// Pairing status reported by relay frames.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum PairStatus {
    Waiting,
    Matched,
}

/// Relay error codes (`errorCode` in contract.ts).
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum RelayErrorCode {
    AuthFailed,
    WrongParam,
    Kicked,
    Internal,
    DeviceOffline,
}

/// Device metadata (`meta` object).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RelayMeta {
    pub name: Option<String>,
    pub platform: Option<String>,
    pub version: Option<String>,
}

/// Outgoing (client -> relay) WebSocket message.
#[derive(Clone, Debug, PartialEq)]
pub enum ClientMessage {
    AuthInit {
        device_sid: String,
        meta: Option<RelayMeta>,
        client_ts: Option<u64>,
    },
    PairStatusQuery {
        client_ts: Option<u64>,
    },
    Data {
        payload: Value,
        client_ts: Option<u64>,
    },
}

/// Incoming (relay -> client) WebSocket message.
#[derive(Clone, Debug, PartialEq)]
pub enum ServerMessage {
    AuthAck {
        device_sid: String,
        terminal_sid: Option<String>,
        pair_status: PairStatus,
        server_ts: Option<u64>,
    },
    PairStatusAck {
        terminal_sid: Option<String>,
        pair_status: PairStatus,
        server_ts: Option<u64>,
    },
    Data {
        payload: Value,
        server_ts: Option<u64>,
    },
    Error {
        code: RelayErrorCode,
        message: Option<String>,
        server_ts: Option<u64>,
    },
}

/// Relay V2 HTTP operations.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum HttpOperation {
    Register,
    List,
    Delete,
    Token,
}

impl HttpOperation {
    /// HTTP method per `WEB_REMOTE_CONTROL_RELAY_V2_HTTP`.
    pub fn method(self) -> &'static str {
        match self {
            Self::Register => "POST",
            Self::List => "GET",
            Self::Delete => "POST",
            Self::Token => "POST",
        }
    }

    /// HTTP path per `WEB_REMOTE_CONTROL_RELAY_V2_HTTP`.
    pub fn path(self) -> &'static str {
        match self {
            Self::Register => HTTP_REGISTER_PATH,
            Self::List => HTTP_LIST_PATH,
            Self::Delete => HTTP_DELETE_PATH,
            Self::Token => HTTP_TOKEN_PATH,
        }
    }
}

/// Typed Relay V2 HTTP request body.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum HttpRequest {
    Register { device_mid: String },
    List,
    Delete { device_sid: String },
    Token { role: RelayRole },
}

impl HttpRequest {
    pub fn operation(&self) -> HttpOperation {
        match self {
            Self::Register { .. } => HttpOperation::Register,
            Self::List => HttpOperation::List,
            Self::Delete { .. } => HttpOperation::Delete,
            Self::Token { .. } => HttpOperation::Token,
        }
    }
}

/// Device record returned by `register` / `list`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RelayDevice {
    pub device_sid: String,
    pub device_mid: String,
    pub online: bool,
    pub created_at: u64,
    pub meta: RelayMeta,
}

/// Token payload returned by `token`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RelayToken {
    pub token: String,
    pub expires_in: u64,
}

/// Non-zero HTTP error envelope.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RelayHttpError {
    pub code: i64,
    pub msg: String,
}

/// Typed payload of a successful (`code: 0`) HTTP response.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum HttpResponseData {
    Register(RelayDevice),
    List(Vec<RelayDevice>),
    Delete,
    Token(RelayToken),
}

/// Parsed Relay V2 HTTP response envelope.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum HttpResponse {
    Success { msg: String, data: HttpResponseData },
    Error { msg: String, error: RelayHttpError },
}

/// Returns true when `value` satisfies the contract `identifier` schema: non-empty after trim,
/// 1..=128 UTF-16 code units (JS `.length`).
///
/// Trim follows JavaScript `String.prototype.trim()` (WhiteSpace + LineTerminator, including
/// U+FEFF and excluding U+0085), matching the contract's Zod `.trim()` validation.
pub fn is_identifier(value: &str) -> bool {
    if value.trim_matches(is_js_whitespace).is_empty() {
        return false;
    }
    let units = value.encode_utf16().count();
    (1..=128).contains(&units)
}

/// JavaScript `String.prototype.trim()` whitespace: WhiteSpace + LineTerminator code points
/// (ECMA-262 §12.2 / §12.3). Notably includes U+FEFF and excludes U+0085.
fn is_js_whitespace(c: char) -> bool {
    matches!(
        c,
        '\u{0009}'
            | '\u{000A}'
            | '\u{000B}'
            | '\u{000C}'
            | '\u{000D}'
            | '\u{0020}'
            | '\u{00A0}'
            | '\u{1680}'
            | '\u{2000}'
            ..='\u{200A}'
                | '\u{2028}'
                | '\u{2029}'
                | '\u{202F}'
                | '\u{205F}'
                | '\u{3000}'
                | '\u{FEFF}'
    )
}

/// Returns true when `value` satisfies the contract `deviceSid` schema (identifier plus <= 128
/// UTF-8 bytes).
pub fn is_device_sid(value: &str) -> bool {
    is_identifier(value) && value.len() <= 128
}

/// Returns true when `value` matches the 16-byte unpadded base64url token regex
/// `^[A-Za-z0-9_-]{21}[AQgw]$`.
pub fn is_relay_token(value: &str) -> bool {
    let bytes = value.as_bytes();
    if bytes.len() != 22 {
        return false;
    }
    let head_ok = bytes[..21]
        .iter()
        .all(|b| b.is_ascii_alphanumeric() || *b == b'-' || *b == b'_');
    let tail_ok = matches!(bytes[21], b'A' | b'Q' | b'g' | b'w');
    head_ok && tail_ok
}

fn is_unix_seconds_value(value: &Value) -> Option<u64> {
    let raw = value.as_u64()?;
    (raw <= MAX_UNIX_SECONDS).then_some(raw)
}

fn from_json_slice(bytes: &[u8], max_frame_bytes: usize) -> Result<Value, FrameError> {
    if bytes.len() > max_frame_bytes {
        return Err(FrameError::FrameTooLarge {
            max_bytes: max_frame_bytes,
        });
    }
    serde_json::from_slice(bytes).map_err(|e| FrameError::InvalidJson(e.to_string()))
}

fn expect_object<'a>(value: &'a Value, context: &str) -> Result<&'a Map<String, Value>, String> {
    value
        .as_object()
        .ok_or_else(|| format!("{context} must be a JSON object"))
}

fn check_strict_keys(
    map: &Map<String, Value>,
    allowed: &[&str],
    context: &str,
) -> Result<(), String> {
    for key in map.keys() {
        if !allowed.contains(&key.as_str()) {
            return Err(format!("{context}: unknown field `{key}`"));
        }
    }
    Ok(())
}

fn require_string(map: &Map<String, Value>, key: &str, context: &str) -> Result<String, String> {
    let value = map
        .get(key)
        .ok_or_else(|| format!("{context}: missing `{key}`"))?;
    value
        .as_str()
        .map(ToOwned::to_owned)
        .ok_or_else(|| format!("{context}: `{key}` must be a string"))
}

fn optional_string(
    map: &Map<String, Value>,
    key: &str,
    context: &str,
) -> Result<Option<String>, String> {
    match map.get(key) {
        None => Ok(None),
        Some(value) => value
            .as_str()
            .map(|s| Some(s.to_owned()))
            .ok_or_else(|| format!("{context}: `{key}` must be a string")),
    }
}

fn optional_unix_seconds(
    map: &Map<String, Value>,
    key: &str,
    context: &str,
) -> Result<Option<u64>, String> {
    match map.get(key) {
        None => Ok(None),
        Some(value) => is_unix_seconds_value(value)
            .map(Some)
            .ok_or_else(|| format!("{context}: `{key}` must be a Unix-seconds integer")),
    }
}

fn parse_meta_strict(value: &Value, context: &str) -> Result<RelayMeta, String> {
    let map = expect_object(value, context)?;
    check_strict_keys(map, &["name", "platform", "version"], context)?;
    Ok(RelayMeta {
        name: optional_string(map, "name", context)?,
        platform: optional_string(map, "platform", context)?,
        version: optional_string(map, "version", context)?,
    })
}

fn parse_meta_lenient(value: &Value, context: &str) -> Result<RelayMeta, String> {
    let map = expect_object(value, context)?;
    // Response schemas ignore unknown fields (z.object default strips unknown keys).
    Ok(RelayMeta {
        name: optional_string(map, "name", context)?,
        platform: optional_string(map, "platform", context)?,
        version: optional_string(map, "version", context)?,
    })
}

fn meta_to_value(meta: &RelayMeta) -> Value {
    let mut map = Map::new();
    if let Some(name) = &meta.name {
        map.insert("name".to_owned(), Value::String(name.clone()));
    }
    if let Some(platform) = &meta.platform {
        map.insert("platform".to_owned(), Value::String(platform.clone()));
    }
    if let Some(version) = &meta.version {
        map.insert("version".to_owned(), Value::String(version.clone()));
    }
    Value::Object(map)
}

fn parse_pair_status(raw: &str, context: &str) -> Result<PairStatus, String> {
    match raw {
        "waiting" => Ok(PairStatus::Waiting),
        "matched" => Ok(PairStatus::Matched),
        other => Err(format!("{context}: invalid pair_status `{other}`")),
    }
}

fn pair_status_str(status: PairStatus) -> &'static str {
    match status {
        PairStatus::Waiting => "waiting",
        PairStatus::Matched => "matched",
    }
}

fn parse_error_code(raw: &str, context: &str) -> Result<RelayErrorCode, String> {
    match raw {
        "AUTH_FAILED" => Ok(RelayErrorCode::AuthFailed),
        "WRONG_PARAM" => Ok(RelayErrorCode::WrongParam),
        "KICKED" => Ok(RelayErrorCode::Kicked),
        "INTERNAL" => Ok(RelayErrorCode::Internal),
        "DEVICE_OFFLINE" => Ok(RelayErrorCode::DeviceOffline),
        other => Err(format!("{context}: invalid error code `{other}`")),
    }
}

fn error_code_str(code: RelayErrorCode) -> &'static str {
    match code {
        RelayErrorCode::AuthFailed => "AUTH_FAILED",
        RelayErrorCode::WrongParam => "WRONG_PARAM",
        RelayErrorCode::Kicked => "KICKED",
        RelayErrorCode::Internal => "INTERNAL",
        RelayErrorCode::DeviceOffline => "DEVICE_OFFLINE",
    }
}

impl ClientMessage {
    /// Validates field constraints before encoding.
    pub fn validate(&self) -> Result<(), String> {
        match self {
            Self::AuthInit {
                device_sid,
                meta: _,
                client_ts,
            } => {
                if !is_device_sid(device_sid) {
                    return Err("auth_init: invalid device_sid".to_owned());
                }
                if let Some(ts) = client_ts {
                    if *ts > MAX_UNIX_SECONDS {
                        return Err("auth_init: client_ts out of range".to_owned());
                    }
                }
                Ok(())
            }
            Self::PairStatusQuery { client_ts } => {
                if let Some(ts) = client_ts {
                    if *ts > MAX_UNIX_SECONDS {
                        return Err("pair_status_query: client_ts out of range".to_owned());
                    }
                }
                Ok(())
            }
            Self::Data {
                payload: _,
                client_ts,
            } => {
                if let Some(ts) = client_ts {
                    if *ts > MAX_UNIX_SECONDS {
                        return Err("data: client_ts out of range".to_owned());
                    }
                }
                Ok(())
            }
        }
    }

    fn to_value(&self) -> Value {
        let mut map = Map::new();
        match self {
            Self::AuthInit {
                device_sid,
                meta,
                client_ts,
            } => {
                map.insert("type".to_owned(), Value::String("auth_init".to_owned()));
                map.insert("device_sid".to_owned(), Value::String(device_sid.clone()));
                if let Some(meta) = meta {
                    map.insert("meta".to_owned(), meta_to_value(meta));
                }
                if let Some(ts) = client_ts {
                    map.insert("client_ts".to_owned(), Value::from(*ts));
                }
            }
            Self::PairStatusQuery { client_ts } => {
                map.insert(
                    "type".to_owned(),
                    Value::String("pair_status_query".to_owned()),
                );
                if let Some(ts) = client_ts {
                    map.insert("client_ts".to_owned(), Value::from(*ts));
                }
            }
            Self::Data { payload, client_ts } => {
                map.insert("type".to_owned(), Value::String("data".to_owned()));
                map.insert("payload".to_owned(), payload.clone());
                if let Some(ts) = client_ts {
                    map.insert("client_ts".to_owned(), Value::from(*ts));
                }
            }
        }
        Value::Object(map)
    }

    fn from_value(value: &Value) -> Result<Self, String> {
        let map = expect_object(value, "outgoing message")?;
        let kind = require_string(map, "type", "outgoing message")?;
        match kind.as_str() {
            "auth_init" => {
                let context = "auth_init";
                check_strict_keys(map, &["type", "device_sid", "meta", "client_ts"], context)?;
                let device_sid = require_string(map, "device_sid", context)?;
                if !is_device_sid(&device_sid) {
                    return Err(format!("{context}: invalid device_sid"));
                }
                let meta = match map.get("meta") {
                    Some(raw) => Some(parse_meta_strict(raw, context)?),
                    None => None,
                };
                let client_ts = optional_unix_seconds(map, "client_ts", context)?;
                Ok(Self::AuthInit {
                    device_sid,
                    meta,
                    client_ts,
                })
            }
            "pair_status_query" => {
                let context = "pair_status_query";
                check_strict_keys(map, &["type", "client_ts"], context)?;
                let client_ts = optional_unix_seconds(map, "client_ts", context)?;
                Ok(Self::PairStatusQuery { client_ts })
            }
            "data" => {
                let context = "data";
                check_strict_keys(map, &["type", "payload", "client_ts"], context)?;
                let payload = map
                    .get("payload")
                    .cloned()
                    .ok_or_else(|| format!("{context}: missing `payload`"))?;
                let client_ts = optional_unix_seconds(map, "client_ts", context)?;
                Ok(Self::Data { payload, client_ts })
            }
            other => Err(format!("outgoing message: unknown type `{other}`")),
        }
    }
}

impl ServerMessage {
    /// Validates field constraints before encoding.
    pub fn validate(&self) -> Result<(), String> {
        match self {
            Self::AuthAck {
                device_sid,
                terminal_sid: _,
                pair_status: _,
                server_ts,
            } => {
                if !is_device_sid(device_sid) {
                    return Err("auth_ack: invalid device_sid".to_owned());
                }
                if let Some(ts) = server_ts {
                    if *ts > MAX_UNIX_SECONDS {
                        return Err("auth_ack: server_ts out of range".to_owned());
                    }
                }
                Ok(())
            }
            Self::PairStatusAck {
                terminal_sid: _,
                pair_status: _,
                server_ts,
            } => {
                if let Some(ts) = server_ts {
                    if *ts > MAX_UNIX_SECONDS {
                        return Err("pair_status_ack: server_ts out of range".to_owned());
                    }
                }
                Ok(())
            }
            Self::Data {
                payload: _,
                server_ts,
            } => {
                if let Some(ts) = server_ts {
                    if *ts > MAX_UNIX_SECONDS {
                        return Err("data: server_ts out of range".to_owned());
                    }
                }
                Ok(())
            }
            Self::Error {
                code: _,
                message: _,
                server_ts,
            } => {
                if let Some(ts) = server_ts {
                    if *ts > MAX_UNIX_SECONDS {
                        return Err("error: server_ts out of range".to_owned());
                    }
                }
                Ok(())
            }
        }
    }

    fn to_value(&self) -> Value {
        let mut map = Map::new();
        match self {
            Self::AuthAck {
                device_sid,
                terminal_sid,
                pair_status,
                server_ts,
            } => {
                map.insert("type".to_owned(), Value::String("auth_ack".to_owned()));
                map.insert("device_sid".to_owned(), Value::String(device_sid.clone()));
                if let Some(terminal_sid) = terminal_sid {
                    map.insert(
                        "terminal_sid".to_owned(),
                        Value::String(terminal_sid.clone()),
                    );
                }
                map.insert(
                    "pair_status".to_owned(),
                    Value::String(pair_status_str(*pair_status).to_owned()),
                );
                if let Some(ts) = server_ts {
                    map.insert("server_ts".to_owned(), Value::from(*ts));
                }
            }
            Self::PairStatusAck {
                terminal_sid,
                pair_status,
                server_ts,
            } => {
                map.insert(
                    "type".to_owned(),
                    Value::String("pair_status_ack".to_owned()),
                );
                if let Some(terminal_sid) = terminal_sid {
                    map.insert(
                        "terminal_sid".to_owned(),
                        Value::String(terminal_sid.clone()),
                    );
                }
                map.insert(
                    "pair_status".to_owned(),
                    Value::String(pair_status_str(*pair_status).to_owned()),
                );
                if let Some(ts) = server_ts {
                    map.insert("server_ts".to_owned(), Value::from(*ts));
                }
            }
            Self::Data { payload, server_ts } => {
                map.insert("type".to_owned(), Value::String("data".to_owned()));
                map.insert("payload".to_owned(), payload.clone());
                if let Some(ts) = server_ts {
                    map.insert("server_ts".to_owned(), Value::from(*ts));
                }
            }
            Self::Error {
                code,
                message,
                server_ts,
            } => {
                map.insert("type".to_owned(), Value::String("error".to_owned()));
                map.insert(
                    "code".to_owned(),
                    Value::String(error_code_str(*code).to_owned()),
                );
                if let Some(message) = message {
                    map.insert("message".to_owned(), Value::String(message.clone()));
                }
                if let Some(ts) = server_ts {
                    map.insert("server_ts".to_owned(), Value::from(*ts));
                }
            }
        }
        Value::Object(map)
    }

    fn from_value(value: &Value) -> Result<Self, String> {
        let map = expect_object(value, "incoming message")?;
        let kind = require_string(map, "type", "incoming message")?;
        match kind.as_str() {
            "auth_ack" => {
                let context = "auth_ack";
                check_strict_keys(
                    map,
                    &[
                        "type",
                        "device_sid",
                        "terminal_sid",
                        "pair_status",
                        "server_ts",
                    ],
                    context,
                )?;
                let device_sid = require_string(map, "device_sid", context)?;
                if !is_device_sid(&device_sid) {
                    return Err(format!("{context}: invalid device_sid"));
                }
                let terminal_sid = optional_string(map, "terminal_sid", context)?;
                let pair_status =
                    parse_pair_status(&require_string(map, "pair_status", context)?, context)?;
                let server_ts = optional_unix_seconds(map, "server_ts", context)?;
                Ok(Self::AuthAck {
                    device_sid,
                    terminal_sid,
                    pair_status,
                    server_ts,
                })
            }
            "pair_status_ack" => {
                let context = "pair_status_ack";
                check_strict_keys(
                    map,
                    &["type", "terminal_sid", "pair_status", "server_ts"],
                    context,
                )?;
                let terminal_sid = optional_string(map, "terminal_sid", context)?;
                let pair_status =
                    parse_pair_status(&require_string(map, "pair_status", context)?, context)?;
                let server_ts = optional_unix_seconds(map, "server_ts", context)?;
                Ok(Self::PairStatusAck {
                    terminal_sid,
                    pair_status,
                    server_ts,
                })
            }
            "data" => {
                let context = "data";
                check_strict_keys(map, &["type", "payload", "server_ts"], context)?;
                let payload = map
                    .get("payload")
                    .cloned()
                    .ok_or_else(|| format!("{context}: missing `payload`"))?;
                let server_ts = optional_unix_seconds(map, "server_ts", context)?;
                Ok(Self::Data { payload, server_ts })
            }
            "error" => {
                let context = "error";
                check_strict_keys(map, &["type", "code", "message", "server_ts"], context)?;
                let code = parse_error_code(&require_string(map, "code", context)?, context)?;
                let message = optional_string(map, "message", context)?;
                let server_ts = optional_unix_seconds(map, "server_ts", context)?;
                Ok(Self::Error {
                    code,
                    message,
                    server_ts,
                })
            }
            other => Err(format!("incoming message: unknown type `{other}`")),
        }
    }
}

/// Encodes a client message, enforcing strict validation and the frame byte limit.
pub fn encode_client_message(
    message: &ClientMessage,
    max_frame_bytes: usize,
) -> Result<Vec<u8>, FrameError> {
    message.validate().map_err(FrameError::InvalidFrame)?;
    let value = message.to_value();
    encode_value(value, max_frame_bytes)
}

/// Decodes a client message from UTF-8 JSON bytes, enforcing the frame byte limit.
pub fn decode_client_message(
    bytes: &[u8],
    max_frame_bytes: usize,
) -> Result<ClientMessage, FrameError> {
    let value = from_json_slice(bytes, max_frame_bytes)?;
    ClientMessage::from_value(&value).map_err(FrameError::InvalidFrame)
}

/// Encodes a server message, enforcing strict validation and the frame byte limit.
pub fn encode_server_message(
    message: &ServerMessage,
    max_frame_bytes: usize,
) -> Result<Vec<u8>, FrameError> {
    message.validate().map_err(FrameError::InvalidFrame)?;
    let value = message.to_value();
    encode_value(value, max_frame_bytes)
}

/// Decodes a server message from UTF-8 JSON bytes, enforcing the frame byte limit.
pub fn decode_server_message(
    bytes: &[u8],
    max_frame_bytes: usize,
) -> Result<ServerMessage, FrameError> {
    let value = from_json_slice(bytes, max_frame_bytes)?;
    ServerMessage::from_value(&value).map_err(FrameError::InvalidFrame)
}

fn encode_value(value: Value, max_frame_bytes: usize) -> Result<Vec<u8>, FrameError> {
    let bytes = serde_json::to_vec(&value).map_err(|e| FrameError::InvalidJson(e.to_string()))?;
    if bytes.len() > max_frame_bytes {
        return Err(FrameError::FrameTooLarge {
            max_bytes: max_frame_bytes,
        });
    }
    Ok(bytes)
}

/// Parses a Relay V2 HTTP request body for `operation` (strict schema).
pub fn parse_http_request(
    operation: HttpOperation,
    value: &Value,
) -> Result<HttpRequest, FrameError> {
    let context = "http request";
    let map = expect_object(value, context).map_err(FrameError::InvalidRequest)?;
    match operation {
        HttpOperation::Register => {
            check_strict_keys(map, &["device_mid"], context).map_err(FrameError::InvalidRequest)?;
            let device_mid =
                require_string(map, "device_mid", context).map_err(FrameError::InvalidRequest)?;
            if !is_identifier(&device_mid) {
                return Err(FrameError::InvalidRequest(
                    "register: invalid device_mid".to_owned(),
                ));
            }
            Ok(HttpRequest::Register { device_mid })
        }
        HttpOperation::List => {
            check_strict_keys(map, &[], context).map_err(FrameError::InvalidRequest)?;
            Ok(HttpRequest::List)
        }
        HttpOperation::Delete => {
            check_strict_keys(map, &["device_sid"], context).map_err(FrameError::InvalidRequest)?;
            let device_sid =
                require_string(map, "device_sid", context).map_err(FrameError::InvalidRequest)?;
            if !is_identifier(&device_sid) {
                return Err(FrameError::InvalidRequest(
                    "delete: invalid device_sid".to_owned(),
                ));
            }
            Ok(HttpRequest::Delete { device_sid })
        }
        HttpOperation::Token => {
            check_strict_keys(map, &["role"], context).map_err(FrameError::InvalidRequest)?;
            let role = require_string(map, "role", context).map_err(FrameError::InvalidRequest)?;
            let role = match role.as_str() {
                "device" => RelayRole::Device,
                "terminal" => RelayRole::Terminal,
                other => {
                    return Err(FrameError::InvalidRequest(format!(
                        "token: invalid role `{other}`"
                    )))
                }
            };
            Ok(HttpRequest::Token { role })
        }
    }
}

/// Encodes a typed HTTP request body.
pub fn encode_http_request(request: &HttpRequest) -> Result<Value, FrameError> {
    let mut map = Map::new();
    match request {
        HttpRequest::Register { device_mid } => {
            if !is_identifier(device_mid) {
                return Err(FrameError::InvalidRequest(
                    "register: invalid device_mid".to_owned(),
                ));
            }
            map.insert("device_mid".to_owned(), Value::String(device_mid.clone()));
        }
        HttpRequest::List => {}
        HttpRequest::Delete { device_sid } => {
            if !is_identifier(device_sid) {
                return Err(FrameError::InvalidRequest(
                    "delete: invalid device_sid".to_owned(),
                ));
            }
            map.insert("device_sid".to_owned(), Value::String(device_sid.clone()));
        }
        HttpRequest::Token { role } => {
            map.insert(
                "role".to_owned(),
                Value::String(
                    match role {
                        RelayRole::Device => "device",
                        RelayRole::Terminal => "terminal",
                    }
                    .to_owned(),
                ),
            );
        }
    }
    Ok(Value::Object(map))
}

/// Parses a Relay V2 HTTP response envelope from raw JSON bytes, enforcing the same byte limit as
/// frame decoding before parsing (`FrameError::FrameTooLarge`).
///
/// # Production entry point
///
/// Relay V2 HTTP clients receiving untrusted response bytes MUST call this bounded parser with the
/// configured `max_frame_bytes` limit instead of parsing JSON themselves and calling
/// [`parse_http_response`] directly; the latter operates on an already-parsed `Value` and cannot
/// enforce a byte limit.
pub fn parse_http_response_bounded(
    operation: HttpOperation,
    bytes: &[u8],
    max_bytes: usize,
) -> Result<HttpResponse, FrameError> {
    let value = from_json_slice(bytes, max_bytes)?;
    parse_http_response(operation, &value)
}

/// Parses a Relay V2 HTTP response envelope for `operation`. Unknown response fields are ignored
/// (the contract's response schemas are non-strict).
///
/// # Low-level helper
///
/// This function validates an already-parsed [`Value`] and therefore does not enforce the response
/// byte limit. Production HTTP clients MUST parse raw response bytes through
/// [`parse_http_response_bounded`] (or enforce the limit before calling this function); do not use
/// this helper as the untrusted-data entry point.
pub fn parse_http_response(
    operation: HttpOperation,
    value: &Value,
) -> Result<HttpResponse, FrameError> {
    let context = "http response";
    let map = expect_object(value, context).map_err(FrameError::InvalidResponse)?;
    let code = map.get("code").and_then(Value::as_i64).ok_or_else(|| {
        FrameError::InvalidResponse(format!("{context}: `code` must be an integer"))
    })?;
    let msg = require_string(map, "msg", context).map_err(FrameError::InvalidResponse)?;
    if code != 0 {
        if let Some(data) = map.get("data") {
            if !data.is_null() {
                return Err(FrameError::InvalidResponse(format!(
                    "{context}: error response `data` must be null"
                )));
            }
        }
        return Ok(HttpResponse::Error {
            msg: msg.clone(),
            error: RelayHttpError { code, msg },
        });
    }
    let data = match operation {
        HttpOperation::Register => {
            HttpResponseData::Register(parse_device(map.get("data").ok_or_else(|| {
                FrameError::InvalidResponse(format!("{context}: missing `data`"))
            })?)?)
        }
        HttpOperation::List => {
            let raw = map
                .get("data")
                .ok_or_else(|| FrameError::InvalidResponse(format!("{context}: missing `data`")))?;
            let items = raw.as_array().ok_or_else(|| {
                FrameError::InvalidResponse(format!("{context}: `data` must be an array"))
            })?;
            let mut devices = Vec::with_capacity(items.len());
            for item in items {
                devices.push(parse_device(item)?);
            }
            HttpResponseData::List(devices)
        }
        HttpOperation::Delete => {
            if let Some(data) = map.get("data") {
                if !data.is_null() {
                    return Err(FrameError::InvalidResponse(format!(
                        "{context}: delete `data` must be null"
                    )));
                }
            }
            HttpResponseData::Delete
        }
        HttpOperation::Token => {
            HttpResponseData::Token(parse_token_payload(map.get("data").ok_or_else(|| {
                FrameError::InvalidResponse(format!("{context}: missing `data`"))
            })?)?)
        }
    };
    Ok(HttpResponse::Success { msg, data })
}

fn parse_device(value: &Value) -> Result<RelayDevice, FrameError> {
    let context = "device";
    let map = expect_object(value, context).map_err(FrameError::InvalidResponse)?;
    let device_sid =
        require_string(map, "device_sid", context).map_err(FrameError::InvalidResponse)?;
    if !is_device_sid(&device_sid) {
        return Err(FrameError::InvalidResponse(
            "device: invalid device_sid".to_owned(),
        ));
    }
    let device_mid =
        require_string(map, "device_mid", context).map_err(FrameError::InvalidResponse)?;
    if !is_identifier(&device_mid) {
        return Err(FrameError::InvalidResponse(
            "device: invalid device_mid".to_owned(),
        ));
    }
    let online = map.get("online").and_then(Value::as_bool).ok_or_else(|| {
        FrameError::InvalidResponse("device: `online` must be a boolean".to_owned())
    })?;
    let created_at = map
        .get("created_at")
        .and_then(is_unix_seconds_value)
        .ok_or_else(|| {
            FrameError::InvalidResponse(
                "device: `created_at` must be a Unix-seconds integer".to_owned(),
            )
        })?;
    let meta_raw = map
        .get("meta")
        .ok_or_else(|| FrameError::InvalidResponse("device: missing `meta`".to_owned()))?;
    let meta = parse_meta_lenient(meta_raw, "device.meta").map_err(FrameError::InvalidResponse)?;
    Ok(RelayDevice {
        device_sid,
        device_mid,
        online,
        created_at,
        meta,
    })
}

fn parse_token_payload(value: &Value) -> Result<RelayToken, FrameError> {
    let context = "token";
    let map = expect_object(value, context).map_err(FrameError::InvalidResponse)?;
    let token = require_string(map, "token", context).map_err(FrameError::InvalidResponse)?;
    if !is_relay_token(&token) {
        return Err(FrameError::InvalidResponse(
            "token: token must be 16-byte unpadded base64url".to_owned(),
        ));
    }
    let expires_in = map
        .get("expires_in")
        .and_then(Value::as_u64)
        .filter(|v| *v > 0)
        .ok_or_else(|| {
            FrameError::InvalidResponse("token: `expires_in` must be a positive integer".to_owned())
        })?;
    Ok(RelayToken { token, expires_in })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const LIMIT: usize = 4096;

    fn auth_init() -> ClientMessage {
        ClientMessage::AuthInit {
            device_sid: "device-sid-1".to_owned(),
            meta: Some(RelayMeta {
                name: Some("Desktop".to_owned()),
                platform: Some("windows".to_owned()),
                version: Some("4.2.0".to_owned()),
            }),
            client_ts: Some(1_700_000_000),
        }
    }

    #[test]
    fn client_messages_roundtrip_and_match_contract_json() {
        let bytes = encode_client_message(&auth_init(), LIMIT).unwrap();
        let value: Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(
            value,
            json!({
                "type": "auth_init",
                "device_sid": "device-sid-1",
                "meta": {"name": "Desktop", "platform": "windows", "version": "4.2.0"},
                "client_ts": 1_700_000_000u64
            })
        );
        assert_eq!(decode_client_message(&bytes, LIMIT).unwrap(), auth_init());

        let query = ClientMessage::PairStatusQuery { client_ts: None };
        let bytes = encode_client_message(&query, LIMIT).unwrap();
        assert_eq!(
            serde_json::from_slice::<Value>(&bytes).unwrap(),
            json!({"type": "pair_status_query"})
        );
        assert_eq!(decode_client_message(&bytes, LIMIT).unwrap(), query);

        let data = ClientMessage::Data {
            payload: json!({"witcode_type": "bootstrap-request", "requestId": "r1"}),
            client_ts: Some(5),
        };
        let bytes = encode_client_message(&data, LIMIT).unwrap();
        assert_eq!(decode_client_message(&bytes, LIMIT).unwrap(), data);
    }

    #[test]
    fn server_messages_roundtrip_and_match_contract_json() {
        let ack = ServerMessage::AuthAck {
            device_sid: "device-sid-1".to_owned(),
            terminal_sid: Some("terminal-1".to_owned()),
            pair_status: PairStatus::Matched,
            server_ts: Some(42),
        };
        let bytes = encode_server_message(&ack, LIMIT).unwrap();
        assert_eq!(
            serde_json::from_slice::<Value>(&bytes).unwrap(),
            json!({
                "type": "auth_ack",
                "device_sid": "device-sid-1",
                "terminal_sid": "terminal-1",
                "pair_status": "matched",
                "server_ts": 42
            })
        );
        assert_eq!(decode_server_message(&bytes, LIMIT).unwrap(), ack);

        let status = ServerMessage::PairStatusAck {
            terminal_sid: None,
            pair_status: PairStatus::Waiting,
            server_ts: None,
        };
        let bytes = encode_server_message(&status, LIMIT).unwrap();
        assert_eq!(
            serde_json::from_slice::<Value>(&bytes).unwrap(),
            json!({"type": "pair_status_ack", "pair_status": "waiting"})
        );

        let data = ServerMessage::Data {
            payload: json!([1, "two", null]),
            server_ts: Some(7),
        };
        let bytes = encode_server_message(&data, LIMIT).unwrap();
        assert_eq!(decode_server_message(&bytes, LIMIT).unwrap(), data);

        let error = ServerMessage::Error {
            code: RelayErrorCode::DeviceOffline,
            message: Some("offline".to_owned()),
            server_ts: Some(9),
        };
        let bytes = encode_server_message(&error, LIMIT).unwrap();
        assert_eq!(
            serde_json::from_slice::<Value>(&bytes).unwrap(),
            json!({"type": "error", "code": "DEVICE_OFFLINE", "message": "offline", "server_ts": 9})
        );
    }

    #[test]
    fn strict_frames_reject_unknown_fields_and_wrong_types() {
        let bad_frames = [
            r#"{"type":"auth_init","device_sid":"d","extra":1}"#,
            r#"{"type":"auth_init","device_sid":""}"#,
            r#"{"type":"auth_init","device_sid":"   "}"#,
            r#"{"type":"auth_init","device_sid":123}"#,
            r#"{"type":"auth_init"}"#,
            r#"{"type":"auth_init","device_sid":"d","meta":{"unknown":"x"}}"#,
            r#"{"type":"auth_init","device_sid":"d","meta":{"name":5}}"#,
            r#"{"type":"auth_init","device_sid":"d","client_ts":-1}"#,
            r#"{"type":"auth_init","device_sid":"d","client_ts":1.5}"#,
            r#"{"type":"auth_init","device_sid":"d","client_ts":253402300800}"#,
            r#"{"type":"pair_status_query","foo":true}"#,
            r#"{"type":"data","client_ts":1}"#,
            r#"{"type":"data","payload":1,"extra":"x"}"#,
            r#"{"type":"unknown"}"#,
            r#"{"type":1}"#,
            r#"[]"#,
            r#"not json"#,
        ];
        for frame in bad_frames {
            assert!(
                decode_client_message(frame.as_bytes(), LIMIT).is_err(),
                "expected rejection: {frame}"
            );
        }

        let bad_server = [
            r#"{"type":"auth_ack","device_sid":"d","pair_status":"maybe"}"#,
            r#"{"type":"auth_ack","device_sid":"","pair_status":"waiting"}"#,
            r#"{"type":"auth_ack","device_sid":"d"}"#,
            r#"{"type":"auth_ack","device_sid":"d","pair_status":"waiting","x":1}"#,
            r#"{"type":"pair_status_ack","pair_status":"waiting","terminal_sid":5}"#,
            r#"{"type":"data"}"#,
            r#"{"type":"error","code":"NOPE"}"#,
            r#"{"type":"error","code":"INTERNAL","message":1}"#,
            r#"{"type":"auth_ack","device_sid":"d","pair_status":"waiting","server_ts":1.5}"#,
        ];
        for frame in bad_server {
            assert!(
                decode_server_message(frame.as_bytes(), LIMIT).is_err(),
                "expected rejection: {frame}"
            );
        }
    }

    #[test]
    fn device_sid_byte_limit_and_identifier_utf16_limit() {
        // 128 ASCII chars is valid; 129 is not.
        let ok = "a".repeat(128);
        assert!(is_identifier(&ok));
        assert!(is_device_sid(&ok));
        assert!(!is_identifier(&"a".repeat(129)));
        // Multi-byte characters: 64 * 2 UTF-16 units = 128 units but 192 UTF-8 bytes.
        let cjk = "汉".repeat(64);
        assert!(is_identifier(&cjk));
        assert!(!is_device_sid(&cjk));
        // 4-byte emoji counts as 2 UTF-16 units (JS .length): 64 emoji = 128 units.
        let emoji = "😀".repeat(64);
        assert!(is_identifier(&emoji));
        assert!(!is_device_sid(&emoji));
    }

    #[test]
    fn identifier_trim_matches_js_trim_semantics() {
        assert!(!is_identifier("\u{FEFF}"));
        assert!(!is_identifier("\u{FEFF}\u{00A0}\u{3000}"));
        assert!(is_identifier("\u{FEFF}a"));
        // U+0085 (NEL) is Rust whitespace but not JavaScript trim whitespace.
        assert!(is_identifier("\u{0085}"));
        assert!(!is_identifier(" \t\r\n\u{2028}\u{2029}\u{FEFF}"));
        assert_eq!(is_identifier("a"), is_device_sid("a"));
    }

    #[test]
    fn bounded_http_response_enforces_byte_limit() {
        let body = serde_json::to_vec(&json!({"code": 0, "msg": "ok"})).unwrap();
        assert_eq!(
            parse_http_response_bounded(HttpOperation::Delete, &body, body.len()).unwrap(),
            HttpResponse::Success {
                msg: "ok".to_owned(),
                data: HttpResponseData::Delete,
            }
        );
        assert_eq!(
            parse_http_response_bounded(HttpOperation::Delete, &body, body.len() - 1).unwrap_err(),
            FrameError::FrameTooLarge {
                max_bytes: body.len() - 1
            }
        );
        assert!(matches!(
            parse_http_response_bounded(HttpOperation::Delete, b"not json", LIMIT),
            Err(FrameError::InvalidJson(_))
        ));
    }

    #[test]
    fn frame_size_limits_are_enforced_on_encode_and_decode() {
        let big_payload = "x".repeat(600);
        let msg = ClientMessage::Data {
            payload: Value::String(big_payload),
            client_ts: None,
        };
        let err = encode_client_message(&msg, 100).unwrap_err();
        assert_eq!(err, FrameError::FrameTooLarge { max_bytes: 100 });
        let bytes = encode_client_message(&msg, LIMIT).unwrap();
        let err = decode_client_message(&bytes, 100).unwrap_err();
        assert_eq!(err, FrameError::FrameTooLarge { max_bytes: 100 });
        assert!(encode_server_message(
            &ServerMessage::Data {
                payload: json!("x".repeat(600)),
                server_ts: None
            },
            100
        )
        .is_err());
    }

    #[test]
    fn invalid_outgoing_messages_fail_before_encoding() {
        let bad = ClientMessage::AuthInit {
            device_sid: " ".to_owned(),
            meta: None,
            client_ts: None,
        };
        assert!(matches!(
            encode_client_message(&bad, LIMIT),
            Err(FrameError::InvalidFrame(_))
        ));
        let bad_ts = ClientMessage::PairStatusQuery {
            client_ts: Some(MAX_UNIX_SECONDS + 1),
        };
        assert!(matches!(
            encode_client_message(&bad_ts, LIMIT),
            Err(FrameError::InvalidFrame(_))
        ));
    }

    #[test]
    fn relay_token_regex_matches_contract() {
        assert!(is_relay_token("AAAAAAAAAAAAAAAAAAAAAA")); // 22 A's
        assert!(is_relay_token("0123456789abcdefghijkQ"));
        assert!(is_relay_token("_____________________g"));
        assert!(is_relay_token("---------------------w"));
        for bad in [
            "AAAAAAAAAAAAAAAAAAAAAB",  // invalid trailing bits (B)
            "AAAAAAAAAAAAAAAAAAAAA",   // 21 chars
            "AAAAAAAAAAAAAAAAAAAAAAA", // 23 chars
            "AAAAAAAAAAAAAAAAAAAAA=",  // padding
            "AAAAAAAAAAAAAAAAAAAAA+",
            "AAAAAAAAAAAAAAAAAAAAA/",
        ] {
            assert!(!is_relay_token(bad), "expected rejection: {bad}");
        }
    }

    #[test]
    fn http_requests_strict_validation_and_roundtrip() {
        let cases = [
            (
                HttpOperation::Register,
                HttpRequest::Register {
                    device_mid: "mid-1".to_owned(),
                },
                json!({"device_mid": "mid-1"}),
            ),
            (HttpOperation::List, HttpRequest::List, json!({})),
            (
                HttpOperation::Delete,
                HttpRequest::Delete {
                    device_sid: "sid-1".to_owned(),
                },
                json!({"device_sid": "sid-1"}),
            ),
            (
                HttpOperation::Token,
                HttpRequest::Token {
                    role: RelayRole::Device,
                },
                json!({"role": "device"}),
            ),
            (
                HttpOperation::Token,
                HttpRequest::Token {
                    role: RelayRole::Terminal,
                },
                json!({"role": "terminal"}),
            ),
        ];
        for (op, expected, body) in cases {
            assert_eq!(parse_http_request(op, &body).unwrap(), expected);
            assert_eq!(encode_http_request(&expected).unwrap(), body);
        }
        assert_eq!(HttpOperation::Register.method(), "POST");
        assert_eq!(HttpOperation::List.method(), "GET");
        assert_eq!(HttpOperation::Delete.path(), HTTP_DELETE_PATH);
        assert_eq!(HttpOperation::Token.path(), HTTP_TOKEN_PATH);

        let bad = [
            (HttpOperation::Register, json!({})),
            (HttpOperation::Register, json!({"device_mid": "  "})),
            (
                HttpOperation::Register,
                json!({"device_mid": "m", "extra": 1}),
            ),
            (HttpOperation::List, json!({"x": 1})),
            (HttpOperation::Delete, json!({"device_sid": 7})),
            (HttpOperation::Token, json!({"role": "admin"})),
            (HttpOperation::Token, json!({"role": "device", "x": 1})),
        ];
        for (op, body) in bad {
            assert!(
                parse_http_request(op, &body).is_err(),
                "expected rejection for {op:?}: {body}"
            );
        }
    }

    #[test]
    fn http_responses_accept_unknown_fields_and_validate_declared_shape() {
        let device = json!({
            "device_sid": "dev-1",
            "device_mid": "mid-1",
            "online": true,
            "created_at": 1_700_000_000u64,
            "meta": {"name": "Desktop", "platform": "windows", "extra": "ignored"},
            "future_field": 123
        });
        let parsed = parse_http_response(
            HttpOperation::Register,
            &json!({"code": 0, "msg": "ok", "data": device, "extra": true}),
        )
        .unwrap();
        assert_eq!(
            parsed,
            HttpResponse::Success {
                msg: "ok".to_owned(),
                data: HttpResponseData::Register(RelayDevice {
                    device_sid: "dev-1".to_owned(),
                    device_mid: "mid-1".to_owned(),
                    online: true,
                    created_at: 1_700_000_000,
                    meta: RelayMeta {
                        name: Some("Desktop".to_owned()),
                        platform: Some("windows".to_owned()),
                        version: None,
                    },
                }),
            }
        );

        let list = parse_http_response(
            HttpOperation::List,
            &json!({"code": 0, "msg": "ok", "data": [device]}),
        )
        .unwrap();
        assert!(matches!(
            list,
            HttpResponse::Success {
                data: HttpResponseData::List(ref items),
                ..
            } if items.len() == 1
        ));

        // Delete allows omitted or null data.
        assert_eq!(
            parse_http_response(HttpOperation::Delete, &json!({"code": 0, "msg": "ok"})).unwrap(),
            HttpResponse::Success {
                msg: "ok".to_owned(),
                data: HttpResponseData::Delete
            }
        );
        assert_eq!(
            parse_http_response(
                HttpOperation::Delete,
                &json!({"code": 0, "msg": "ok", "data": null})
            )
            .unwrap(),
            HttpResponse::Success {
                msg: "ok".to_owned(),
                data: HttpResponseData::Delete
            }
        );

        let token = parse_http_response(
            HttpOperation::Token,
            &json!({"code": 0, "msg": "ok", "data": {"token": "AAAAAAAAAAAAAAAAAAAAAA", "expires_in": 300}}),
        )
        .unwrap();
        assert_eq!(
            token,
            HttpResponse::Success {
                msg: "ok".to_owned(),
                data: HttpResponseData::Token(RelayToken {
                    token: "AAAAAAAAAAAAAAAAAAAAAA".to_owned(),
                    expires_in: 300,
                }),
            }
        );

        let err = parse_http_response(
            HttpOperation::Token,
            &json!({"code": 4001, "msg": "bad auth", "data": null}),
        )
        .unwrap();
        assert_eq!(
            err,
            HttpResponse::Error {
                msg: "bad auth".to_owned(),
                error: RelayHttpError {
                    code: 4001,
                    msg: "bad auth".to_owned(),
                },
            }
        );
    }

    #[test]
    fn http_responses_reject_malformed_envelopes() {
        let bad: &[(HttpOperation, Value)] = &[
            (
                HttpOperation::Register,
                json!({"code": 1, "msg": "err", "data": {"x": 1}}),
            ),
            (HttpOperation::Register, json!({"code": 0, "msg": "ok"})),
            (
                HttpOperation::Register,
                json!({"code": 0, "msg": "ok", "data": {"device_sid": "d"}}),
            ),
            (
                HttpOperation::Register,
                json!({"code": 0, "msg": "ok", "data": {
                    "device_sid": "d", "device_mid": "m", "online": "yes",
                    "created_at": 1, "meta": {}
                }}),
            ),
            (
                HttpOperation::Register,
                json!({"code": 0, "msg": "ok", "data": {
                    "device_sid": "d", "device_mid": "m", "online": true,
                    "created_at": 253402300800u64, "meta": {}
                }}),
            ),
            (
                HttpOperation::Register,
                json!({"code": 0, "msg": "ok", "data": {
                    "device_sid": "d", "device_mid": "m", "online": true,
                    "created_at": 1, "meta": "nope"
                }}),
            ),
            (
                HttpOperation::List,
                json!({"code": 0, "msg": "ok", "data": {}}),
            ),
            (
                HttpOperation::Delete,
                json!({"code": 0, "msg": "ok", "data": 1}),
            ),
            (
                HttpOperation::Token,
                json!({"code": 0, "msg": "ok", "data": {"token": "short", "expires_in": 1}}),
            ),
            (
                HttpOperation::Token,
                json!({"code": 0, "msg": "ok", "data": {"token": "AAAAAAAAAAAAAAAAAAAAAA", "expires_in": 0}}),
            ),
            (
                HttpOperation::Token,
                json!({"code": 0.5, "msg": "ok", "data": {}}),
            ),
            (HttpOperation::Token, json!({"code": 0, "data": {}})),
            (HttpOperation::Token, json!([])),
        ];
        for (op, body) in bad {
            assert!(
                matches!(
                    parse_http_response(*op, body),
                    Err(FrameError::InvalidResponse(_))
                ),
                "expected rejection for {op:?}: {body}"
            );
        }
    }
}
