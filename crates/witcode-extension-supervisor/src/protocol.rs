//! Newline-delimited JSON-RPC wire protocol between the Rust supervisor and the
//! Node extension host.
//!
//! The method names and payload shapes mirror the vendor `extension-host`
//! contract (`ui/vendor/witcode/shared/src/extension-host/`):
//!
//! - `extension-host/init`, `extension-host/probe`, `extension-host/dispose` —
//!   the L0 lifecycle control messages (`control.ts`).
//! - `setDeclarations`, `executeCommand`, `openView`, `viewRequest`,
//!   `closeView` — the `IExtensionHostChannel` methods (`channels.ts`).
//! - `extension-host/log`, `extension-host/request-restart`,
//!   `onDynamicContributions`, `onDynamicViewNotifications` — extension host
//!   events (vendor `ExtensionHostToMainMessage` + channel events).
//! - `extension-window/call`, `extension-window/onDynamicSubscribe`,
//!   `extension-window/unsubscribe` — the `IExtensionWindowChannel` capability
//!   gateway, transferred in the reverse direction as JSON-RPC requests.
//! - `extension-window/subscriptionMessage` — capability subscription events
//!   (`capabilitySubscriptionMessageSchema` + `subscriptionId`).

use serde::{Deserialize, Serialize};
use serde_json::{json, Value as Json};

use crate::errors::{ExtensionError, SupervisorError, WireError};

pub const JSONRPC_VERSION: &str = "2.0";

pub mod methods {
    // Supervisor -> extension host requests.
    pub const INIT: &str = "extension-host/init";
    pub const PROBE: &str = "extension-host/probe";
    pub const DISPOSE: &str = "extension-host/dispose";
    pub const SET_DECLARATIONS: &str = "setDeclarations";
    pub const EXECUTE_COMMAND: &str = "executeCommand";
    pub const OPEN_VIEW: &str = "openView";
    pub const VIEW_REQUEST: &str = "viewRequest";
    pub const CLOSE_VIEW: &str = "closeView";

    // Extension host -> supervisor notifications.
    pub const LOG: &str = "extension-host/log";
    pub const REQUEST_RESTART: &str = "extension-host/request-restart";
    pub const CONTRIBUTIONS: &str = "onDynamicContributions";
    pub const VIEW_NOTIFICATION: &str = "onDynamicViewNotifications";

    // Extension host -> supervisor requests.
    pub const WINDOW_CALL: &str = "extension-window/call";
    pub const WINDOW_SUBSCRIBE: &str = "extension-window/onDynamicSubscribe";
    pub const WINDOW_UNSUBSCRIBE: &str = "extension-window/unsubscribe";

    // Supervisor -> extension host notification.
    pub const SUBSCRIPTION_MESSAGE: &str = "extension-window/subscriptionMessage";
}

/// A decoded JSON-RPC message received over the wire.
#[derive(Debug, Clone, PartialEq)]
pub enum IncomingMessage {
    Request {
        id: u64,
        method: String,
        params: Json,
    },
    Notification {
        method: String,
        params: Json,
    },
    Response {
        id: u64,
        result: Result<Json, WireError>,
    },
}

#[derive(Debug, Serialize)]
struct RequestEnvelope<'a> {
    jsonrpc: &'a str,
    id: u64,
    method: &'a str,
    params: &'a Json,
}

#[derive(Debug, Serialize)]
struct NotificationEnvelope<'a> {
    jsonrpc: &'a str,
    method: &'a str,
    params: &'a Json,
}

#[derive(Debug, Serialize)]
struct ResultEnvelope {
    jsonrpc: &'static str,
    id: u64,
    result: Json,
}

#[derive(Debug, Serialize)]
struct ErrorEnvelope {
    jsonrpc: &'static str,
    id: u64,
    error: WireError,
}

fn encode<T: Serialize>(envelope: &T) -> String {
    serde_json::to_string(envelope).unwrap_or_else(|_| {
        // Serialization of JSON values and plain strings cannot fail; keep an explicit
        // fallback so a broken value never produces a truncated line.
        "{\"jsonrpc\":\"2.0\",\"id\":0,\"error\":{\"code\":\"internal\",\"message\":\"failed to encode protocol message\"}}".to_owned()
    })
}

/// Encodes a request line (without the trailing newline).
pub fn encode_request(id: u64, method: &str, params: &Json) -> String {
    encode(&RequestEnvelope {
        jsonrpc: JSONRPC_VERSION,
        id,
        method,
        params,
    })
}

/// Encodes a notification line.
pub fn encode_notification(method: &str, params: &Json) -> String {
    encode(&NotificationEnvelope {
        jsonrpc: JSONRPC_VERSION,
        method,
        params,
    })
}

/// Encodes a successful response line.
pub fn encode_result(id: u64, result: &Json) -> String {
    encode(&ResultEnvelope {
        jsonrpc: JSONRPC_VERSION,
        id,
        result: result.clone(),
    })
}

/// Encodes an error response line.
pub fn encode_error(id: u64, error: &WireError) -> String {
    encode(&ErrorEnvelope {
        jsonrpc: JSONRPC_VERSION,
        id,
        error: error.clone(),
    })
}

fn parse_id(value: Option<&Json>) -> Result<u64, SupervisorError> {
    match value {
        Some(Json::Number(number)) => number.as_u64().ok_or_else(|| {
            SupervisorError::Protocol("message id must be a non-negative integer".into())
        }),
        _ => Err(SupervisorError::Protocol(
            "message id must be a non-negative integer".into(),
        )),
    }
}

/// Decodes a single protocol line. Empty lines are rejected; callers skip empty
/// lines before calling this function.
pub fn decode_line(line: &str) -> Result<IncomingMessage, SupervisorError> {
    let trimmed = line.trim();
    if trimmed.is_empty() {
        return Err(SupervisorError::Protocol("empty protocol line".into()));
    }
    let value: Json = serde_json::from_str(trimmed)
        .map_err(|error| SupervisorError::Protocol(format!("invalid JSON: {error}")))?;
    let object = value.as_object().ok_or_else(|| {
        SupervisorError::Protocol("protocol message must be a JSON object".into())
    })?;

    match object.get("jsonrpc") {
        Some(Json::String(version)) if version == JSONRPC_VERSION => {}
        Some(_) => {
            return Err(SupervisorError::Protocol(
                "unsupported jsonrpc version (expected 2.0)".into(),
            ))
        }
        None => {
            return Err(SupervisorError::Protocol(
                "protocol message is missing jsonrpc".into(),
            ))
        }
    }

    let method = match object.get("method") {
        Some(Json::String(method)) if !method.is_empty() => Some(method.clone()),
        Some(_) => {
            return Err(SupervisorError::Protocol(
                "message method must be a non-empty string".into(),
            ))
        }
        None => None,
    };

    if let Some(method) = method {
        let params = object.get("params").cloned().unwrap_or(Json::Null);
        if let Some(id) = object.get("id") {
            let id = parse_id(Some(id))?;
            Ok(IncomingMessage::Request { id, method, params })
        } else {
            Ok(IncomingMessage::Notification { method, params })
        }
    } else {
        let id = parse_id(object.get("id"))?;
        if let Some(error) = object.get("error") {
            let error_object = error.as_object().ok_or_else(|| {
                SupervisorError::Protocol("response error must be an object".into())
            })?;
            let code = error_object
                .get("code")
                .and_then(Json::as_str)
                .filter(|code| !code.is_empty())
                .ok_or_else(|| {
                    SupervisorError::Protocol(
                        "response error.code must be a non-empty string".into(),
                    )
                })?;
            let message = error_object
                .get("message")
                .and_then(Json::as_str)
                .ok_or_else(|| {
                    SupervisorError::Protocol("response error.message must be a string".into())
                })?;
            Ok(IncomingMessage::Response {
                id,
                result: Err(WireError::new(code, message)),
            })
        } else if let Some(result) = object.get("result") {
            Ok(IncomingMessage::Response {
                id,
                result: Ok(result.clone()),
            })
        } else {
            Err(SupervisorError::Protocol(
                "response must contain result or error".into(),
            ))
        }
    }
}

/// Outbound capability subscription message (`capabilitySubscriptionMessageSchema`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "lowercase")]
pub enum CapabilitySubscriptionMessage {
    Event { event: Json },
    Error { code: String, message: String },
}

impl CapabilitySubscriptionMessage {
    pub fn error(error: ExtensionError) -> Self {
        Self::Error {
            code: error.code,
            message: error.message,
        }
    }

    pub fn to_params(&self, subscription_id: &str) -> Json {
        match self {
            Self::Event { event } => json!({
                "subscriptionId": subscription_id,
                "kind": "event",
                "event": event,
            }),
            Self::Error { code, message } => json!({
                "subscriptionId": subscription_id,
                "kind": "error",
                "code": code,
                "message": message,
            }),
        }
    }
}

/// Parsed capability call/subscribe input (`capabilityCallInputSchema`, strictObject).
#[derive(Debug, Clone, PartialEq)]
pub struct CapabilityRequestInput {
    pub plugin_id: String,
    pub capability_id: String,
    pub input: Json,
}

pub fn parse_capability_request_input(
    params: &Json,
) -> Result<CapabilityRequestInput, ExtensionError> {
    let object = params
        .as_object()
        .ok_or_else(|| ExtensionError::invalid_input("capability request must be an object"))?;
    for key in object.keys() {
        if !matches!(key.as_str(), "pluginId" | "capabilityId" | "input") {
            return Err(ExtensionError::invalid_input(format!(
                "unknown field: {key}"
            )));
        }
    }
    let plugin_id = object
        .get("pluginId")
        .and_then(Json::as_str)
        .filter(|value| !value.is_empty())
        .ok_or_else(|| {
            ExtensionError::invalid_input("capability request.pluginId must be a non-empty string")
        })?
        .to_owned();
    let capability_id = object
        .get("capabilityId")
        .and_then(Json::as_str)
        .filter(|value| !value.is_empty())
        .ok_or_else(|| {
            ExtensionError::invalid_input(
                "capability request.capabilityId must be a non-empty string",
            )
        })?
        .to_owned();
    let input = object.get("input").cloned().unwrap_or(Json::Null);
    Ok(CapabilityRequestInput {
        plugin_id,
        capability_id,
        input,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn request_round_trip() {
        let params = json!({ "gen": 3, "nested": [1, true, null] });
        let line = encode_request(7, methods::INIT, &params);
        let decoded = decode_line(&line).expect("decode request");
        assert_eq!(
            decoded,
            IncomingMessage::Request {
                id: 7,
                method: methods::INIT.to_owned(),
                params,
            }
        );
    }

    #[test]
    fn notification_round_trip() {
        let params = json!({ "level": "info", "message": "hi", "pluginId": "demo" });
        let line = encode_notification(methods::LOG, &params);
        let decoded = decode_line(&line).expect("decode notification");
        assert_eq!(
            decoded,
            IncomingMessage::Notification {
                method: methods::LOG.to_owned(),
                params,
            }
        );
    }

    #[test]
    fn response_round_trip_ok_and_error() {
        let ok = encode_result(11, &json!({ "ok": true }));
        assert_eq!(
            decode_line(&ok).expect("ok"),
            IncomingMessage::Response {
                id: 11,
                result: Ok(json!({ "ok": true })),
            }
        );

        let error = encode_error(12, &WireError::new("not-granted", "missing grant"));
        assert_eq!(
            decode_line(&error).expect("error"),
            IncomingMessage::Response {
                id: 12,
                result: Err(WireError::new("not-granted", "missing grant")),
            }
        );
    }

    #[test]
    fn rejects_malformed_lines() {
        assert!(decode_line("").is_err());
        assert!(decode_line("not json").is_err());
        assert!(decode_line("[]").is_err());
        assert!(decode_line("{\"id\":1,\"result\":null}").is_err());
        assert!(decode_line("{\"jsonrpc\":\"1.0\",\"method\":\"x\"}").is_err());
        assert!(decode_line("{\"jsonrpc\":\"2.0\",\"id\":-1,\"method\":\"x\"}").is_err());
        assert!(decode_line("{\"jsonrpc\":\"2.0\",\"id\":1.5,\"result\":null}").is_err());
        assert!(decode_line("{\"jsonrpc\":\"2.0\",\"id\":\"1\",\"result\":null}").is_err());
        assert!(decode_line("{\"jsonrpc\":\"2.0\",\"id\":1}").is_err());
        assert!(decode_line(
            "{\"jsonrpc\":\"2.0\",\"id\":1,\"error\":{\"code\":1,\"message\":\"x\"}}"
        )
        .is_err());
        assert!(decode_line("{\"jsonrpc\":\"2.0\",\"id\":1,\"error\":{\"code\":\"x\"}}").is_err());
        assert!(decode_line("{\"jsonrpc\":\"2.0\",\"method\":\"\"}").is_err());
    }

    #[test]
    fn capability_input_parsing_is_strict() {
        let parsed = parse_capability_request_input(&json!({
            "pluginId": "demo",
            "capabilityId": "context.get",
            "input": { "sessionId": "s1" }
        }))
        .expect("valid");
        assert_eq!(parsed.plugin_id, "demo");
        assert_eq!(parsed.capability_id, "context.get");
        assert_eq!(parsed.input, json!({ "sessionId": "s1" }));

        let missing_input = parse_capability_request_input(&json!({
            "pluginId": "demo",
            "capabilityId": "models.list"
        }))
        .expect("optional input");
        assert_eq!(missing_input.input, Json::Null);

        assert!(parse_capability_request_input(&json!({
            "pluginId": "demo",
            "capabilityId": "models.list",
            "extra": true
        }))
        .is_err());
        assert!(
            parse_capability_request_input(&json!({ "pluginId": "", "capabilityId": "x" }))
                .is_err()
        );
        assert!(parse_capability_request_input(&json!({ "pluginId": "p" })).is_err());
    }

    #[test]
    fn subscription_message_params_match_vendor_envelope() {
        let event = CapabilitySubscriptionMessage::Event {
            event: json!({ "n": 1 }),
        };
        assert_eq!(
            event.to_params("sub-1"),
            json!({ "subscriptionId": "sub-1", "kind": "event", "event": { "n": 1 } })
        );
        let error = CapabilitySubscriptionMessage::error(ExtensionError::new("not-granted", "no"));
        assert_eq!(
            error.to_params("sub-1"),
            json!({
                "subscriptionId": "sub-1",
                "kind": "error",
                "code": "not-granted",
                "message": "no"
            })
        );
    }
}
