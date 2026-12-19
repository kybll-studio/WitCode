//! Test-only integration harness for the native WitCode Rust crates.
//!
//! The crate intentionally contains no production logic. It provides:
//!
//! - [`provider_adapter`]: an adapter from `witcode-agent::provider::ModelProvider`
//!   to the HTTP/SSE `witcode-provider::ProviderClient`;
//! - [`tool_adapter`]: an adapter from `witcode-agent::tool::ToolExecutor` to the
//!   real `witcode-tools` registry/executor;
//! - [`approval_adapter`]: an adapter from `witcode-agent`'s `ApprovalGate` to the
//!   real `witcode-tools` permission service and permission broker;
//! - [`tools_backend`]: shared wiring for the `witcode-tools` components;
//! - [`storage_adapter`]: an adapter from `witcode-agent`'s `ContextStore` to the
//!   real SQLite database initialized by `witcode-storage`;
//! - [`v4_bridge`]: conversion of `witcode-agent` session events into the
//!   `witcode-v4` projection event model;
//! - [`mock_server`]: a local in-process HTTP/SSE mock server for provider tests;
//! - [`test_support`]: event collection, broker drivers and configuration helpers.
//!
//! The adapters live here (not in the production crates) so cross-crate
//! mismatches can be exercised without touching production boundaries.

#![allow(clippy::result_large_err)]

pub mod approval_adapter;
pub mod mock_server;
pub mod provider_adapter;
pub mod storage_adapter;
pub mod test_support;
pub mod tool_adapter;
pub mod tools_backend;
pub mod v4_bridge;
