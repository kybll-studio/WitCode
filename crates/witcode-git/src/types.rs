//! Wire types for the `git` and `git-checkpoint` ServiceChannels.
//!
//! Every structure mirrors the TypeScript definitions in
//! `packages/shared/src/git.ts` (WitCode v4.2.0). JSON field names are
//! camelCase and enum values use the exact upstream string literals.

use serde::ser::SerializeMap;
use serde::{Deserialize, Serialize, Serializer};

// ── Enums ────────────────────────────────────────────────────────────────────

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum GitHeadRefType {
    #[default]
    Branch,
    Detached,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum GitChangeKind {
    Modified,
    Added,
    Deleted,
    Renamed,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum GitChangeSectionId {
    #[serde(rename = "staged")]
    Staged,
    #[serde(rename = "unstaged")]
    Unstaged,
    #[serde(rename = "untracked")]
    Untracked,
    #[serde(rename = "conflicted")]
    Conflicted,
    #[serde(rename = "branch")]
    Branch,
    #[serde(rename = "last-turn")]
    LastTurn,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum GitDiffAvailability {
    Patch,
    Binary,
    Truncated,
    Unavailable,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum GitBranchMutationAction {
    Switch,
    CreateAndSwitch,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum GitBranchMutationIssueCode {
    InvalidBranchName,
    BranchAlreadyExists,
    TargetBranchNotFound,
    TrackedChangesWouldBeOverwritten,
    UntrackedChangesWouldBeOverwritten,
    ConflictsPresent,
    OperationInProgress,
    BranchInOtherWorktree,
    Unknown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum GitWorkspaceRepositoryKind {
    NotRepository,
    MainTree,
    LinkedWorktree,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum GitCommitGraphRefKind {
    Branch,
    Remote,
    Tag,
    Head,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum GitCheckpointScope {
    Workspace,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum GitCheckpointConflictReason {
    ContentMismatch,
    MissingInWorktree,
    UnexpectedFileInWorktree,
    TypeMismatch,
}

// ── git channel types ────────────────────────────────────────────────────────

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GitRepositoryAutoRefreshWatchPath {
    pub path: String,
    pub recursive: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GitRepositorySummary {
    pub workspace_path: String,
    pub repo_root: String,
    pub workspace_in_repo_path: String,
    pub auto_refresh_watch_paths: Vec<GitRepositoryAutoRefreshWatchPath>,
    pub branch_name: Option<String>,
    pub tracking_branch_name: Option<String>,
    pub head_ref_type: GitHeadRefType,
    pub ahead: i64,
    pub behind: i64,
    pub is_dirty: bool,
    pub is_git_available: bool,
    pub is_repository: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GitFileChange {
    pub path: String,
    pub repo_relative_path: String,
    pub workspace_relative_path: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub x: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub y: Option<String>,
    pub kind: GitChangeKind,
    pub section: GitChangeSectionId,
    pub added: i64,
    pub removed: i64,
    pub is_staged: bool,
    pub is_untracked: bool,
    pub is_conflicted: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GitDiffResult {
    pub path: String,
    pub availability: GitDiffAvailability,
    pub patch: Option<String>,
    pub before_content: Option<String>,
    pub after_content: Option<String>,
    pub summary: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GitIdentity {
    pub user_name: Option<String>,
    pub user_email: Option<String>,
    pub name_source: Option<String>,
    pub email_source: Option<String>,
    pub scope_label: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GitRepositoryRequest {
    pub workspace_path: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GitCommitGraphRef {
    pub name: String,
    pub kind: GitCommitGraphRefKind,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GitCommitGraphCommit {
    pub hash: String,
    pub parents: Vec<String>,
    pub refs: Vec<GitCommitGraphRef>,
    pub subject: String,
    pub author_name: Option<String>,
    pub authored_at_ms: Option<i64>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GitCommitGraphRequest {
    pub workspace_path: String,
    #[serde(default)]
    pub max_count: Option<f64>,
    #[serde(default)]
    pub skip: Option<f64>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GitCommitGraphResult {
    pub commits: Vec<GitCommitGraphCommit>,
    pub has_more: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GitRefreshRequest {
    pub workspace_path: String,
    #[serde(default)]
    pub include_identity: Option<bool>,
    #[serde(default)]
    pub include_branch_comparison: Option<bool>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GitWorkspaceRepositoryInfo {
    pub workspace_path: String,
    pub kind: GitWorkspaceRepositoryKind,
    pub is_git_available: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GitSwitchBranchRequest {
    pub workspace_path: String,
    pub target_branch_name: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GitCreateBranchRequest {
    pub workspace_path: String,
    pub branch_name: String,
    #[serde(default)]
    pub start_point: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GitChangesRequest {
    pub workspace_path: String,
    pub source_id: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GitIgnoredPathsRequest {
    pub workspace_path: String,
    pub paths: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GitDiffQuery {
    pub workspace_path: String,
    pub path: String,
    #[serde(default)]
    pub staged: Option<bool>,
    #[serde(default)]
    pub source_id: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GitBranchComparisonTotal {
    pub files: i64,
    pub added: i64,
    pub removed: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GitBranchComparisonTruncation {
    pub limit_bytes: i64,
    pub total: Option<GitBranchComparisonTotal>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GitBranchComparison {
    pub base_ref: Option<String>,
    pub head_ref: Option<String>,
    pub comparison_label: Option<String>,
    pub changes: Vec<GitFileChange>,
    pub truncation: Option<GitBranchComparisonTruncation>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GitBranchComparisonFailure {
    NoCommonHistory {
        branch_name: Option<String>,
        tracking_branch_name: String,
    },
    Failed {
        message: String,
    },
}

impl Serialize for GitBranchComparisonFailure {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        match self {
            Self::NoCommonHistory {
                branch_name,
                tracking_branch_name,
            } => {
                let mut map = serializer.serialize_map(Some(3))?;
                map.serialize_entry("code", "no-common-history")?;
                map.serialize_entry("branchName", branch_name)?;
                map.serialize_entry("trackingBranchName", tracking_branch_name)?;
                map.end()
            }
            Self::Failed { message } => {
                let mut map = serializer.serialize_map(Some(2))?;
                map.serialize_entry("code", "failed")?;
                map.serialize_entry("message", message)?;
                map.end()
            }
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GitLocalBranch {
    pub name: String,
    pub is_current: bool,
    pub upstream_name: Option<String>,
    pub commit_hash: Option<String>,
    pub commit_timestamp_ms: Option<i64>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GitLocalBranchListResult {
    pub head_ref_type: GitHeadRefType,
    pub current_branch_name: Option<String>,
    pub branches: Vec<GitLocalBranch>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GitBranchMutationIssue {
    pub code: GitBranchMutationIssueCode,
    pub message: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub paths: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GitBranchMutationResult {
    pub ok: bool,
    pub action: GitBranchMutationAction,
    pub branch_name: Option<String>,
    pub did_change: bool,
    pub created: bool,
    pub summary: GitRepositorySummary,
    pub issues: Vec<GitBranchMutationIssue>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GitPathMutationRequest {
    pub workspace_path: String,
    pub paths: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GitDiscardPathsRequest {
    pub workspace_path: String,
    pub paths: Vec<String>,
    #[serde(default)]
    pub staged: Option<bool>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GitCommitRequest {
    pub workspace_path: String,
    pub message: String,
    #[serde(default)]
    pub paths: Option<Vec<String>>,
    #[serde(default)]
    pub staged_only: Option<bool>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GitCommitResult {
    pub commit_hash: String,
    pub summary: GitRepositorySummary,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GitCommitMessageConversationMessage {
    pub role: String,
    pub content: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct GitCommitMessageConversationContext {
    #[serde(default)]
    pub session_id: Option<String>,
    #[serde(default)]
    pub omitted_message_count: Option<i64>,
    #[serde(default)]
    pub messages: Vec<GitCommitMessageConversationMessage>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GitGenerateCommitMessageRequest {
    pub workspace_path: String,
    #[serde(default)]
    pub workspace_identity: Option<String>,
    #[serde(default)]
    pub locale: Option<String>,
    #[serde(default)]
    pub include_unstaged: Option<bool>,
    #[serde(default)]
    pub current_session_file_paths: Option<Vec<String>>,
    #[serde(default)]
    pub conversation_context: Option<GitCommitMessageConversationContext>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GitGenerateCommitMessageResult {
    pub message: String,
    pub provider_id: String,
    pub model: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GitPushRequest {
    pub workspace_path: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GitPushResult {
    pub branch_name: Option<String>,
    pub tracking_branch_name: Option<String>,
    pub remote_name: Option<String>,
    pub set_upstream: bool,
    pub summary: GitRepositorySummary,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct GitRefreshResult {
    pub summary: GitRepositorySummary,
    pub identity: Option<GitIdentity>,
    pub unstaged_changes: Vec<GitFileChange>,
    pub staged_changes: Vec<GitFileChange>,
    pub branch_comparison: Option<GitBranchComparison>,
    pub branch_comparison_error: Option<GitBranchComparisonFailure>,
}

// ── git-checkpoint channel types ─────────────────────────────────────────────

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GitCheckpointMeta {
    pub checkpoint_id: String,
    pub workspace_path: String,
    pub repo_root: String,
    pub workspace_in_repo_path: String,
    pub created_at: i64,
    pub ref_name: String,
    pub commit_oid: String,
    pub scope: GitCheckpointScope,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GitCheckpointRequest {
    pub workspace_path: String,
    pub checkpoint_id: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GitCheckpointDiffQuery {
    pub workspace_path: String,
    pub from_checkpoint_id: String,
    pub to_checkpoint_id: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GitCheckpointFileDiff {
    pub path: String,
    pub repo_relative_path: String,
    pub workspace_relative_path: String,
    pub original_path: Option<String>,
    pub kind: GitChangeKind,
    pub added: i64,
    pub removed: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GitCheckpointDiff {
    pub from_checkpoint_id: String,
    pub to_checkpoint_id: String,
    pub files: Vec<GitCheckpointFileDiff>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GitCheckpointRestoreQuery {
    pub workspace_path: String,
    pub from_checkpoint_id: String,
    pub to_checkpoint_id: String,
    #[serde(default)]
    pub force: Option<bool>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GitCheckpointConflict {
    pub path: String,
    pub repo_relative_path: String,
    pub workspace_relative_path: String,
    pub reason: GitCheckpointConflictReason,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GitCheckpointRestoreResult {
    pub success: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub conflicts: Option<Vec<GitCheckpointConflict>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub restored_paths: Option<Vec<String>>,
}
