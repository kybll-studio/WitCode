//! `git-checkpoint` service: workspace-scoped hidden-ref snapshots.
//!
//! Ports `gitCheckpointService.ts`, `gitCheckpointRepo.ts`,
//! `gitCheckpointHelpers.ts` and `gitCheckpointStore.ts`. Checkpoint manifests
//! are stored as JSON files under `{appConfigDir}/checkpoints/{workspaceHash}/
//! {checkpointId}.json` (upstream-compatible layout); snapshot git objects are
//! anchored on hidden refs `refs/witcode/checkpoints/{workspaceHash}/{id}`.

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use sha2::{Digest, Sha256};
use witcode_rpc::Error;
use witcode_storage::atomic_file::{atomic_write_json_newline, AtomicWriteOptions};
use witcode_storage::paths::WitcodePaths;

use crate::command::GitCommandProvider;
use crate::config::{
    is_absolute_path_str, normalize_affected_repo_path, repo_relative_from_absolute,
    resolve_native, to_absolute_path, to_workspace_relative_git_path,
};
use crate::error::plain_error;
use crate::parse::{
    ensure_git_command_succeeded, parse_checkpoint_numstat, parse_ls_tree, parse_name_status,
    AddedRemoved,
};
use crate::repo::{now_millis, GitRepo, GitResolvedRepository, GitRunKind};
use crate::types::*;

const CHECKPOINT_AUTHOR_NAME: &str = "WitCode Checkpoint";
const CHECKPOINT_AUTHOR_EMAIL: &str = "checkpoint@witcode.local";

/// `getWorkspaceHash`: first 12 hex characters of SHA-256(workspaceKey).
pub fn workspace_hash(workspace_path: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(workspace_path.as_bytes());
    let digest = hasher.finalize();
    let hex = witcode_storage::hex::encode(&digest);
    hex.chars().take(12).collect()
}

pub fn get_checkpoint_ref_name(workspace_path: &str, checkpoint_id: &str) -> String {
    format!(
        "refs/witcode/checkpoints/{}/{}",
        workspace_hash(workspace_path),
        checkpoint_id
    )
}

fn get_workspace_pathspec(workspace_in_repo_path: &str) -> String {
    if workspace_in_repo_path == "." {
        ".".to_owned()
    } else {
        workspace_in_repo_path.to_owned()
    }
}

fn is_valid_checkpoint_id(checkpoint_id: &str) -> bool {
    !checkpoint_id.is_empty()
        && checkpoint_id.len() <= 256
        && checkpoint_id.chars().all(|character| {
            character.is_ascii_alphanumeric() || character == '-' || character == '_'
        })
}

fn is_git_checkpoint_meta(value: &serde_json::Value) -> bool {
    let Some(object) = value.as_object() else {
        return false;
    };
    let is_string = |key: &str| object.get(key).is_some_and(|entry| entry.is_string());
    is_string("checkpointId")
        && is_string("workspacePath")
        && is_string("repoRoot")
        && is_string("workspaceInRepoPath")
        && object
            .get("createdAt")
            .is_some_and(|entry| entry.is_number())
        && is_string("refName")
        && is_string("commitOid")
        && object.get("scope").and_then(|entry| entry.as_str()) == Some("workspace")
}

/// File-backed checkpoint manifest store.
pub struct GitCheckpointStore {
    root_dir: PathBuf,
}

impl GitCheckpointStore {
    pub fn new(root_dir: PathBuf) -> Self {
        Self { root_dir }
    }

    /// One workspace's checkpoint directory (`{root}/{workspaceHash}`).
    pub fn workspace_checkpoint_directory(&self, workspace_path: &str) -> PathBuf {
        self.root_dir.join(workspace_hash(workspace_path))
    }

    fn checkpoint_file_path(&self, workspace_path: &str, checkpoint_id: &str) -> Option<PathBuf> {
        if !is_valid_checkpoint_id(checkpoint_id) {
            return None;
        }
        Some(
            self.workspace_checkpoint_directory(workspace_path)
                .join(format!("{checkpoint_id}.json")),
        )
    }

    pub fn save(&self, meta: &GitCheckpointMeta) -> Result<(), Error> {
        let Some(file_path) = self.checkpoint_file_path(&meta.workspace_path, &meta.checkpoint_id)
        else {
            return Err(plain_error(format!(
                "Invalid Git checkpoint id: {}",
                meta.checkpoint_id
            )));
        };
        atomic_write_json_newline(&file_path, meta, &AtomicWriteOptions::default())
            .map_err(|error| plain_error(format!("Failed to save Git checkpoint: {error}")))
    }

    pub fn load(&self, workspace_path: &str, checkpoint_id: &str) -> Option<GitCheckpointMeta> {
        let file_path = self.checkpoint_file_path(workspace_path, checkpoint_id)?;
        let raw = fs::read_to_string(file_path).ok()?;
        let parsed: serde_json::Value = serde_json::from_str(&raw).ok()?;
        if !is_git_checkpoint_meta(&parsed) {
            return None;
        }
        serde_json::from_value::<GitCheckpointMeta>(parsed).ok()
    }

    pub fn delete(&self, workspace_path: &str, checkpoint_id: &str) -> Result<(), Error> {
        let Some(file_path) = self.checkpoint_file_path(workspace_path, checkpoint_id) else {
            return Ok(());
        };
        match fs::remove_file(&file_path) {
            Ok(()) => Ok(()),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(error) => Err(plain_error(format!(
                "Failed to delete Git checkpoint manifest: {error}"
            ))),
        }
    }
}

fn build_checkpoint_env(temp_index_path: &str) -> Vec<(String, String)> {
    vec![
        ("GIT_INDEX_FILE".to_owned(), temp_index_path.to_owned()),
        (
            "GIT_AUTHOR_NAME".to_owned(),
            CHECKPOINT_AUTHOR_NAME.to_owned(),
        ),
        (
            "GIT_AUTHOR_EMAIL".to_owned(),
            CHECKPOINT_AUTHOR_EMAIL.to_owned(),
        ),
        (
            "GIT_COMMITTER_NAME".to_owned(),
            CHECKPOINT_AUTHOR_NAME.to_owned(),
        ),
        (
            "GIT_COMMITTER_EMAIL".to_owned(),
            CHECKPOINT_AUTHOR_EMAIL.to_owned(),
        ),
    ]
}

fn build_affected_repo_paths(files: &[GitCheckpointFileDiff]) -> Vec<String> {
    let mut values: Vec<String> = Vec::new();
    let mut push = |value: String| {
        if !values.iter().any(|existing| existing == &value) {
            values.push(value);
        }
    };
    for file in files {
        push(file.repo_relative_path.clone());
        if let Some(original_path) = &file.original_path {
            push(original_path.clone());
        }
    }
    values
}

fn remove_path_if_exists(path: &Path) {
    let Ok(metadata) = fs::symlink_metadata(path) else {
        return;
    };
    if metadata.is_dir() && !metadata.file_type().is_symlink() {
        let _ = fs::remove_dir_all(path);
    } else {
        let _ = fs::remove_file(path);
    }
}

#[derive(Default)]
pub struct GitCheckpointServiceOptions {
    pub paths: Option<WitcodePaths>,
    /// When set, only these git binary candidates are probed.
    pub git_binary_candidates: Option<Vec<String>>,
    /// Overrides `{appConfigDir}/checkpoints`.
    pub checkpoint_root_dir: Option<PathBuf>,
    /// Overrides `{dataRootDir}/git-checkpoint-index`.
    pub index_root_dir: Option<PathBuf>,
}

pub struct GitCheckpointService {
    paths: WitcodePaths,
    git: Arc<GitRepo>,
    store: GitCheckpointStore,
    index_root_dir: PathBuf,
}

impl GitCheckpointService {
    pub fn new(paths: WitcodePaths) -> Self {
        Self::with_options(GitCheckpointServiceOptions {
            paths: Some(paths),
            ..GitCheckpointServiceOptions::default()
        })
    }

    pub fn with_data_dir(base_dir: impl Into<PathBuf>) -> Self {
        Self::new(WitcodePaths::with_base_dir(base_dir))
    }

    pub fn with_options(options: GitCheckpointServiceOptions) -> Self {
        let paths = options
            .paths
            .unwrap_or_else(|| WitcodePaths::with_base_dir(std::env::temp_dir()));
        let checkpoint_root_dir = options
            .checkpoint_root_dir
            .unwrap_or_else(|| paths.app_config_dir().join("checkpoints"));
        let index_root_dir = options
            .index_root_dir
            .unwrap_or_else(|| paths.data_root_dir().join("git-checkpoint-index"));
        let candidates = match options.git_binary_candidates {
            Some(candidates) => candidates,
            None => crate::config::default_git_binary_candidates(),
        };
        let provider = Arc::new(GitCommandProvider::new(candidates));
        Self {
            paths,
            git: Arc::new(GitRepo::new(provider)),
            store: GitCheckpointStore::new(checkpoint_root_dir),
            index_root_dir,
        }
    }

    pub fn paths(&self) -> &WitcodePaths {
        &self.paths
    }

    pub fn store(&self) -> &GitCheckpointStore {
        &self.store
    }

    async fn ensure_repository(
        &self,
        workspace_path: &str,
    ) -> Result<GitResolvedRepository, Error> {
        let resolution = self.git.resolve_repository(workspace_path).await?;
        if !resolution.is_git_available {
            return Err(plain_error(
                "Git binary is not available in the current environment.",
            ));
        }
        if !resolution.is_repository {
            return Err(plain_error("Workspace is not inside a Git repository."));
        }
        Ok(resolution)
    }

    fn load_checkpoint(
        &self,
        workspace_path: &str,
        checkpoint_id: &str,
    ) -> Result<GitCheckpointMeta, Error> {
        let Some(meta) = self.store.load(workspace_path, checkpoint_id) else {
            return Err(plain_error(format!(
                "Checkpoint does not exist: {checkpoint_id}"
            )));
        };
        if meta.workspace_path != workspace_path {
            return Err(plain_error(format!(
                "Checkpoint workspace mismatch: {checkpoint_id}"
            )));
        }
        Ok(meta)
    }

    fn ensure_comparable(left: &GitCheckpointMeta, right: &GitCheckpointMeta) -> Result<(), Error> {
        if left.repo_root != right.repo_root {
            return Err(plain_error("Checkpoint repoRoot mismatch."));
        }
        if left.scope != right.scope {
            return Err(plain_error("Checkpoint scope mismatch."));
        }
        if left.workspace_in_repo_path != right.workspace_in_repo_path {
            return Err(plain_error("Checkpoint workspace scope mismatch."));
        }
        Ok(())
    }

    async fn compute_checkpoint_diff(
        &self,
        resolution: &GitResolvedRepository,
        from: &GitCheckpointMeta,
        to: &GitCheckpointMeta,
    ) -> Result<GitCheckpointDiff, Error> {
        let pathspec = get_workspace_pathspec(&resolution.workspace_in_repo_path);
        let repo_root = resolution.repo_root.as_str();
        let name_status_args = [
            "diff",
            "--name-status",
            "--find-renames",
            "-z",
            &from.commit_oid,
            &to.commit_oid,
            "--",
            &pathspec,
        ];
        let numstat_args = [
            "diff",
            "--numstat",
            "--find-renames",
            "-z",
            &from.commit_oid,
            &to.commit_oid,
            "--",
            &pathspec,
        ];
        let name_status_future =
            self.git
                .run_args(repo_root, &name_status_args, GitRunKind::Command, &[]);
        let numstat_future = self
            .git
            .run_args(repo_root, &numstat_args, GitRunKind::Command, &[]);
        let (name_status_result, numstat_result) = tokio::join!(name_status_future, numstat_future);
        let name_status_result = name_status_result?;
        let numstat_result = numstat_result?;
        ensure_git_command_succeeded(
            "git diff --name-status checkpoint",
            &name_status_result,
            &[0],
        )?;
        ensure_git_command_succeeded("git diff --numstat checkpoint", &numstat_result, &[0])?;

        let name_status_entries = parse_name_status(&name_status_result.stdout);
        let numstat = parse_checkpoint_numstat(&numstat_result.stdout);
        let empty = AddedRemoved {
            added: 0,
            removed: 0,
        };
        let files: Vec<GitCheckpointFileDiff> = name_status_entries
            .into_iter()
            .map(|entry| {
                let stat = numstat
                    .get(&entry.path)
                    .or_else(|| {
                        entry
                            .original_path
                            .as_deref()
                            .and_then(|original| numstat.get(original))
                    })
                    .copied()
                    .unwrap_or(empty);
                GitCheckpointFileDiff {
                    path: to_absolute_path(repo_root, &entry.path),
                    repo_relative_path: entry.path.clone(),
                    workspace_relative_path: to_workspace_relative_git_path(
                        &entry.path,
                        &resolution.workspace_in_repo_path,
                    ),
                    original_path: entry
                        .original_path
                        .as_deref()
                        .map(|original| to_absolute_path(repo_root, original)),
                    kind: entry.kind,
                    added: stat.added,
                    removed: stat.removed,
                }
            })
            .collect();

        Ok(GitCheckpointDiff {
            from_checkpoint_id: from.checkpoint_id.clone(),
            to_checkpoint_id: to.checkpoint_id.clone(),
            files,
        })
    }

    async fn collect_workspace_conflicts(
        &self,
        repo_root: &str,
        workspace_in_repo_path: &str,
        from: &GitCheckpointMeta,
        affected_repo_paths: &[String],
    ) -> Result<Vec<GitCheckpointConflict>, Error> {
        if affected_repo_paths.is_empty() {
            return Ok(Vec::new());
        }
        let mut args: Vec<String> = vec![
            "ls-tree".to_owned(),
            "-r".to_owned(),
            "-z".to_owned(),
            from.commit_oid.clone(),
            "--".to_owned(),
        ];
        args.extend(affected_repo_paths.iter().cloned());
        let result = self
            .git
            .run_args(
                repo_root,
                &args.iter().map(String::as_str).collect::<Vec<_>>(),
                GitRunKind::Command,
                &[],
            )
            .await?;
        ensure_git_command_succeeded("git ls-tree checkpoint paths", &result, &[0])?;
        let tree_entries = parse_ls_tree(&result.stdout);

        let mut conflicts: Vec<GitCheckpointConflict> = Vec::new();
        for repo_relative_path in affected_repo_paths {
            let absolute_path = to_absolute_path(repo_root, repo_relative_path);
            let workspace_relative_path =
                to_workspace_relative_git_path(repo_relative_path, workspace_in_repo_path);
            let expected_entry = tree_entries.get(repo_relative_path);

            let Some(expected_entry) = expected_entry else {
                if fs::symlink_metadata(&absolute_path).is_err() {
                    continue;
                }
                conflicts.push(GitCheckpointConflict {
                    path: absolute_path,
                    repo_relative_path: repo_relative_path.clone(),
                    workspace_relative_path,
                    reason: GitCheckpointConflictReason::UnexpectedFileInWorktree,
                });
                continue;
            };

            let Ok(metadata) = fs::symlink_metadata(&absolute_path) else {
                conflicts.push(GitCheckpointConflict {
                    path: absolute_path,
                    repo_relative_path: repo_relative_path.clone(),
                    workspace_relative_path,
                    reason: GitCheckpointConflictReason::MissingInWorktree,
                });
                continue;
            };

            let expects_symlink = expected_entry.mode == "120000";
            if metadata.is_dir() || (expects_symlink && !metadata.file_type().is_symlink()) {
                conflicts.push(GitCheckpointConflict {
                    path: absolute_path,
                    repo_relative_path: repo_relative_path.clone(),
                    workspace_relative_path,
                    reason: GitCheckpointConflictReason::TypeMismatch,
                });
                continue;
            }

            let hash_result = self
                .git
                .run_args(
                    repo_root,
                    &["hash-object", "--no-filters", &absolute_path],
                    GitRunKind::Command,
                    &[],
                )
                .await?;
            ensure_git_command_succeeded("git hash-object checkpoint verify", &hash_result, &[0])?;
            if hash_result.stdout.trim() == expected_entry.object_id {
                continue;
            }
            conflicts.push(GitCheckpointConflict {
                path: absolute_path,
                repo_relative_path: repo_relative_path.clone(),
                workspace_relative_path,
                reason: GitCheckpointConflictReason::ContentMismatch,
            });
        }

        let mut deduped: Vec<GitCheckpointConflict> = Vec::new();
        for conflict in conflicts {
            if let Some(existing) = deduped
                .iter_mut()
                .find(|entry| entry.repo_relative_path == conflict.repo_relative_path)
            {
                *existing = conflict;
            } else {
                deduped.push(conflict);
            }
        }
        Ok(deduped)
    }

    pub async fn create_checkpoint(
        &self,
        request: &GitRepositoryRequest,
    ) -> Result<GitCheckpointMeta, Error> {
        let workspace_path = &request.workspace_path;
        let checkpoint_id = uuid::Uuid::new_v4().to_string();
        let resolution = self.ensure_repository(workspace_path).await?;
        let ref_name = get_checkpoint_ref_name(workspace_path, &checkpoint_id);
        fs::create_dir_all(&self.index_root_dir).map_err(|error| {
            plain_error(format!(
                "Failed to create Git checkpoint index directory: {error}"
            ))
        })?;
        let temp_index_dir = self
            .index_root_dir
            .join(format!("index-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&temp_index_dir).map_err(|error| {
            plain_error(format!(
                "Failed to create Git checkpoint index directory: {error}"
            ))
        })?;
        let temp_index_path = temp_index_dir.join("index").to_string_lossy().into_owned();
        let env = build_checkpoint_env(&temp_index_path);
        let pathspec = get_workspace_pathspec(&resolution.workspace_in_repo_path);
        let repo_root = resolution.repo_root.as_str();

        let build_result = async {
            let mut primed = false;
            if let Ok(index_path_result) = self
                .git
                .run_args(
                    repo_root,
                    &["rev-parse", "--git-path", "index"],
                    GitRunKind::Command,
                    &[],
                )
                .await
            {
                if index_path_result.exit_code == Some(0) {
                    let index_rel_path = index_path_result.stdout.trim();
                    if !index_rel_path.is_empty() {
                        let user_index_path = if is_absolute_path_str(index_rel_path) {
                            PathBuf::from(index_rel_path)
                        } else {
                            PathBuf::from(resolve_native(repo_root, index_rel_path))
                        };
                        if fs::copy(&user_index_path, &temp_index_path).is_ok() {
                            primed = true;
                        }
                    }
                }
            }
            if !primed {
                if let Ok(read_tree_result) = self
                    .git
                    .run_args(repo_root, &["read-tree", "HEAD"], GitRunKind::Command, &env)
                    .await
                {
                    if read_tree_result.exit_code == Some(0) {
                        primed = true;
                    }
                }
            }
            let _ = primed;

            let add_result = self
                .git
                .run_args(
                    repo_root,
                    &["add", "-A", "--", &pathspec],
                    GitRunKind::Command,
                    &env,
                )
                .await?;
            ensure_git_command_succeeded("git add checkpoint", &add_result, &[0])?;

            let tree_result = self
                .git
                .run_args(repo_root, &["write-tree"], GitRunKind::Command, &env)
                .await?;
            ensure_git_command_succeeded("git write-tree checkpoint", &tree_result, &[0])?;
            let tree_oid = tree_result.stdout.trim().to_owned();

            let commit_message = format!("witcode checkpoint {checkpoint_id}");
            let commit_result = self
                .git
                .run_args(
                    repo_root,
                    &["commit-tree", &tree_oid, "-m", &commit_message],
                    GitRunKind::Command,
                    &env,
                )
                .await?;
            ensure_git_command_succeeded("git commit-tree checkpoint", &commit_result, &[0])?;
            let commit_oid = commit_result.stdout.trim().to_owned();

            let update_ref_result = self
                .git
                .run_args(
                    repo_root,
                    &["update-ref", &ref_name, &commit_oid],
                    GitRunKind::Command,
                    &[],
                )
                .await?;
            ensure_git_command_succeeded("git update-ref checkpoint", &update_ref_result, &[0])?;

            Ok::<String, Error>(commit_oid)
        }
        .await;

        let _ = fs::remove_dir_all(&temp_index_dir);
        let commit_oid = build_result?;

        let meta = GitCheckpointMeta {
            checkpoint_id,
            workspace_path: workspace_path.clone(),
            repo_root: resolution.repo_root,
            workspace_in_repo_path: resolution.workspace_in_repo_path,
            created_at: now_millis(),
            ref_name,
            commit_oid,
            scope: GitCheckpointScope::Workspace,
        };
        self.store.save(&meta)?;
        Ok(meta)
    }

    pub async fn diff_checkpoints(
        &self,
        request: &GitCheckpointDiffQuery,
    ) -> Result<GitCheckpointDiff, Error> {
        let from = self.load_checkpoint(&request.workspace_path, &request.from_checkpoint_id)?;
        let to = self.load_checkpoint(&request.workspace_path, &request.to_checkpoint_id)?;
        Self::ensure_comparable(&from, &to)?;
        let resolution = self.ensure_repository(&request.workspace_path).await?;
        self.compute_checkpoint_diff(&resolution, &from, &to).await
    }

    pub async fn restore_between_checkpoints(
        &self,
        request: &GitCheckpointRestoreQuery,
    ) -> Result<GitCheckpointRestoreResult, Error> {
        let from = self.load_checkpoint(&request.workspace_path, &request.from_checkpoint_id)?;
        let to = self.load_checkpoint(&request.workspace_path, &request.to_checkpoint_id)?;
        Self::ensure_comparable(&from, &to)?;
        let resolution = self.ensure_repository(&request.workspace_path).await?;
        let diff = self
            .compute_checkpoint_diff(&resolution, &from, &to)
            .await?;

        let mut affected_repo_paths: Vec<String> = Vec::new();
        for path in build_affected_repo_paths(&diff.files) {
            let normalized = normalize_affected_repo_path(&resolution.repo_root, &path);
            if !affected_repo_paths
                .iter()
                .any(|existing| existing == &normalized)
            {
                affected_repo_paths.push(normalized);
            }
        }

        if affected_repo_paths.is_empty() {
            return Ok(GitCheckpointRestoreResult {
                success: true,
                conflicts: None,
                restored_paths: Some(Vec::new()),
            });
        }

        let conflicts = self
            .collect_workspace_conflicts(
                &resolution.repo_root,
                &resolution.workspace_in_repo_path,
                &from,
                &affected_repo_paths,
            )
            .await?;
        if !conflicts.is_empty() && request.force != Some(true) {
            return Ok(GitCheckpointRestoreResult {
                success: false,
                conflicts: Some(conflicts),
                restored_paths: None,
            });
        }

        let restore_repo_paths: Vec<String> = diff
            .files
            .iter()
            .filter(|file| file.kind != GitChangeKind::Deleted)
            .map(|file| file.repo_relative_path.clone())
            .collect();
        if !restore_repo_paths.is_empty() {
            let source_flag = format!("--source={}", to.commit_oid);
            let mut args: Vec<String> = vec![
                "restore".to_owned(),
                source_flag,
                "--worktree".to_owned(),
                "--".to_owned(),
            ];
            args.extend(restore_repo_paths);
            let arg_refs: Vec<&str> = args.iter().map(String::as_str).collect();
            let restore_result = self
                .git
                .run_args(&resolution.repo_root, &arg_refs, GitRunKind::Command, &[])
                .await?;
            ensure_git_command_succeeded("git restore checkpoint", &restore_result, &[0])?;
        }

        let mut delete_absolute_paths: Vec<String> = Vec::new();
        for file in &diff.files {
            if file.kind == GitChangeKind::Deleted {
                delete_absolute_paths.push(file.path.clone());
            } else if file.kind == GitChangeKind::Renamed {
                if let Some(original_path) = &file.original_path {
                    delete_absolute_paths.push(original_path.clone());
                }
            }
        }
        for path in delete_absolute_paths {
            if repo_relative_from_absolute(&resolution.repo_root, &path).is_some() {
                remove_path_if_exists(Path::new(&path));
            }
        }

        let verify_conflicts = self
            .collect_workspace_conflicts(
                &resolution.repo_root,
                &resolution.workspace_in_repo_path,
                &to,
                &affected_repo_paths,
            )
            .await?;
        if !verify_conflicts.is_empty() {
            return Err(plain_error("Checkpoint restore verification failed."));
        }

        Ok(GitCheckpointRestoreResult {
            success: true,
            conflicts: None,
            restored_paths: Some(diff.files.iter().map(|file| file.path.clone()).collect()),
        })
    }

    pub async fn delete_checkpoint(&self, request: &GitCheckpointRequest) -> Result<(), Error> {
        let checkpoint = self.load_checkpoint(&request.workspace_path, &request.checkpoint_id)?;
        let resolution = self.ensure_repository(&request.workspace_path).await?;
        let delete_ref_result = self
            .git
            .run_args(
                &resolution.repo_root,
                &["update-ref", "-d", &checkpoint.ref_name],
                GitRunKind::Command,
                &[],
            )
            .await?;
        ensure_git_command_succeeded("git update-ref -d checkpoint", &delete_ref_result, &[0, 1])?;
        self.store
            .delete(&request.workspace_path, &request.checkpoint_id)?;
        Ok(())
    }
}
