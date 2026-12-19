//! RPC error helpers matching upstream WitCode v4.2.0 service error shapes.

use witcode_rpc::Error;

/// Upstream `PluginUiBridgeError` name.
pub const PLUGIN_UI_BRIDGE_ERROR_NAME: &str = "PluginUiBridgeError";

/// Builds an upstream-shaped `PluginUiBridgeError(code, message)`.
pub fn bridge_error(code: &str, message: impl Into<String>) -> Error {
    Error::named(PLUGIN_UI_BRIDGE_ERROR_NAME, message).with_code(code)
}

/// Mirrors `unavailable(feature)` from upstream `pluginUiBridgeService.ts`:
/// `Plugin UI <feature> are unavailable in this runtime`.
pub fn unavailable(feature: &str) -> Error {
    bridge_error(
        "unavailable",
        format!("Plugin UI {feature} are unavailable in this runtime"),
    )
}

/// Plain JavaScript `Error` (`name = "Error"`).
pub fn plain(message: impl Into<String>) -> Error {
    Error::named("Error", message)
}

/// Invalid RPC argument error used by the channel adapters.
pub fn invalid_params(method: &str, detail: impl AsRef<str>) -> Error {
    plain(format!("Invalid params for {method}: {}", detail.as_ref()))
}

/// Upstream `ProxyChannel` error for an unknown method.
pub fn method_not_found(command: &str) -> Error {
    plain(format!("Method not found: {command}"))
}

/// Upstream `ProxyChannel` error for an unknown event.
pub fn event_not_found(event: &str) -> Error {
    plain(format!("Event not found: {event}"))
}

/// Mirrors upstream CLI `ProtocolRequestError(code, message)` (JSON-RPC style
/// numeric code carried in the RPC error `code` field).
pub fn protocol_error(code: i32, message: impl Into<String>) -> Error {
    Error::named("ProtocolRequestError", message).with_code(code)
}

/// Maps an I/O error to a JavaScript-like plain `Error` carrying the OS message.
pub fn io_plain_error(error: &std::io::Error) -> Error {
    plain(error.to_string())
}
