//! WitCode v4.2.0 native Rust prompt-asset services.
//!
//! This crate ports the six local prompt-asset `ServiceChannel`
//! implementations from the upstream WitCode services package:
//!
//! | Channel (wire name) | Contract interface | Implementation |
//! |---|---|---|
//! | `commands` | `ICommandsService` | [`CommandsService`] |
//! | `skills` | `ISkillsService` | [`SkillsService`] |
//! | `subagents` | `ISubagentsService` | [`SubagentsService`] |
//! | `hooks` | `IHooksService` | [`HooksService`] |
//! | `memory` | `IMemoryService` | [`MemoryService`] |
//! | `output-style` | `IOutputStyleService` | [`OutputStyleService`] |
//!
//! Every service exposes an async `dispatch` entry point and implements
//! [`witcode_rpc::ServerChannel`]; each channel can be registered individually
//! through `register_*_channel` or all at once through [`register_all`] using
//! the canonical channel names from `witcode_shared::channels::service_channels`.
//! Unknown methods return `Method not found: <command>` and unknown events
//! return `Event not found: <event>`.

pub mod channels;
pub mod commands;
pub mod error;
pub mod hooks;
pub mod memory;
pub mod output_style;
pub mod plugins;
pub mod skills;
pub mod subagent_markdown;
pub mod subagents;
pub mod util;

pub use channels::{
    implemented_channel_names, register_all, register_commands_channel, register_hooks_channel,
    register_memory_channel, register_output_style_channel, register_skills_channel,
    register_subagents_channel, CommandsChannel, HooksChannel, MemoryChannel, OutputStyleChannel,
    SkillsChannel, SubagentsChannel,
};
pub use commands::*;
pub use error::{AssetResult, Error};
pub use hooks::*;
pub use memory::*;
pub use output_style::*;
pub use plugins::*;
pub use skills::*;
pub use subagent_markdown::*;
pub use subagents::*;
pub use util::*;
