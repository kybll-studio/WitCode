//! Shared error type for the client services.
//!
//! Every error maps to a structured [`witcode_rpc::Error`] carrying a stable
//! `name` where upstream code relies on one (`FeedbackUploadCanceledError`,
//! `FeedbackApiError`, `ApiError`). No error is swallowed into a fake success.

use std::fmt;

use witcode_rpc::{Error as RpcError, Value};

/// Error raised by a client service before crossing the RPC boundary.
#[derive(Debug, Clone)]
pub struct ServiceError {
    pub name: String,
    pub message: String,
    pub code: Option<Value>,
    pub status: Option<i64>,
    pub response_headers: Vec<(String, String)>,
}

impl ServiceError {
    pub fn new(message: impl Into<String>) -> Self {
        Self {
            name: "Error".to_owned(),
            message: message.into(),
            code: None,
            status: None,
            response_headers: Vec::new(),
        }
    }

    pub fn named(name: impl Into<String>, message: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            message: message.into(),
            code: None,
            status: None,
            response_headers: Vec::new(),
        }
    }

    pub fn with_code(mut self, code: Value) -> Self {
        self.code = Some(code);
        self
    }

    pub fn with_status(mut self, status: u16) -> Self {
        self.status = Some(i64::from(status));
        self
    }

    pub fn with_response_headers(mut self, headers: Vec<(String, String)>) -> Self {
        self.response_headers = headers;
        self
    }

    pub fn into_rpc(self) -> RpcError {
        let mut error = RpcError::named(self.name, self.message);
        if let Some(code) = self.code {
            error = error.with_code(code);
        }
        if let Some(status) = self.status {
            error = error.with_status(status);
        }
        if !self.response_headers.is_empty() {
            let details = Value::Object(
                self.response_headers
                    .into_iter()
                    .map(|(key, value)| (key, Value::String(value)))
                    .collect(),
            );
            error = error.with_details(details);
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

impl From<ServiceError> for RpcError {
    fn from(error: ServiceError) -> Self {
        error.into_rpc()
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

/// Convenience alias used internally.
pub type ServiceResult<T> = Result<T, ServiceError>;

/// Converts a production error into an RPC error, preserving structured fields.
pub fn rpc_error(error: ServiceError) -> RpcError {
    error.into()
}
