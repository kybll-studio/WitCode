//! Contract metadata and implementation coverage for the channel handlers.

/// Channel names from `contracts/witcode-4.2/service-channels.json` /
/// `packages/shared/src/channels.ts` (`ServiceChannels`).
pub mod channels {
    pub const SETTING: &str = "setting";
    pub const CREDENTIAL: &str = "credential";
    pub const SYSTEM: &str = "system";
    pub const ONBOARDING_RECORD: &str = "onboarding-record";
    pub const BROADCAST: &str = "broadcast";
}

/// Methods declared by `ISettingService` (`service-channels.json` `setting`).
pub const SETTING_METHODS: &[&str] = &[
    "get",
    "getUserInstructions",
    "saveUserInstructions",
    "update",
    "updateDataBaseDir",
];

/// Methods declared by `ICredentialService`.
pub const CREDENTIAL_METHODS: &[&str] = &["delete", "inspectStore", "load", "recoverStore", "save"];

/// Methods declared by `ISystemService`.
pub const SYSTEM_METHODS: &[&str] = &["info", "listIntegratedTerminalShells", "probeIntranet"];

/// Methods declared by `IOnboardingRecordService`.
pub const ONBOARDING_RECORD_METHODS: &[&str] = &[
    "appendRecord",
    "claimAnonymousRecord",
    "clearRecords",
    "dismissOnboarding",
    "getLatestEntry",
    "getRecords",
    "shouldOnboard",
    "syncSettingsFromRecord",
    "updateRecordPreferences",
];

/// Methods declared by `IBroadcastService`.
pub const BROADCAST_METHODS: &[&str] = &[
    "acquireClaim",
    "commitClaim",
    "releaseClaim",
    "send",
    "tryClaim",
];

/// Events declared by `IBroadcastService`.
pub const BROADCAST_EVENTS: &[&str] = &["onMessage"];

/// Host-private `ObservableSettingService.onDidUpdate` port. Not part of the
/// upstream `ISettingService` RPC contract (contract `events` is empty), but exposed
/// on the native Rust channel via `listen("onDidUpdate")` for in-process Host wiring.
pub const SETTING_HOST_EVENTS: &[&str] = &["onDidUpdate"];

/// Describes one implemented channel: contract methods, contract events and any
/// Host-private events that are not part of the upstream RPC contract.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ChannelImplementation {
    pub channel: &'static str,
    pub methods: &'static [&'static str],
    pub events: &'static [&'static str],
    pub host_only_events: &'static [&'static str],
}

/// Channels implemented by this crate. Every method listed here is dispatched and
/// performs real work; unknown methods return a structured `Method not found` RPC
/// error (`Error` name, message `Method not found: <name>`) and are never silently
/// accepted.
pub const IMPLEMENTED_CHANNELS: [ChannelImplementation; 5] = [
    ChannelImplementation {
        channel: channels::SETTING,
        methods: SETTING_METHODS,
        events: &[],
        host_only_events: SETTING_HOST_EVENTS,
    },
    ChannelImplementation {
        channel: channels::CREDENTIAL,
        methods: CREDENTIAL_METHODS,
        events: &[],
        host_only_events: &[],
    },
    ChannelImplementation {
        channel: channels::SYSTEM,
        methods: SYSTEM_METHODS,
        events: &[],
        host_only_events: &[],
    },
    ChannelImplementation {
        channel: channels::ONBOARDING_RECORD,
        methods: ONBOARDING_RECORD_METHODS,
        events: &[],
        host_only_events: &[],
    },
    ChannelImplementation {
        channel: channels::BROADCAST,
        methods: BROADCAST_METHODS,
        events: BROADCAST_EVENTS,
        host_only_events: &[],
    },
];

/// Returns the implementation description for `channel`, if implemented here.
pub fn implementation_for(channel: &str) -> Option<&'static ChannelImplementation> {
    IMPLEMENTED_CHANNELS
        .iter()
        .find(|implementation| implementation.channel == channel)
}

/// Lists methods implemented for `channel` (contract method names).
pub fn methods_implemented(channel: &str) -> &'static [&'static str] {
    implementation_for(channel)
        .map(|implementation| implementation.methods)
        .unwrap_or(&[])
}

/// Lists contract events implemented for `channel`.
pub fn events_implemented(channel: &str) -> &'static [&'static str] {
    implementation_for(channel)
        .map(|implementation| implementation.events)
        .unwrap_or(&[])
}
