//! Contract metadata for the four channels implemented by this crate.
//!
//! Compare against `contracts/witcode-4.2/service-channels.json` (tests in
//! `tests/contract.rs` assert exact method/event sets and shared constants).

use witcode_shared::channels::service_channels;

/// `gen-ui` is not part of upstream `SERVICE_CHANNELS` (its descriptor in
/// `packages/services/src/gen-ui/contract.ts` uses the literal `"gen-ui"`).
pub const GEN_UI_CHANNEL: &str = "gen-ui";

pub const BRIDGE_CHANNEL: &str = service_channels::PLUGIN_UI_BRIDGE;
pub const SAMPLING_CHANNEL: &str = service_channels::PLUGIN_UI_SAMPLING;
pub const APP_TOOLS_CHANNEL: &str = service_channels::PLUGIN_UI_APP_TOOLS;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ChannelImplementation {
    pub channel: &'static str,
    pub methods: &'static [&'static str],
    pub events: &'static [&'static str],
}

pub const BRIDGE_METHODS: &[&str] = &[
    "callTool",
    "cancelToolCall",
    "closeInstance",
    "listResourceTemplates",
    "listResources",
    "listSurfaces",
    "prepareSandbox",
    "readResource",
    "recycleInstance",
    "subscribeResource",
    "unsubscribeResource",
    "validateInstance",
];

pub const SAMPLING_METHODS: &[&str] = &["cancelSampling", "sample"];

pub const APP_TOOLS_METHODS: &[&str] = &[
    "claimAppToolCall",
    "registerAppTools",
    "resolveAppToolCall",
    "unregisterAppTools",
];

pub const GEN_UI_METHODS: &[&str] = &[
    "getState",
    "listState",
    "prepareSandbox",
    "readDocument",
    "setState",
];

pub const GEN_UI_EVENTS: &[&str] = &["onStateChanged"];

pub const IMPLEMENTED_CHANNELS: [ChannelImplementation; 4] = [
    ChannelImplementation {
        channel: BRIDGE_CHANNEL,
        methods: BRIDGE_METHODS,
        events: &[],
    },
    ChannelImplementation {
        channel: SAMPLING_CHANNEL,
        methods: SAMPLING_METHODS,
        events: &[],
    },
    ChannelImplementation {
        channel: APP_TOOLS_CHANNEL,
        methods: APP_TOOLS_METHODS,
        events: &[],
    },
    ChannelImplementation {
        channel: GEN_UI_CHANNEL,
        methods: GEN_UI_METHODS,
        events: GEN_UI_EVENTS,
    },
];

pub fn implementation_for(channel: &str) -> Option<&'static ChannelImplementation> {
    IMPLEMENTED_CHANNELS
        .iter()
        .find(|implementation| implementation.channel == channel)
}

pub fn methods_implemented(channel: &str) -> &'static [&'static str] {
    implementation_for(channel)
        .map(|implementation| implementation.methods)
        .unwrap_or(&[])
}

pub fn events_implemented(channel: &str) -> &'static [&'static str] {
    implementation_for(channel)
        .map(|implementation| implementation.events)
        .unwrap_or(&[])
}
