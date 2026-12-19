//! Shared error type for the misc Host services.
//!
//! Every error maps to a structured [`witcode_rpc::Error`] carrying a stable
//! `name` (and HTTP status / business code where upstream exposes one). No
//! error is swallowed into a fake success.

use std::fmt;

use witcode_rpc::{Error as RpcCallError, RpcError, Value};

/// Optional structured fields carried by a [`ServiceError`].
///
/// Kept behind a `Box` on [`ServiceError`] so `Result<T, ServiceError>` stays
/// small on the hot path.
#[derive(Debug, Clone, Default)]
pub struct ServiceErrorDetails {
    pub code: Option<Value>,
    pub kind: Option<Value>,
    pub status: Option<i64>,
    pub details: Option<Value>,
    pub data: Option<Value>,
    pub retryable: Option<bool>,
}

/// Error raised by a misc service before crossing the RPC boundary.
#[derive(Debug, Clone)]
pub struct ServiceError {
    pub name: String,
    pub message: String,
    extra: Option<Box<ServiceErrorDetails>>,
}

impl ServiceError {
    pub fn new(message: impl Into<String>) -> Self {
        Self::named("Error", message)
    }

    pub fn named(name: impl Into<String>, message: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            message: message.into(),
            extra: None,
        }
    }

    fn extra_mut(&mut self) -> &mut ServiceErrorDetails {
        self.extra
            .get_or_insert_with(|| Box::new(ServiceErrorDetails::default()))
    }

    pub fn with_code(mut self, code: impl Into<Value>) -> Self {
        self.extra_mut().code = Some(code.into());
        self
    }

    pub fn with_kind(mut self, kind: impl Into<Value>) -> Self {
        self.extra_mut().kind = Some(kind.into());
        self
    }

    pub fn with_status(mut self, status: u16) -> Self {
        self.extra_mut().status = Some(i64::from(status));
        self
    }

    pub fn with_status_i64(mut self, status: i64) -> Self {
        self.extra_mut().status = Some(status);
        self
    }

    pub fn with_details(mut self, details: Value) -> Self {
        self.extra_mut().details = Some(details);
        self
    }

    pub fn with_data(mut self, data: Value) -> Self {
        self.extra_mut().data = Some(data);
        self
    }

    pub fn with_retryable(mut self, retryable: bool) -> Self {
        self.extra_mut().retryable = Some(retryable);
        self
    }

    pub fn code(&self) -> Option<&Value> {
        self.extra.as_deref().and_then(|extra| extra.code.as_ref())
    }

    pub fn kind(&self) -> Option<&Value> {
        self.extra.as_deref().and_then(|extra| extra.kind.as_ref())
    }

    pub fn status(&self) -> Option<i64> {
        self.extra.as_deref().and_then(|extra| extra.status)
    }

    pub fn details(&self) -> Option<&Value> {
        self.extra
            .as_deref()
            .and_then(|extra| extra.details.as_ref())
    }

    pub fn data(&self) -> Option<&Value> {
        self.extra.as_deref().and_then(|extra| extra.data.as_ref())
    }

    pub fn retryable(&self) -> Option<bool> {
        self.extra.as_deref().and_then(|extra| extra.retryable)
    }

    pub fn into_rpc(self) -> RpcError {
        let mut error = RpcError::named(self.name, self.message);
        if let Some(extra) = self.extra {
            let ServiceErrorDetails {
                code,
                kind,
                status,
                details,
                data,
                retryable,
            } = *extra;
            if let Some(code) = code {
                error = error.with_code(code);
            }
            if let Some(kind) = kind {
                error = error.with_kind(kind);
            }
            if let Some(status) = status {
                error = error.with_status(Value::Int(status as i32));
            }
            if let Some(details) = details {
                error = error.with_details(details);
            }
            if let Some(data) = data {
                error = error.with_data(data);
            }
            if let Some(retryable) = retryable {
                error = error.with_retryable(Value::Bool(retryable));
            }
        }
        error
    }
}

impl fmt::Display for ServiceError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.message)
    }
}

impl std::error::Error for ServiceError {}

impl From<ServiceError> for RpcCallError {
    fn from(error: ServiceError) -> Self {
        RpcCallError::Rpc(Box::new(error.into_rpc()))
    }
}

impl From<std::io::Error> for ServiceError {
    fn from(error: std::io::Error) -> Self {
        Self::new(error.to_string())
    }
}

impl From<serde_json::Error> for ServiceError {
    fn from(error: serde_json::Error) -> Self {
        Self::new(error.to_string())
    }
}

impl From<witcode_storage::error::StorageError> for ServiceError {
    fn from(error: witcode_storage::error::StorageError) -> Self {
        Self::new(error.to_string())
    }
}

/// Convenience alias used internally.
pub type ServiceResult<T> = Result<T, ServiceError>;
