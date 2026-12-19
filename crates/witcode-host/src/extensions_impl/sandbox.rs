//! Sandbox registrars backed by a [`HostChannelHub`].
//!
//! Both the extension view sandbox and the Gen UI sandbox must be created by
//! the desktop main process (the process that owns the webview / WebView2 and
//! the `ui://` protocol). The native Rust host has no embedded webview, so the
//! only real implementation is a message round-trip to that process:
//!
//! - no connected sandbox host => the call fails with `unavailable` (never a
//!   fabricated [`PluginSandboxHandle`]),
//! - a connected host that does not answer => `timeout`,
//! - a malformed host response => `protocol_error`.
//!
//! Windows-specific WebView2 availability is a platform concern of the Tauri
//! main process; this crate deliberately performs no OS probing and does not
//! add dependencies. When the main process reports that it cannot create a
//! sandbox, its structured error is passed through verbatim.

use std::sync::Arc;

use serde::de::DeserializeOwned;
use serde::Serialize;
use serde_json::Value as Json;
use witcode_extensions::{ExtensionHostError, ExtensionSandboxRegistrar};
use witcode_plugin_ui::{
    PluginSandboxHandle, PluginSandboxRegisterInput, PluginUiFuture, SandboxRegistrar,
};

use super::channel::{HostChannelError, HostChannelHub};

/// Wire method used for both extension-view and Gen UI sandbox registration.
pub const SANDBOX_REGISTER_METHOD: &str = "sandbox.register";

/// Snapshot of whether a desktop sandbox host is currently reachable.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SandboxCapability {
    pub available: bool,
    pub reason: Option<String>,
}

impl SandboxCapability {
    pub fn available() -> Self {
        Self {
            available: true,
            reason: None,
        }
    }

    pub fn unavailable(reason: impl Into<String>) -> Self {
        Self {
            available: false,
            reason: Some(reason.into()),
        }
    }

    pub fn to_json(&self) -> Json {
        match &self.reason {
            Some(reason) => serde_json::json!({ "available": self.available, "reason": reason }),
            None => serde_json::json!({ "available": self.available }),
        }
    }
}

/// Capability probe based on hub connectivity.
///
/// Connected means "a sandbox host is attached"; it does not guarantee that a
/// particular webview can be created. Actual registration failures surface the
/// host's structured error.
pub fn sandbox_capability(hub: &HostChannelHub) -> SandboxCapability {
    if hub.is_connected() {
        SandboxCapability::available()
    } else {
        SandboxCapability::unavailable(
            "plugin sandbox host is not connected: no desktop main-process peer is attached",
        )
    }
}

fn map_extension_error(error: HostChannelError) -> ExtensionHostError {
    ExtensionHostError::with_code(error.code, error.message)
}

fn map_bridge_error(error: HostChannelError) -> witcode_rpc::Error {
    witcode_plugin_ui::bridge_error(&error.code, error.message)
}

fn encode<T: Serialize + ?Sized>(input: &T) -> Result<Json, witcode_rpc::Error> {
    serde_json::to_value(input).map_err(|error| {
        witcode_plugin_ui::bridge_error(
            "internal",
            format!("failed to encode sandbox registration: {error}"),
        )
    })
}

fn decode<T: DeserializeOwned>(value: Json) -> Result<T, witcode_rpc::Error> {
    serde_json::from_value(value).map_err(|error| {
        witcode_plugin_ui::bridge_error(
            "protocol_error",
            format!("invalid sandbox registration result: {error}"),
        )
    })
}

/// Synchronous registrar used by `extension-views.prepareView`.
pub struct HostExtensionSandboxRegistrar {
    hub: Arc<HostChannelHub>,
}

impl std::fmt::Debug for HostExtensionSandboxRegistrar {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("HostExtensionSandboxRegistrar")
            .field("hub", &self.hub)
            .finish()
    }
}

impl HostExtensionSandboxRegistrar {
    pub fn new(hub: Arc<HostChannelHub>) -> Self {
        Self { hub }
    }

    pub fn capability(&self) -> SandboxCapability {
        sandbox_capability(&self.hub)
    }
}

impl ExtensionSandboxRegistrar for HostExtensionSandboxRegistrar {
    fn register_sandbox(&self, input: &Json) -> Result<Json, ExtensionHostError> {
        self.hub
            .request_sync(SANDBOX_REGISTER_METHOD, input.clone())
            .map_err(map_extension_error)
    }
}

/// Asynchronous registrar used by `gen-ui.prepareSandbox`.
pub struct HostGenUiSandboxRegistrar {
    hub: Arc<HostChannelHub>,
}

impl std::fmt::Debug for HostGenUiSandboxRegistrar {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("HostGenUiSandboxRegistrar")
            .field("hub", &self.hub)
            .finish()
    }
}

impl HostGenUiSandboxRegistrar {
    pub fn new(hub: Arc<HostChannelHub>) -> Self {
        Self { hub }
    }

    pub fn capability(&self) -> SandboxCapability {
        sandbox_capability(&self.hub)
    }
}

impl SandboxRegistrar for HostGenUiSandboxRegistrar {
    fn register_sandbox(
        &self,
        input: PluginSandboxRegisterInput,
    ) -> PluginUiFuture<'_, PluginSandboxHandle> {
        Box::pin(async move {
            let params = encode(&input)?;
            let result = self
                .hub
                .request(SANDBOX_REGISTER_METHOD, params)
                .await
                .map_err(map_bridge_error)?;
            decode(result)
        })
    }
}
