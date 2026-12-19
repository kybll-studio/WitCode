//! RPC call errors and their upstream wire payload fields.

use std::fmt;

use crate::serialization::{format_js_number, Value};

/// Structured error payload carried by `ResponseType::PromiseError` (202).
///
/// Field order mirrors the upstream TypeScript payload object so JSON fallback
/// encoding is byte-identical (`message`, `name`, `stack`, then the passthrough
/// keys in the same order).
#[derive(Debug, Clone, PartialEq)]
pub struct RpcError {
    pub message: String,
    pub name: String,
    pub stack: Option<Vec<String>>,
    pub code: Option<Value>,
    pub kind: Option<Value>,
    pub status: Option<Value>,
    pub retry_after_ms: Option<Value>,
    pub data: Option<Value>,
    pub detail: Option<Value>,
    pub details: Option<Value>,
    pub task_id: Option<Value>,
    pub trace_id: Option<Value>,
    pub retryable: Option<Value>,
    pub profile_id: Option<Value>,
}

impl RpcError {
    pub fn new(message: impl Into<String>) -> Self {
        Self::named("Error", message)
    }

    pub fn named(name: impl Into<String>, message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            name: name.into(),
            stack: None,
            code: None,
            kind: None,
            status: None,
            retry_after_ms: None,
            data: None,
            detail: None,
            details: None,
            task_id: None,
            trace_id: None,
            retryable: None,
            profile_id: None,
        }
    }

    pub fn with_stack(mut self, stack: Vec<String>) -> Self {
        self.stack = Some(stack);
        self
    }

    pub fn with_code(mut self, value: impl Into<Value>) -> Self {
        self.code = Some(value.into());
        self
    }

    pub fn with_kind(mut self, value: impl Into<Value>) -> Self {
        self.kind = Some(value.into());
        self
    }

    pub fn with_status(mut self, value: impl Into<Value>) -> Self {
        self.status = Some(value.into());
        self
    }

    pub fn with_retry_after_ms(mut self, value: impl Into<Value>) -> Self {
        self.retry_after_ms = Some(value.into());
        self
    }

    pub fn with_data(mut self, value: impl Into<Value>) -> Self {
        self.data = Some(value.into());
        self
    }

    pub fn with_detail(mut self, value: impl Into<Value>) -> Self {
        self.detail = Some(value.into());
        self
    }

    pub fn with_details(mut self, value: impl Into<Value>) -> Self {
        self.details = Some(value.into());
        self
    }

    pub fn with_task_id(mut self, value: impl Into<Value>) -> Self {
        self.task_id = Some(value.into());
        self
    }

    pub fn with_trace_id(mut self, value: impl Into<Value>) -> Self {
        self.trace_id = Some(value.into());
        self
    }

    pub fn with_retryable(mut self, value: impl Into<Value>) -> Self {
        self.retryable = Some(value.into());
        self
    }

    pub fn with_profile_id(mut self, value: impl Into<Value>) -> Self {
        self.profile_id = Some(value.into());
        self
    }

    /// Encodes this error as the `PromiseError` body payload (`Value::Object`).
    pub fn to_value(&self) -> Value {
        let mut entries: Vec<(String, Value)> = Vec::with_capacity(16);
        entries.push(("message".to_owned(), Value::String(self.message.clone())));
        entries.push(("name".to_owned(), Value::String(self.name.clone())));
        if let Some(stack) = &self.stack {
            entries.push((
                "stack".to_owned(),
                Value::Array(stack.iter().cloned().map(Value::String).collect()),
            ));
        }
        push_optional(&mut entries, "code", &self.code);
        push_optional(&mut entries, "kind", &self.kind);
        push_optional(&mut entries, "status", &self.status);
        push_optional(&mut entries, "retryAfterMs", &self.retry_after_ms);
        push_optional(&mut entries, "data", &self.data);
        push_optional(&mut entries, "detail", &self.detail);
        push_optional(&mut entries, "details", &self.details);
        push_optional(&mut entries, "taskId", &self.task_id);
        push_optional(&mut entries, "traceId", &self.trace_id);
        push_optional(&mut entries, "retryable", &self.retryable);
        push_optional(&mut entries, "profileId", &self.profile_id);
        Value::Object(entries)
    }

    /// Decodes the `PromiseError` body payload produced by `to_value`.
    pub fn from_value(value: &Value) -> Self {
        let message = value
            .get("message")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned();
        let name = value
            .get("name")
            .and_then(Value::as_str)
            .unwrap_or("Error")
            .to_owned();
        let stack = match value.get("stack") {
            Some(Value::Array(lines)) => Some(lines.iter().map(stringify_js_value).collect()),
            _ => None,
        };
        Self {
            message,
            name,
            stack,
            code: optional_field(value, "code"),
            kind: optional_field(value, "kind"),
            status: optional_field(value, "status"),
            retry_after_ms: optional_field(value, "retryAfterMs"),
            data: optional_field(value, "data"),
            detail: optional_field(value, "detail"),
            details: optional_field(value, "details"),
            task_id: optional_field(value, "taskId"),
            trace_id: optional_field(value, "traceId"),
            retryable: optional_field(value, "retryable"),
            profile_id: optional_field(value, "profileId"),
        }
    }

    pub(crate) fn event_error_payload(&self) -> Value {
        let mut entries = vec![
            ("name".to_owned(), Value::String(self.name.clone())),
            ("message".to_owned(), Value::String(self.message.clone())),
        ];
        if let Some(stack) = &self.stack {
            entries.push((
                "stack".to_owned(),
                Value::Array(stack.iter().cloned().map(Value::String).collect()),
            ));
        }
        Value::Object(entries)
    }
}

fn push_optional(entries: &mut Vec<(String, Value)>, key: &str, value: &Option<Value>) {
    if let Some(value) = value {
        if !matches!(value, Value::Undefined) {
            entries.push((key.to_owned(), value.clone()));
        }
    }
}

fn optional_field(value: &Value, key: &str) -> Option<Value> {
    match value.get(key) {
        None | Some(Value::Undefined) => None,
        Some(field) => Some(field.clone()),
    }
}

/// Error returned by `ServerChannel` implementations.
///
/// `Rpc` corresponds to a JavaScript `Error` instance (`PromiseError`, 202).
/// `Thrown` corresponds to a thrown non-`Error` value (`PromiseErrorObj`, 203).
#[derive(Debug, Clone, PartialEq)]
pub enum Error {
    Rpc(Box<RpcError>),
    Thrown(Value),
}

impl Error {
    pub fn new(message: impl Into<String>) -> Self {
        Self::rpc(RpcError::new(message))
    }

    pub fn named(name: impl Into<String>, message: impl Into<String>) -> Self {
        Self::rpc(RpcError::named(name, message))
    }

    pub fn rpc(error: RpcError) -> Self {
        Self::Rpc(Box::new(error))
    }

    pub fn as_rpc(&self) -> Option<&RpcError> {
        match self {
            Self::Rpc(error) => Some(error.as_ref()),
            Self::Thrown(_) => None,
        }
    }

    pub fn message(&self) -> String {
        match self {
            Self::Rpc(error) => error.message.clone(),
            Self::Thrown(value) => stringify_js_value(value),
        }
    }

    fn map_rpc(self, transform: impl FnOnce(RpcError) -> RpcError) -> Self {
        match self {
            Self::Rpc(error) => Self::Rpc(Box::new(transform(*error))),
            Self::Thrown(value) => Self::Thrown(value),
        }
    }

    pub fn with_stack(self, stack: Vec<String>) -> Self {
        self.map_rpc(|error| error.with_stack(stack))
    }

    pub fn with_code(self, value: impl Into<Value>) -> Self {
        self.map_rpc(|error| error.with_code(value))
    }

    pub fn with_kind(self, value: impl Into<Value>) -> Self {
        self.map_rpc(|error| error.with_kind(value))
    }

    pub fn with_status(self, value: impl Into<Value>) -> Self {
        self.map_rpc(|error| error.with_status(value))
    }

    pub fn with_retry_after_ms(self, value: impl Into<Value>) -> Self {
        self.map_rpc(|error| error.with_retry_after_ms(value))
    }

    pub fn with_data(self, value: impl Into<Value>) -> Self {
        self.map_rpc(|error| error.with_data(value))
    }

    pub fn with_detail(self, value: impl Into<Value>) -> Self {
        self.map_rpc(|error| error.with_detail(value))
    }

    pub fn with_details(self, value: impl Into<Value>) -> Self {
        self.map_rpc(|error| error.with_details(value))
    }

    pub fn with_task_id(self, value: impl Into<Value>) -> Self {
        self.map_rpc(|error| error.with_task_id(value))
    }

    pub fn with_trace_id(self, value: impl Into<Value>) -> Self {
        self.map_rpc(|error| error.with_trace_id(value))
    }

    pub fn with_retryable(self, value: impl Into<Value>) -> Self {
        self.map_rpc(|error| error.with_retryable(value))
    }

    pub fn with_profile_id(self, value: impl Into<Value>) -> Self {
        self.map_rpc(|error| error.with_profile_id(value))
    }
}

impl fmt::Display for Error {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Rpc(error) => formatter.write_str(&error.message),
            Self::Thrown(value) => formatter.write_str(&stringify_js_value(value)),
        }
    }
}

impl std::error::Error for Error {}

impl From<RpcError> for Error {
    fn from(error: RpcError) -> Self {
        Self::rpc(error)
    }
}

impl From<String> for Error {
    fn from(message: String) -> Self {
        Self::new(message)
    }
}

impl From<&str> for Error {
    fn from(message: &str) -> Self {
        Self::new(message)
    }
}

impl From<std::io::Error> for Error {
    fn from(error: std::io::Error) -> Self {
        Self::new(error.to_string())
    }
}

impl From<serde_json::Error> for Error {
    fn from(error: serde_json::Error) -> Self {
        Self::new(error.to_string())
    }
}

/// Best-effort JavaScript `String(value)` conversion used for non-`Error` errors.
pub(crate) fn stringify_js_value(value: &Value) -> String {
    match value {
        Value::Undefined => "undefined".to_owned(),
        Value::Null => "null".to_owned(),
        Value::Bool(true) => "true".to_owned(),
        Value::Bool(false) => "false".to_owned(),
        Value::Int(integer) => integer.to_string(),
        Value::Float(number) => {
            if number.is_nan() {
                "NaN".to_owned()
            } else if number.is_infinite() {
                if number.is_sign_positive() {
                    "Infinity".to_owned()
                } else {
                    "-Infinity".to_owned()
                }
            } else {
                format_js_number(*number)
            }
        }
        Value::String(text) => text.clone(),
        Value::Buffer(bytes) => bytes
            .iter()
            .map(u8::to_string)
            .collect::<Vec<_>>()
            .join(","),
        Value::VSBuffer(bytes) => String::from_utf8_lossy(bytes).into_owned(),
        Value::Array(items) => items
            .iter()
            .map(|item| match item {
                Value::Undefined | Value::Null => String::new(),
                other => stringify_js_value(other),
            })
            .collect::<Vec<_>>()
            .join(","),
        Value::Object(_) => "[object Object]".to_owned(),
    }
}

pub(crate) fn event_error_payload(error: &Error) -> Value {
    match error {
        Error::Rpc(rpc) => rpc.event_error_payload(),
        Error::Thrown(value) => Value::Object(vec![
            ("name".to_owned(), Value::String("Error".to_owned())),
            (
                "message".to_owned(),
                Value::String(stringify_js_value(value)),
            ),
        ]),
    }
}
