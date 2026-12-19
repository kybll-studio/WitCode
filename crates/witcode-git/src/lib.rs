//! WitCode v4.2.0 Host `git` and `git-checkpoint` services in native Rust.
//!
//! This crate implements both git ServiceChannels from
//! `contracts/witcode-4.2/service-channels.json` by driving the local `git` CLI
//! (no Node.js runtime):
//!
//! | Channel (wire name) | Contract interface | Implementation |
//! |---|---|---|
//! | `git` | `IGitService` | [`GitService`] / [`GitChannel`] |
//! | `git-checkpoint` | `IGitCheckpointService` | [`GitCheckpointService`] / [`GitCheckpointChannel`] |
//!
//! # Method coverage
//!
//! - `git` (18/18): `commit`, `createBranchAndSwitch`, `discardPaths`,
//!   `generateCommitMessage`, `getBranchComparison`, `getChanges`,
//!   `getCommitGraph`, `getDiff`, `getIdentity`, `getIgnoredPaths`,
//!   `getLocalBranches`, `getRepositorySummary`, `getWorkspaceRepositoryInfo`,
//!   `push`, `refresh`, `stagePaths`, `switchBranch`, `unstagePaths`.
//!   `generateCommitMessage` mirrors upstream `createGitService`: without an
//!   injected [`CommitMessageGenerator`] it fails with
//!   `Commit message generation is not available.`; the built-in
//!   [`GitCommitMessageGenerator`] implements the upstream prompt construction
//!   and Conventional Commit validation on top of injected model providers.
//! - `git-checkpoint` (4/4): `createCheckpoint`, `deleteCheckpoint`,
//!   `diffCheckpoints`, `restoreBetweenCheckpoints`.
//! - Events: neither channel declares events in the v4.2.0 contract, so
//!   `listen` returns `Event not found: <event>`.
//!
//! Checkpoint manifests are persisted as JSON files under
//! `{appConfigDir}/checkpoints/{workspaceHash}/{checkpointId}.json` and
//! snapshots live on hidden refs `refs/witcode/checkpoints/{workspaceHash}/{id}`.

pub mod channel;
pub mod checkpoint;
pub mod command;
pub mod commit_message;
pub mod config;
pub mod error;
pub mod ordered;
pub mod parse;
pub mod repo;
pub mod service;
pub mod types;

pub use channel::{
    register_all, register_git_channel, register_git_checkpoint_channel, GitChannel,
    GitCheckpointChannel,
};
pub use checkpoint::{
    get_checkpoint_ref_name, workspace_hash, GitCheckpointService, GitCheckpointServiceOptions,
    GitCheckpointStore,
};
pub use command::{GitCommandProvider, GitCommandResult, GitInstallation, GitVersion};
pub use commit_message::{
    build_git_commit_message_generation_prompt, filter_commit_message_files_by_current_session,
    validate_generated_git_commit_message, CommitMessageCurrentModelProvider,
    CommitMessageGenerationError, CommitMessageGenerator, CommitMessageModelSelection,
    CommitMessageTextGenerator, CommitMessageTextParams, CommitMessageValidationError,
    GitCommitMessageGenerator, GitCommitMessageInput, COMMIT_MESSAGE_QUERY_SOURCE,
};
pub use config::{
    default_git_binary_candidates, get_git_command_env, is_absolute_path_str, normalize_git_path,
    normalize_input_path, normalize_workspace_in_repo_path, to_workspace_relative_git_path,
};
pub use error::GIT_BINARY_UNAVAILABLE_ERROR;
pub use service::{GitService, GitServiceOptions};
pub use types::*;
