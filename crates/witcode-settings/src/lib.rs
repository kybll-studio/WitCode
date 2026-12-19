//! WitCode v4.2.0 native Rust Host core services.
//!
//! This crate ports the upstream Host-side service implementations for:
//!
//! - `setting` (`ISettingService`, plus the Host-private `onDidUpdate` observable port)
//! - `credential` (`ICredentialService`, with the upstream RPC recovery scoping)
//! - `system` (`ISystemService`)
//! - `onboarding-record` (`IOnboardingRecordService`, plus local usage evidence helpers)
//! - `broadcast` (`IBroadcastService`, in-process local hub with `onMessage`)
//!
//! Every service implements [`witcode_rpc::ServerChannel`] and can be registered on a
//! [`witcode_rpc::ChannelServer`]. The dispatch layer follows the upstream
//! `ProxyChannel.fromService` convention: `call(ctx, method, argsArray)` where the
//! argument value is an array of positional arguments, and `listen(ctx, event)` for
//! `on*` events.
//!
//! All persistent state uses the native Rust `witcode-storage` crate (paths, atomic
//! JSON writes, file locks, credential encryption/keyring).

pub mod broadcast;
pub mod channels;
pub mod contract;
pub mod credential;
pub mod error;
pub mod onboarding;
pub mod proxy;
pub mod setting;
pub mod system;
pub mod wire;

pub use broadcast::{BroadcastMessage, BroadcastService, BroadcastServiceOptions};
pub use channels::{
    implemented_channel_names, register_all, register_broadcast_channel,
    register_credential_channel, register_onboarding_record_channel, register_setting_channel,
    register_system_channel, BroadcastChannel, CredentialChannel, LocalServiceSet,
    OnboardingRecordChannel, RegisterOptions, SettingChannel, SystemChannel,
};
pub use contract::{
    events_implemented, implementation_for, methods_implemented, ChannelImplementation,
    IMPLEMENTED_CHANNELS,
};
pub use credential::{
    CredentialMutationEvent, CredentialMutationListener, CredentialMutationOperation,
    CredentialService, CredentialServiceOptions, InspectStoreResult, RecoverStoreResult,
    OAUTH_LINKED_BIGMODEL_KEY,
};
pub use error::{storage_error, ServiceResult};
pub use onboarding::{
    evidence, OnboardingDecision, OnboardingRecordEntry, OnboardingRecordFile,
    OnboardingRecordService, OnboardingRecordServiceOptions, OnboardingSettingsSyncPatch,
};
pub use proxy::{
    apply_proxy, build_http_client, load_proxy_settings_from_env, load_proxy_settings_from_files,
    HttpClientSlot, ProxyConfigError, ProxyConfigErrorKind, ProxySettings,
};
pub use setting::{
    AppSettings, AppSettingsSchemaError, SettingService, SettingServiceOptions,
    SettingUpdatedEvent, UserInstructions, UserInstructionsPath,
};
pub use system::{
    GitBashDiscoveryOverrides, GitBashInstallation, IntegratedTerminalShellOption,
    IntranetProbeResult, IntranetProbeTargetResult, SystemInfo, SystemService,
    SystemServiceOptions,
};
pub use witcode_shared::SERVICE_CHANNELS;
