//! Removal pre-checks (docs/git/worktree.md §8.3 steps 3–7), mirroring
//! `packages/services/src/managed-worktree-tasks/removal.ts`.
//!
//! The inventory service calls [`check_worktree_removal`] while holding the
//! removal lease; only when every check passes does it relax the lease and
//! enqueue the background `git worktree remove`.

use std::collections::HashSet;

use witcode_rpc::Error;

use crate::git_backend::WorktreeGitBackend;
use crate::ports::WorktreeRuntimePort;
use crate::project_repo::WorktreeProjectRepository;
use crate::removal_gate::WorktreeRemovalGate;
use crate::types::{worktree_error, ManagedWorktreeError, ManagedWorktreeErrorCode};

/// Removal target resolved from a candidate path.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorktreeRemovalTarget {
    pub worktree_root: String,
    /// Careful removals of the same source repository run in order; directory-only
    /// removals are queued by the worktree root itself.
    pub queue_key: String,
    /// Directory-only removal: the source repository is gone (or the git backend
    /// is unusable), so no git facts can be checked.
    pub source_missing: bool,
    /// Interrupted removal: git already deleted the content and registration and
    /// only the directory is left, so there are no changes to lose.
    pub leftover: bool,
}

/// Outcome of the pre-removal checks.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WorktreeRemovalCheck {
    Ok { released_session_ids: Vec<String> },
    Err { error: ManagedWorktreeError },
}

fn reject(code: ManagedWorktreeErrorCode, detail: Option<&str>) -> WorktreeRemovalCheck {
    let error = match detail {
        Some(detail) if !detail.is_empty() => worktree_error(code, Some(detail.to_owned())),
        _ => ManagedWorktreeError::new(code),
    };
    WorktreeRemovalCheck::Err { error }
}

/// Checks run after the removal lease has been acquired (`checking` = true).
///
/// `Err` represents an unexpected thrown failure (for example the task query
/// failing); the inventory service turns that into `git-failed` with the error
/// string as detail. Expected rejections are returned as
/// [`WorktreeRemovalCheck::Err`].
pub async fn check_worktree_removal(
    git: &dyn WorktreeGitBackend,
    repository: &dyn WorktreeProjectRepository,
    runtime: &dyn WorktreeRuntimePort,
    removal_gate: &WorktreeRemovalGate,
    target: &WorktreeRemovalTarget,
    force: bool,
    confirmed_task_ids: &[String],
) -> Result<WorktreeRemovalCheck, Error> {
    let discards_changes = force || target.source_missing;
    let confirmed: HashSet<&str> = if target.source_missing {
        HashSet::new()
    } else {
        confirmed_task_ids.iter().map(String::as_str).collect()
    };
    let guards_tasks = discards_changes && !target.leftover;

    // Let every session operation that passed the gate before the lease finish so
    // the busy/task checks below observe it; read the task list afterwards.
    removal_gate.settle().await;
    let tasks = repository.list_tasks_by_worktree(&target.worktree_root)?;
    if guards_tasks
        && tasks
            .iter()
            .any(|task| !confirmed.contains(task.task_id.as_str()))
    {
        return Ok(reject(
            ManagedWorktreeErrorCode::WorktreeInUse,
            Some("tasks"),
        ));
    }
    if runtime.has_terminals_under(&target.worktree_root).await? {
        return Ok(reject(
            ManagedWorktreeErrorCode::WorktreeInUse,
            Some("terminal"),
        ));
    }
    // The dirty check precedes unloading sessions: a rejected removal must not
    // leave "sessions unloaded" side effects behind.
    if !target.source_missing {
        let dirty = git
            .is_dirty(&target.worktree_root)
            .await
            .map_err(|error| Error::new(error.message()))?;
        let Some(dirty) = dirty else {
            return Ok(reject(ManagedWorktreeErrorCode::GitFailed, None));
        };
        if dirty && !force {
            return Ok(reject(ManagedWorktreeErrorCode::WorktreeDirty, None));
        }
    }
    let release = match runtime.release_sessions_under(&target.worktree_root).await {
        Ok(release) => release,
        Err(error) => {
            tracing::warn!(
                worktree_root = %target.worktree_root,
                error = %error,
                "failed to unload sessions before worktree removal; keeping worktree"
            );
            return Ok(reject(
                ManagedWorktreeErrorCode::SessionCloseFailed,
                Some(error.message().as_str()),
            ));
        }
    };
    if !release.busy.is_empty() {
        return Ok(reject(
            ManagedWorktreeErrorCode::WorktreeInUse,
            Some("running"),
        ));
    }
    if guards_tasks
        && release
            .released
            .iter()
            .any(|session_id| !confirmed.contains(session_id.as_str()))
    {
        return Ok(reject(
            ManagedWorktreeErrorCode::WorktreeInUse,
            Some("tasks"),
        ));
    }
    Ok(WorktreeRemovalCheck::Ok {
        released_session_ids: release.released,
    })
}
