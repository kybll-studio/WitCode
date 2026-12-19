//! Native git backend for managed worktrees.
//!
//! Mirrors `packages/services/src/git/managed-worktree/gitWorktreeRepo.ts` and
//! `worktreeSupport.ts` using the hardened `witcode-git` CLI runner (no Node.js).
//! The single source of truth is the managed root scan + `git worktree list
//! --porcelain` + managed directory layout; nothing is cached.

use std::collections::HashSet;
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;

use witcode_git::command::{GitCommandProvider, GitCommandResult, GitRunOptions};
use witcode_git::config::normalize_git_path;
use witcode_git::GIT_BINARY_UNAVAILABLE_ERROR;
use witcode_rpc::BoxFuture;
use witcode_storage::paths::WitcodePaths;

use crate::layout::{
    existence, is_managed_worktree_bucket, is_path_inside, is_same_path,
    managed_worktree_directory_name, normalize_lexical, parse_gitdir_pointer,
    parse_managed_worktree_path, path_exists, real_path_or, relative_path,
    resolve_managed_worktree_root, safe_join_relative, system_time_millis, Existence,
};
use crate::types::{
    worktree_error, CreateManagedWorktreeRequest, CreateManagedWorktreeResult,
    CreatedManagedWorktree, ManagedWorktreeError, ManagedWorktreeErrorCode, ManagedWorktreeInfo,
    ManagedWorktreeStartRefHead, ManagedWorktreeStartRefs, ManagedWorktreeState,
    PruneWorktreesRequest, RemoveManagedWorktreeRequest, RemoveManagedWorktreeResult,
    ResolvedManagedWorktree, ResolvedOrphanWorktree,
};

/// `git worktree add` is a full checkout; large repositories can take a while.
const WORKTREE_ADD_TIMEOUT_MS: u64 = 10 * 60_000;
/// `git worktree remove` deletes the entire tree (including ignored dependencies).
const WORKTREE_REMOVE_TIMEOUT_MS: u64 = 5 * 60_000;
const DEFAULT_GIT_COMMAND_TIMEOUT_MS: u64 = 15_000;
const DEFAULT_GIT_OUTPUT_BYTES: usize = 512 * 1024;
const FILE_LIST_TIMEOUT_MS: u64 = 2 * 60_000;
const FILE_LIST_OUTPUT_BYTES: usize = 32 * 1024 * 1024;
const MAX_BUCKET_ATTEMPTS: usize = 64;
const STDERR_DETAIL_LIMIT: usize = 2_000;
const CHECK_IGNORE_BATCH: usize = 100;
/// Manifest in the source repository root listing ignored files to copy.
pub const WORKTREE_INCLUDE_FILE: &str = ".worktreeinclude";
/// Temporary patch files written in the bucket directory (outside the worktree).
const CARRY_STAGED_PATCH: &str = ".witcode-carry-staged.patch";
const CARRY_UNSTAGED_PATCH: &str = ".witcode-carry-unstaged.patch";

/// Backend failure that maps to upstream thrown exceptions from `GitWorktreeRepo`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GitBackendError {
    /// No usable git binary (`GIT_BINARY_UNAVAILABLE_ERROR`).
    GitUnavailable,
    /// Any other thrown error / message.
    Message(String),
}

impl GitBackendError {
    pub fn message(&self) -> String {
        match self {
            Self::GitUnavailable => GIT_BINARY_UNAVAILABLE_ERROR.to_owned(),
            Self::Message(message) => message.clone(),
        }
    }

    pub fn is_git_unavailable(&self) -> bool {
        matches!(self, Self::GitUnavailable)
    }
}

impl std::fmt::Display for GitBackendError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&self.message())
    }
}

impl std::error::Error for GitBackendError {}

impl From<witcode_rpc::Error> for GitBackendError {
    fn from(error: witcode_rpc::Error) -> Self {
        let message = error.message();
        if message == GIT_BINARY_UNAVAILABLE_ERROR {
            Self::GitUnavailable
        } else {
            Self::Message(message)
        }
    }
}

/// Callback type used by creation progress hooks.
pub type WorktreeCallback = Arc<dyn Fn(&str) + Send + Sync>;

/// Callbacks for a worktree creation (output tail + allocated root path).
#[derive(Clone, Default)]
pub struct GitCreateOptions {
    /// Git output and progress lines, invoked in arrival order.
    pub on_output: Option<WorktreeCallback>,
    /// Called immediately after the bucket is reserved with the future worktree root.
    pub on_path_allocated: Option<WorktreeCallback>,
}

impl GitCreateOptions {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn with_on_output(mut self, callback: WorktreeCallback) -> Self {
        self.on_output = Some(callback);
        self
    }

    pub fn with_on_path_allocated(mut self, callback: WorktreeCallback) -> Self {
        self.on_path_allocated = Some(callback);
        self
    }
}

/// Injectable git port for managed worktrees. Every method mirrors the upstream
/// `GitWorktreeRepo` contract; tests may inject their own implementation (for
/// example to script inventory scan results).
pub trait WorktreeGitBackend: Send + Sync {
    fn scan<'a>(
        &'a self,
        source_paths: &'a [String],
    ) -> BoxFuture<'a, Result<Vec<ManagedWorktreeInfo>, GitBackendError>>;

    fn create<'a>(
        &'a self,
        request: &'a CreateManagedWorktreeRequest,
        options: &'a GitCreateOptions,
    ) -> BoxFuture<'a, Result<CreateManagedWorktreeResult, GitBackendError>>;

    fn remove<'a>(
        &'a self,
        request: &'a RemoveManagedWorktreeRequest,
    ) -> BoxFuture<'a, Result<RemoveManagedWorktreeResult, GitBackendError>>;

    fn prune<'a>(
        &'a self,
        request: &'a PruneWorktreesRequest,
    ) -> BoxFuture<'a, Result<(), GitBackendError>>;

    fn list_start_refs<'a>(
        &'a self,
        source_path: &'a str,
    ) -> BoxFuture<'a, Result<Option<ManagedWorktreeStartRefs>, GitBackendError>>;

    fn is_dirty<'a>(
        &'a self,
        worktree_root: &'a str,
    ) -> BoxFuture<'a, Result<Option<bool>, GitBackendError>>;

    fn resolve_managed_worktree<'a>(
        &'a self,
        path: &'a str,
    ) -> BoxFuture<'a, Result<Option<ResolvedManagedWorktree>, GitBackendError>>;

    fn resolve_orphan_worktree<'a>(
        &'a self,
        path: &'a str,
    ) -> BoxFuture<'a, Result<Option<ResolvedOrphanWorktree>, GitBackendError>>;
}

#[derive(Debug, Clone)]
struct SourceRepository {
    /// Toplevel of the checkout `sourcePath` is in (where `worktree add` runs).
    checkout_root: PathBuf,
    /// Main repository toplevel (parent of the common dir).
    source_root: PathBuf,
    /// `sourcePath` relative to `checkout_root` (task cwd inside the worktree).
    relative_cwd: PathBuf,
}

#[derive(Debug, Clone)]
struct ManagedDirectory {
    path: PathBuf,
    bucket: String,
    name: String,
}

enum ManagedDirectoryKind {
    Ok {
        source: SourceRepository,
        created_at: Option<i64>,
    },
    SourceMissing {
        created_at: Option<i64>,
    },
    RemovalLeftover,
}

#[derive(Debug, Clone)]
struct PorcelainWorktree {
    path: String,
    head: Option<String>,
    branch_name: Option<String>,
    prunable: bool,
    bare: bool,
}

struct CarriedChanges {
    staged: String,
    unstaged: String,
    untracked: Vec<String>,
    count: usize,
}

struct WorktreeCopyError {
    relative_path: String,
    detail: String,
}

impl WorktreeCopyError {
    fn new(relative_path: impl Into<String>, detail: impl Into<String>) -> Self {
        Self {
            relative_path: relative_path.into(),
            detail: detail.into(),
        }
    }
}

impl std::fmt::Display for WorktreeCopyError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if self.relative_path.is_empty() {
            formatter.write_str(&self.detail)
        } else {
            write!(formatter, "{}: {}", self.relative_path, self.detail)
        }
    }
}

fn path_string(path: &Path) -> String {
    path.to_string_lossy().into_owned()
}

fn stderr_detail(result: &GitCommandResult) -> String {
    let text = if !result.stderr.is_empty() {
        result.stderr.trim()
    } else {
        result.stdout.trim()
    };
    text.chars().take(STDERR_DETAIL_LIMIT).collect()
}

fn succeeded(result: &GitCommandResult) -> bool {
    result.exit_code == Some(0) && !result.timed_out
}

fn failure(code: ManagedWorktreeErrorCode, detail: Option<String>) -> CreateManagedWorktreeResult {
    CreateManagedWorktreeResult::Err {
        error: worktree_error(code, detail),
    }
}

fn remove_failure(
    code: ManagedWorktreeErrorCode,
    detail: Option<String>,
) -> RemoveManagedWorktreeResult {
    RemoveManagedWorktreeResult::Err {
        error: worktree_error(code, detail),
    }
}

/// Confirms that a removed worktree root is really gone.
///
/// On Windows `git worktree remove` can report success while a transient handle
/// (Defender, the search indexer, a scan that just ran) keeps the now-empty
/// directory from being deleted. Such an empty leftover has no `.git` and is
/// classified as [`ManagedWorktreeState::RemovalLeftover`] by the next scan, so
/// the inventory would never converge and the removal would look stuck. Remove
/// empty leftovers with a short backoff; never delete non-empty content. When
/// the directory still exists after the retries, report an error so the caller
/// surfaces a failed removal instead of a silent residue.
pub(crate) async fn cleanup_removed_worktree_root(root: &Path) -> Result<(), String> {
    const MAX_ATTEMPTS: u32 = 5;
    const RETRY_DELAY: std::time::Duration = std::time::Duration::from_millis(100);
    let mut last_detail: Option<String> = None;
    for attempt in 0..MAX_ATTEMPTS {
        if attempt > 0 {
            tokio::time::sleep(RETRY_DELAY).await;
        }
        match std::fs::symlink_metadata(root) {
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(error) => {
                last_detail = Some(format!(
                    "failed to inspect removed worktree directory {}: {error}",
                    root.display()
                ));
                continue;
            }
            Ok(metadata) => {
                if !metadata.file_type().is_dir() {
                    return Err(format!(
                        "removed worktree path {} is not a directory",
                        root.display()
                    ));
                }
            }
        }
        match std::fs::read_dir(root) {
            Ok(mut entries) => {
                if entries.next().is_some() {
                    return Err(format!(
                        "removed worktree directory {} still contains files",
                        root.display()
                    ));
                }
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(error) => {
                last_detail = Some(format!(
                    "failed to list removed worktree directory {}: {error}",
                    root.display()
                ));
                continue;
            }
        }
        match std::fs::remove_dir(root) {
            Ok(()) => return Ok(()),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(error) => {
                last_detail = Some(format!(
                    "failed to remove empty worktree directory {}: {error}",
                    root.display()
                ));
            }
        }
    }
    Err(last_detail
        .unwrap_or_else(|| format!("removed worktree directory {} still exists", root.display())))
}

fn parse_worktree_list_porcelain(output: &str) -> Vec<PorcelainWorktree> {
    let mut records: Vec<PorcelainWorktree> = Vec::new();
    let mut current: Option<PorcelainWorktree> = None;
    for field in output.split('\0') {
        if field.is_empty() {
            if let Some(record) = current.take() {
                records.push(record);
            }
            continue;
        }
        let (key, value) = match field.find(' ') {
            Some(index) => (&field[..index], &field[index + 1..]),
            None => (field, ""),
        };
        if key == "worktree" {
            if let Some(record) = current.take() {
                records.push(record);
            }
            current = Some(PorcelainWorktree {
                path: value.to_owned(),
                head: None,
                branch_name: None,
                prunable: false,
                bare: false,
            });
            continue;
        }
        let Some(record) = current.as_mut() else {
            continue;
        };
        match key {
            "HEAD" => {
                record.head = if value.is_empty() {
                    None
                } else {
                    Some(value.to_owned())
                }
            }
            "branch" => {
                record.branch_name = Some(
                    value
                        .strip_prefix("refs/heads/")
                        .unwrap_or(value)
                        .to_owned(),
                );
            }
            "prunable" => record.prunable = true,
            "bare" => record.bare = true,
            _ => {}
        }
    }
    if let Some(record) = current.take() {
        records.push(record);
    }
    records
}

/// Native git backend driving the real `git` CLI through `witcode-git`.
pub struct NativeGitWorktreeBackend {
    command_provider: GitCommandProvider,
    data_base_dir: PathBuf,
}

impl NativeGitWorktreeBackend {
    /// Creates a backend rooted at `data_base_dir` (managed root = `<dir>/.witcode/worktrees`).
    pub fn new(data_base_dir: impl Into<PathBuf>) -> Self {
        Self {
            command_provider: GitCommandProvider::with_default_candidates(),
            data_base_dir: data_base_dir.into(),
        }
    }

    /// Creates a backend using an existing hardened git command provider.
    pub fn with_command_provider(
        command_provider: GitCommandProvider,
        data_base_dir: impl Into<PathBuf>,
    ) -> Self {
        Self {
            command_provider,
            data_base_dir: data_base_dir.into(),
        }
    }

    /// Creates a backend from `WitcodePaths` (`WITCODE_DATA_BASE_DIR` / base directory).
    pub fn from_paths(paths: &WitcodePaths) -> Self {
        Self::new(paths.data_base_dir().to_path_buf())
    }

    fn managed_root(&self) -> PathBuf {
        resolve_managed_worktree_root(&self.data_base_dir)
    }

    #[allow(clippy::too_many_arguments)]
    async fn run_git(
        &self,
        cwd: &Path,
        args: Vec<String>,
        timeout_ms: u64,
        max_output_bytes: usize,
        env: Vec<(String, String)>,
        on_output: Option<&(dyn Fn(&str) + Send + Sync)>,
    ) -> Result<GitCommandResult, GitBackendError> {
        let mut options = GitRunOptions::new(cwd, args)
            .timeout_ms(timeout_ms)
            .max_output_bytes(max_output_bytes);
        for (key, value) in env {
            options = options.env(key, value);
        }
        let result = self
            .command_provider
            .run(options)
            .await
            .map_err(GitBackendError::from)?;
        if let Some(callback) = on_output {
            if !result.stdout.is_empty() {
                callback(&result.stdout);
            }
            if !result.stderr.is_empty() {
                callback(&result.stderr);
            }
        }
        Ok(result)
    }

    async fn resolve_source_repository(
        &self,
        source_path: &str,
    ) -> Result<Option<SourceRepository>, GitBackendError> {
        let real_source = real_path_or(Path::new(source_path));
        let result = self
            .run_git(
                &real_source,
                vec![
                    "rev-parse".to_owned(),
                    "--path-format=absolute".to_owned(),
                    "--show-toplevel".to_owned(),
                    "--git-common-dir".to_owned(),
                ],
                DEFAULT_GIT_COMMAND_TIMEOUT_MS,
                DEFAULT_GIT_OUTPUT_BYTES,
                Vec::new(),
                None,
            )
            .await?;
        if !succeeded(&result) {
            return Ok(None);
        }
        let mut lines = result.stdout.lines().filter(|line| !line.trim().is_empty());
        let Some(toplevel) = lines.next() else {
            return Ok(None);
        };
        let Some(common_dir) = lines.next() else {
            return Ok(None);
        };
        let checkout_root = real_path_or(Path::new(toplevel.trim()));
        let real_common = real_path_or(Path::new(common_dir.trim()));
        // Only ordinary repositories (common dir = <toplevel>/.git); bare repos have no source checkout.
        if real_common.file_name().and_then(|value| value.to_str()) != Some(".git") {
            return Ok(None);
        }
        let Some(source_root) = real_common.parent() else {
            return Ok(None);
        };
        let relative_cwd = relative_path(&checkout_root, &real_source);
        Ok(Some(SourceRepository {
            checkout_root,
            source_root: source_root.to_path_buf(),
            relative_cwd,
        }))
    }

    async fn list_porcelain(
        &self,
        source_root: &Path,
    ) -> Result<Option<Vec<PorcelainWorktree>>, GitBackendError> {
        let result = self
            .run_git(
                source_root,
                vec![
                    "worktree".to_owned(),
                    "list".to_owned(),
                    "--porcelain".to_owned(),
                    "-z".to_owned(),
                ],
                DEFAULT_GIT_COMMAND_TIMEOUT_MS,
                DEFAULT_GIT_OUTPUT_BYTES,
                Vec::new(),
                None,
            )
            .await?;
        if !succeeded(&result) {
            return Ok(None);
        }
        Ok(Some(parse_worktree_list_porcelain(&result.stdout)))
    }

    async fn commit_subject(
        &self,
        worktree_root: &Path,
    ) -> Result<Option<String>, GitBackendError> {
        let result = self
            .run_git(
                worktree_root,
                vec![
                    "log".to_owned(),
                    "-1".to_owned(),
                    "--format=%s".to_owned(),
                    "HEAD".to_owned(),
                ],
                DEFAULT_GIT_COMMAND_TIMEOUT_MS,
                DEFAULT_GIT_OUTPUT_BYTES,
                Vec::new(),
                None,
            )
            .await?;
        if !succeeded(&result) {
            return Ok(None);
        }
        let subject = result.stdout.trim();
        Ok(if subject.is_empty() {
            None
        } else {
            Some(subject.to_owned())
        })
    }

    fn list_managed_directories(real_managed_root: &Path) -> Vec<ManagedDirectory> {
        let mut directories = Vec::new();
        let Ok(buckets) = std::fs::read_dir(real_managed_root) else {
            return directories;
        };
        for bucket in buckets.flatten() {
            let Ok(bucket_type) = bucket.file_type() else {
                continue;
            };
            if !bucket_type.is_dir() {
                continue;
            }
            let bucket_name = bucket.file_name().to_string_lossy().into_owned();
            if !is_managed_worktree_bucket(&bucket_name) {
                continue;
            }
            let bucket_dir = real_managed_root.join(&bucket_name);
            let Ok(entries) = std::fs::read_dir(&bucket_dir) else {
                continue;
            };
            for entry in entries.flatten() {
                let Ok(entry_type) = entry.file_type() else {
                    continue;
                };
                if !entry_type.is_dir() {
                    continue;
                }
                let name = entry.file_name().to_string_lossy().into_owned();
                directories.push(ManagedDirectory {
                    path: bucket_dir.join(&name),
                    bucket: bucket_name.clone(),
                    name,
                });
            }
        }
        directories
    }

    async fn classify_managed_directory(
        &self,
        path: &Path,
    ) -> Result<Option<ManagedDirectoryKind>, GitBackendError> {
        let dot_git_path = path.join(".git");
        let dot_git = match std::fs::symlink_metadata(&dot_git_path) {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                // `git worktree add` writes `.git` first; without it git deleted halfway.
                return Ok(Some(ManagedDirectoryKind::RemovalLeftover));
            }
            Err(_) => return Ok(None),
        };
        if !dot_git.file_type().is_file() {
            return Ok(None);
        }
        let created_at = system_time_millis(dot_git.modified());
        let content = std::fs::read_to_string(&dot_git_path).unwrap_or_default();
        let Some(pointer) = parse_gitdir_pointer(&content) else {
            return Ok(None);
        };
        let pointer_path = Path::new(&pointer);
        let admin_dir = if pointer_path.is_absolute() {
            pointer_path.to_path_buf()
        } else {
            normalize_lexical(&path.join(pointer_path))
        };
        let admin = existence(&admin_dir);
        if admin == Existence::Missing {
            return Ok(Some(ManagedDirectoryKind::SourceMissing { created_at }));
        }
        if admin == Existence::Unknown {
            return Ok(None);
        }
        let Some(source) = self.resolve_source_repository(&path_string(path)).await? else {
            return Ok(None);
        };
        if !is_same_path(&source.checkout_root, path) {
            return Ok(None);
        }
        Ok(Some(ManagedDirectoryKind::Ok { source, created_at }))
    }

    async fn ensure_managed_root(&self) -> Result<PathBuf, GitBackendError> {
        let root = self.managed_root();
        std::fs::create_dir_all(&root).map_err(|error| {
            GitBackendError::Message(format!(
                "Failed to create managed worktree root {}: {error}",
                root.display()
            ))
        })?;
        #[cfg(target_os = "macos")]
        {
            let marker = root.join(crate::layout::MANAGED_WORKTREE_SPOTLIGHT_MARKER);
            if !marker.exists() {
                let _ = std::fs::write(&marker, "");
            }
        }
        Ok(real_path_or(&root))
    }

    fn allocate_bucket(
        &self,
        real_managed_root: &Path,
    ) -> Result<Option<PathBuf>, GitBackendError> {
        for _ in 0..MAX_BUCKET_ATTEMPTS {
            let uuid = uuid::Uuid::new_v4();
            let bytes = uuid.as_bytes();
            let bucket = format!("{:02x}{:02x}", bytes[0], bytes[1]);
            let bucket_dir = real_managed_root.join(bucket);
            match std::fs::create_dir(&bucket_dir) {
                Ok(()) => return Ok(Some(bucket_dir)),
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(error) => {
                    return Err(GitBackendError::Message(format!(
                        "Failed to allocate worktree bucket: {error}"
                    )));
                }
            }
        }
        Ok(None)
    }

    fn assert_no_symlink_parent(
        &self,
        worktree_root: &Path,
        relative_path: &str,
    ) -> Result<(), String> {
        let relative = Path::new(relative_path);
        let Some(parent) = relative.parent() else {
            return Ok(());
        };
        let mut current = worktree_root.to_path_buf();
        for component in parent.components() {
            match component {
                Component::Normal(segment) => {
                    current.push(segment);
                    match std::fs::symlink_metadata(&current) {
                        Ok(metadata) => {
                            if metadata.file_type().is_symlink() {
                                return Err("path passes through a symbolic link".to_owned());
                            }
                        }
                        Err(_) => return Ok(()),
                    }
                }
                Component::CurDir => {}
                _ => return Err("path escapes root".to_owned()),
            }
        }
        Ok(())
    }

    async fn copy_one(
        &self,
        source_root: &Path,
        worktree_root: &Path,
        relative_path: &str,
    ) -> Result<bool, WorktreeCopyError> {
        let from = safe_join_relative(source_root, relative_path)
            .map_err(|detail| WorktreeCopyError::new(relative_path, detail))?;
        let metadata = match std::fs::symlink_metadata(&from) {
            Ok(metadata) => metadata,
            Err(_) => return Ok(false),
        };
        // Symlinks themselves are never followed or copied; only regular files.
        if !metadata.file_type().is_file() {
            return Ok(false);
        }
        self.assert_no_symlink_parent(worktree_root, relative_path)
            .map_err(|detail| WorktreeCopyError::new(relative_path, detail))?;
        let to = safe_join_relative(worktree_root, relative_path)
            .map_err(|detail| WorktreeCopyError::new(relative_path, detail))?;
        if let Some(parent) = to.parent() {
            std::fs::create_dir_all(parent)
                .map_err(|error| WorktreeCopyError::new(relative_path, error.to_string()))?;
        }
        match std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&to)
        {
            Ok(mut target) => {
                let mut source = std::fs::File::open(&from)
                    .map_err(|error| WorktreeCopyError::new(relative_path, error.to_string()))?;
                std::io::copy(&mut source, &mut target)
                    .map_err(|error| WorktreeCopyError::new(relative_path, error.to_string()))?;
                Ok(true)
            }
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => Ok(false),
            Err(error) => Err(WorktreeCopyError::new(relative_path, error.to_string())),
        }
    }

    async fn list_included_ignored_files(
        &self,
        source_root: &Path,
    ) -> Result<Vec<String>, WorktreeCopyError> {
        if !path_exists(&source_root.join(WORKTREE_INCLUDE_FILE)) {
            return Ok(Vec::new());
        }
        let candidates = self
            .run_git(
                source_root,
                vec![
                    "ls-files".to_owned(),
                    "--others".to_owned(),
                    "--ignored".to_owned(),
                    format!("--exclude-from={WORKTREE_INCLUDE_FILE}"),
                    "-z".to_owned(),
                ],
                FILE_LIST_TIMEOUT_MS,
                FILE_LIST_OUTPUT_BYTES,
                Vec::new(),
                None,
            )
            .await
            .map_err(|error| WorktreeCopyError::new(WORKTREE_INCLUDE_FILE, error.message()))?;
        if !succeeded(&candidates) || candidates.output_truncated {
            return Err(WorktreeCopyError::new(
                WORKTREE_INCLUDE_FILE,
                stderr_detail(&candidates),
            ));
        }
        let paths: Vec<String> = candidates
            .stdout
            .split('\0')
            .filter(|path| !path.is_empty())
            .map(str::to_owned)
            .collect();
        let mut ignored: Vec<String> = Vec::new();
        for batch in paths.chunks(CHECK_IGNORE_BATCH) {
            // `git check-ignore -z` requires `--stdin` (which the hardened git runner
            // does not pipe), so ask for verbose output including non-matching entries.
            // With `--verbose --non-matching` git prints exactly one line per argument,
            // in argument order; unmatched entries start with the empty `::\t` prefix.
            // Unusual pathnames are C-quoted on a single line, keeping the mapping stable.
            let mut args = vec![
                "check-ignore".to_owned(),
                "-v".to_owned(),
                "-n".to_owned(),
                "--".to_owned(),
            ];
            args.extend(batch.iter().cloned());
            let checked = self
                .run_git(
                    source_root,
                    args,
                    DEFAULT_GIT_COMMAND_TIMEOUT_MS,
                    DEFAULT_GIT_OUTPUT_BYTES,
                    Vec::new(),
                    None,
                )
                .await
                .map_err(|error| WorktreeCopyError::new(WORKTREE_INCLUDE_FILE, error.message()))?;
            // exit 1 = none of this batch is ignored; any other non-zero is a real error.
            if checked.exit_code == Some(1) {
                continue;
            }
            if !succeeded(&checked) {
                return Err(WorktreeCopyError::new(
                    WORKTREE_INCLUDE_FILE,
                    stderr_detail(&checked),
                ));
            }
            let records: Vec<&str> = checked.stdout.lines().collect();
            if records.len() != batch.len() {
                return Err(WorktreeCopyError::new(
                    WORKTREE_INCLUDE_FILE,
                    "unexpected git check-ignore output",
                ));
            }
            for (path, record) in batch.iter().zip(records) {
                if !record.starts_with("::\t") {
                    ignored.push(path.clone());
                }
            }
        }
        Ok(ignored)
    }

    async fn copy_included_files(
        &self,
        source_root: &Path,
        worktree_root: &Path,
    ) -> Result<usize, WorktreeCopyError> {
        let paths = self.list_included_ignored_files(source_root).await?;
        let mut copied = 0usize;
        for relative_path in paths {
            if self
                .copy_one(source_root, worktree_root, &relative_path)
                .await?
            {
                copied += 1;
            }
        }
        Ok(copied)
    }

    async fn read_carried(&self, cwd: &Path, args: Vec<String>) -> Result<String, String> {
        let first = args.first().cloned().unwrap_or_default();
        let result = self
            .run_git(
                cwd,
                args,
                FILE_LIST_TIMEOUT_MS,
                FILE_LIST_OUTPUT_BYTES,
                Vec::new(),
                None,
            )
            .await
            .map_err(|error| error.message())?;
        if !succeeded(&result) || result.output_truncated {
            let detail = stderr_detail(&result);
            let detail = if detail.is_empty() {
                "output too large".to_owned()
            } else {
                detail
            };
            return Err(format!("git {first} failed: {detail}"));
        }
        Ok(result.stdout)
    }

    async fn read_carried_changes(
        &self,
        checkout_root: &Path,
        commit: &str,
    ) -> Result<CarriedChanges, String> {
        let staged = self
            .read_carried(
                checkout_root,
                vec![
                    "diff".to_owned(),
                    "--cached".to_owned(),
                    "--binary".to_owned(),
                    commit.to_owned(),
                ],
            )
            .await?;
        let unstaged = self
            .read_carried(
                checkout_root,
                vec!["diff".to_owned(), "--binary".to_owned()],
            )
            .await?;
        let staged_names = self
            .read_carried(
                checkout_root,
                vec![
                    "diff".to_owned(),
                    "--cached".to_owned(),
                    "--name-only".to_owned(),
                    "-z".to_owned(),
                    commit.to_owned(),
                ],
            )
            .await?;
        let unstaged_names = self
            .read_carried(
                checkout_root,
                vec!["diff".to_owned(), "--name-only".to_owned(), "-z".to_owned()],
            )
            .await?;
        let untracked_raw = self
            .read_carried(
                checkout_root,
                vec![
                    "ls-files".to_owned(),
                    "--others".to_owned(),
                    "--exclude-standard".to_owned(),
                    "-z".to_owned(),
                ],
            )
            .await?;
        let mut changed: HashSet<String> = HashSet::new();
        for name in staged_names.split('\0').chain(unstaged_names.split('\0')) {
            if !name.is_empty() {
                changed.insert(name.to_owned());
            }
        }
        let untracked: Vec<String> = untracked_raw
            .split('\0')
            .filter(|path| !path.is_empty())
            .map(str::to_owned)
            .collect();
        for path in &untracked {
            changed.insert(path.clone());
        }
        changed.remove("");
        Ok(CarriedChanges {
            staged,
            unstaged,
            untracked,
            count: changed.len(),
        })
    }

    async fn apply_patch(
        &self,
        bucket_dir: &Path,
        worktree_root: &Path,
        name: &str,
        patch: &str,
        extra_args: &[&str],
    ) -> Result<(), String> {
        if patch.is_empty() {
            return Ok(());
        }
        let file = bucket_dir.join(name);
        std::fs::write(&file, patch).map_err(|error| error.to_string())?;
        let mut args = vec!["apply".to_owned()];
        args.extend(extra_args.iter().map(|arg| (*arg).to_owned()));
        args.push("--binary".to_owned());
        args.push(file.to_string_lossy().into_owned());
        let result = self
            .run_git(
                worktree_root,
                args,
                DEFAULT_GIT_COMMAND_TIMEOUT_MS,
                DEFAULT_GIT_OUTPUT_BYTES,
                Vec::new(),
                None,
            )
            .await;
        let _ = std::fs::remove_file(&file);
        match result {
            Ok(result) if succeeded(&result) => Ok(()),
            Ok(result) => {
                let detail = stderr_detail(&result);
                let detail = if detail.is_empty() {
                    result
                        .exit_code
                        .map(|code| code.to_string())
                        .unwrap_or_else(|| "failed".to_owned())
                } else {
                    detail
                };
                Err(format!("git apply failed: {detail}"))
            }
            Err(error) => Err(format!("git apply failed: {}", error.message())),
        }
    }

    async fn apply_carried_changes(
        &self,
        checkout_root: &Path,
        bucket_dir: &Path,
        worktree_root: &Path,
        changes: &CarriedChanges,
    ) -> Result<(), String> {
        self.apply_patch(
            bucket_dir,
            worktree_root,
            CARRY_STAGED_PATCH,
            &changes.staged,
            &["--index"],
        )
        .await?;
        self.apply_patch(
            bucket_dir,
            worktree_root,
            CARRY_UNSTAGED_PATCH,
            &changes.unstaged,
            &[],
        )
        .await?;
        for relative_path in &changes.untracked {
            self.copy_one(checkout_root, worktree_root, relative_path)
                .await
                .map_err(|error| error.to_string())?;
        }
        Ok(())
    }

    async fn rollback(&self, source_root: &Path, bucket_dir: &Path, worktree_root: &Path) {
        let _ = self
            .run_git(
                source_root,
                vec![
                    "worktree".to_owned(),
                    "remove".to_owned(),
                    "--force".to_owned(),
                    path_string(worktree_root),
                ],
                WORKTREE_REMOVE_TIMEOUT_MS,
                DEFAULT_GIT_OUTPUT_BYTES,
                Vec::new(),
                None,
            )
            .await;
        let _ = std::fs::remove_dir_all(bucket_dir);
        let _ = self
            .run_git(
                source_root,
                vec!["worktree".to_owned(), "prune".to_owned()],
                DEFAULT_GIT_COMMAND_TIMEOUT_MS,
                DEFAULT_GIT_OUTPUT_BYTES,
                Vec::new(),
                None,
            )
            .await;
    }

    async fn create_inner(
        &self,
        request: &CreateManagedWorktreeRequest,
        options: &GitCreateOptions,
    ) -> Result<CreateManagedWorktreeResult, GitBackendError> {
        let emit = |text: &str| {
            if let Some(callback) = &options.on_output {
                callback(text);
            }
        };
        emit("[info] Starting worktree creation\n");
        let Some(source) = self.resolve_source_repository(&request.source_path).await? else {
            return Ok(failure(ManagedWorktreeErrorCode::NotRepository, None));
        };

        if request.carry_changes
            && request
                .start_ref
                .as_deref()
                .is_some_and(|value| !value.trim().is_empty())
        {
            return Ok(failure(ManagedWorktreeErrorCode::InvalidStartRef, None));
        }
        let start_ref = request
            .start_ref
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .unwrap_or("HEAD")
            .to_owned();
        let resolved = self
            .run_git(
                &source.checkout_root,
                vec![
                    "rev-parse".to_owned(),
                    "--verify".to_owned(),
                    "--quiet".to_owned(),
                    "--end-of-options".to_owned(),
                    format!("{start_ref}^{{commit}}"),
                ],
                DEFAULT_GIT_COMMAND_TIMEOUT_MS,
                DEFAULT_GIT_OUTPUT_BYTES,
                Vec::new(),
                None,
            )
            .await?;
        let mut commit = resolved.stdout.trim().to_owned();
        if !succeeded(&resolved) || commit.is_empty() {
            if start_ref != "HEAD" || !source.relative_cwd.as_os_str().is_empty() {
                return Ok(failure(
                    ManagedWorktreeErrorCode::InvalidStartRef,
                    Some(start_ref),
                ));
            }
            let branch_result = self
                .run_git(
                    &source.checkout_root,
                    vec![
                        "symbolic-ref".to_owned(),
                        "--quiet".to_owned(),
                        "HEAD".to_owned(),
                    ],
                    DEFAULT_GIT_COMMAND_TIMEOUT_MS,
                    DEFAULT_GIT_OUTPUT_BYTES,
                    Vec::new(),
                    None,
                )
                .await?;
            let branch = branch_result.stdout.trim().to_owned();
            let refs = self
                .run_git(
                    &source.checkout_root,
                    vec![
                        "for-each-ref".to_owned(),
                        "--count=1".to_owned(),
                        "--format=%(refname)".to_owned(),
                    ],
                    DEFAULT_GIT_COMMAND_TIMEOUT_MS,
                    DEFAULT_GIT_OUTPUT_BYTES,
                    Vec::new(),
                    None,
                )
                .await?;
            if !branch.starts_with("refs/heads/")
                || !succeeded(&refs)
                || !refs.stdout.trim().is_empty()
            {
                return Ok(failure(
                    ManagedWorktreeErrorCode::InvalidStartRef,
                    Some(start_ref),
                ));
            }
            if request.initialize_branch.as_deref() != Some(branch.as_str()) {
                return Ok(CreateManagedWorktreeResult::Err {
                    error: ManagedWorktreeError::new(ManagedWorktreeErrorCode::UnbornHead)
                        .with_unborn_branch(branch),
                });
            }
            // Build an empty root tree without touching the index. Compare-and-set the named
            // ref so a concurrent first commit is never overwritten or given an empty child.
            let tree = self
                .run_git(
                    &source.checkout_root,
                    vec!["mktree".to_owned()],
                    DEFAULT_GIT_COMMAND_TIMEOUT_MS,
                    DEFAULT_GIT_OUTPUT_BYTES,
                    Vec::new(),
                    None,
                )
                .await?;
            if !succeeded(&tree) {
                return Ok(failure(
                    ManagedWorktreeErrorCode::GitFailed,
                    Some(stderr_detail(&tree)),
                ));
            }
            let configured_only = ["-c".to_owned(), "user.useConfigOnly=true".to_owned()];
            let mut env: Vec<(String, String)> = Vec::new();
            for role in ["AUTHOR", "COMMITTER"] {
                let mut args = configured_only.to_vec();
                args.push("var".to_owned());
                args.push(format!("GIT_{role}_IDENT"));
                let ident = self
                    .run_git(
                        &source.checkout_root,
                        args,
                        DEFAULT_GIT_COMMAND_TIMEOUT_MS,
                        DEFAULT_GIT_OUTPUT_BYTES,
                        Vec::new(),
                        None,
                    )
                    .await?;
                if succeeded(&ident) {
                    continue;
                }
                if ident.exit_code != Some(128) || ident.timed_out {
                    return Ok(failure(
                        ManagedWorktreeErrorCode::GitFailed,
                        Some(stderr_detail(&ident)),
                    ));
                }
                env.push((format!("GIT_{role}_NAME"), "WitCode".to_owned()));
                env.push((
                    format!("GIT_{role}_EMAIL"),
                    "witcode@users.invalid".to_owned(),
                ));
            }
            let mut root_args = configured_only.to_vec();
            root_args.extend([
                "commit-tree".to_owned(),
                tree.stdout.trim().to_owned(),
                "-m".to_owned(),
                "Initial commit".to_owned(),
            ]);
            let root = self
                .run_git(
                    &source.checkout_root,
                    root_args,
                    DEFAULT_GIT_COMMAND_TIMEOUT_MS,
                    DEFAULT_GIT_OUTPUT_BYTES,
                    env,
                    None,
                )
                .await?;
            if !succeeded(&root) {
                return Ok(failure(
                    ManagedWorktreeErrorCode::GitFailed,
                    Some(stderr_detail(&root)),
                ));
            }
            commit = root.stdout.trim().to_owned();
            let update = self
                .run_git(
                    &source.checkout_root,
                    vec![
                        "update-ref".to_owned(),
                        "-m".to_owned(),
                        "Initial commit".to_owned(),
                        branch,
                        commit.clone(),
                        String::new(),
                    ],
                    DEFAULT_GIT_COMMAND_TIMEOUT_MS,
                    DEFAULT_GIT_OUTPUT_BYTES,
                    Vec::new(),
                    None,
                )
                .await?;
            if !succeeded(&update) {
                return Ok(failure(
                    ManagedWorktreeErrorCode::GitFailed,
                    Some(stderr_detail(&update)),
                ));
            }
            emit("[info] Created empty initial commit\n");
        }

        if !source.relative_cwd.as_os_str().is_empty() {
            let relative_git = normalize_git_path(&path_string(&source.relative_cwd));
            let tree_path = format!("{commit}:{relative_git}");
            let kind = self
                .run_git(
                    &source.checkout_root,
                    vec!["cat-file".to_owned(), "-t".to_owned(), tree_path],
                    DEFAULT_GIT_COMMAND_TIMEOUT_MS,
                    DEFAULT_GIT_OUTPUT_BYTES,
                    Vec::new(),
                    None,
                )
                .await?;
            if !succeeded(&kind) || kind.stdout.trim() != "tree" {
                return Ok(failure(
                    ManagedWorktreeErrorCode::StartRefMissingSubdir,
                    Some(path_string(&source.relative_cwd)),
                ));
            }
        }

        // Snapshot uncommitted changes before checkout (later parent edits are not carried).
        let carried = if request.carry_changes {
            match self
                .read_carried_changes(&source.checkout_root, &commit)
                .await
            {
                Ok(changes) => Some(changes),
                Err(detail) => {
                    emit(&format!(
                        "[error] Failed to read uncommitted changes: {detail}\n"
                    ));
                    return Ok(failure(ManagedWorktreeErrorCode::CarryFailed, Some(detail)));
                }
            }
        } else {
            None
        };

        let real_managed_root = self.ensure_managed_root().await?;
        let Some(bucket_dir) = self.allocate_bucket(&real_managed_root)? else {
            return Ok(failure(ManagedWorktreeErrorCode::BucketExhausted, None));
        };
        let directory_name = managed_worktree_directory_name(&source.source_root);
        // Defense in depth: the directory name must be a single safe path component.
        if directory_name.is_empty()
            || directory_name == "."
            || directory_name == ".."
            || directory_name.contains(['/', '\\'])
        {
            let _ = std::fs::remove_dir_all(&bucket_dir);
            return Ok(failure(
                ManagedWorktreeErrorCode::GitFailed,
                Some("invalid worktree directory name".to_owned()),
            ));
        }
        let worktree_root = bucket_dir.join(&directory_name);
        if !is_path_inside(&real_managed_root, &worktree_root)
            || is_same_path(&real_managed_root, &worktree_root)
        {
            let _ = std::fs::remove_dir_all(&bucket_dir);
            return Ok(failure(
                ManagedWorktreeErrorCode::GitFailed,
                Some("worktree path escapes managed root".to_owned()),
            ));
        }
        if let Some(callback) = &options.on_path_allocated {
            callback(&path_string(&worktree_root));
        }

        let added = self
            .run_git(
                &source.checkout_root,
                vec![
                    "worktree".to_owned(),
                    "add".to_owned(),
                    "--detach".to_owned(),
                    path_string(&worktree_root),
                    commit.clone(),
                ],
                WORKTREE_ADD_TIMEOUT_MS,
                DEFAULT_GIT_OUTPUT_BYTES,
                Vec::new(),
                options.on_output.as_deref(),
            )
            .await?;
        if !succeeded(&added) {
            // Roll back only this bucket, then prune any half-written git registration.
            let _ = std::fs::remove_dir_all(&bucket_dir);
            let _ = self
                .run_git(
                    &source.source_root,
                    vec!["worktree".to_owned(), "prune".to_owned()],
                    DEFAULT_GIT_COMMAND_TIMEOUT_MS,
                    DEFAULT_GIT_OUTPUT_BYTES,
                    Vec::new(),
                    None,
                )
                .await;
            tracing::warn!(
                source = %source.source_root.display(),
                bucket = %bucket_dir.file_name().and_then(|name| name.to_str()).unwrap_or(""),
                "git worktree add failed"
            );
            return Ok(failure(
                ManagedWorktreeErrorCode::GitFailed,
                Some(stderr_detail(&added)),
            ));
        }

        let real_worktree_root = real_path_or(&worktree_root);
        let layout_ok = parse_managed_worktree_path(&real_managed_root, &real_worktree_root)
            .map(|parts| parts.relative_path.is_empty())
            .unwrap_or(false);
        if !layout_ok {
            self.rollback(&source.source_root, &bucket_dir, &real_worktree_root)
                .await;
            return Ok(failure(
                ManagedWorktreeErrorCode::GitFailed,
                Some("worktree path escapes managed root".to_owned()),
            ));
        }
        emit(&format!(
            "Worktree created at {}\n",
            path_string(&real_worktree_root)
        ));
        if let Some(changes) = &carried {
            if let Err(detail) = self
                .apply_carried_changes(
                    &source.checkout_root,
                    &bucket_dir,
                    &real_worktree_root,
                    changes,
                )
                .await
            {
                emit(&format!(
                    "[error] Failed to carry uncommitted changes: {detail}\n"
                ));
                self.rollback(&source.source_root, &bucket_dir, &real_worktree_root)
                    .await;
                return Ok(failure(ManagedWorktreeErrorCode::CarryFailed, Some(detail)));
            }
            emit(&format!(
                "Carried {} changed {} from {}\n",
                changes.count,
                if changes.count == 1 { "file" } else { "files" },
                path_string(&source.checkout_root)
            ));
        }
        match self
            .copy_included_files(&source.source_root, &real_worktree_root)
            .await
        {
            Ok(copied) => {
                if copied > 0 {
                    emit(&format!(
                        "Copied {copied} {} from {WORKTREE_INCLUDE_FILE}\n",
                        if copied == 1 { "file" } else { "files" }
                    ));
                }
            }
            Err(error) => {
                let detail = error.to_string();
                emit(&format!("[error] Failed to copy {detail}\n"));
                self.rollback(&source.source_root, &bucket_dir, &real_worktree_root)
                    .await;
                return Ok(failure(ManagedWorktreeErrorCode::CopyFailed, Some(detail)));
            }
        }
        let cwd = if source.relative_cwd.as_os_str().is_empty() {
            real_worktree_root.clone()
        } else {
            let cwd_path = real_worktree_root.join(&source.relative_cwd);
            if !is_path_inside(&real_worktree_root, &cwd_path) {
                self.rollback(&source.source_root, &bucket_dir, &real_worktree_root)
                    .await;
                return Ok(failure(
                    ManagedWorktreeErrorCode::GitFailed,
                    Some("task cwd escapes worktree root".to_owned()),
                ));
            }
            cwd_path
        };
        let bucket = bucket_dir
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_default();
        tracing::info!(
            source = %source.source_root.display(),
            path = %real_worktree_root.display(),
            "managed worktree created"
        );
        Ok(CreateManagedWorktreeResult::Ok {
            worktree: CreatedManagedWorktree {
                path: path_string(&real_worktree_root),
                bucket,
                source_root: path_string(&source.source_root),
                head: commit,
            },
            cwd: path_string(&cwd),
        })
    }

    async fn resolve_managed_worktree_inner(
        &self,
        path: &str,
    ) -> Result<Option<ResolvedManagedWorktree>, GitBackendError> {
        let root = self.managed_root();
        if !path_exists(&root) {
            return Ok(None);
        }
        let candidate = real_path_or(Path::new(path));
        let Some(parts) = parse_managed_worktree_path(&real_path_or(&root), &candidate) else {
            return Ok(None);
        };
        if !path_exists(&parts.worktree_root) {
            return Ok(None);
        }
        let Some(source) = self
            .resolve_source_repository(&path_string(&parts.worktree_root))
            .await?
        else {
            return Ok(None);
        };
        if !is_same_path(&source.checkout_root, &parts.worktree_root) {
            return Ok(None);
        }
        let records = self
            .list_porcelain(&source.source_root)
            .await?
            .unwrap_or_default();
        let mut registered = false;
        for record in &records {
            let registered_path = real_path_or(Path::new(&record.path));
            if is_same_path(&registered_path, &parts.worktree_root) {
                registered = true;
                break;
            }
        }
        if !registered {
            return Ok(None);
        }
        Ok(Some(ResolvedManagedWorktree {
            worktree_root: path_string(&parts.worktree_root),
            source_root: path_string(&source.source_root),
        }))
    }

    async fn resolve_orphan_worktree_inner(
        &self,
        path: &str,
    ) -> Result<Option<ResolvedOrphanWorktree>, GitBackendError> {
        let metadata = match std::fs::symlink_metadata(Path::new(path)) {
            Ok(metadata) => metadata,
            Err(_) => return Ok(None),
        };
        if !metadata.file_type().is_dir() {
            return Ok(None);
        }
        let root = self.managed_root();
        let candidate = real_path_or(Path::new(path));
        let Some(parts) = parse_managed_worktree_path(&real_path_or(&root), &candidate) else {
            return Ok(None);
        };
        if !parts.relative_path.is_empty() {
            return Ok(None);
        }
        let kind = self
            .classify_managed_directory(&parts.worktree_root)
            .await?;
        match kind {
            Some(ManagedDirectoryKind::SourceMissing { .. }) => Ok(Some(ResolvedOrphanWorktree {
                worktree_root: path_string(&parts.worktree_root),
                state: ManagedWorktreeState::SourceMissing,
            })),
            Some(ManagedDirectoryKind::RemovalLeftover) => Ok(Some(ResolvedOrphanWorktree {
                worktree_root: path_string(&parts.worktree_root),
                state: ManagedWorktreeState::RemovalLeftover,
            })),
            _ => Ok(None),
        }
    }

    async fn remove_inner(
        &self,
        request: &RemoveManagedWorktreeRequest,
    ) -> Result<RemoveManagedWorktreeResult, GitBackendError> {
        let managed = self.resolve_managed_worktree_inner(&request.path).await?;
        let Some(managed) = managed else {
            if request.expected_source_missing == Some(false) {
                return Ok(remove_failure(ManagedWorktreeErrorCode::NotManaged, None));
            }
            return self.remove_orphan_inner(request).await;
        };
        if request.expected_source_missing == Some(true) {
            return Ok(remove_failure(ManagedWorktreeErrorCode::NotManaged, None));
        }
        if !is_same_path(
            Path::new(&managed.worktree_root),
            &real_path_or(Path::new(&request.path)),
        ) {
            return Ok(remove_failure(ManagedWorktreeErrorCode::NotManaged, None));
        }
        if !request.force {
            let status = self
                .run_git(
                    Path::new(&managed.worktree_root),
                    vec![
                        "status".to_owned(),
                        "--porcelain".to_owned(),
                        "-z".to_owned(),
                        "--untracked-files=normal".to_owned(),
                    ],
                    DEFAULT_GIT_COMMAND_TIMEOUT_MS,
                    DEFAULT_GIT_OUTPUT_BYTES,
                    Vec::new(),
                    None,
                )
                .await?;
            if !succeeded(&status) {
                return Ok(remove_failure(
                    ManagedWorktreeErrorCode::GitFailed,
                    Some(stderr_detail(&status)),
                ));
            }
            if !status.stdout.is_empty() {
                return Ok(remove_failure(
                    ManagedWorktreeErrorCode::WorktreeDirty,
                    None,
                ));
            }
        }
        let mut args = vec!["worktree".to_owned(), "remove".to_owned()];
        if request.force {
            args.push("--force".to_owned());
        }
        args.push(managed.worktree_root.clone());
        let removed = self
            .run_git(
                Path::new(&managed.source_root),
                args,
                WORKTREE_REMOVE_TIMEOUT_MS,
                DEFAULT_GIT_OUTPUT_BYTES,
                Vec::new(),
                None,
            )
            .await?;
        if !succeeded(&removed) {
            let git_detail = stderr_detail(&removed);
            // Windows: after git has already deleted the worktree content and
            // its git-side registration, the final `rmdir` can fail on a
            // transient handle (`Permission denied`), leaving an empty
            // directory that every scan lists as a removal leftover forever.
            // Only an empty residue is ever cleaned; pruning then removes a
            // half-deleted registration so the scan converges. If anything is
            // left behind, the original git failure is reported.
            if let Err(detail) =
                cleanup_removed_worktree_root(Path::new(&managed.worktree_root)).await
            {
                let detail = if git_detail.is_empty() {
                    detail
                } else {
                    format!("{git_detail}; {detail}")
                };
                tracing::warn!(
                    source = %managed.source_root,
                    path = %managed.worktree_root,
                    detail = %detail,
                    "git failed to remove the worktree and its directory could not be cleaned"
                );
                return Ok(remove_failure(
                    ManagedWorktreeErrorCode::GitFailed,
                    Some(detail),
                ));
            }
            let _ = self
                .run_git(
                    Path::new(&managed.source_root),
                    vec!["worktree".to_owned(), "prune".to_owned()],
                    DEFAULT_GIT_COMMAND_TIMEOUT_MS,
                    DEFAULT_GIT_OUTPUT_BYTES,
                    Vec::new(),
                    None,
                )
                .await;
            let still_registered =
                match self.list_porcelain(Path::new(&managed.source_root)).await? {
                    Some(records) => records.iter().any(|record| {
                        is_same_path(Path::new(&record.path), Path::new(&managed.worktree_root))
                    }),
                    // Cannot confirm the registration state: fail closed.
                    None => true,
                };
            if still_registered {
                let detail = if git_detail.is_empty() {
                    "worktree registration is still present after cleanup".to_owned()
                } else {
                    format!("{git_detail}; worktree registration is still present after cleanup")
                };
                return Ok(remove_failure(
                    ManagedWorktreeErrorCode::RemoveFailed,
                    Some(detail),
                ));
            }
            tracing::warn!(
                source = %managed.source_root,
                path = %managed.worktree_root,
                stderr = %git_detail,
                "git reported a removal failure after deleting the registration; cleaned the empty residue"
            );
            if let Some(parent) = Path::new(&managed.worktree_root).parent() {
                let _ = std::fs::remove_dir(parent);
            }
            return Ok(RemoveManagedWorktreeResult::Ok);
        }
        // `git worktree remove` can report success while leaving an empty
        // directory behind on Windows; fail closed if the residue cannot be
        // cleaned instead of letting the scan list a permanent leftover.
        if let Err(detail) = cleanup_removed_worktree_root(Path::new(&managed.worktree_root)).await
        {
            tracing::warn!(
                source = %managed.source_root,
                path = %managed.worktree_root,
                detail = %detail,
                "git removed the worktree registration but its directory is still present"
            );
            return Ok(remove_failure(
                ManagedWorktreeErrorCode::RemoveFailed,
                Some(detail),
            ));
        }
        // Bucket holds one worktree; only remove it when empty (leave evidence otherwise).
        if let Some(parent) = Path::new(&managed.worktree_root).parent() {
            let _ = std::fs::remove_dir(parent);
        }
        tracing::info!(
            source = %managed.source_root,
            path = %managed.worktree_root,
            "managed worktree removed"
        );
        Ok(RemoveManagedWorktreeResult::Ok)
    }

    async fn remove_orphan_inner(
        &self,
        request: &RemoveManagedWorktreeRequest,
    ) -> Result<RemoveManagedWorktreeResult, GitBackendError> {
        let Some(target) = self.resolve_orphan_worktree_inner(&request.path).await? else {
            return Ok(remove_failure(ManagedWorktreeErrorCode::NotManaged, None));
        };
        // `remove_dir_all` can fail halfway on Windows; whatever it left must
        // be gone as well. The cleanup only deletes an empty directory and
        // reports anything else as a failed removal instead of a silent
        // residue.
        let remove_error = std::fs::remove_dir_all(&target.worktree_root).err();
        if let Err(detail) = cleanup_removed_worktree_root(Path::new(&target.worktree_root)).await {
            let detail = match remove_error {
                Some(error) => format!("{error}; {detail}"),
                None => detail,
            };
            tracing::warn!(
                path = %target.worktree_root,
                detail = %detail,
                "orphan managed worktree directory is still present after removal"
            );
            return Ok(remove_failure(
                ManagedWorktreeErrorCode::RemoveFailed,
                Some(detail),
            ));
        }
        if let Some(error) = remove_error {
            tracing::warn!(
                path = %target.worktree_root,
                error = %error,
                "remove_dir_all partially failed but the orphan directory is now gone"
            );
        }
        if let Some(parent) = Path::new(&target.worktree_root).parent() {
            let _ = std::fs::remove_dir(parent);
        }
        tracing::info!(
            state = target.state.as_str(),
            path = %target.worktree_root,
            "orphan managed worktree removed"
        );
        Ok(RemoveManagedWorktreeResult::Ok)
    }
}

impl WorktreeGitBackend for NativeGitWorktreeBackend {
    fn scan<'a>(
        &'a self,
        source_paths: &'a [String],
    ) -> BoxFuture<'a, Result<Vec<ManagedWorktreeInfo>, GitBackendError>> {
        Box::pin(async move {
            let real_managed_root = real_path_or(&self.managed_root());
            let directories = Self::list_managed_directories(&real_managed_root);
            let mut kinds: Vec<Option<ManagedDirectoryKind>> =
                Vec::with_capacity(directories.len());
            for directory in &directories {
                kinds.push(self.classify_managed_directory(&directory.path).await?);
            }
            let mut source_roots: Vec<PathBuf> = Vec::new();
            let push_source_root = |root: PathBuf, list: &mut Vec<PathBuf>| {
                if !list.iter().any(|existing| is_same_path(existing, &root)) {
                    list.push(root);
                }
            };
            for kind in &kinds {
                if let Some(ManagedDirectoryKind::Ok { source, .. }) = kind {
                    push_source_root(source.source_root.clone(), &mut source_roots);
                }
            }
            for path in source_paths {
                if !path_exists(Path::new(path)) {
                    continue;
                }
                if let Some(source) = self.resolve_source_repository(path).await? {
                    push_source_root(source.source_root, &mut source_roots);
                }
            }
            let mut registrations: Vec<(PathBuf, Vec<(PorcelainWorktree, PathBuf)>)> = Vec::new();
            for source_root in &source_roots {
                let records = self.list_porcelain(source_root).await?.unwrap_or_default();
                let mut mapped = Vec::with_capacity(records.len());
                for record in records {
                    let real_path = real_path_or(Path::new(&record.path));
                    mapped.push((record, real_path));
                }
                registrations.push((source_root.clone(), mapped));
            }
            let mut worktrees: Vec<ManagedWorktreeInfo> = Vec::new();
            for (directory, kind) in directories.iter().zip(kinds.iter()) {
                let Some(kind) = kind else {
                    continue;
                };
                let base = (
                    path_string(&directory.path),
                    directory.bucket.clone(),
                    directory.name.clone(),
                );
                match kind {
                    ManagedDirectoryKind::Ok { source, created_at } => {
                        let Some((_, records)) = registrations
                            .iter()
                            .find(|(root, _)| is_same_path(root, &source.source_root))
                        else {
                            continue;
                        };
                        let Some((record, _)) = records
                            .iter()
                            .find(|(_, real_path)| is_same_path(real_path, &directory.path))
                        else {
                            continue;
                        };
                        let dirty = self.is_dirty(&path_string(&directory.path)).await?;
                        let subject = self.commit_subject(&directory.path).await?;
                        worktrees.push(ManagedWorktreeInfo {
                            path: base.0,
                            bucket: base.1,
                            name: base.2,
                            source_root: Some(path_string(&source.source_root)),
                            state: ManagedWorktreeState::Ok,
                            head: record.head.clone(),
                            branch_name: record.branch_name.clone(),
                            commit_subject: subject,
                            dirty,
                            created_at: *created_at,
                        });
                    }
                    ManagedDirectoryKind::SourceMissing { created_at } => {
                        worktrees.push(ManagedWorktreeInfo {
                            path: base.0,
                            bucket: base.1,
                            name: base.2,
                            source_root: None,
                            state: ManagedWorktreeState::SourceMissing,
                            head: None,
                            branch_name: None,
                            commit_subject: None,
                            dirty: None,
                            created_at: *created_at,
                        });
                    }
                    ManagedDirectoryKind::RemovalLeftover => {
                        worktrees.push(ManagedWorktreeInfo {
                            path: base.0,
                            bucket: base.1,
                            name: base.2,
                            source_root: None,
                            state: ManagedWorktreeState::RemovalLeftover,
                            head: None,
                            branch_name: None,
                            commit_subject: None,
                            dirty: None,
                            created_at: None,
                        });
                    }
                }
            }
            for (source_root, records) in &registrations {
                for (record, real_path) in records {
                    if record.bare || !record.prunable {
                        continue;
                    }
                    // Only accept the <root>/<bucket>/<name> root itself.
                    let Some(parts) = parse_managed_worktree_path(&real_managed_root, real_path)
                    else {
                        continue;
                    };
                    if !parts.relative_path.is_empty() {
                        continue;
                    }
                    if worktrees
                        .iter()
                        .any(|entry| is_same_path(Path::new(&entry.path), &parts.worktree_root))
                    {
                        continue;
                    }
                    worktrees.push(ManagedWorktreeInfo {
                        path: path_string(&parts.worktree_root),
                        bucket: parts.bucket,
                        name: parts.name,
                        source_root: Some(path_string(source_root)),
                        state: ManagedWorktreeState::Missing,
                        head: None,
                        branch_name: None,
                        commit_subject: None,
                        dirty: None,
                        created_at: None,
                    });
                }
            }
            Ok(worktrees)
        })
    }

    fn create<'a>(
        &'a self,
        request: &'a CreateManagedWorktreeRequest,
        options: &'a GitCreateOptions,
    ) -> BoxFuture<'a, Result<CreateManagedWorktreeResult, GitBackendError>> {
        Box::pin(async move { self.create_inner(request, options).await })
    }

    fn remove<'a>(
        &'a self,
        request: &'a RemoveManagedWorktreeRequest,
    ) -> BoxFuture<'a, Result<RemoveManagedWorktreeResult, GitBackendError>> {
        Box::pin(async move { self.remove_inner(request).await })
    }

    fn prune<'a>(
        &'a self,
        request: &'a PruneWorktreesRequest,
    ) -> BoxFuture<'a, Result<(), GitBackendError>> {
        Box::pin(async move {
            let Some(source) = self.resolve_source_repository(&request.source_path).await? else {
                return Ok(());
            };
            let _ = self
                .run_git(
                    &source.source_root,
                    vec!["worktree".to_owned(), "prune".to_owned()],
                    DEFAULT_GIT_COMMAND_TIMEOUT_MS,
                    DEFAULT_GIT_OUTPUT_BYTES,
                    Vec::new(),
                    None,
                )
                .await?;
            Ok(())
        })
    }

    fn list_start_refs<'a>(
        &'a self,
        source_path: &'a str,
    ) -> BoxFuture<'a, Result<Option<ManagedWorktreeStartRefs>, GitBackendError>> {
        Box::pin(async move {
            let Some(source) = self.resolve_source_repository(source_path).await? else {
                return Ok(None);
            };
            let head_result = self
                .run_git(
                    &source.checkout_root,
                    vec![
                        "rev-parse".to_owned(),
                        "--verify".to_owned(),
                        "--quiet".to_owned(),
                        "HEAD".to_owned(),
                    ],
                    DEFAULT_GIT_COMMAND_TIMEOUT_MS,
                    DEFAULT_GIT_OUTPUT_BYTES,
                    Vec::new(),
                    None,
                )
                .await?;
            let branch_result = self
                .run_git(
                    &source.checkout_root,
                    vec![
                        "symbolic-ref".to_owned(),
                        "--quiet".to_owned(),
                        "--short".to_owned(),
                        "HEAD".to_owned(),
                    ],
                    DEFAULT_GIT_COMMAND_TIMEOUT_MS,
                    DEFAULT_GIT_OUTPUT_BYTES,
                    Vec::new(),
                    None,
                )
                .await?;
            let refs_result = self
                .run_git(
                    &source.checkout_root,
                    vec![
                        "for-each-ref".to_owned(),
                        "--format=%(refname)".to_owned(),
                        "refs/heads".to_owned(),
                        "refs/remotes".to_owned(),
                    ],
                    DEFAULT_GIT_COMMAND_TIMEOUT_MS,
                    DEFAULT_GIT_OUTPUT_BYTES,
                    Vec::new(),
                    None,
                )
                .await?;
            let sha = if succeeded(&head_result) {
                head_result.stdout.trim().to_owned()
            } else {
                String::new()
            };
            let mut local_branches = Vec::new();
            let mut remote_branches = Vec::new();
            if succeeded(&refs_result) {
                for reference in refs_result.stdout.lines().filter(|line| !line.is_empty()) {
                    if let Some(rest) = reference.strip_prefix("refs/heads/") {
                        local_branches.push(rest.to_owned());
                    } else if let Some(rest) = reference.strip_prefix("refs/remotes/") {
                        if !rest.ends_with("/HEAD") {
                            remote_branches.push(rest.to_owned());
                        }
                    }
                }
            }
            let head = if sha.is_empty() {
                None
            } else {
                let branch_name = if succeeded(&branch_result) {
                    let name = branch_result.stdout.trim();
                    if name.is_empty() {
                        None
                    } else {
                        Some(name.to_owned())
                    }
                } else {
                    None
                };
                Some(ManagedWorktreeStartRefHead { sha, branch_name })
            };
            Ok(Some(ManagedWorktreeStartRefs {
                head,
                local_branches,
                remote_branches,
            }))
        })
    }

    fn is_dirty<'a>(
        &'a self,
        worktree_root: &'a str,
    ) -> BoxFuture<'a, Result<Option<bool>, GitBackendError>> {
        Box::pin(async move {
            let status = self
                .run_git(
                    Path::new(worktree_root),
                    vec![
                        "status".to_owned(),
                        "--porcelain".to_owned(),
                        "-z".to_owned(),
                        "--untracked-files=normal".to_owned(),
                    ],
                    DEFAULT_GIT_COMMAND_TIMEOUT_MS,
                    DEFAULT_GIT_OUTPUT_BYTES,
                    Vec::new(),
                    None,
                )
                .await?;
            if succeeded(&status) {
                Ok(Some(!status.stdout.is_empty()))
            } else {
                Ok(None)
            }
        })
    }

    fn resolve_managed_worktree<'a>(
        &'a self,
        path: &'a str,
    ) -> BoxFuture<'a, Result<Option<ResolvedManagedWorktree>, GitBackendError>> {
        Box::pin(async move { self.resolve_managed_worktree_inner(path).await })
    }

    fn resolve_orphan_worktree<'a>(
        &'a self,
        path: &'a str,
    ) -> BoxFuture<'a, Result<Option<ResolvedOrphanWorktree>, GitBackendError>> {
        Box::pin(async move { self.resolve_orphan_worktree_inner(path).await })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_root(label: &str) -> PathBuf {
        let mut path = std::env::temp_dir();
        path.push(format!(
            "witcode-worktrees-git-backend-{label}-{}-{}",
            std::process::id(),
            uuid::Uuid::new_v4()
        ));
        std::fs::create_dir_all(&path).expect("create temp root");
        path
    }

    #[tokio::test]
    async fn cleanup_removed_worktree_root_removes_empty_leftover() {
        let root = temp_root("cleanup-empty");
        let worktree_root = root.join("0a0b").join("repo");
        std::fs::create_dir_all(&worktree_root).unwrap();
        cleanup_removed_worktree_root(&worktree_root)
            .await
            .expect("empty leftover must be removed");
        assert!(!worktree_root.exists());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn cleanup_removed_worktree_root_keeps_non_empty_residue() {
        let root = temp_root("cleanup-non-empty");
        let worktree_root = root.join("0a0b").join("repo");
        std::fs::create_dir_all(&worktree_root).unwrap();
        std::fs::write(worktree_root.join("leftover.txt"), "leftover").unwrap();
        let error = cleanup_removed_worktree_root(&worktree_root)
            .await
            .expect_err("non-empty residue must not be deleted");
        assert!(error.contains("still contains files"), "{error}");
        assert!(worktree_root.join("leftover.txt").is_file());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn cleanup_removed_worktree_root_accepts_missing_directory() {
        let root = temp_root("cleanup-missing");
        cleanup_removed_worktree_root(&root.join("0a0b").join("repo"))
            .await
            .expect("missing directory is already clean");
        let _ = std::fs::remove_dir_all(&root);
    }
}
