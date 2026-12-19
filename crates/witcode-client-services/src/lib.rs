//! WitCode v4.2.0 native Rust client services.
//!
//! Implements the four WitCode ServiceChannel handlers required by the desktop
//! host:
//!
//! | Channel | Service | Contract methods |
//! |---|---|---|
//! | `client-config` | [`ClientConfigService`] | `getSnapshot` |
//! | `client-scenes` | [`ClientScenesService`] | `list` |
//! | `usage-stats` | [`UsageStatsService`] | 10 methods (local agent DB + Coding Plan monitor/quota/reset/entitlement) |
//! | `feedback` | [`FeedbackService`] | 14 methods + `onDynamicUploadProgress` event |

pub mod client_config;
pub mod client_scenes;
pub mod credentials;
pub mod error;
pub mod feedback;
pub mod http;
#[path = "../../witcode-settings/src/proxy.rs"]
pub mod proxy;
pub mod settings;
pub mod tz;
pub mod usage_stats;
pub mod wire;

use std::sync::Arc;

use witcode_rpc::ChannelServer;

pub use client_config::{
    register_client_config_channel, ClientConfigChannel, ClientConfigRequestContext,
    ClientConfigResponse, ClientConfigService, ClientConfigServiceOptions, ClientConfigSnapshot,
};
pub use client_scenes::{
    register_client_scenes_channel, ClientScenesChannel, ClientScenesService,
    ClientScenesServiceOptions,
};
pub use credentials::{
    create_store, CredentialAccess, MemoryCredentialAccess, StoreCredentialAccess,
};
pub use error::{rpc_error, ServiceError, ServiceResult};
pub use feedback::{
    register_feedback_channel, FeedbackChannel, FeedbackService, FeedbackServiceOptions,
};
pub use usage_stats::{
    register_usage_stats_channel, UsageRequest, UsageStatsChannel, UsageStatsService,
    UsageStatsServiceOptions,
};

/// Registers all four client-services channels on `server`.
pub fn register_all<C: Send + Sync + 'static>(
    server: &ChannelServer<C>,
    client_config: Arc<ClientConfigService>,
    client_scenes: Arc<ClientScenesService>,
    usage_stats: Arc<UsageStatsService>,
    feedback: Arc<FeedbackService>,
) {
    register_client_config_channel(server, client_config);
    register_client_scenes_channel(server, client_scenes);
    register_usage_stats_channel(server, usage_stats);
    register_feedback_channel(server, feedback);
}
