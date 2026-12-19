//! WitCode v4.2 V4 conversation protocol core (Rust).
//!
//! Native implementation of the V4 command envelope/ACK schemas, command inbox
//! idempotency/CAS, conversation / sessions-index / workspace-config topic publishers,
//! snapshot/delta apply/coalesce, physical wire frames and an in-memory replay runtime.

pub mod command;
pub mod constants;
pub mod delta;
pub mod inbox;
pub mod model;
pub mod projection;
pub mod rows;
pub mod runtime;
pub mod sessions_index;
pub mod snapshot;
pub mod topic;
pub mod transport;
pub mod wire;
pub mod workspace_config;
