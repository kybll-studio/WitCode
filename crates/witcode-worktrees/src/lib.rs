//! WitCode v4.2.0 native Rust managed worktree services.
//!
//! Implemented channels:
//!
//! - `managed-worktrees` (`IManagedWorktreeService`, 9 methods + 2 events):
//!   creation orchestration backed by real `git worktree add/remove/list/...`
//!   CLI commands, with creation records kept in Host memory.
//! - `managed-worktree-inventory` (`IManagedWorktreeInventoryService`, 4 methods
//!   and 1 event): device-level list, measure, guarded asynchronous remove and
//!   prune. Shares the creation records, removal records and removal lease with
//!   `managed-worktrees` through a common core.
//!
//! All managed directories live strictly under
//! `<WitcodePaths::data_base_dir()>/.witcode/worktrees/<4-hex-bucket>/<repo-name>`;
//! every path accepted from RPC is resolved and re-parsed against that layout,
//! and copies performed during fork / `.worktreeinclude` reject absolute paths,
//! parent traversal and symlink parents.
//!
//! # Ports and defaults
//!
//! [`ManagedWorktreeOptions`] injects every external dependency for testing:
//! the git backend ([`WorktreeGitBackend`]), the project task repository
//! ([`WorktreeProjectRepository`]), the agent command port
//! ([`WorktreeAgentPort`]) and the runtime port ([`WorktreeRuntimePort`]).
//!
//! Defaults:
//!
//! - git: [`NativeGitWorktreeBackend`] (real git CLI via `witcode-git`).
//! - repository: [`TasksIndexProjectRepository`] (`tasks-index.sqlite` via
//!   `witcode-project`).
//! - runtime: [`NativeWorktreeRuntimePort`] with a real native directory
//!   measurement. Terminal probing and CLI session unloading default to "no
//!   terminals" / "nothing released" because the terminal registry and CLI
//!   processes live outside this crate; inject probes/releasers or a custom
//!   [`WorktreeRuntimePort`] when hosting real terminals and CLI sessions.
//! - agent: [`UnsupportedWorktreeAgentPort`] (fail-closed: reports no
//!   worktree-cwd support and rejects commands). A Host wiring sessions injects
//!   a real [`WorktreeAgentPort`].
//!
//! # Events
//!
//! Subscribing to `onDidChangeCreations` immediately replays the current
//! creation snapshot to the new listener; subscribing to `onDidChangeWorktrees`
//! immediately sends one initial (`undefined`) notification;
//! `onDidSettleCreation` only delivers settlements that occur after
//! subscription.

pub mod channels;
pub mod events;
pub mod git_backend;
pub mod inventory;
pub mod layout;
pub mod ports;
pub mod project_repo;
pub mod removal;
pub mod removal_gate;
pub mod service;
pub mod types;
pub mod wire;

pub use channels::{
    implemented_channel_names, register_all, register_managed_worktree_inventory_channel,
    register_managed_worktrees_channel, ManagedWorktreeInventoryChannel, ManagedWorktreesChannel,
    MANAGED_WORKTREES_EVENTS, MANAGED_WORKTREES_METHODS, MANAGED_WORKTREE_INVENTORY_EVENTS,
    MANAGED_WORKTREE_INVENTORY_METHODS,
};
pub use events::WireEmitter;
pub use git_backend::{
    GitBackendError, GitCreateOptions, NativeGitWorktreeBackend, WorktreeGitBackend,
    WORKTREE_INCLUDE_FILE,
};
pub use inventory::{
    ManagedWorktreeInventoryService, MeasureWorktreeParams, PruneWorktreesParams,
    RemoveWorktreeParams,
};
pub use layout::{
    is_managed_worktree_bucket, is_path_inside, is_same_path, managed_worktree_directory_name,
    map_project_roots_into_worktree, parse_managed_worktree_path, resolve_managed_worktree_root,
    safe_join_relative, MANAGED_WORKTREE_BUCKET_LENGTH, MANAGED_WORKTREE_HOME_SEGMENTS,
};
pub use ports::{
    NativeWorktreeRuntimePort, ScriptedWorktreeAgentPort, ScriptedWorktreeRuntimePort,
    SessionRelease, UnsupportedWorktreeAgentPort, WorktreeAgentPort, WorktreeRuntimePort,
};
pub use project_repo::{
    worktree_task_ref, InMemoryWorktreeProjectRepository, ReserveCreatedTaskInput,
    TaskReleaseOutcome, TasksIndexProjectRepository, WorktreeProject, WorktreeProjectRepository,
    WorktreeProjectRoot, WorktreeSessionDirectories, WorktreeTaskRef, WorktreeTaskRow,
};
pub use removal::{check_worktree_removal, WorktreeRemovalCheck, WorktreeRemovalTarget};
pub use removal_gate::{WorktreeRemovalGate, WORKTREE_REMOVING_ERROR};
pub use service::{
    ActivityReporter, AfterChangeHook, CreationIdParams, ForkToWorktreeParams,
    IsWorktreeAvailableParams, ListStartRefsParams, ManagedWorktreeOptions,
    ManagedWorktreeServices, ManagedWorktreesService, NowFn, RetryCreationParams,
    StartNewTaskParams, SupportsWorktreeCwdParams,
};
pub use types::{
    creation_snapshot_value, worktree_error, CommandQueryTarget, CreateManagedWorktreeRequest,
    CreateManagedWorktreeResult, CreatedManagedWorktree, ManagedWorktreeActivity,
    ManagedWorktreeActivityKind, ManagedWorktreeCommand, ManagedWorktreeCreation,
    ManagedWorktreeCreationKind, ManagedWorktreeCreationPhase, ManagedWorktreeCreationSettlement,
    ManagedWorktreeError, ManagedWorktreeErrorCode, ManagedWorktreeInfo,
    ManagedWorktreeInventoryEntry, ManagedWorktreeInventoryTask, ManagedWorktreeProjectRef,
    ManagedWorktreeRemoval, ManagedWorktreeStartRefHead, ManagedWorktreeStartRefs,
    ManagedWorktreeState, ManagedWorktreeUsage, ManagedWorktreeWorkspace, PruneWorktreesRequest,
    RemoveManagedWorktreeRequest, RemoveManagedWorktreeResult, ResolvedManagedWorktree,
    ResolvedOrphanWorktree, StartManagedWorktreeCreationResult, COMMAND_QUERY_UNAVAILABLE_REASON,
    COMMAND_UNCONFIRMED_ERROR, GIT_BINARY_UNAVAILABLE_ERROR, MANAGED_WORKTREE_OUTPUT_LIMIT,
    MANAGED_WORKTREE_UNSUPPORTED_DEVICE_ERROR, SESSION_CLOSE_FAILED_ERROR, SESSION_ID_PREFIX,
    WORKTREE_IN_USE_ERROR,
};
