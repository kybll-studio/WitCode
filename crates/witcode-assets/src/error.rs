//! Error construction helpers shared by the prompt asset services.
//!
//! Upstream services throw plain JavaScript `Error` instances. Structured
//! codes are attached only where upstream attaches them (`ENOENT`, project
//! memory preview / changed codes).

use std::path::Path;

pub use witcode_rpc::Error;
use witcode_storage::error::StorageError;

pub type AssetResult<T> = Result<T, Error>;

/// Upstream `new Error(message)`.
pub fn plain_error(message: impl Into<String>) -> Error {
    Error::named("Error", message)
}

/// Builds an invalid-parameter error for malformed RPC arguments.
pub fn invalid_params(method: &str, detail: impl AsRef<str>) -> Error {
    plain_error(format!("Invalid params for {method}: {}", detail.as_ref()))
}

/// Missing required positional argument error.
pub fn missing_arg(name: &str) -> Error {
    plain_error(format!("Missing argument: {name}"))
}

/// Builds an error carrying a structured `code` field, like Node errors.
pub fn coded_error(code: &str, message: impl Into<String>) -> Error {
    Error::named("Error", message).with_code(code)
}

/// Maps an I/O error to a Node-style error with an `ERR_*` style `code`.
pub fn io_error(error: &std::io::Error, syscall: &str, path: &str) -> Error {
    let code = io_error_code(error);
    let detail = error.to_string();
    Error::named("Error", format!("{code}: {detail}, {syscall} '{path}'")).with_code(code)
}

/// Preserves an OS error's code (`ENOENT`) while keeping the platform message.
pub fn from_io(error: std::io::Error, syscall: &str, path: &Path) -> Error {
    let display = path.display().to_string();
    io_error(&error, syscall, &display)
}

/// Converts a `witcode-storage` error into an RPC error.
pub fn from_storage(error: StorageError) -> Error {
    let code = error.code().map(|code| code.to_owned());
    let rpc = Error::named("Error", error.to_string());
    match code {
        Some(code) => rpc.with_code(code),
        None => rpc,
    }
}

fn io_error_code(error: &std::io::Error) -> &'static str {
    use std::io::ErrorKind;
    match error.kind() {
        ErrorKind::NotFound => "ENOENT",
        ErrorKind::PermissionDenied => "EACCES",
        ErrorKind::AlreadyExists => "EEXIST",
        ErrorKind::InvalidInput => "EINVAL",
        ErrorKind::IsADirectory => "EISDIR",
        ErrorKind::NotADirectory => "ENOTDIR",
        ErrorKind::DirectoryNotEmpty => "ENOTEMPTY",
        ErrorKind::BrokenPipe => "EPIPE",
        ErrorKind::WouldBlock => "EAGAIN",
        _ => match error.raw_os_error() {
            Some(2) => "ENOENT",
            Some(13) => "EACCES",
            Some(17) => "EEXIST",
            Some(20) => "ENOTDIR",
            Some(21) => "EISDIR",
            Some(22) => "EINVAL",
            Some(39) => "ENOTEMPTY",
            _ => "EIO",
        },
    }
}
