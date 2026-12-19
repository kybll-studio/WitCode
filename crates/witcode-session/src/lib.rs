//! Native Rust implementation of the WitCode v4.2.0 `witcode-session` Host service.
//!
//! This crate ports the Host-side `IWitCodeSessionService` channel (16 methods,
//! no events) without a Node runtime:
//!
//! - Sessions, messages, parts and session entries are persisted in the
//!   upstream-compatible SQLite layout created by `witcode-storage`'s
//!   `SessionDatabase` migrations under [`witcode_storage::paths::WitcodePaths`].
//! - Session mutations are projected as V4 host command envelopes (`uuidv7`
//!   command ids, CAS `baseRevision`, `sess_<uuid>` allocation) submitted to an
//!   injectable [`v4_bridge::V4HostBridge`] (default: `witcode-v4`'s
//!   `InMemoryRuntime`); the resulting conversation snapshot projection and
//!   protocol events are persisted.
//! - Deferred draft sessions live only in memory until promoted or closed,
//!   mirroring upstream deferred-draft semantics.
//! - Provider runtime headers responses are delivered through the injectable
//!   [`provider_headers::ProviderRuntimeHeadersResponder`]; without a configured
//!   responder the service returns an explicit error instead of faking success.
//!
//! Public API: [`WitCodeSessionService`] / [`WitCodeSessionServiceOptions`] (with
//! injectable `WitcodePaths` and dependencies) plus
//! [`register_witcode_session_channel`] / [`register_all`] for registering the
//! [`channel::WitCodeSessionChannel`] on a [`witcode_rpc::ChannelServer`].

mod error;
mod message;
mod model;
mod store;
mod types;
mod wire;

pub mod channel;
pub mod provider_headers;
pub mod service;
pub mod v4_bridge;

pub use channel::{
    implemented_channel_names, implemented_method_names, register_all,
    register_witcode_session_channel, witcode_session_channel_name, WitCodeSessionChannel,
    WITCODE_SESSION_METHODS,
};
pub use provider_headers::{
    ProviderRequestAuth, ProviderRuntimeHeadersRequest, ProviderRuntimeHeadersResponder,
    ProviderRuntimeHeadersResponderResponse,
};
pub use service::{
    EnsureSessionRequest, EnsuredSession, WitCodeSessionService, WitCodeSessionServiceOptions,
};
pub use types::ModelCatalog;
pub use v4_bridge::{
    assert_v4_command_ack_ok, create_host_command_envelope, get_host_v4_client_id,
    send_host_cas_command_v4, uuidv7, HostCommandEnvelopeInput, InMemoryV4Bridge, V4HostBridge,
};

/// Current Unix timestamp in milliseconds.
pub fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_millis() as i64)
        .unwrap_or(0)
}
