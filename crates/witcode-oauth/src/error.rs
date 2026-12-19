//! Shared error type for the cloud compatibility services.
//!
//! Every error maps to a structured [`witcode_rpc::Error`] carrying `name`,
//! `message`, optional `code`/`kind`/`status`/`retryAfterMs` and diagnostic
//! response headers in `details` (mirroring upstream `ApiError`).

use std::fmt;

use witcode_rpc::{Error as RpcCallError, RpcError, Value};

#[derive(Debug, Clone, Default)]
pub struct ServiceError {
    pub name: String,
    pub message: String,
    pub code: Option<Value>,
    pub kind: Option<Value>,
    pub status: Option<i64>,
    pub retry_after_ms: Option<Value>,
    pub response_headers: Vec<(String, String)>,
    pub data: Option<Value>,
}

impl ServiceError {
    pub fn new(message: impl Into<String>) -> Self {
        Self {
            name: "Error".to_owned(),
            message: message.into(),
            ..Self::default()
        }
    }

    pub fn named(name: impl Into<String>, message: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            message: message.into(),
            ..Self::default()
        }
    }

    pub fn api(message: impl Into<String>, url: &str, method: &str, status: u16) -> Self {
        let mut error = Self::named("ApiError", message);
        error.status = Some(i64::from(status));
        error.data = Some(Value::String(url.to_owned()));
        if !method.is_empty() {
            error
                .response_headers
                .push(("x-witcode-method".to_owned(), method.to_uppercase()));
        }
        error
    }

    pub fn with_code(mut self, code: impl Into<Value>) -> Self {
        self.code = Some(code.into());
        self
    }

    pub fn with_kind(mut self, kind: impl Into<Value>) -> Self {
        self.kind = Some(kind.into());
        self
    }

    pub fn with_status(mut self, status: i64) -> Self {
        self.status = Some(status);
        self
    }

    pub fn with_retry_after_ms(mut self, value: impl Into<Value>) -> Self {
        self.retry_after_ms = Some(value.into());
        self
    }

    pub fn with_response_headers(mut self, headers: Vec<(String, String)>) -> Self {
        self.response_headers = headers;
        self
    }

    pub fn with_data(mut self, data: impl Into<Value>) -> Self {
        self.data = Some(data.into());
        self
    }

    pub fn is_unauthorized_message(&self) -> bool {
        let lower = self.message.to_lowercase();
        lower.contains("unauthorized") || lower.contains("forbidden")
    }

    pub fn into_rpc(self) -> RpcError {
        let mut error = RpcError::named(self.name, self.message);
        if let Some(code) = self.code {
            error = error.with_code(code);
        }
        if let Some(kind) = self.kind {
            error = error.with_kind(kind);
        }
        if let Some(status) = self.status {
            error = error.with_status(status);
        }
        if let Some(retry_after_ms) = self.retry_after_ms {
            error = error.with_retry_after_ms(retry_after_ms);
        }
        if let Some(data) = self.data {
            error = error.with_data(data);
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

impl From<ServiceError> for RpcCallError {
    fn from(error: ServiceError) -> Self {
        RpcCallError::rpc(error.into_rpc())
    }
}

impl From<serde_json::Error> for ServiceError {
    fn from(error: serde_json::Error) -> Self {
        Self::new(error.to_string())
    }
}

impl From<std::io::Error> for ServiceError {
    fn from(error: std::io::Error) -> Self {
        Self::new(error.to_string())
    }
}

impl From<witcode_storage::error::StorageError> for ServiceError {
    fn from(error: witcode_storage::error::StorageError) -> Self {
        Self::new(error.to_string())
    }
}

pub type ServiceResult<T> = Result<T, ServiceError>;
