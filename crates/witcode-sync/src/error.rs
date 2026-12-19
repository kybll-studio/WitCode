//! Error helpers shared by the sync services.
//!
//! Upstream services throw plain JavaScript `Error` instances; structured
//! codes are attached only where upstream attaches them (`SKILL_SYNC_SIZE_LIMIT_EXCEEDED`,
//! Node-style `ENOENT`/`EACCES` on I/O failures).

use std::path::Path;

pub use witcode_rpc::{Error, RpcError};

pub type SyncResult<T> = Result<T, Error>;

/// Upstream `new Error(message)`.
pub fn plain_error(message: impl Into<String>) -> Error {
    Error::named("Error", message)
}

/// Error with a structured `code` field.
pub fn coded_error(code: impl Into<String>, message: impl Into<String>) -> Error {
    Error::named("Error", message).with_code(code.into())
}

/// Missing required positional argument error.
pub fn missing_arg(name: &str) -> Error {
    plain_error(format!("Missing argument: {name}"))
}

/// Maps an I/O error to a Node-like error string with an `ERR_*` style code.
pub fn io_error_message(error: &std::io::Error) -> String {
    error.to_string()
}

/// Maps an I/O error to the upstream-style message prefix (keeps OS detail).
pub fn io_message(error: &std::io::Error, syscall: &str, path: &Path) -> String {
    format!("{error}: {syscall} '{}'", path.display())
}

/// Preserves a storage failure as an RPC error.
pub fn storage_error(error: witcode_storage::error::StorageError) -> Error {
    plain_error(error.to_string())
}

/// Converts a `witcode-assets`/`witcode-settings` error (same `witcode_rpc::Error` type).
pub fn from_asset_error(error: Error) -> Error {
    error
}
