//! OAuth cloud compatibility service and channel.

pub mod channel;
pub mod providers;
pub mod repo;
pub mod service;
pub mod types;

pub use channel::{
    register_oauth_channel, OAuthChannel, OAUTH_CHANNEL_NAME, OAUTH_EVENTS, OAUTH_METHODS,
    OAUTH_SESSION_EVENT,
};
pub use providers::{
    build_bigmodel_runtime_config, build_builtin_providers, build_zai_runtime_config,
    BigModelProviderAdapter, OAuthProviderAdapter, OAuthProviderContext,
    OAuthProviderRuntimeConfig, ZaiProviderAdapter,
};
pub use repo::{
    is_credential_decrypt_error, OAuthAccountMaterial, OAuthCredentialRepo, OAuthIdentityMaterial,
    OAuthSessionSnapshot, OAuthStartPlanMaterial,
};
pub use service::{
    system_now_ms, OAuthCachedSessionRestoreResult, OAuthClock, OAuthExpectedAvailability,
    OAuthProviderLogoutHandler, OAuthService, OAuthServiceOptions, SystemClock,
};
pub use types::{
    attribution_callback_result, duplicate_callback_result, is_builtin_oauth_provider,
    is_zai_oauth_provider, parse_oauth_login_attribution, read_linked_bigmodel,
    session_callback_result, with_provider_profile_schema, OAuthAccountAvailability,
    OAuthCallbackParams, OAuthLinkedBigModel, OAuthLoginAttribution, OAuthProviderMeta,
    OAuthStartResponse, OAuthTokenSet, OAuthUserProfile, OAuthWebsiteSession, BIGMODEL_PROVIDER_ID,
    ZAI_CN_PROVIDER_ID, ZAI_PROVIDER_ID,
};
