//! Schema validation error type for the settings schema module.

use std::fmt;

/// Error returned when settings or a settings patch fail schema validation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AppSettingsSchemaError {
    message: String,
}

impl AppSettingsSchemaError {
    pub fn new(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
        }
    }

    pub fn message(&self) -> &str {
        &self.message
    }
}

impl fmt::Display for AppSettingsSchemaError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for AppSettingsSchemaError {}

/// Alias used by the schema implementation.
pub type SchemaError = AppSettingsSchemaError;
