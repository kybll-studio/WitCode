//! Structured service errors and their `witcode-rpc` mapping.
//!
//! Upstream services throw plain `Error` instances or attach a stable `code`
//! (for example `remote-project.host-not-found` or public remote connection
//! codes such as `remote-authentication-failed`). This module keeps those
//! structured fields so channel handlers can convert errors without losing
//! `code` / `retryable` / `kind`.

use std::fmt;

use witcode_rpc::{Error as RpcError, RpcError as RpcPayload};

/// Error raised by the remote services before crossing the RPC boundary.
#[derive(Debug, Clone, PartialEq)]
pub struct ServiceError {
    pub name: String,
    pub message: String,
    pub code: Option<String>,
    pub retryable: Option<bool>,
    pub kind: Option<String>,
}

impl ServiceError {
    pub fn new(message: impl Into<String>) -> Self {
        Self {
            name: "Error".to_owned(),
            message: message.into(),
            code: None,
            retryable: None,
            kind: None,
        }
    }

    pub fn named(name: impl Into<String>, message: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            message: message.into(),
            code: None,
            retryable: None,
            kind: None,
        }
    }

    /// Upstream `codedError(code)`: `message` equals `code` and carries `code`.
    pub fn coded(code: impl Into<String>) -> Self {
        let code = code.into();
        Self::new(code.clone()).with_code(code)
    }

    pub fn with_code(mut self, code: impl Into<String>) -> Self {
        self.code = Some(code.into());
        self
    }

    pub fn with_retryable(mut self, retryable: bool) -> Self {
        self.retryable = Some(retryable);
        self
    }

    pub fn with_kind(mut self, kind: impl Into<String>) -> Self {
        self.kind = Some(kind.into());
        self
    }

    pub fn with_name(mut self, name: impl Into<String>) -> Self {
        self.name = name.into();
        self
    }

    pub fn code(&self) -> Option<&str> {
        self.code.as_deref()
    }

    pub fn message(&self) -> &str {
        &self.message
    }

    pub fn into_rpc(self) -> RpcError {
        let mut payload = RpcPayload::named(self.name, self.message);
        if let Some(code) = self.code {
            payload = payload.with_code(code);
        }
        if let Some(retryable) = self.retryable {
            payload = payload.with_retryable(retryable);
        }
        if let Some(kind) = self.kind {
            payload = payload.with_kind(kind);
        }
        RpcError::rpc(payload)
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

impl From<serde_json::Error> for ServiceError {
    fn from(error: serde_json::Error) -> Self {
        Self::new(error.to_string())
    }
}

impl From<rusqlite::Error> for ServiceError {
    fn from(error: rusqlite::Error) -> Self {
        Self::new(format!("SQLite error: {error}"))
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
