//! WitCode v4.2.0 native Rust Host `witcode-task` ServiceChannel.
//!
//! Implements all 66 `witcode-task` methods and 6 dynamic events declared in
//! `contracts/witcode-4.2/service-channels.json` on top of `witcode-session`,
//! `witcode-host` (agent runtime), and the tasks index SQLite store.

#![allow(clippy::result_large_err)]

mod agent_flow;
mod channels;
mod claude_import;
pub mod contract;
mod events;
mod methods;
mod service;
mod session_aux;
mod task_index;
mod trajectory;
mod wire;

pub use channels::{register_all, register_witcode_task_channel, WitCodeTaskChannel};
pub use contract::{
    validate_contract, WITCODE_TASK_EVENTS as IMPLEMENTED_EVENTS,
    WITCODE_TASK_METHODS as IMPLEMENTED_METHODS,
};
pub use service::{
    BotAttachmentUploader, SessionMessageDeliveryPort, WitCodeTaskService,
    WitCodeTaskServiceOptions,
};
