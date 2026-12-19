//! WitCode v4.2.0 cloud compatibility services (native Rust):
//! `oauth`, `coding-plan-subscription` and `bots` ServiceChannels.

#![allow(clippy::result_large_err)]

use std::sync::Arc;

use witcode_rpc::ChannelServer;

pub mod bots;
pub mod coding_plan;
pub mod credential;
pub mod endpoints;
pub mod error;
pub mod http;
pub mod jwt;
pub mod oauth;
#[path = "../../witcode-settings/src/proxy.rs"]
pub mod proxy;
pub mod wire;

pub use bots::{
    register_bots_channel, BotsChannel, BotsService, BotsServiceOptions, BOTS_CHANNEL_NAME,
    BOTS_METHODS,
};
pub use coding_plan::{
    register_coding_plan_subscription_channel, CodingPlanSubscriptionChannel,
    CodingPlanSubscriptionService, CodingPlanSubscriptionServiceOptions,
    CODING_PLAN_SUBSCRIPTION_CHANNEL_NAME, CODING_PLAN_SUBSCRIPTION_METHODS,
};
pub use credential::{
    create_credential_store, create_store_access, CredentialAccess, MemoryCredentialAccess,
    StoreCredentialAccess,
};
pub use error::{ServiceError, ServiceResult};
pub use oauth::{
    register_oauth_channel, OAuthChannel, OAuthService, OAuthServiceOptions, OAUTH_CHANNEL_NAME,
    OAUTH_EVENTS, OAUTH_METHODS, OAUTH_SESSION_EVENT,
};

/// Registers all three implemented ServiceChannels on the given server.
pub fn register_all<C: Send + Sync + 'static>(
    server: &ChannelServer<C>,
    oauth_service: impl Into<Arc<OAuthService>>,
    coding_plan_service: impl Into<Arc<CodingPlanSubscriptionService>>,
    bots_service: impl Into<Arc<BotsService>>,
) {
    register_oauth_channel(server, oauth_service);
    register_coding_plan_subscription_channel(server, coding_plan_service);
    register_bots_channel(server, bots_service);
}

/// Names of the ServiceChannels implemented by this crate.
pub fn implemented_channel_names() -> [&'static str; 3] {
    [
        OAUTH_CHANNEL_NAME,
        CODING_PLAN_SUBSCRIPTION_CHANNEL_NAME,
        BOTS_CHANNEL_NAME,
    ]
}
