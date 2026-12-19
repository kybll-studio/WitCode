//! Native Rust implementation of the WitCode 4.2.0 `witcode-agent` ServiceChannel
//! (144 RPC methods + 27 events).
//!
//! The service is assembled from the native host crates (`witcode-host`,
//! `witcode-session`, `witcode-v4`, `witcode-extensions`, `witcode-plugin-ui`,
//! `witcode-mcp`, `witcode-assets`, `witcode-storage`) and exposes:
//!
//! - [`WitCodeAgentService`] — shared service state, event bus, V4 frame pump and
//!   lifecycle bookkeeping;
//! - [`register_witcode_agent_channel`] / [`register_all`] — register the
//!   [`WitCodeAgentChannel`] on a `witcode-rpc` [`ChannelServer`];
//! - [`IMPLEMENTED_METHODS`] / [`IMPLEMENTED_EVENTS`] and
//!   [`contract_self_check`] — contract inventory + completeness self-check.
//!
//! # Method status
//!
//! [`METHOD_SPECS`] and [`EVENT_SPECS`] record the implementation status of
//! every contract entry (`full`, `approximate` or `unsupported`) with a note
//! describing the approximation or the reason an entry is unavailable.

#![forbid(unsafe_code)]

mod attachment_methods;
mod automation_methods;
mod automation_port;
mod automation_scheduler;
mod automation_store;
mod dispatch;
mod events;
mod misc_methods;
mod off_peak_controller;
mod plugin_methods;
mod service;
mod session_methods;
mod state;
mod usage_observability;
mod v4_methods;
mod wire;
mod workflow_methods;

pub mod contract;

pub use automation_port::{
    automation_port_for_service, automation_port_for_sessions, automation_port_for_workspace,
    automation_store_for_service, HostAutomationPort,
};
pub use automation_scheduler::{
    classify_turn_result, spawn_automation_scheduler, spawn_automation_scheduler_with_handle,
    AutomationScheduler, AutomationTickReport, AutomationTurnExecution, AutomationTurnOutcome,
    AutomationTurnRunner, AUTOMATION_CLAIM_HEARTBEAT, AUTOMATION_SCHEDULER_POLL_INTERVAL,
};
pub use automation_store::{
    compute_retry_at, AutomationClaimOwner, AutomationCreateRequest, AutomationDeleteRequest,
    AutomationPauseRequest, AutomationRecord, AutomationRunListRequest, AutomationRunRecord,
    AutomationScheduledClaim, AutomationStore, AutomationStoreError, AutomationStoreErrorKind,
    AutomationUpdateRequest, AutomationWorkspace, SqliteAutomationStore, AUTOMATION_CREATE_LIMIT,
    AUTOMATION_CREATE_LIMIT_CODE, CLAIM_STALE_MS, DISPATCH_MAX_ATTEMPTS, DISPATCH_RETRY_BASE_MS,
    DISPATCH_RETRY_CAP_MS,
};
pub use contract::{
    contract_self_check, event_status_counts, events_with_status, implemented_event_names,
    implemented_method_names, method_status_counts, methods_with_status, EventSpec,
    ImplementationStatus, MethodSpec, EVENT_SPECS, METHOD_SPECS, WITCODE_AGENT_EVENTS,
    WITCODE_AGENT_METHODS,
};
pub use dispatch::WitCodeAgentChannel;
pub use service::{
    register_all, register_witcode_agent_channel, WitCodeAgentService, WitCodeAgentServiceOptions,
};
/// Re-export of the host-facing automation port trait implemented by
/// [`HostAutomationPort`] (defined in `witcode-tools` so both `witcode-host` and
/// this crate can name it without a reverse dependency).
pub use witcode_tools::AutomationPort;

/// Methods handled by the `witcode-agent` channel handler (all 144 contract
/// methods).
pub const IMPLEMENTED_METHODS: [&str; 144] = WITCODE_AGENT_METHODS;

/// Events handled by the `witcode-agent` channel listener (all 27 contract
/// events).
pub const IMPLEMENTED_EVENTS: [&str; 27] = WITCODE_AGENT_EVENTS;

/// Runs the contract inventory self-check: every contract method and event is
/// present exactly once in the implementation inventory.
pub fn self_check() -> Result<(), String> {
    contract_self_check()
}
