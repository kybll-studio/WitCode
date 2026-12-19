//! Native Rust Agent runtime core for WitCode v4.2.0 (Phase 1B).
//!
//! Layers:
//! - [`types`]: wire-compatible model/message/content/usage types.
//! - [`error`]: `CoreError` / `CoreErrorType` / payloads.
//! - [`turn`]: turn state machine (`TurnPhase`, transitions, tool states).
//! - [`events`]: `SessionEvent` and typed event payloads.
//! - [`provider`], [`tool`], [`permission`], [`cancel`]: injection traits and
//!   permission policy engine.
//! - [`context`]: context builder, sections, instructions and env info.
//! - [`system_reminder`]: reminder source registry, descriptors and rendering.
//! - [`compact`]: auto-compact policy, manual compact helpers, token
//!   estimation, compact prompt formatting and local microcompaction.
//! - [`runtime`]: `AgentRuntime`, the turn loop orchestrating all of the above.

// `CoreError` mirrors the upstream wire error shape (fields are intentionally
// public and unboxed); returning it by value keeps the domain APIs ergonomic.
#![allow(clippy::result_large_err)]

pub type BoxFuture<'a, T> = std::pin::Pin<Box<dyn std::future::Future<Output = T> + Send + 'a>>;

pub mod cancel;
pub mod compact;
pub mod context;
pub mod error;
pub mod events;
pub mod permission;
pub mod provider;
pub mod runtime;
pub mod system_reminder;
pub mod tool;
pub mod turn;
pub mod types;
