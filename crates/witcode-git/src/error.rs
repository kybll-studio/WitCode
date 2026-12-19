//! RPC error helpers for the git services.
//!
//! Upstream `gitService` / `gitCheckpointService` throw plain JavaScript
//! `Error` objects (`name = "Error"`), with one exception: branch comparison
//! reports a dedicated `GitBranchComparisonError`. The helpers here keep the
//! same wire shape.

use witcode_rpc::Error;

/// Upstream `GIT_BINARY_UNAVAILABLE_ERROR` from `packages/shared/src/git.ts`.
pub const GIT_BINARY_UNAVAILABLE_ERROR: &str = "Git binary is not available";

/// Builds an ordinary `Error` (`name = "Error"`).
pub fn plain_error(message: impl Into<String>) -> Error {
    Error::named("Error", message)
}

/// Invalid / malformed RPC parameters.
pub fn invalid_params(method: &str, detail: impl AsRef<str>) -> Error {
    plain_error(format!("Invalid params for {method}: {}", detail.as_ref()))
}

/// Upstream `ProxyChannel` error for an unknown method.
pub fn method_not_found(command: &str) -> Error {
    plain_error(format!("Method not found: {command}"))
}

/// Upstream `ProxyChannel` error for an unknown event.
pub fn event_not_found(event: &str) -> Error {
    plain_error(format!("Event not found: {event}"))
}

/// Upstream `normalizeInputPath` rejection message.
pub fn path_outside_scope(path: &str) -> Error {
    plain_error(format!("Path is outside repository scope: {path}"))
}
