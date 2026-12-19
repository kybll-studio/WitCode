//! Host capability bridge (`IExtensionWindowChannel`).
//!
//! The Node extension host never talks to the host directly: capability calls
//! and subscriptions are forwarded to the supervisor (`extension-window/call`,
//! `extension-window/onDynamicSubscribe`, `extension-window/unsubscribe`), which
//! authorizes them against the plugin policy and delegates to a
//! [`CapabilityHost`] implementation supplied by the embedding host.

use std::future::Future;
use std::pin::Pin;

use serde_json::Value as Json;

use crate::errors::ExtensionError;

pub type CapabilityFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// Backend for host capabilities. `input` (and subscription `input`) is the raw
/// JSON payload produced by the extension host; the supervisor has already
/// validated the capability id, protocol version, manifest declaration and user
/// grant before calling this trait.
pub trait CapabilityHost: Send + Sync + 'static {
    /// Whether a host bridge is attached. When `false`, capability requests fail
    /// closed with `host-unavailable` without calling `call`/`subscribe`.
    fn is_available(&self) -> bool {
        true
    }

    fn call<'a>(
        &'a self,
        plugin_id: &'a str,
        capability_id: &'a str,
        input: &'a Json,
    ) -> CapabilityFuture<'a, Result<Json, ExtensionError>>;

    fn subscribe<'a>(
        &'a self,
        _plugin_id: &'a str,
        _capability_id: &'a str,
        _subscription_id: &'a str,
        _input: &'a Json,
    ) -> CapabilityFuture<'a, Result<(), ExtensionError>> {
        Box::pin(async move {
            Err(ExtensionError::host_unavailable(
                "capability subscriptions are not supported by this host bridge",
            ))
        })
    }

    fn unsubscribe<'a>(
        &'a self,
        _subscription_id: &'a str,
    ) -> CapabilityFuture<'a, Result<(), ExtensionError>> {
        Box::pin(async { Ok(()) })
    }
}

/// Default host bridge used when the supervisor runs standalone: every
/// capability call fails closed with `host-unavailable`.
#[derive(Debug, Default, Clone, Copy)]
pub struct UnavailableCapabilityHost;

impl CapabilityHost for UnavailableCapabilityHost {
    fn is_available(&self) -> bool {
        false
    }

    fn call<'a>(
        &'a self,
        _plugin_id: &'a str,
        _capability_id: &'a str,
        _input: &'a Json,
    ) -> CapabilityFuture<'a, Result<Json, ExtensionError>> {
        Box::pin(async move {
            Err(ExtensionError::host_unavailable(
                "no host capability bridge is attached",
            ))
        })
    }

    fn subscribe<'a>(
        &'a self,
        _plugin_id: &'a str,
        _capability_id: &'a str,
        _subscription_id: &'a str,
        _input: &'a Json,
    ) -> CapabilityFuture<'a, Result<(), ExtensionError>> {
        Box::pin(async move {
            Err(ExtensionError::host_unavailable(
                "no host capability bridge is attached",
            ))
        })
    }
}
