//! Shared WitCode wire constants.
//!
//! Phase 0 starter: generated service/platform channel name constants that mirror
//! upstream `packages/shared/src/channels.ts` (WitCode v4.2.0). Later phases extend
//! this crate with wire schemas and types.

pub mod channels;
pub mod preinstalled_environment;

pub use channels::{PLATFORM_CHANNELS, SERVICE_CHANNELS};
pub use preinstalled_environment::{
    prepend_path_entry, PreinstalledEnvironment, WITCODE_PREINSTALLED_TOOLS_AVAILABLE_ENV,
    WITCODE_PREINSTALLED_TOOLS_CANDIDATE_DIRS_ENV,
};
