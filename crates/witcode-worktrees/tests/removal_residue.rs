//! Regression tests for removal residue: on Windows `git worktree remove` can
//! report success while the worktree directory is left behind (a transient
//! handle blocks its deletion). An empty residue is classified as
//! `removal-leftover` by every scan, so the inventory would never converge;
//! a non-empty residue must surface as a failed removal, never as success.

mod common;

use std::path::Path;
use std::sync::Arc;

use common::*;
use witcode_rpc::BoxFuture;
use witcode_worktrees::{
    is_same_path, CreateManagedWorktreeRequest, CreateManagedWorktreeResult, GitBackendError,
    GitCreateOptions, ManagedWorktreeErrorCode, ManagedWorktreeInfo, ManagedWorktreeOptions,
    ManagedWorktreeRemoval, ManagedWorktreeServices, ManagedWorktreeStartRefs,
    ManagedWorktreeState, NativeGitWorktreeBackend, PruneWorktreesRequest,
    RemoveManagedWorktreeRequest, RemoveManagedWorktreeResult, RemoveWorktreeParams,
    ResolvedManagedWorktree, ResolvedOrphanWorktree, ScriptedWorktreeAgentPort, StartNewTaskParams,
    WorktreeGitBackend,
};

const RESIDUE_FILE: &str = "witcode-residue.txt";

#[derive(Clone, Copy)]
enum Residue {
    EmptyDirectory,
    NonEmptyDirectory,
}

/// Wraps the native git backend and reintroduces the residue observed on
/// Windows: the git registration is gone, the backend reports success, but the
/// worktree directory (empty or with leftover files) exists again.
struct ResidueGitBackend {
    inner: NativeGitWorktreeBackend,
    residue: Residue,
}

impl ResidueGitBackend {
    fn new(paths: &witcode_storage::paths::WitcodePaths, residue: Residue) -> Self {
        Self {
            inner: NativeGitWorktreeBackend::from_paths(paths),
            residue,
        }
    }
}

fn residue_error(action: &str, path: &Path, error: std::io::Error) -> GitBackendError {
    GitBackendError::Message(format!(
        "failed to {action} removal residue at {}: {error}",
        path.display()
    ))
}

impl WorktreeGitBackend for ResidueGitBackend {
    fn scan<'a>(
        &'a self,
        source_paths: &'a [String],
    ) -> BoxFuture<'a, Result<Vec<ManagedWorktreeInfo>, GitBackendError>> {
        self.inner.scan(source_paths)
    }

    fn create<'a>(
        &'a self,
        request: &'a CreateManagedWorktreeRequest,
        options: &'a GitCreateOptions,
    ) -> BoxFuture<'a, Result<CreateManagedWorktreeResult, GitBackendError>> {
        self.inner.create(request, options)
    }

    fn remove<'a>(
        &'a self,
        request: &'a RemoveManagedWorktreeRequest,
    ) -> BoxFuture<'a, Result<RemoveManagedWorktreeResult, GitBackendError>> {
        Box::pin(async move {
            let result = self.inner.remove(request).await?;
            if matches!(result, RemoveManagedWorktreeResult::Ok) {
                let root = Path::new(&request.path);
                std::fs::create_dir_all(root)
                    .map_err(|error| residue_error("recreate", root, error))?;
                if matches!(self.residue, Residue::NonEmptyDirectory) {
                    std::fs::write(root.join(RESIDUE_FILE), "residue\n")
                        .map_err(|error| residue_error("write", root, error))?;
                }
            }
            Ok(result)
        })
    }

    fn prune<'a>(
        &'a self,
        request: &'a PruneWorktreesRequest,
    ) -> BoxFuture<'a, Result<(), GitBackendError>> {
        self.inner.prune(request)
    }

    fn list_start_refs<'a>(
        &'a self,
        source_path: &'a str,
    ) -> BoxFuture<'a, Result<Option<ManagedWorktreeStartRefs>, GitBackendError>> {
        self.inner.list_start_refs(source_path)
    }

    fn is_dirty<'a>(
        &'a self,
        worktree_root: &'a str,
    ) -> BoxFuture<'a, Result<Option<bool>, GitBackendError>> {
        self.inner.is_dirty(worktree_root)
    }

    fn resolve_managed_worktree<'a>(
        &'a self,
        path: &'a str,
    ) -> BoxFuture<'a, Result<Option<ResolvedManagedWorktree>, GitBackendError>> {
        self.inner.resolve_managed_worktree(path)
    }

    fn resolve_orphan_worktree<'a>(
        &'a self,
        path: &'a str,
    ) -> BoxFuture<'a, Result<Option<ResolvedOrphanWorktree>, GitBackendError>> {
        self.inner.resolve_orphan_worktree(path)
    }
}

async fn start_worktree(
    services: &ManagedWorktreeServices,
    agent: &ScriptedWorktreeAgentPort,
    settle_log: &EventLog,
    repo_str: &str,
    project_id: &str,
    command_id: &str,
) -> String {
    let started = services
        .worktrees
        .start_new_task(StartNewTaskParams {
            workspace_path: repo_str.to_owned(),
            workspace_identity: None,
            start_ref: None,
            project_id: project_id.to_owned(),
            envelope: envelope_new_task(command_id, "prompt"),
        })
        .await
        .unwrap();
    let creation_id = match started {
        witcode_worktrees::StartManagedWorktreeCreationResult::Ok { creation_id } => creation_id,
        other => panic!("expected ok start result, got {other:?}"),
    };
    let settlement = wait_for_settlement(settle_log).await;
    assert_eq!(settlement["outcome"], "session-started");
    assert_eq!(settlement["creationId"], creation_id);
    let worktree_path = agent.sent_commands()[0].envelope["payload"]["worktreeCreation"]["path"]
        .as_str()
        .expect("worktree path recorded on the agent command")
        .to_owned();
    assert!(Path::new(&worktree_path).exists());
    worktree_path
}

async fn environment(
    residue: Residue,
    prefix: &str,
) -> (
    TempDir,
    Arc<ScriptedWorktreeAgentPort>,
    ManagedWorktreeServices,
    String,
    String,
) {
    let temp = TempDir::new(prefix);
    let paths = data_paths(temp.path());
    let repo = temp.path().join("repo");
    init_repo(&repo);
    let repo_str = path_string(&repo);
    let project_id = create_project(&paths, &[&repo], "Repo");

    let agent = Arc::new(ScriptedWorktreeAgentPort::supported());
    let services = ManagedWorktreeServices::with_options(
        ManagedWorktreeOptions::new(paths.clone())
            .with_git(Arc::new(ResidueGitBackend::new(&paths, residue)))
            .with_agent(agent.clone()),
    );
    (temp, agent, services, repo_str, project_id)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn removal_cleans_empty_residue_left_by_git() {
    let (temp, agent, services, repo_str, project_id) =
        environment(Residue::EmptyDirectory, "residue-empty").await;
    let settle_log = EventLog::new();
    let _settle_sub = services
        .worktrees
        .subscribe_settlement(settle_log.listener());
    let worktree_path = start_worktree(
        &services,
        agent.as_ref(),
        &settle_log,
        &repo_str,
        &project_id,
        "cmd-residue-empty",
    )
    .await;

    let removed = services
        .inventory
        .remove_worktree(RemoveWorktreeParams {
            path: worktree_path.clone(),
            force: false,
            confirmed_task_ids: Vec::new(),
        })
        .await
        .unwrap();
    assert!(matches!(removed, RemoveManagedWorktreeResult::Ok));

    wait_for_true(10_000, || async {
        services
            .inventory
            .list_worktrees()
            .await
            .unwrap()
            .iter()
            .all(|entry| !is_same_path(Path::new(&entry.path), Path::new(&worktree_path)))
    })
    .await;
    assert!(
        !Path::new(&worktree_path).exists(),
        "empty residue must be cleaned so the inventory converges"
    );
    drop(temp);
}

/// Windows: after `git worktree remove` deletes the content, the final `rmdir`
/// fails with `Permission denied` while a directory handle without DELETE
/// sharing is open. This test holds such a handle until the directory is
/// empty, then releases it while the cleanup backoff is still running. The
/// removal must converge instead of leaving an empty (unlistable-to-empty)
/// removal-leftover directory behind.
#[cfg(windows)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn git_permission_denied_on_rmdir_converges_after_handle_release() {
    use std::fs::OpenOptions;
    use std::os::windows::fs::OpenOptionsExt;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::time::{Duration, Instant};

    const FILE_SHARE_READ: u32 = 0x0000_0001;
    const FILE_SHARE_WRITE: u32 = 0x0000_0002;
    const FILE_FLAG_BACKUP_SEMANTICS: u32 = 0x0200_0000;

    fn directory_is_empty(path: &Path) -> bool {
        std::fs::read_dir(path)
            .map(|mut entries| entries.next().is_none())
            .unwrap_or(false)
    }

    let temp = TempDir::new("residue-git-locked");
    let paths = data_paths(temp.path());
    let repo = temp.path().join("repo");
    init_repo(&repo);
    let repo_str = path_string(&repo);
    let project_id = create_project(&paths, &[&repo], "Repo");

    let agent = Arc::new(ScriptedWorktreeAgentPort::supported());
    let settle_log = EventLog::new();
    let services = ManagedWorktreeServices::with_options(
        ManagedWorktreeOptions::new(paths.clone()).with_agent(agent.clone()),
    );
    let _settle_sub = services
        .worktrees
        .subscribe_settlement(settle_log.listener());
    let worktree_path = start_worktree(
        &services,
        agent.as_ref(),
        &settle_log,
        &repo_str,
        &project_id,
        "cmd-residue-locked",
    )
    .await;

    // Deny DELETE sharing on the directory: git deletes the content but its
    // final rmdir fails with a permission error.
    let handle = OpenOptions::new()
        .read(true)
        .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS)
        .open(&worktree_path)
        .expect("open worktree directory handle");
    let released = Arc::new(AtomicBool::new(false));
    let release_flag = Arc::clone(&released);
    let releaser_path = worktree_path.clone();
    let releaser = std::thread::spawn(move || {
        // Keep the handle while git deletes the content and attempts rmdir.
        let deadline = Instant::now() + Duration::from_secs(10);
        while !directory_is_empty(Path::new(&releaser_path)) && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(5));
        }
        // Release inside the cleanup retry window (5 x 100ms).
        std::thread::sleep(Duration::from_millis(200));
        drop(handle);
        release_flag.store(true, Ordering::SeqCst);
    });

    let removed = services
        .inventory
        .remove_worktree(RemoveWorktreeParams {
            path: worktree_path.clone(),
            force: false,
            confirmed_task_ids: Vec::new(),
        })
        .await
        .unwrap();
    assert!(matches!(removed, RemoveManagedWorktreeResult::Ok));

    wait_for_true(15_000, || async {
        services
            .inventory
            .list_worktrees()
            .await
            .unwrap()
            .iter()
            .all(|entry| !is_same_path(Path::new(&entry.path), Path::new(&worktree_path)))
    })
    .await;
    assert!(
        !Path::new(&worktree_path).exists(),
        "locked empty residue must be cleaned once the handle is released"
    );
    releaser.join().unwrap();
    assert!(released.load(Ordering::SeqCst));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn non_empty_residue_is_reported_as_failed_not_success() {
    let (temp, agent, services, repo_str, project_id) =
        environment(Residue::NonEmptyDirectory, "residue-non-empty").await;
    let settle_log = EventLog::new();
    let _settle_sub = services
        .worktrees
        .subscribe_settlement(settle_log.listener());
    let worktree_path = start_worktree(
        &services,
        agent.as_ref(),
        &settle_log,
        &repo_str,
        &project_id,
        "cmd-residue-non-empty",
    )
    .await;

    let removed = services
        .inventory
        .remove_worktree(RemoveWorktreeParams {
            path: worktree_path.clone(),
            force: false,
            confirmed_task_ids: Vec::new(),
        })
        .await
        .unwrap();
    assert!(matches!(removed, RemoveManagedWorktreeResult::Ok));

    wait_for_true(10_000, || async {
        services
            .inventory
            .list_worktrees()
            .await
            .unwrap()
            .iter()
            .any(|entry| {
                is_same_path(Path::new(&entry.path), Path::new(&worktree_path))
                    && matches!(entry.removal, Some(ManagedWorktreeRemoval::Failed { .. }))
            })
    })
    .await;

    let entries = services.inventory.list_worktrees().await.unwrap();
    let entry = entries
        .iter()
        .find(|entry| is_same_path(Path::new(&entry.path), Path::new(&worktree_path)))
        .expect("residue entry listed");
    assert_eq!(entry.state, ManagedWorktreeState::RemovalLeftover);
    match entry.removal.as_ref().expect("removal record") {
        ManagedWorktreeRemoval::Failed { error } => {
            assert_eq!(error.code, ManagedWorktreeErrorCode::RemoveFailed);
            assert!(
                error
                    .detail
                    .as_deref()
                    .is_some_and(|detail| detail.contains("still contains files")),
                "unexpected detail: {:?}",
                error.detail
            );
        }
        other => panic!("expected failed removal, got {other:?}"),
    }
    assert!(
        Path::new(&worktree_path).join(RESIDUE_FILE).is_file(),
        "non-empty residue must never be deleted"
    );
    drop(temp);
}
