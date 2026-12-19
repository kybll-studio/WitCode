//! Small error helpers shared by the service modules.
//!
//! Upstream services throw plain `Error(errorCode)` instances whose `message` is
//! the stable error code (for example `project.not-found`). The RPC layer exposes
//! that message to clients, so services return `witcode_rpc::Error` constructed with
//! [`plain`].

pub use witcode_rpc::Error;

/// Creates a plain `Error` with the upstream error code/message.
pub fn plain(message: impl Into<String>) -> Error {
    Error::new(message)
}

/// Converts a database/storage failure into an RPC error.
pub fn db_error(context: &str, error: impl std::fmt::Display) -> Error {
    Error::new(format!("{context}: {error}"))
}

pub type ProjectResult<T> = std::result::Result<T, Error>;
