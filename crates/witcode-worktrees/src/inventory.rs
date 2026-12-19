//! Device-level managed worktree management (`managed-worktree-inventory`).
//!
//! Mirrors `packages/services/src/managed-worktree-tasks/inventory.ts`: reads
//! the device scan + task rows without caching, measures one worktree, runs the
//! guarded asynchronous removal and prunes stale registrations.

use std::path::Path;
use std::sync::Arc;

use serde::Deserialize;
use witcode_rpc::{Error, EventListener, Subscription};

use crate::layout::{is_path_inside, is_same_path, real_path_or};
use crate::project_repo::WorktreeProject;
use crate::removal::{check_worktree_removal, WorktreeRemovalCheck, WorktreeRemovalTarget};
use crate::removal_gate::WorktreeRemovalGate;
use crate::service::WorktreeCore;
use crate::types::{
    worktree_error, ManagedWorktreeErrorCode, ManagedWorktreeInventoryEntry,
    ManagedWorktreeInventoryTask, ManagedWorktreeProjectRef, ManagedWorktreeRemoval,
    ManagedWorktreeUsage, PruneWorktreesRequest, RemoveManagedWorktreeResult,
};

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MeasureWorktreeParams {
    pub path: String,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RemoveWorktreeParams {
    pub path: String,
    #[serde(default)]
    pub force: bool,
    #[serde(default)]
    pub confirmed_task_ids: Vec<String>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PruneWorktreesParams {
    pub source_root: String,
}

struct ProjectWithRealRoots {
    project: WorktreeProject,
    real_roots: Vec<String>,
}

/// `managed-worktree-inventory` service: device-level list, measure, remove, prune.
pub struct ManagedWorktreeInventoryService {
    pub(crate) core: Arc<WorktreeCore>,
}

impl ManagedWorktreeInventoryService {
    pub fn new(paths: witcode_storage::paths::WitcodePaths) -> Self {
        Self::with_options(crate::service::ManagedWorktreeOptions::new(paths))
    }

    pub fn with_options(options: crate::service::ManagedWorktreeOptions) -> Self {
        Self {
            core: Arc::new(WorktreeCore::new(options)),
        }
    }

    /// Returns the worktree creation service sharing this service's core state.
    pub fn worktrees(&self) -> crate::service::ManagedWorktreesService {
        crate::service::ManagedWorktreesService {
            core: Arc::clone(&self.core),
        }
    }

    pub fn removal_gate(&self) -> Arc<WorktreeRemovalGate> {
        Arc::clone(&self.core.options.removal_gate)
    }

    pub fn subscribe_changes(&self, listener: EventListener) -> Subscription {
        self.core.subscribe_inventory_changes(listener)
    }

    pub async fn list_worktrees(&self) -> Result<Vec<ManagedWorktreeInventoryEntry>, Error> {
        let repository = self.core.options.repository.as_ref();
        let projects: Vec<ProjectWithRealRoots> = repository
            .read_projects()?
            .into_iter()
            .map(|project| {
                // git reports source roots as real paths; canonicalize roots first so
                // symlinks and case differences do not affect ownership.
                let real_roots = project
                    .roots
                    .iter()
                    .map(|root| {
                        real_path_or(Path::new(&root.root_path))
                            .to_string_lossy()
                            .into_owned()
                    })
                    .collect();
                ProjectWithRealRoots {
                    project,
                    real_roots,
                }
            })
            .collect();
        let source_paths: Vec<String> = projects
            .iter()
            .flat_map(|entry| {
                entry
                    .project
                    .roots
                    .iter()
                    .map(|root| root.root_path.clone())
            })
            .collect();
        let infos = self
            .core
            .options
            .git
            .scan(&source_paths)
            .await
            .map_err(|error| Error::new(error.message()))?;
        let creating = self.core.creating_paths();
        let mut entries = Vec::with_capacity(infos.len());
        for info in infos {
            let tasks = repository.list_tasks_by_worktree(&info.path)?;
            let project = project_of(&info, &tasks, &projects);
            let entry_creating = creating
                .iter()
                .any(|path| is_same_path(Path::new(path), Path::new(&info.path)));
            let removal = self.core.removal_of(&info.path);
            entries.push(ManagedWorktreeInventoryEntry {
                path: info.path,
                bucket: info.bucket,
                name: info.name,
                source_root: info.source_root,
                state: info.state,
                head: info.head,
                branch_name: info.branch_name,
                commit_subject: info.commit_subject,
                dirty: info.dirty,
                created_at: info.created_at,
                supports_confirmed_task_removal: true,
                project,
                creating: entry_creating,
                removal,
                tasks: tasks
                    .into_iter()
                    .map(|task| ManagedWorktreeInventoryTask {
                        task_id: task.task_id,
                        workspace_path: task.workspace_path,
                        title: task.title,
                        archived: task.archived,
                        created_at: task.created_at,
                    })
                    .collect(),
            });
        }
        Ok(entries)
    }

    pub async fn measure_worktree(
        &self,
        params: MeasureWorktreeParams,
    ) -> Result<Option<ManagedWorktreeUsage>, Error> {
        // Only directories inside the managed layout are measured; never arbitrary paths.
        let Some(target) = self.core.resolve_target(&params.path).await? else {
            return Ok(None);
        };
        self.core
            .options
            .runtime
            .measure_directory(&target.worktree_root)
            .await
            .map(Some)
    }

    pub async fn remove_worktree(
        &self,
        params: RemoveWorktreeParams,
    ) -> Result<RemoveManagedWorktreeResult, Error> {
        let force = params.force;
        let Some(target) = self.core.resolve_target(&params.path).await? else {
            return Ok(RemoveManagedWorktreeResult::failure(
                ManagedWorktreeErrorCode::NotManaged,
                None::<String>,
            ));
        };
        // Worktrees being created are handled through the creation record's "dismiss".
        if self
            .core
            .creating_paths()
            .iter()
            .any(|path| is_same_path(Path::new(path), Path::new(&target.worktree_root)))
        {
            return Ok(RemoveManagedWorktreeResult::failure(
                ManagedWorktreeErrorCode::WorktreeInUse,
                Some("creating".to_owned()),
            ));
        }
        // Acquire the lease synchronously (no await between the creating check and
        // this call), then run all checks while holding it.
        if !self
            .core
            .options
            .removal_gate
            .acquire(&target.worktree_root)
        {
            return Ok(RemoveManagedWorktreeResult::failure(
                ManagedWorktreeErrorCode::WorktreeInUse,
                Some("removing".to_owned()),
            ));
        }
        // A new removal supersedes the previous failure record.
        if self.core.remove_removal_record(&target.worktree_root) {
            self.core.notify_inventory_changed();
        }
        let check = match check_worktree_removal(
            self.core.options.git.as_ref(),
            self.core.options.repository.as_ref(),
            self.core.options.runtime.as_ref(),
            self.core.options.removal_gate.as_ref(),
            &target,
            force,
            &params.confirmed_task_ids,
        )
        .await
        {
            Ok(check) => check,
            Err(error) => WorktreeRemovalCheck::Err {
                error: worktree_error(ManagedWorktreeErrorCode::GitFailed, Some(error.message())),
            },
        };
        match check {
            WorktreeRemovalCheck::Err { error } => {
                self.core
                    .options
                    .removal_gate
                    .release(&target.worktree_root);
                tracing::info!(
                    worktree_root = %target.worktree_root,
                    code = error.code.as_str(),
                    detail = error.detail.as_deref().unwrap_or(""),
                    "managed worktree removal rejected"
                );
                Ok(RemoveManagedWorktreeResult::error(error))
            }
            WorktreeRemovalCheck::Ok {
                released_session_ids,
            } => {
                // Step 7 confirmed no resident sessions remain in the worktree; while
                // removing in the background only reject cwd-inside operations and the
                // sessions the CLI just unloaded.
                self.core
                    .options
                    .removal_gate
                    .relax(&target.worktree_root, &released_session_ids);
                tracing::info!(
                    worktree_root = %target.worktree_root,
                    force = force,
                    source_missing = target.source_missing,
                    leftover = target.leftover,
                    "scheduled background managed worktree removal"
                );
                self.core.set_removal(
                    &target.worktree_root,
                    Some(ManagedWorktreeRemoval::Removing),
                );
                WorktreeCore::enqueue_removal(&self.core, target, force);
                Ok(RemoveManagedWorktreeResult::Ok)
            }
        }
    }

    pub async fn prune_worktrees(&self, params: PruneWorktreesParams) -> Result<(), Error> {
        self.core
            .options
            .git
            .prune(&PruneWorktreesRequest {
                source_path: params.source_root,
            })
            .await
            .map_err(|error| Error::new(error.message()))?;
        self.core.notify_inventory_changed();
        Ok(())
    }
}

/// Owning project: the project of a task using the worktree; otherwise the
/// project whose root lies inside the worktree's source repository.
fn project_of(
    info: &crate::types::ManagedWorktreeInfo,
    tasks: &[crate::project_repo::WorktreeTaskRow],
    projects: &[ProjectWithRealRoots],
) -> Option<ManagedWorktreeProjectRef> {
    let by_task = tasks
        .iter()
        .filter_map(|task| task.project_id.as_deref())
        .find_map(|project_id| projects.iter().find(|entry| entry.project.id == project_id));
    let project = by_task.or_else(|| {
        info.source_root.as_deref().and_then(|source_root| {
            let source_root = Path::new(source_root);
            projects.iter().find(|entry| {
                entry
                    .real_roots
                    .iter()
                    .any(|root| is_path_inside(source_root, Path::new(root)))
            })
        })
    })?;
    Some(ManagedWorktreeProjectRef {
        id: project.project.id.clone(),
        name: project.project.name.clone(),
    })
}

/// Helper kept for callers that need the target type.
pub fn removal_target_matches(target: &WorktreeRemovalTarget, path: &str) -> bool {
    is_same_path(Path::new(&target.worktree_root), Path::new(path))
}
