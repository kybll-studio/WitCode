//! Structured errors mirroring the upstream `ProtocolRequestError` JSON-RPC codes.

use serde_json::{json, Value as Json};
use witcode_rpc::Error;

use crate::wire::json_to_value;

pub(crate) type ServiceResult<T> = Result<T, Error>;

/// `-32602` invalid params (upstream `ProtocolRequestError(-32602, ...)`).
pub(crate) fn invalid_params(message: impl Into<String>) -> Error {
    Error::named("InvalidParams", message).with_code(-32602)
}

/// Upstream `ProtocolRequestError(code, message)`.
pub(crate) fn protocol_error(code: i64, message: impl Into<String>) -> Error {
    Error::named("ProtocolRequestError", message).with_code(code)
}

/// Upstream `ProtocolRequestError(code, message, data)`.
pub(crate) fn protocol_error_with_data(code: i64, message: impl Into<String>, data: Json) -> Error {
    protocol_error(code, message).with_data(json_to_value(data))
}

/// The shared protocol `sessionUnavailable` code (-32004) with a not-found message.
pub(crate) fn session_not_found(session_id: &str) -> Error {
    protocol_error(-32004, format!("Session not found: {session_id}"))
}

/// `requireSession` error for an inactive/unknown runtime record.
pub(crate) fn session_not_active(session_id: &str) -> Error {
    protocol_error(-32004, format!("Session is not active: {session_id}"))
}

/// Cold message read error when a persisted session is missing/deleted.
pub(crate) fn session_not_available(session_id: &str) -> Error {
    protocol_error(-32004, format!("Session is not available: {session_id}"))
}

/// `assertExpectedRevision` error (code -32009 with actual/expected data).
pub(crate) fn revision_mismatch(actual: i64, expected: i64) -> Error {
    protocol_error_with_data(
        -32009,
        "Session state revision mismatch",
        json!({ "actualRevision": actual, "expectedRevision": expected }),
    )
}

/// Wraps a storage failure as an RPC error with context.
pub(crate) fn storage_error(context: &str, error: impl std::fmt::Display) -> Error {
    Error::new(format!("{context}: {error}"))
}
