//! RPC error construction and normalization helpers.
//!
//! Upstream services throw plain JavaScript `Error` objects; the RPC layer keeps
//! `name`/`message` and passes through selected structured fields such as `code`
//! and `kind`. Errors produced here follow the same shape.

use witcode_rpc::Error;

/// Builds an ordinary `Error` (`name = "Error"`) like upstream `new Error(message)`.
pub fn plain_error(message: impl Into<String>) -> Error {
    Error::named("Error", message)
}

/// Builds a structured "not supported" error used for optional endpoints that
/// require a platform layer not attached in this crate.
pub fn not_supported(method: &str, detail: &str) -> Error {
    Error::named(
        "NotSupported",
        format!("{method} is not supported by this host: {detail}"),
    )
    .with_code("E_NOT_SUPPORTED")
    .with_kind("platform-unavailable")
}

/// Builds an invalid-parameter error for malformed or missing RPC arguments.
pub fn invalid_params(method: &str, detail: impl AsRef<str>) -> Error {
    plain_error(format!("Invalid params for {method}: {}", detail.as_ref()))
}

/// Maps an I/O error to a Node-style `Error` with an `ERR_*` style `code`.
///
/// Upstream Node fs errors carry fields such as `code = "ENOENT"` and a message
/// beginning with that code. Exact OS wording varies by platform, so the code is
/// normalized from `ErrorKind`/raw OS error and the OS message is preserved.
pub fn io_error(error: &std::io::Error, syscall: &str, path: &str) -> Error {
    let code = io_error_code(error);
    let detail = error.to_string();
    Error::named("Error", format!("{code}: {detail}, {syscall} '{path}'")).with_code(code)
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
