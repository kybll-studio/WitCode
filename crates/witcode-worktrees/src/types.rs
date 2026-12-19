//! Shared wire types and constants for the managed worktree services.
//!
//! Mirrors the upstream TypeScript definitions in
//! `packages/shared/src/git.ts` (`managed-worktree` section) and the contract
//! interfaces in `packages/services/src/managed-worktree-tasks/`.

use serde::ser::SerializeStruct;
use serde::{Deserialize, Serialize, Serializer};
use serde_json::{json, Value as Json};
use witcode_v4::command::CommandKey;

/// Footer size of the git / copy output kept on a creation record (JS string
/// length limit in `MANAGED_WORKTREE_OUTPUT_LIMIT`).
pub const MANAGED_WORKTREE_OUTPUT_LIMIT: usize = 32 * 1024;

/// Stable across old Host / new renderer combinations.
pub const GIT_BINARY_UNAVAILABLE_ERROR: &str = "Git binary is not available";

/// Error returned by an inventory channel for a device that does not declare
/// managed worktree support.
pub const MANAGED_WORKTREE_UNSUPPORTED_DEVICE_ERROR: &str = "worktree.unsupported-device";

/// Unable to confirm whether the last session command was executed.
pub const COMMAND_UNCONFIRMED_ERROR: &str = "worktree.command-unconfirmed";

/// A leftover worktree still has busy sessions and cannot be removed.
pub const WORKTREE_IN_USE_ERROR: &str = "worktree.worktree-in-use";

/// Asking the CLI to unload sessions in a leftover worktree failed.
pub const SESSION_CLOSE_FAILED_ERROR: &str = "worktree.session-close-failed";

/// `COMMAND_QUERY_UNAVAILABLE_REASON` from the shared protocol-v4 `command.ts` module.
pub const COMMAND_QUERY_UNAVAILABLE_REASON: &str = "fault.command.queryUnavailable";

/// Format of pre-allocated session IDs; the CLI accepts them as ordinary IDs.
pub const SESSION_ID_PREFIX: &str = "sess_";

/// Forbidden path inside a deletion lease.
pub const WORKTREE_REMOVING_ERROR: &str = "worktree.removing";

/// Managed worktree state as read by a device scan.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ManagedWorktreeState {
    Ok,
    Missing,
    SourceMissing,
    RemovalLeftover,
}

impl ManagedWorktreeState {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Ok => "ok",
            Self::Missing => "missing",
            Self::SourceMissing => "source-missing",
            Self::RemovalLeftover => "removal-leftover",
        }
    }
}

/// One managed worktree read from a device scan.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ManagedWorktreeInfo {
    /// Worktree root directory.
    pub path: String,
    /// 4-character lowercase hex bucket under the managed root.
    pub bucket: String,
    /// Worktree directory name (= source repository basename).
    pub name: String,
    /// Source repository toplevel; null when the source repository is gone.
    pub source_root: Option<String>,
    pub state: ManagedWorktreeState,
    /// HEAD SHA; null when not `ok`.
    pub head: Option<String>,
    /// Branch name; null when detached.
    pub branch_name: Option<String>,
    /// First line of the HEAD commit subject.
    pub commit_subject: Option<String>,
    /// Uncommitted changes or untracked files; null when unknown / not `ok`.
    pub dirty: Option<bool>,
    /// mtime (ms) of `<worktree>/.git`; null when unreadable.
    pub created_at: Option<i64>,
}

/// Background removal state of one worktree (kept in device Host memory).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "lowercase")]
pub enum ManagedWorktreeRemoval {
    Removing,
    Failed { error: ManagedWorktreeError },
}

impl ManagedWorktreeRemoval {
    pub fn is_removing(&self) -> bool {
        matches!(self, Self::Removing)
    }
}

/// One task row attached to a managed worktree.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ManagedWorktreeInventoryTask {
    pub task_id: String,
    /// Workspace path (project primary directory) of the task.
    pub workspace_path: String,
    pub title: String,
    pub archived: bool,
    pub created_at: i64,
}

/// Project ownership summary on an inventory entry.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ManagedWorktreeProjectRef {
    pub id: String,
    pub name: String,
}

/// One row of the settings Worktrees page.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ManagedWorktreeInventoryEntry {
    pub path: String,
    pub bucket: String,
    pub name: String,
    pub source_root: Option<String>,
    pub state: ManagedWorktreeState,
    pub head: Option<String>,
    pub branch_name: Option<String>,
    pub commit_subject: Option<String>,
    pub dirty: Option<bool>,
    pub created_at: Option<i64>,
    /// The serving Host checks confirmed task IDs before discarding changes.
    pub supports_confirmed_task_removal: bool,
    /// Owning project; null = not associated with any project.
    pub project: Option<ManagedWorktreeProjectRef>,
    /// Occupied by a creation record; no removal button is shown.
    pub creating: bool,
    pub removal: Option<ManagedWorktreeRemoval>,
    /// Tasks using this worktree, ordered by creation time ascending.
    pub tasks: Vec<ManagedWorktreeInventoryTask>,
}

/// Estimated disk usage of one worktree (sum of lstat sizes, symlinks not followed).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ManagedWorktreeUsage {
    pub bytes: u64,
    /// Maximum file mtime (ms); null when there are no files.
    pub last_modified_at: Option<i64>,
}

/// In-progress worktree operation that would be interrupted by quitting / stopping.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ManagedWorktreeActivity {
    pub kind: ManagedWorktreeActivityKind,
    pub path: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ManagedWorktreeActivityKind {
    WorktreeCreating,
    WorktreeRemoving,
}

/// Stable error codes returned in `ManagedWorktreeError.code`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ManagedWorktreeErrorCode {
    GitUnavailable,
    NotRepository,
    InvalidStartRef,
    UnbornHead,
    StartRefMissingSubdir,
    BucketExhausted,
    WorktreeDirty,
    WorktreeInUse,
    NotManaged,
    GitFailed,
    CopyFailed,
    UnsupportedAgent,
    SessionFailed,
    CarryFailed,
    SessionCloseFailed,
    RemoveFailed,
    SourceOffline,
}

impl ManagedWorktreeErrorCode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::GitUnavailable => "git-unavailable",
            Self::NotRepository => "not-repository",
            Self::InvalidStartRef => "invalid-start-ref",
            Self::UnbornHead => "unborn-head",
            Self::StartRefMissingSubdir => "start-ref-missing-subdir",
            Self::BucketExhausted => "bucket-exhausted",
            Self::WorktreeDirty => "worktree-dirty",
            Self::WorktreeInUse => "worktree-in-use",
            Self::NotManaged => "not-managed",
            Self::GitFailed => "git-failed",
            Self::CopyFailed => "copy-failed",
            Self::UnsupportedAgent => "unsupported-agent",
            Self::SessionFailed => "session-failed",
            Self::CarryFailed => "carry-failed",
            Self::SessionCloseFailed => "session-close-failed",
            Self::RemoveFailed => "remove-failed",
            Self::SourceOffline => "source-offline",
        }
    }
}

/// Structured worktree error (`{ code, unbornBranch?, detail? }`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ManagedWorktreeError {
    pub code: ManagedWorktreeErrorCode,
    /// Branch observed when reporting an unborn HEAD.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub unborn_branch: Option<String>,
    /// Diagnostic text (git stderr summary); display only.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
}

impl ManagedWorktreeError {
    pub fn new(code: ManagedWorktreeErrorCode) -> Self {
        Self {
            code,
            unborn_branch: None,
            detail: None,
        }
    }

    pub fn with_detail(mut self, detail: impl Into<String>) -> Self {
        let detail = detail.into();
        if !detail.is_empty() {
            self.detail = Some(detail);
        }
        self
    }

    pub fn with_unborn_branch(mut self, branch: impl Into<String>) -> Self {
        self.unborn_branch = Some(branch.into());
        self
    }
}

/// `errorOf(code, detail?)` helper.
pub fn worktree_error(
    code: ManagedWorktreeErrorCode,
    detail: Option<impl Into<String>>,
) -> ManagedWorktreeError {
    match detail {
        Some(detail) => ManagedWorktreeError::new(code).with_detail(detail),
        None => ManagedWorktreeError::new(code),
    }
}

/// Request to create a managed worktree through the git backend.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CreateManagedWorktreeRequest {
    /// Project primary directory; may be a repository subdirectory (monorepo).
    pub source_path: String,
    /// Start ref; omitted = current HEAD of `source_path`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub start_ref: Option<String>,
    /// Carry uncommitted changes from `source_path` (fork only; mutually exclusive with `start_ref`).
    #[serde(default)]
    pub carry_changes: bool,
    /// Explicitly confirmed initialization of an unborn branch.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub initialize_branch: Option<String>,
}

/// Newly created managed worktree.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CreatedManagedWorktree {
    /// Worktree root directory.
    pub path: String,
    pub bucket: String,
    /// Source repository toplevel.
    pub source_root: String,
    /// Checked-out commit SHA.
    pub head: String,
}

/// Result of creating a managed worktree.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CreateManagedWorktreeResult {
    Ok {
        worktree: CreatedManagedWorktree,
        /// Task cwd = worktree root + `sourcePath` relative to toplevel.
        cwd: String,
    },
    Err {
        error: ManagedWorktreeError,
    },
}

impl CreateManagedWorktreeResult {
    pub fn is_ok(&self) -> bool {
        matches!(self, Self::Ok { .. })
    }

    pub fn failure(code: ManagedWorktreeErrorCode, detail: Option<impl Into<String>>) -> Self {
        Self::Err {
            error: worktree_error(code, detail),
        }
    }
}

impl Serialize for CreateManagedWorktreeResult {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        match self {
            Self::Ok { worktree, cwd } => {
                let mut state = serializer.serialize_struct("CreateManagedWorktreeResult", 3)?;
                state.serialize_field("ok", &true)?;
                state.serialize_field("worktree", worktree)?;
                state.serialize_field("cwd", cwd)?;
                state.end()
            }
            Self::Err { error } => {
                let mut state = serializer.serialize_struct("CreateManagedWorktreeResult", 2)?;
                state.serialize_field("ok", &false)?;
                state.serialize_field("error", error)?;
                state.end()
            }
        }
    }
}

/// Request to remove a managed worktree.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RemoveManagedWorktreeRequest {
    pub path: String,
    /// Whether the settings pre-check expects a directory-only removal.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub expected_source_missing: Option<bool>,
    /// Explicitly discard uncommitted changes (`git worktree remove --force`).
    #[serde(default)]
    pub force: bool,
}

/// Result of removing a managed worktree.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RemoveManagedWorktreeResult {
    Ok,
    Err { error: ManagedWorktreeError },
}

impl RemoveManagedWorktreeResult {
    pub fn failure(code: ManagedWorktreeErrorCode, detail: Option<impl Into<String>>) -> Self {
        Self::Err {
            error: worktree_error(code, detail),
        }
    }

    pub fn error(error: ManagedWorktreeError) -> Self {
        Self::Err { error }
    }
}

impl Serialize for RemoveManagedWorktreeResult {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        match self {
            Self::Ok => {
                let mut state = serializer.serialize_struct("RemoveManagedWorktreeResult", 1)?;
                state.serialize_field("ok", &true)?;
                state.end()
            }
            Self::Err { error } => {
                let mut state = serializer.serialize_struct("RemoveManagedWorktreeResult", 2)?;
                state.serialize_field("ok", &false)?;
                state.serialize_field("error", error)?;
                state.end()
            }
        }
    }
}

/// Request to prune stale worktree registrations of a source repository.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PruneWorktreesRequest {
    pub source_path: String,
}

/// One deletable managed directory without a usable git registration.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ResolvedOrphanWorktree {
    pub worktree_root: String,
    pub state: ManagedWorktreeState,
}

/// A path resolved to a managed linked worktree.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ResolvedManagedWorktree {
    pub worktree_root: String,
    pub source_root: String,
}

/// Kind of a managed worktree creation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ManagedWorktreeCreationKind {
    NewTask,
    Fork,
}

/// Creation phase. Creation records are the single source of truth while creating.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ManagedWorktreeCreationPhase {
    Creating,
    StartingSession,
    Failed,
}

/// One in-progress worktree creation record (Host memory only).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ManagedWorktreeCreation {
    pub id: String,
    pub kind: ManagedWorktreeCreationKind,
    pub project_id: String,
    /// Owning workspace (project primary directory).
    pub workspace_path: String,
    /// Remote workspace stable identity (omitted for local projects).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub workspace_identity: Option<String>,
    pub phase: ManagedWorktreeCreationPhase,
    /// Start ref; null = current HEAD of the source directory.
    #[serde(rename = "ref")]
    pub start_ref: Option<String>,
    /// Worktree root written after the bucket has been allocated.
    pub worktree_path: Option<String>,
    /// Tail of git / copy output, capped at [`MANAGED_WORKTREE_OUTPUT_LIMIT`].
    pub output: String,
    pub error: Option<ManagedWorktreeError>,
    /// First message text of a new task (for the bubble and draft restore); null for fork.
    pub prompt_text: Option<String>,
    /// Parent task of a fork; null for new tasks.
    pub parent_session_id: Option<String>,
    pub created_at: i64,
}

/// Published once when a creation finishes (session started or dismissed).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(
    tag = "outcome",
    rename_all = "kebab-case",
    rename_all_fields = "camelCase"
)]
pub enum ManagedWorktreeCreationSettlement {
    SessionStarted {
        creation_id: String,
        workspace_path: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        workspace_identity: Option<String>,
        session_id: String,
    },
    Dismissed {
        creation_id: String,
        workspace_path: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        workspace_identity: Option<String>,
        prompt_text: Option<String>,
    },
}

/// Result of `startNewTask` / `forkToWorktree`: creation runs in the background
/// when `ok` is true; progress is pushed through `onDidChangeCreations`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StartManagedWorktreeCreationResult {
    Ok { creation_id: String },
    Err { error: ManagedWorktreeError },
}

impl StartManagedWorktreeCreationResult {
    pub fn failure(code: ManagedWorktreeErrorCode) -> Self {
        Self::Err {
            error: ManagedWorktreeError::new(code),
        }
    }
}

impl Serialize for StartManagedWorktreeCreationResult {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        match self {
            Self::Ok { creation_id } => {
                let mut state =
                    serializer.serialize_struct("StartManagedWorktreeCreationResult", 2)?;
                state.serialize_field("ok", &true)?;
                state.serialize_field("creationId", creation_id)?;
                state.end()
            }
            Self::Err { error } => {
                let mut state =
                    serializer.serialize_struct("StartManagedWorktreeCreationResult", 2)?;
                state.serialize_field("ok", &false)?;
                state.serialize_field("error", error)?;
                state.end()
            }
        }
    }
}

/// Start-ref candidates for a new worktree (no fetch is performed).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ManagedWorktreeStartRefs {
    /// Current HEAD; `branchName` is null when detached. Null when the repo has no commits.
    pub head: Option<ManagedWorktreeStartRefHead>,
    pub local_branches: Vec<String>,
    /// e.g. `origin/main`; excludes `<remote>/HEAD` symbolic refs.
    pub remote_branches: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ManagedWorktreeStartRefHead {
    pub sha: String,
    pub branch_name: Option<String>,
}

/// Workspace reference passed to the agent and worktree services.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ManagedWorktreeWorkspace {
    /// Owning workspace (project primary directory).
    pub workspace_path: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workspace_identity: Option<String>,
}

/// Host-trusted V4 session command sent by the managed worktree service.
#[derive(Debug, Clone, PartialEq)]
pub struct ManagedWorktreeCommand {
    pub workspace_path: String,
    pub workspace_identity: Option<String>,
    pub project_id: Option<String>,
    pub envelope: Json,
}

/// Target for `commands/query` lookups.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommandQueryTarget {
    pub workspace_path: String,
    pub workspace_identity: Option<String>,
    pub key: CommandKey,
}

/// Serializes a creation snapshot the same way the wire event expects.
pub fn creation_snapshot_value(creations: &[ManagedWorktreeCreation]) -> Json {
    json!(creations)
}
