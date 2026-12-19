//! Pure Rust core for WitCode's embedded browser (`witcode-browser`).
//!
//! This crate contains no COM/WebView2 code and performs no platform I/O besides the explicitly
//! injected persistence paths. It hosts logical browser tabs, the residency state machine, URL and
//! preview-grant policy, the DevTools allow-list, site permission storage, download limits and tab
//! persistence so the Tauri/WebView2 adapter and automated tests share one fail-closed core.
#![forbid(unsafe_code)]

pub mod cdp_policy;
pub mod downloads;
pub mod host;
pub mod operation;
pub mod permissions;
pub mod persistence;
pub mod preview_grant;
pub mod residency;
pub mod residency_policy;
pub mod tabs;
pub mod url_policy;
