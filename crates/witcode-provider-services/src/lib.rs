//! WitCode v4.2.0 native Rust provider services.
//!
//! Implements four `ServiceChannel`s over `witcode-rpc`:
//!
//! * `provider-settings`: 14 methods + `onDidChange`
//! * `model-selection`: `getView` + `onDidChange`
//! * `provider-provisioning-target`: `apply`
//! * `provider-provisioning-status`: `getStatus`, `retry`
//!
//! The provider configuration semantics (sparse overlay with explicit `null`
//! clearing, strict validation at write boundaries, content-hash revisions,
//! owned-order resolution and built-in model rule evaluation) are ported from
//! the upstream TypeScript `@witcode/provider` and `@witcode/provider-node`
//! packages while reusing `witcode-provider`, `witcode-settings` and
//! `witcode-storage` for selection resolution, settings CAS and encrypted
//! credential storage.

pub mod account_auth;
pub mod catalog;
pub mod channels;
pub mod connectivity;
pub mod entitlement;
pub mod json_config;
pub mod model_rules;
pub mod model_selection;
pub mod personal_config;
pub mod provider_settings;
pub mod provisioning_status;
pub mod provisioning_target;
pub mod resolver;
pub mod runtime;
pub mod runtime_headers;
pub mod wire;

pub use account_auth::{
    account_scope_for_credentials, load_account_credentials, load_account_credentials_at,
    validate_expected_account_scope, AccountAuthError, OAuthAccountCredentials,
};
pub use catalog::{BuiltinCatalog, BuiltinTemplate, TemplateLogos};
pub use channels::{
    implemented_channel_names, register_all, register_model_selection_channel,
    register_provider_provisioning_status_channel, register_provider_provisioning_target_channel,
    register_provider_settings_channel, ModelSelectionChannel, ProviderChannelServices,
    ProviderProvisioningStatusChannel, ProviderProvisioningTargetChannel, ProviderSettingsChannel,
    MODEL_SELECTION_EVENTS, MODEL_SELECTION_METHODS, PROVIDER_PROVISIONING_STATUS_METHODS,
    PROVIDER_PROVISIONING_TARGET_METHODS, PROVIDER_SETTINGS_EVENTS, PROVIDER_SETTINGS_METHODS,
};
pub use connectivity::{run_connectivity_test, ConnectivityTestInput};
pub use entitlement::{
    AccountEntitlementSnapshot, AccountEntitlementSource, AccountProviderEntitlement,
    LocalAccountEntitlementSource,
};
pub use json_config::ConfigValidationIssue;
pub use model_selection::{classify_provider, ModelSelectionService, ModelSelectionViewInput};
pub use provider_settings::ProviderSettingsService;
pub use provisioning_status::{
    ProviderProvisioningStatusService, RetryExecutionError, RetryExecutor, RetryFuture,
};
pub use provisioning_target::{
    AccountRefreshFn, AccountRefreshFuture, ProviderProvisioningTargetService,
};
pub use runtime::{
    CreatePersonalProviderInput, CreatePersonalProviderResult, ProviderRuleMetadata,
    ProviderRuntime, ResolveModelConfigInput, RuntimeSnapshot, SavePersonalModelDraftInput,
};
pub use runtime_headers::{
    AccountProviderRuntimeHeadersResolver, ProviderRuntimeHeadersAccountAccess,
    ProviderRuntimeHeadersBroker, ProviderRuntimeHeadersEventSink,
    ProviderRuntimeHeadersInteraction, ProviderRuntimeHeadersInteractionFuture,
    ProviderRuntimeHeadersInteractionResponse, ProviderRuntimeHeadersRequestEvent,
    ProviderRuntimeHeadersWorkspaceRef, DEFAULT_PROVIDER_RUNTIME_HEADERS_TIMEOUT,
    PROJECT_TOKEN_SCOPE_INVALIDATED_MESSAGE, PROVIDER_REQUEST_AUTH_MISSING_MESSAGE,
    PROVIDER_REQUEST_AUTH_UNAVAILABLE_MESSAGE, PROVIDER_RUNTIME_HEADERS_CANCELLED_MESSAGE,
    PROVIDER_RUNTIME_HEADERS_TIMEOUT_MESSAGE,
};
