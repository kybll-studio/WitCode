//! Git CLI repository operations.
//!
//! Ports `packages/services/src/git/repo/gitCliRepo.ts`,
//! `gitCliHelpers.ts` and the service-level change/branch-comparison
//! projections from `gitService.ts`.

use std::collections::HashSet;
use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

use witcode_rpc::Error;

use crate::command::{GitCommandProvider, GitCommandResult, GitRunOptions};
use crate::config::{
    is_absolute_path_str, is_path_in_workspace_scope, normalize_git_path, normalize_input_path,
    normalize_workspace_in_repo_path, resolve_native, to_absolute_path, to_literal_pathspec,
    to_workspace_pathspec, to_workspace_relative_git_path, DEFAULT_GIT_COMMAND_TIMEOUT_MS,
    DEFAULT_GIT_DIFF_BYTES, DEFAULT_GIT_DIFF_TIMEOUT_MS, DEFAULT_GIT_OUTPUT_BYTES,
    DEFAULT_GIT_PUSH_OUTPUT_BYTES, DEFAULT_GIT_PUSH_TIMEOUT_MS, GIT_UNTRACKED_STAT_MAX_BYTES,
};
use crate::error::plain_error;
use crate::ordered::OrderedMap;
use crate::parse::{
    drop_incomplete_numstat_record, ensure_git_command_succeeded, infer_kind_from_numstat,
    is_missing_working_directory_result, is_not_repository_result, parse_branch_ref_records,
    parse_git_branch_mutation_issues, parse_git_config_value, parse_git_graph_records,
    parse_numstat, parse_shortstat, parse_status_porcelain, to_invalid_branch_name_issue,
    to_result_message, GitStatusEntry, LineStat, ParsedStatus,
};
use crate::types::{
    GitBranchComparison, GitBranchComparisonFailure, GitBranchComparisonTotal,
    GitBranchComparisonTruncation, GitBranchMutationAction, GitBranchMutationIssue,
    GitBranchMutationIssueCode, GitBranchMutationResult, GitChangeKind, GitChangeSectionId,
    GitCommitGraphCommit, GitCommitGraphResult, GitDiffAvailability, GitDiffQuery, GitDiffResult,
    GitFileChange, GitHeadRefType, GitIdentity, GitLocalBranchListResult, GitPushResult,
    GitRepositoryAutoRefreshWatchPath, GitRepositorySummary, GitWorkspaceRepositoryInfo,
    GitWorkspaceRepositoryKind,
};

const GIT_OPERATION_MARKERS: [&str; 7] = [
    "MERGE_HEAD",
    "CHERRY_PICK_HEAD",
    "REVERT_HEAD",
    "REBASE_HEAD",
    "rebase-merge",
    "rebase-apply",
    "BISECT_LOG",
];
const DEFAULT_GIT_GRAPH_MAX_COUNT: i64 = 100;
const MAX_GIT_GRAPH_MAX_COUNT: i64 = 200;
const CONFLICTED_STATS_BATCH_SIZE: usize = 100;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GitRunKind {
    Command,
    Diff,
    Push,
}

impl GitRunKind {
    fn defaults(self) -> (u64, usize) {
        match self {
            Self::Command => (DEFAULT_GIT_COMMAND_TIMEOUT_MS, DEFAULT_GIT_OUTPUT_BYTES),
            Self::Diff => (DEFAULT_GIT_DIFF_TIMEOUT_MS, DEFAULT_GIT_DIFF_BYTES),
            Self::Push => (DEFAULT_GIT_PUSH_TIMEOUT_MS, DEFAULT_GIT_PUSH_OUTPUT_BYTES),
        }
    }
}

#[derive(Debug, Clone)]
pub struct GitResolvedRepository {
    pub workspace_path: String,
    pub repo_root: String,
    pub workspace_in_repo_path: String,
    pub auto_refresh_watch_paths: Vec<GitRepositoryAutoRefreshWatchPath>,
    pub is_git_available: bool,
    pub is_repository: bool,
}

#[derive(Debug, Clone)]
pub struct GitStatusSnapshot {
    pub resolution: GitResolvedRepository,
    pub summary: GitRepositorySummary,
    pub entries: Vec<GitStatusEntry>,
    pub staged_stats: OrderedMap<LineStat>,
    pub unstaged_stats: OrderedMap<LineStat>,
    pub untracked_stats: OrderedMap<LineStat>,
    pub conflicted_stats: OrderedMap<LineStat>,
}

#[derive(Debug, Clone)]
pub struct GitBranchComparisonChange {
    pub path: String,
    pub original_path: Option<String>,
    pub kind: GitChangeKind,
    pub added: i64,
    pub removed: i64,
}

#[derive(Debug, Clone)]
pub struct GitBranchComparisonSnapshot {
    pub resolution: GitResolvedRepository,
    pub base_ref: Option<String>,
    pub head_ref: Option<String>,
    pub comparison_label: Option<String>,
    pub changes: Vec<GitBranchComparisonChange>,
    pub truncation: Option<GitBranchComparisonTruncation>,
}

#[derive(Debug, Clone)]
pub enum BranchComparisonError {
    NoCommonHistory {
        branch_name: Option<String>,
        tracking_branch_name: String,
    },
    Failed(Error),
}

impl From<Error> for BranchComparisonError {
    fn from(error: Error) -> Self {
        Self::Failed(error)
    }
}

impl BranchComparisonError {
    pub fn message(&self) -> String {
        match self {
            Self::NoCommonHistory {
                tracking_branch_name,
                ..
            } => format!("branch has no common history with upstream {tracking_branch_name}"),
            Self::Failed(error) => error.message(),
        }
    }

    pub fn failure(&self) -> GitBranchComparisonFailure {
        match self {
            Self::NoCommonHistory {
                branch_name,
                tracking_branch_name,
            } => GitBranchComparisonFailure::NoCommonHistory {
                branch_name: branch_name.clone(),
                tracking_branch_name: tracking_branch_name.clone(),
            },
            Self::Failed(error) => GitBranchComparisonFailure::Failed {
                message: error.message(),
            },
        }
    }

    pub fn into_rpc_error(self) -> Error {
        match self {
            Self::NoCommonHistory {
                tracking_branch_name,
                ..
            } => Error::named(
                "GitBranchComparisonError",
                format!("branch has no common history with upstream {tracking_branch_name}"),
            ),
            Self::Failed(error) => error,
        }
    }
}

pub fn ensure_repository_available(
    resolution: &GitResolvedRepository,
    label: &str,
) -> Result<(), Error> {
    if !resolution.is_git_available {
        return Err(plain_error(format!(
            "Cannot {label}: Git binary is not available"
        )));
    }
    if !resolution.is_repository {
        return Err(plain_error(format!(
            "Cannot {label}: workspace is not inside a Git repository"
        )));
    }
    Ok(())
}

fn create_empty_summary(resolution: &GitResolvedRepository) -> GitRepositorySummary {
    GitRepositorySummary {
        workspace_path: resolution.workspace_path.clone(),
        repo_root: resolution.repo_root.clone(),
        workspace_in_repo_path: resolution.workspace_in_repo_path.clone(),
        auto_refresh_watch_paths: resolution.auto_refresh_watch_paths.clone(),
        branch_name: None,
        tracking_branch_name: None,
        head_ref_type: GitHeadRefType::Branch,
        ahead: 0,
        behind: 0,
        is_dirty: false,
        is_git_available: resolution.is_git_available,
        is_repository: resolution.is_repository,
    }
}

fn normalize_watch_path(path: &str) -> String {
    let trimmed = path.trim();
    let bytes = trimmed.as_bytes();
    let is_root = trimmed == "/"
        || (bytes.len() >= 2
            && bytes[0].is_ascii_alphabetic()
            && bytes[1] == b':'
            && (bytes.len() == 2 || (bytes.len() == 3 && (bytes[2] == b'/' || bytes[2] == b'\\'))));
    if is_root {
        return trimmed.to_owned();
    }
    trimmed.trim_end_matches(['/', '\\']).to_owned()
}

fn add_auto_refresh_watch_path(
    paths: &mut Vec<GitRepositoryAutoRefreshWatchPath>,
    path: &str,
    recursive: bool,
) {
    let normalized = normalize_watch_path(path);
    if normalized.is_empty() || paths.iter().any(|entry| entry.path == normalized) {
        return;
    }
    paths.push(GitRepositoryAutoRefreshWatchPath {
        path: normalized,
        recursive,
    });
}

fn build_auto_refresh_watch_paths(
    workspace_path: &str,
    absolute_git_dir: &str,
    git_common_dir: &str,
) -> Vec<GitRepositoryAutoRefreshWatchPath> {
    let mut paths = Vec::new();
    add_auto_refresh_watch_path(&mut paths, absolute_git_dir, true);
    let resolved_common_dir = if git_common_dir.is_empty() {
        absolute_git_dir.to_owned()
    } else if is_absolute_path_str(git_common_dir) {
        git_common_dir.to_owned()
    } else {
        resolve_native(workspace_path, git_common_dir)
    };
    add_auto_refresh_watch_path(&mut paths, &resolved_common_dir, true);
    paths
}

fn parse_status_shortstat_or_default(stdout: &str) -> (i64, i64, i64) {
    let shortstat = parse_shortstat(stdout);
    (shortstat.files, shortstat.added, shortstat.removed)
}

fn infer_kind_from_status_entry(entry: &GitStatusEntry) -> GitChangeKind {
    entry.kind
}

fn is_previewable_text(content: &str) -> bool {
    !content.contains('\0')
}

fn read_working_tree_preview_content(absolute_path: &str) -> Option<String> {
    let metadata = fs::metadata(absolute_path).ok()?;
    if !metadata.is_file() || metadata.len() > DEFAULT_GIT_DIFF_BYTES as u64 {
        return None;
    }
    let bytes = fs::read(absolute_path).ok()?;
    if bytes.contains(&0) {
        return None;
    }
    Some(String::from_utf8_lossy(&bytes).into_owned())
}

fn count_untracked_file_lines(absolute_path: &Path) -> i64 {
    let Ok(metadata) = fs::metadata(absolute_path) else {
        return 0;
    };
    if !metadata.is_file() || metadata.len() > GIT_UNTRACKED_STAT_MAX_BYTES {
        return 0;
    }
    let Ok(file) = fs::File::open(absolute_path) else {
        return 0;
    };
    let mut reader = file.take(GIT_UNTRACKED_STAT_MAX_BYTES + 1);
    let mut buffer = [0u8; 64 * 1024];
    let mut total_bytes: u64 = 0;
    let mut newlines: i64 = 0;
    let mut last_byte: u8 = b'\n';
    loop {
        match reader.read(&mut buffer) {
            Ok(0) => {
                return newlines + if last_byte == b'\n' { 0 } else { 1 };
            }
            Ok(read) => {
                total_bytes += read as u64;
                if total_bytes > GIT_UNTRACKED_STAT_MAX_BYTES {
                    return 0;
                }
                for byte in &buffer[..read] {
                    if *byte == 0 {
                        return 0;
                    }
                    if *byte == b'\n' {
                        newlines += 1;
                    }
                }
                last_byte = buffer[read - 1];
            }
            Err(_) => return 0,
        }
    }
}

fn split_untracked_text(content: &str) -> (Vec<String>, bool) {
    let normalized = content.replace("\r\n", "\n");
    if normalized.is_empty() {
        return (Vec::new(), false);
    }
    let has_trailing_newline = normalized.ends_with('\n');
    let mut lines: Vec<String> = normalized.split('\n').map(str::to_owned).collect();
    if has_trailing_newline {
        lines.pop();
    }
    (lines, has_trailing_newline)
}

fn build_untracked_text_diff_result(
    absolute_path: &str,
    repo_relative_path: &str,
    max_preview_bytes: usize,
) -> Option<GitDiffResult> {
    let bytes = fs::read(absolute_path).ok()?;
    let binary_result = |summary: &str| GitDiffResult {
        path: absolute_path.to_owned(),
        availability: GitDiffAvailability::Binary,
        patch: None,
        before_content: None,
        after_content: None,
        summary: Some(summary.to_owned()),
    };
    if bytes.contains(&0) {
        return Some(binary_result("Binary diff is not previewable."));
    }
    if bytes.len() > max_preview_bytes {
        return Some(GitDiffResult {
            path: absolute_path.to_owned(),
            availability: GitDiffAvailability::Truncated,
            patch: None,
            before_content: None,
            after_content: None,
            summary: Some("Git diff output exceeded the preview limit.".to_owned()),
        });
    }
    let content = String::from_utf8_lossy(&bytes).into_owned();
    let normalized_path = normalize_git_path(repo_relative_path);
    let (lines, has_trailing_newline) = split_untracked_text(&content);
    let mut patch_lines: Vec<String> = vec![
        "--- /dev/null".to_owned(),
        format!("+++ b/{normalized_path}"),
    ];
    if !lines.is_empty() {
        patch_lines.push(format!("@@ -0,0 +1,{} @@", lines.len()));
        for line in &lines {
            patch_lines.push(format!("+{line}"));
        }
        if !has_trailing_newline {
            patch_lines.push("\\ No newline at end of file".to_owned());
        }
    }
    let mut patch = patch_lines.join("\n");
    patch.push('\n');
    Some(GitDiffResult {
        path: absolute_path.to_owned(),
        availability: GitDiffAvailability::Patch,
        patch: Some(patch),
        before_content: Some(String::new()),
        after_content: Some(content),
        summary: None,
    })
}

fn is_binary_diff(stdout: &str) -> bool {
    stdout.contains("GIT binary patch") || stdout.contains("Binary files ")
}

fn to_unavailable_diff(path: &str, summary: &str) -> GitDiffResult {
    GitDiffResult {
        path: path.to_owned(),
        availability: GitDiffAvailability::Unavailable,
        patch: None,
        before_content: None,
        after_content: None,
        summary: Some(summary.to_owned()),
    }
}

fn to_diff_result(
    path: &str,
    result: &GitCommandResult,
    allowed_exit_codes: &[i32],
    empty_summary: &str,
    binary_summary: &str,
) -> GitDiffResult {
    if result.timed_out {
        return GitDiffResult {
            path: path.to_owned(),
            availability: GitDiffAvailability::Unavailable,
            patch: None,
            before_content: None,
            after_content: None,
            summary: Some("Git diff command timed out.".to_owned()),
        };
    }
    if result.output_truncated {
        return GitDiffResult {
            path: path.to_owned(),
            availability: GitDiffAvailability::Truncated,
            patch: None,
            before_content: None,
            after_content: None,
            summary: Some("Git diff output exceeded the preview limit.".to_owned()),
        };
    }
    let exit_ok = result
        .exit_code
        .is_some_and(|code| allowed_exit_codes.contains(&code));
    if !exit_ok {
        return GitDiffResult {
            path: path.to_owned(),
            availability: GitDiffAvailability::Unavailable,
            patch: None,
            before_content: None,
            after_content: None,
            summary: Some(to_result_message(result)),
        };
    }
    if result.stdout.trim().is_empty() {
        return GitDiffResult {
            path: path.to_owned(),
            availability: GitDiffAvailability::Unavailable,
            patch: None,
            before_content: None,
            after_content: None,
            summary: Some(empty_summary.to_owned()),
        };
    }
    if is_binary_diff(&result.stdout) {
        return GitDiffResult {
            path: path.to_owned(),
            availability: GitDiffAvailability::Binary,
            patch: None,
            before_content: None,
            after_content: None,
            summary: Some(binary_summary.to_owned()),
        };
    }
    GitDiffResult {
        path: path.to_owned(),
        availability: GitDiffAvailability::Patch,
        patch: Some(result.stdout.clone()),
        before_content: None,
        after_content: None,
        summary: None,
    }
}

fn with_diff_contents(diff: GitDiffResult, contents: Option<(String, String)>) -> GitDiffResult {
    if diff.availability != GitDiffAvailability::Patch {
        return diff;
    }
    let Some((before_content, after_content)) = contents else {
        return diff;
    };
    GitDiffResult {
        before_content: Some(before_content),
        after_content: Some(after_content),
        ..diff
    }
}

fn parse_tracking_remote_name(tracking_branch_name: Option<&str>) -> Option<String> {
    let name = tracking_branch_name?.split('/').next().unwrap_or("").trim();
    if name.is_empty() {
        None
    } else {
        Some(name.to_owned())
    }
}

fn parse_remote_list(stdout: &str) -> Vec<String> {
    stdout
        .replace("\r\n", "\n")
        .split('\n')
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .map(str::to_owned)
        .collect()
}

struct GitIndexEntry {
    mode: String,
    object_hash: String,
    stage: String,
    path: String,
}

fn parse_git_index_entries(stdout: &str) -> Result<Vec<GitIndexEntry>, Error> {
    let mut entries = Vec::new();
    for record in stdout.split('\0').filter(|record| !record.is_empty()) {
        let Some(tab_index) = record.find('\t') else {
            return Err(plain_error("Failed to parse staged Git index entry."));
        };
        let header = record[..tab_index].trim();
        let mut fields = header.split_whitespace();
        let mode = fields.next().unwrap_or("");
        let object_hash = fields.next().unwrap_or("");
        let stage = fields.next().unwrap_or("");
        let path = normalize_git_path(&record[tab_index + 1..]);
        if mode.is_empty() || object_hash.is_empty() || stage.is_empty() || path.is_empty() {
            return Err(plain_error("Failed to parse staged Git index entry."));
        }
        entries.push(GitIndexEntry {
            mode: mode.to_owned(),
            object_hash: object_hash.to_owned(),
            stage: stage.to_owned(),
            path,
        });
    }
    Ok(entries)
}

fn normalize_git_graph_max_count(max_count: Option<f64>) -> i64 {
    match max_count {
        Some(value) if value.is_finite() => {
            let floored = value.floor();
            if floored >= MAX_GIT_GRAPH_MAX_COUNT as f64 {
                MAX_GIT_GRAPH_MAX_COUNT
            } else if floored <= 1.0 {
                1
            } else {
                floored as i64
            }
        }
        _ => DEFAULT_GIT_GRAPH_MAX_COUNT,
    }
}

fn normalize_git_graph_skip(skip: Option<f64>) -> i64 {
    match skip {
        Some(value) if value.is_finite() => {
            let floored = value.floor();
            if floored <= 0.0 {
                0
            } else if floored >= i64::MAX as f64 {
                i64::MAX
            } else {
                floored as i64
            }
        }
        _ => 0,
    }
}

fn dedup_paths(paths: &[String]) -> Vec<String> {
    let mut seen = HashSet::new();
    let mut result = Vec::new();
    for path in paths {
        if seen.insert(path.clone()) {
            result.push(path.clone());
        }
    }
    result
}

/// Returns the changed files for `sourceId` (`"staged"` or `"unstaged"`).
pub fn get_changes_for_source(snapshot: &GitStatusSnapshot, source_id: &str) -> Vec<GitFileChange> {
    snapshot
        .entries
        .iter()
        .filter_map(|entry| to_change_for_source(snapshot, entry, source_id))
        .collect()
}

fn matches_workspace_scope(
    workspace_in_repo_path: &str,
    path: &str,
    original_path: Option<&str>,
) -> bool {
    is_path_in_workspace_scope(path, workspace_in_repo_path)
        || original_path
            .is_some_and(|original| is_path_in_workspace_scope(original, workspace_in_repo_path))
}

fn build_file_change(
    snapshot: &GitStatusSnapshot,
    entry: &GitStatusEntry,
    section: GitChangeSectionId,
    added: i64,
    removed: i64,
) -> GitFileChange {
    GitFileChange {
        path: to_absolute_path(&snapshot.resolution.repo_root, &entry.path),
        repo_relative_path: entry.path.clone(),
        workspace_relative_path: to_workspace_relative_git_path(
            &entry.path,
            &snapshot.summary.workspace_in_repo_path,
        ),
        x: entry.x.clone(),
        y: entry.y.clone(),
        kind: infer_kind_from_status_entry(entry),
        section,
        added,
        removed,
        is_staged: section == GitChangeSectionId::Staged,
        is_untracked: section == GitChangeSectionId::Untracked,
        is_conflicted: section == GitChangeSectionId::Conflicted,
    }
}

fn to_change_for_source(
    snapshot: &GitStatusSnapshot,
    entry: &GitStatusEntry,
    source_id: &str,
) -> Option<GitFileChange> {
    if !matches_workspace_scope(
        &snapshot.summary.workspace_in_repo_path,
        &entry.path,
        entry.original_path.as_deref(),
    ) {
        return None;
    }

    if source_id == "staged" {
        if entry.is_untracked
            || entry.is_conflicted
            || entry.x.as_deref().is_none()
            || entry.x.as_deref() == Some(".")
        {
            return None;
        }
        let stat = snapshot
            .staged_stats
            .get(&entry.path)
            .cloned()
            .unwrap_or_default();
        return Some(build_file_change(
            snapshot,
            entry,
            GitChangeSectionId::Staged,
            stat.added,
            stat.removed,
        ));
    }

    if entry.is_conflicted {
        let stat = snapshot
            .conflicted_stats
            .get(&entry.path)
            .cloned()
            .unwrap_or_default();
        return Some(build_file_change(
            snapshot,
            entry,
            GitChangeSectionId::Conflicted,
            stat.added,
            stat.removed,
        ));
    }

    if entry.is_untracked {
        let stat = snapshot
            .untracked_stats
            .get(&entry.path)
            .cloned()
            .unwrap_or_default();
        if !(entry.path.ends_with('/') || stat.added > 0 || stat.removed > 0) {
            return None;
        }
        return Some(build_file_change(
            snapshot,
            entry,
            GitChangeSectionId::Untracked,
            stat.added,
            stat.removed,
        ));
    }

    if entry.y.as_deref().is_none() || entry.y.as_deref() == Some(".") {
        return None;
    }

    let stat = snapshot
        .unstaged_stats
        .get(&entry.path)
        .cloned()
        .unwrap_or_default();
    Some(build_file_change(
        snapshot,
        entry,
        GitChangeSectionId::Unstaged,
        stat.added,
        stat.removed,
    ))
}

/// Projects a branch-comparison snapshot into the wire result shape.
pub fn to_branch_comparison(snapshot: &GitBranchComparisonSnapshot) -> GitBranchComparison {
    let changes = snapshot
        .changes
        .iter()
        .filter(|change| {
            matches_workspace_scope(
                &snapshot.resolution.workspace_in_repo_path,
                &change.path,
                change.original_path.as_deref(),
            )
        })
        .map(|change| GitFileChange {
            path: to_absolute_path(&snapshot.resolution.repo_root, &change.path),
            repo_relative_path: change.path.clone(),
            workspace_relative_path: to_workspace_relative_git_path(
                &change.path,
                &snapshot.resolution.workspace_in_repo_path,
            ),
            x: None,
            y: None,
            kind: change.kind,
            section: GitChangeSectionId::Branch,
            added: change.added,
            removed: change.removed,
            is_staged: false,
            is_untracked: false,
            is_conflicted: false,
        })
        .collect();
    GitBranchComparison {
        base_ref: snapshot.base_ref.clone(),
        head_ref: snapshot.head_ref.clone(),
        comparison_label: snapshot.comparison_label.clone(),
        changes,
        truncation: snapshot.truncation.clone(),
    }
}

pub struct GitRepo {
    provider: Arc<GitCommandProvider>,
    collapsed_untracked_roots: Mutex<HashSet<String>>,
}

impl GitRepo {
    pub fn new(provider: Arc<GitCommandProvider>) -> Self {
        Self {
            provider,
            collapsed_untracked_roots: Mutex::new(HashSet::new()),
        }
    }

    pub fn provider(&self) -> &Arc<GitCommandProvider> {
        &self.provider
    }

    async fn run_owned(
        &self,
        cwd: &str,
        args: Vec<String>,
        kind: GitRunKind,
        env: &[(String, String)],
    ) -> Result<GitCommandResult, Error> {
        let (timeout_ms, max_output_bytes) = kind.defaults();
        self.provider
            .run(
                GitRunOptions::new(cwd, args)
                    .timeout_ms(timeout_ms)
                    .max_output_bytes(max_output_bytes)
                    .envs(env.iter().cloned()),
            )
            .await
    }

    pub(crate) async fn run_args(
        &self,
        cwd: &str,
        args: &[&str],
        kind: GitRunKind,
        env: &[(String, String)],
    ) -> Result<GitCommandResult, Error> {
        self.run_owned(
            cwd,
            args.iter().map(|arg| (*arg).to_owned()).collect(),
            kind,
            env,
        )
        .await
    }

    // ── Repository discovery ─────────────────────────────────────────────

    pub async fn resolve_repository(
        &self,
        workspace_path: &str,
    ) -> Result<GitResolvedRepository, Error> {
        let Some(_binary) = self.provider.resolve_git_binary().await else {
            return Ok(GitResolvedRepository {
                workspace_path: workspace_path.to_owned(),
                repo_root: workspace_path.to_owned(),
                workspace_in_repo_path: ".".to_owned(),
                auto_refresh_watch_paths: Vec::new(),
                is_git_available: false,
                is_repository: false,
            });
        };

        // A missing (or non-directory) workspace cannot host a repository; upstream
        // degrades this case to "not a repository" as well (spawn ENOENT on POSIX).
        if workspace_path.is_empty() || !Path::new(workspace_path).is_dir() {
            return Ok(GitResolvedRepository {
                workspace_path: workspace_path.to_owned(),
                repo_root: workspace_path.to_owned(),
                workspace_in_repo_path: ".".to_owned(),
                auto_refresh_watch_paths: Vec::new(),
                is_git_available: true,
                is_repository: false,
            });
        }

        let result = self
            .run_owned(
                workspace_path,
                vec![
                    "rev-parse".to_owned(),
                    "--show-toplevel".to_owned(),
                    "--show-prefix".to_owned(),
                    "--absolute-git-dir".to_owned(),
                    "--git-common-dir".to_owned(),
                ],
                GitRunKind::Command,
                &[],
            )
            .await?;

        if result.exit_code != Some(0) {
            if is_missing_working_directory_result(&result) || is_not_repository_result(&result) {
                return Ok(GitResolvedRepository {
                    workspace_path: workspace_path.to_owned(),
                    repo_root: workspace_path.to_owned(),
                    workspace_in_repo_path: ".".to_owned(),
                    auto_refresh_watch_paths: Vec::new(),
                    is_git_available: true,
                    is_repository: false,
                });
            }
            ensure_git_command_succeeded("git rev-parse", &result, &[0])?;
        }

        let normalized = result.stdout.replace("\r\n", "\n");
        let lines: Vec<&str> = normalized.split('\n').collect();
        let repo_root = lines.first().map(|line| line.trim()).unwrap_or("");
        if repo_root.is_empty() {
            return Err(plain_error("Failed to resolve Git repository root"));
        }
        let prefix = lines.get(1).map(|line| line.trim()).unwrap_or("");
        let absolute_git_dir = lines.get(2).map(|line| line.trim()).unwrap_or("");
        let git_common_dir = lines.get(3).map(|line| line.trim()).unwrap_or("");

        Ok(GitResolvedRepository {
            workspace_path: workspace_path.to_owned(),
            repo_root: repo_root.to_owned(),
            workspace_in_repo_path: normalize_workspace_in_repo_path(prefix),
            auto_refresh_watch_paths: build_auto_refresh_watch_paths(
                workspace_path,
                absolute_git_dir,
                git_common_dir,
            ),
            is_git_available: true,
            is_repository: true,
        })
    }

    pub async fn get_workspace_repository_info(
        &self,
        workspace_path: &str,
    ) -> Result<GitWorkspaceRepositoryInfo, Error> {
        let resolution = self.resolve_repository(workspace_path).await?;
        if !resolution.is_git_available || !resolution.is_repository {
            return Ok(GitWorkspaceRepositoryInfo {
                workspace_path: workspace_path.to_owned(),
                kind: GitWorkspaceRepositoryKind::NotRepository,
                is_git_available: resolution.is_git_available,
            });
        }

        let git_entry_path = PathBuf::from(&resolution.repo_root).join(".git");
        if let Ok(metadata) = fs::metadata(&git_entry_path) {
            if metadata.is_dir() {
                return Ok(GitWorkspaceRepositoryInfo {
                    workspace_path: workspace_path.to_owned(),
                    kind: GitWorkspaceRepositoryKind::MainTree,
                    is_git_available: true,
                });
            }
            if metadata.is_file() {
                if let Ok(content) = fs::read_to_string(&git_entry_path) {
                    let normalized = content.replace("\r\n", "\n");
                    let first_line = normalized.split('\n').next().map(str::trim).unwrap_or("");
                    if let Some(raw_git_dir) = first_line.strip_prefix("gitdir:") {
                        let raw_git_dir = raw_git_dir.trim();
                        let resolved_git_dir = if raw_git_dir.is_empty() {
                            String::new()
                        } else if is_absolute_path_str(raw_git_dir) {
                            raw_git_dir.to_owned()
                        } else {
                            resolve_native(&resolution.repo_root, raw_git_dir)
                        };
                        let normalized_git_dir = resolved_git_dir.replace('\\', "/");
                        if normalized_git_dir.contains("/.git/worktrees/") {
                            return Ok(GitWorkspaceRepositoryInfo {
                                workspace_path: workspace_path.to_owned(),
                                kind: GitWorkspaceRepositoryKind::LinkedWorktree,
                                is_git_available: true,
                            });
                        }
                    }
                }
            }
        }

        Ok(GitWorkspaceRepositoryInfo {
            workspace_path: workspace_path.to_owned(),
            kind: GitWorkspaceRepositoryKind::MainTree,
            is_git_available: true,
        })
    }

    // ── Status snapshot ──────────────────────────────────────────────────

    async fn run_git_status(
        &self,
        resolution: &GitResolvedRepository,
        collapsed: bool,
    ) -> Result<GitCommandResult, Error> {
        let mode = if collapsed { "normal" } else { "all" };
        let untracked_flag = format!("--untracked-files={mode}");
        let result = self
            .run_args(
                &resolution.repo_root,
                &[
                    "status",
                    "--porcelain=v2",
                    "--branch",
                    &untracked_flag,
                    "-z",
                ],
                GitRunKind::Command,
                &[],
            )
            .await?;
        if collapsed || !result.output_truncated {
            return Ok(result);
        }
        {
            let mut roots = self
                .collapsed_untracked_roots
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            roots.insert(resolution.repo_root.clone());
        }
        tracing::warn!(
            "git status detailed output exceeded limit; collapsing untracked directories repoRoot={}",
            resolution.repo_root
        );
        self.run_args(
            &resolution.repo_root,
            &[
                "status",
                "--porcelain=v2",
                "--branch",
                "--untracked-files=normal",
                "-z",
            ],
            GitRunKind::Command,
            &[],
        )
        .await
    }

    pub async fn get_status(&self, workspace_path: &str) -> Result<GitStatusSnapshot, Error> {
        let resolution = self.resolve_repository(workspace_path).await?;
        if !resolution.is_git_available || !resolution.is_repository {
            return Ok(GitStatusSnapshot {
                summary: create_empty_summary(&resolution),
                resolution,
                entries: Vec::new(),
                staged_stats: OrderedMap::new(),
                unstaged_stats: OrderedMap::new(),
                untracked_stats: OrderedMap::new(),
                conflicted_stats: OrderedMap::new(),
            });
        }

        let collapsed = {
            let roots = self
                .collapsed_untracked_roots
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            roots.contains(&resolution.repo_root)
        };
        let status_future = self.run_git_status(&resolution, collapsed);
        let staged_future = self.run_args(
            &resolution.repo_root,
            &[
                "diff",
                "--cached",
                "--numstat",
                "-z",
                "--find-renames",
                "--",
            ],
            GitRunKind::Command,
            &[],
        );
        let unstaged_future = self.run_args(
            &resolution.repo_root,
            &["diff", "--numstat", "-z", "--find-renames", "--"],
            GitRunKind::Command,
            &[],
        );
        let (status_result, staged_result, unstaged_result) =
            tokio::join!(status_future, staged_future, unstaged_future);
        let status_result = status_result?;
        let staged_result = staged_result?;
        let unstaged_result = unstaged_result?;

        ensure_git_command_succeeded("git status", &status_result, &[0])?;
        ensure_git_command_succeeded("git diff --cached --numstat", &staged_result, &[0])?;
        ensure_git_command_succeeded("git diff --numstat", &unstaged_result, &[0])?;

        let parsed: ParsedStatus = parse_status_porcelain(&status_result.stdout);

        let mut untracked_stats: OrderedMap<LineStat> = OrderedMap::new();
        for entry in parsed.entries.iter().filter(|entry| entry.is_untracked) {
            let absolute = to_absolute_path(&resolution.repo_root, &entry.path);
            let added = count_untracked_file_lines(Path::new(&absolute));
            untracked_stats.insert(
                entry.path.clone(),
                LineStat {
                    added,
                    removed: 0,
                    kind: None,
                    original_path: None,
                },
            );
        }

        let conflicted_paths: Vec<String> = parsed
            .entries
            .iter()
            .filter(|entry| entry.is_conflicted)
            .map(|entry| entry.path.clone())
            .collect();
        let conflicted_stats = self
            .read_conflicted_stats(&resolution.repo_root, &conflicted_paths)
            .await;

        let summary = GitRepositorySummary {
            workspace_path: resolution.workspace_path.clone(),
            repo_root: resolution.repo_root.clone(),
            workspace_in_repo_path: resolution.workspace_in_repo_path.clone(),
            auto_refresh_watch_paths: resolution.auto_refresh_watch_paths.clone(),
            branch_name: parsed.branch_name.clone(),
            tracking_branch_name: parsed.tracking_branch_name.clone(),
            head_ref_type: parsed.head_ref_type,
            ahead: parsed.ahead,
            behind: parsed.behind,
            is_dirty: !parsed.entries.is_empty(),
            is_git_available: true,
            is_repository: true,
        };

        Ok(GitStatusSnapshot {
            resolution,
            summary,
            entries: parsed.entries,
            staged_stats: parse_numstat(&staged_result.stdout),
            unstaged_stats: parse_numstat(&unstaged_result.stdout),
            untracked_stats,
            conflicted_stats,
        })
    }

    async fn read_conflicted_stats(
        &self,
        repo_root: &str,
        conflicted_paths: &[String],
    ) -> OrderedMap<LineStat> {
        let mut stats = OrderedMap::new();
        for batch in conflicted_paths.chunks(CONFLICTED_STATS_BATCH_SIZE) {
            let mut args: Vec<String> = vec![
                "diff".to_owned(),
                "HEAD".to_owned(),
                "--numstat".to_owned(),
                "-z".to_owned(),
                "--".to_owned(),
            ];
            args.extend(batch.iter().map(|path| to_literal_pathspec(path)));
            let Ok(result) = self
                .run_owned(repo_root, args, GitRunKind::Command, &[])
                .await
            else {
                continue;
            };
            if result.timed_out || result.output_truncated || result.exit_code != Some(0) {
                tracing::warn!(
                    "conflicted numstat unavailable; keep zero stats repoRoot={} exitCode={:?} truncated={} timedOut={}",
                    repo_root,
                    result.exit_code,
                    result.output_truncated,
                    result.timed_out
                );
                continue;
            }
            for (path, stat) in parse_numstat(&result.stdout).iter() {
                stats.insert(path.clone(), stat.clone());
            }
        }
        stats
    }

    // ── Ignored paths / branches / graph ─────────────────────────────────

    pub async fn get_ignored_paths(
        &self,
        workspace_path: &str,
        paths: &[String],
    ) -> Result<Vec<String>, Error> {
        if paths.is_empty() {
            return Ok(Vec::new());
        }
        let resolution = self.resolve_repository(workspace_path).await?;
        if !resolution.is_git_available || !resolution.is_repository {
            return Ok(Vec::new());
        }

        struct InputPair {
            absolute_path: String,
            repo_relative_path: String,
        }
        let mut pairs: Vec<InputPair> = Vec::new();
        for path in paths {
            let Ok(repo_relative) =
                normalize_input_path(&resolution.repo_root, &resolution.workspace_path, path)
            else {
                continue;
            };
            let absolute_path = if is_absolute_path_str(path) {
                path.clone()
            } else {
                resolve_native(&resolution.workspace_path, path)
            };
            pairs.push(InputPair {
                absolute_path,
                repo_relative_path: repo_relative,
            });
        }
        if pairs.is_empty() {
            return Ok(Vec::new());
        }

        let mut args: Vec<String> = vec!["check-ignore".to_owned(), "--".to_owned()];
        args.extend(pairs.iter().map(|pair| pair.repo_relative_path.clone()));
        let result = self
            .run_owned(&resolution.repo_root, args, GitRunKind::Command, &[])
            .await?;
        if result.exit_code == Some(1) {
            return Ok(Vec::new());
        }
        ensure_git_command_succeeded("git check-ignore", &result, &[0])?;

        let ignored: HashSet<String> = result
            .stdout
            .lines()
            .map(str::trim)
            .filter(|line| !line.is_empty())
            .map(|line| line.replace('\\', "/"))
            .collect();
        Ok(pairs
            .into_iter()
            .filter(|pair| ignored.contains(&pair.repo_relative_path))
            .map(|pair| pair.absolute_path)
            .collect())
    }

    pub async fn list_local_branches(
        &self,
        workspace_path: &str,
    ) -> Result<GitLocalBranchListResult, Error> {
        let status = self.get_status(workspace_path).await?;
        if !status.resolution.is_git_available || !status.resolution.is_repository {
            return Ok(GitLocalBranchListResult {
                head_ref_type: status.summary.head_ref_type,
                current_branch_name: status.summary.branch_name.clone(),
                branches: Vec::new(),
            });
        }

        let result = self
            .run_args(
                &status.resolution.repo_root,
                &[
                    "for-each-ref",
                    "refs/heads",
                    "--format=%(refname:short)%00%(upstream:short)%00%(objectname)%00%(committerdate:unix)",
                ],
                GitRunKind::Command,
                &[],
            )
            .await?;
        ensure_git_command_succeeded("git for-each-ref refs/heads", &result, &[0])?;
        let current_branch_name = if status.summary.head_ref_type == GitHeadRefType::Branch {
            status.summary.branch_name.clone()
        } else {
            None
        };
        let branches = parse_branch_ref_records(&result.stdout, current_branch_name.as_deref());
        Ok(GitLocalBranchListResult {
            head_ref_type: status.summary.head_ref_type,
            current_branch_name: status.summary.branch_name.clone(),
            branches,
        })
    }

    pub async fn get_commit_graph(
        &self,
        workspace_path: &str,
        max_count: Option<f64>,
        skip: Option<f64>,
    ) -> Result<GitCommitGraphResult, Error> {
        let resolution = self.resolve_repository(workspace_path).await?;
        if !resolution.is_git_available || !resolution.is_repository {
            return Ok(GitCommitGraphResult {
                commits: Vec::new(),
                has_more: false,
            });
        }
        let normalized_max = normalize_git_graph_max_count(max_count);
        let normalized_skip = normalize_git_graph_skip(skip);
        let max_count_flag = format!("--max-count={}", normalized_max + 1);
        let skip_flag = format!("--skip={normalized_skip}");
        let result = self
            .run_args(
                &resolution.repo_root,
                &[
                    "log",
                    "HEAD",
                    "--branches",
                    "--tags",
                    "--remotes",
                    "--date-order",
                    "--topo-order",
                    &skip_flag,
                    &max_count_flag,
                    "--format=%H%x00%P%x00%an%x00%at%x00%s%x00%D%x1e",
                ],
                GitRunKind::Command,
                &[],
            )
            .await?;

        if result.exit_code != Some(0) {
            let stderr = result.stderr.to_lowercase();
            if stderr.contains("does not have any commits yet")
                || stderr.contains("your current branch")
                || stderr.contains("bad default revision")
                || stderr.contains("ambiguous argument 'head'")
            {
                return Ok(GitCommitGraphResult {
                    commits: Vec::new(),
                    has_more: false,
                });
            }
            ensure_git_command_succeeded("git log visible refs", &result, &[0])?;
        }

        let mut commits: Vec<GitCommitGraphCommit> = parse_git_graph_records(&result.stdout);
        let has_more = commits.len() as i64 > normalized_max;
        commits.truncate(normalized_max.max(0) as usize);
        Ok(GitCommitGraphResult { commits, has_more })
    }

    // ── Branch mutation ──────────────────────────────────────────────────

    async fn validate_branch_name(
        &self,
        resolution: &GitResolvedRepository,
        branch_name: &str,
    ) -> Result<Option<GitBranchMutationIssue>, Error> {
        let result = self
            .run_args(
                &resolution.repo_root,
                &["check-ref-format", "--branch", branch_name],
                GitRunKind::Command,
                &[],
            )
            .await?;
        if result.timed_out || result.output_truncated {
            ensure_git_command_succeeded("git check-ref-format --branch", &result, &[0])?;
        }
        if result.exit_code == Some(0) {
            Ok(None)
        } else {
            Ok(Some(to_invalid_branch_name_issue(Some(&result.stderr))))
        }
    }

    async fn has_operation_in_progress(
        &self,
        resolution: &GitResolvedRepository,
    ) -> Result<bool, Error> {
        let mut args: Vec<String> = vec!["rev-parse".to_owned()];
        for marker in GIT_OPERATION_MARKERS {
            args.push("--git-path".to_owned());
            args.push(marker.to_owned());
        }
        let result = self
            .run_owned(&resolution.repo_root, args, GitRunKind::Command, &[])
            .await?;
        ensure_git_command_succeeded("git rev-parse --git-path", &result, &[0])?;
        let normalized = result.stdout.replace("\r\n", "\n");
        for line in normalized.split('\n') {
            let trimmed = line.trim();
            if trimmed.is_empty() {
                continue;
            }
            let candidate = if is_absolute_path_str(trimmed) {
                PathBuf::from(trimmed)
            } else {
                PathBuf::from(resolve_native(&resolution.repo_root, trimmed))
            };
            if fs::symlink_metadata(&candidate).is_ok() {
                return Ok(true);
            }
        }
        Ok(false)
    }

    fn branch_mutation_failure(
        action: GitBranchMutationAction,
        branch_name: Option<String>,
        created: bool,
        summary: GitRepositorySummary,
        issues: Vec<GitBranchMutationIssue>,
    ) -> GitBranchMutationResult {
        GitBranchMutationResult {
            ok: false,
            action,
            branch_name,
            did_change: false,
            created,
            summary,
            issues,
        }
    }

    fn branch_mutation_success(
        action: GitBranchMutationAction,
        branch_name: String,
        did_change: bool,
        created: bool,
        summary: GitRepositorySummary,
    ) -> GitBranchMutationResult {
        GitBranchMutationResult {
            ok: true,
            action,
            branch_name: Some(branch_name),
            did_change,
            created,
            summary,
            issues: Vec::new(),
        }
    }

    pub async fn switch_branch(
        &self,
        workspace_path: &str,
        target_branch_name: &str,
    ) -> Result<GitBranchMutationResult, Error> {
        let status = self.get_status(workspace_path).await?;
        ensure_repository_available(&status.resolution, "switch branches")?;
        let resolution = status.resolution.clone();
        let normalized = target_branch_name.trim();
        if normalized.is_empty() {
            return Ok(Self::branch_mutation_failure(
                GitBranchMutationAction::Switch,
                None,
                false,
                status.summary,
                vec![to_invalid_branch_name_issue(None)],
            ));
        }
        if status.summary.head_ref_type == GitHeadRefType::Branch
            && status.summary.branch_name.as_deref() == Some(normalized)
        {
            return Ok(Self::branch_mutation_success(
                GitBranchMutationAction::Switch,
                normalized.to_owned(),
                false,
                false,
                status.summary,
            ));
        }
        if status.entries.iter().any(|entry| entry.is_conflicted) {
            return Ok(Self::branch_mutation_failure(
                GitBranchMutationAction::Switch,
                Some(normalized.to_owned()),
                false,
                status.summary,
                vec![GitBranchMutationIssue {
                    code: GitBranchMutationIssueCode::ConflictsPresent,
                    message: "Repository still has unresolved conflicts.".to_owned(),
                    paths: None,
                    detail: None,
                }],
            ));
        }
        if self.has_operation_in_progress(&resolution).await? {
            return Ok(Self::branch_mutation_failure(
                GitBranchMutationAction::Switch,
                Some(normalized.to_owned()),
                false,
                status.summary,
                vec![GitBranchMutationIssue {
                    code: GitBranchMutationIssueCode::OperationInProgress,
                    message: "Another Git operation is still in progress.".to_owned(),
                    paths: None,
                    detail: None,
                }],
            ));
        }
        if let Some(issue) = self.validate_branch_name(&resolution, normalized).await? {
            return Ok(Self::branch_mutation_failure(
                GitBranchMutationAction::Switch,
                Some(normalized.to_owned()),
                false,
                status.summary,
                vec![issue],
            ));
        }

        let result = self
            .run_args(
                &resolution.repo_root,
                &["switch", "--no-guess", normalized],
                GitRunKind::Command,
                &[],
            )
            .await?;
        if result.exit_code != Some(0) {
            return Ok(Self::branch_mutation_failure(
                GitBranchMutationAction::Switch,
                Some(normalized.to_owned()),
                false,
                status.summary,
                parse_git_branch_mutation_issues(&result),
            ));
        }

        let next_status = self.get_status(workspace_path).await?;
        Ok(Self::branch_mutation_success(
            GitBranchMutationAction::Switch,
            normalized.to_owned(),
            true,
            false,
            next_status.summary,
        ))
    }

    pub async fn create_branch_and_switch(
        &self,
        workspace_path: &str,
        branch_name: &str,
        start_point: Option<&str>,
    ) -> Result<GitBranchMutationResult, Error> {
        let status = self.get_status(workspace_path).await?;
        ensure_repository_available(&status.resolution, "create and switch branches")?;
        let resolution = status.resolution.clone();
        let normalized = branch_name.trim();
        if normalized.is_empty() {
            return Ok(Self::branch_mutation_failure(
                GitBranchMutationAction::CreateAndSwitch,
                None,
                false,
                status.summary,
                vec![to_invalid_branch_name_issue(None)],
            ));
        }
        if status.entries.iter().any(|entry| entry.is_conflicted) {
            return Ok(Self::branch_mutation_failure(
                GitBranchMutationAction::CreateAndSwitch,
                Some(normalized.to_owned()),
                false,
                status.summary,
                vec![GitBranchMutationIssue {
                    code: GitBranchMutationIssueCode::ConflictsPresent,
                    message: "Repository still has unresolved conflicts.".to_owned(),
                    paths: None,
                    detail: None,
                }],
            ));
        }
        if self.has_operation_in_progress(&resolution).await? {
            return Ok(Self::branch_mutation_failure(
                GitBranchMutationAction::CreateAndSwitch,
                Some(normalized.to_owned()),
                false,
                status.summary,
                vec![GitBranchMutationIssue {
                    code: GitBranchMutationIssueCode::OperationInProgress,
                    message: "Another Git operation is still in progress.".to_owned(),
                    paths: None,
                    detail: None,
                }],
            ));
        }
        if let Some(issue) = self.validate_branch_name(&resolution, normalized).await? {
            return Ok(Self::branch_mutation_failure(
                GitBranchMutationAction::CreateAndSwitch,
                Some(normalized.to_owned()),
                false,
                status.summary,
                vec![issue],
            ));
        }

        let trimmed_start = start_point.map(str::trim).filter(|value| !value.is_empty());
        let mut args: Vec<String> = vec![
            "switch".to_owned(),
            "--no-guess".to_owned(),
            "-c".to_owned(),
            normalized.to_owned(),
        ];
        if let Some(start) = trimmed_start {
            args.push("--".to_owned());
            args.push(start.to_owned());
        }
        let result = self
            .run_owned(&resolution.repo_root, args, GitRunKind::Command, &[])
            .await?;
        if result.exit_code != Some(0) {
            return Ok(Self::branch_mutation_failure(
                GitBranchMutationAction::CreateAndSwitch,
                Some(normalized.to_owned()),
                false,
                status.summary,
                parse_git_branch_mutation_issues(&result),
            ));
        }

        let next_status = self.get_status(workspace_path).await?;
        Ok(Self::branch_mutation_success(
            GitBranchMutationAction::CreateAndSwitch,
            normalized.to_owned(),
            true,
            true,
            next_status.summary,
        ))
    }

    // ── Diff ─────────────────────────────────────────────────────────────

    async fn read_git_blob_preview_content(
        &self,
        repo_root: &str,
        git_ref: &str,
        repo_relative_path: &str,
    ) -> Option<String> {
        let spec = format!("{git_ref}:{repo_relative_path}");
        let result = self
            .run_args(repo_root, &["show", &spec], GitRunKind::Diff, &[])
            .await
            .ok()?;
        if result.timed_out
            || result.output_truncated
            || result.exit_code != Some(0)
            || !is_previewable_text(&result.stdout)
        {
            return None;
        }
        Some(result.stdout)
    }

    async fn read_staged_diff_contents(
        &self,
        repo_root: &str,
        repo_relative_path: &str,
    ) -> Option<(String, String)> {
        let before = self
            .read_git_blob_preview_content(repo_root, "HEAD", repo_relative_path)
            .await?;
        let after = self
            .read_git_blob_preview_content(repo_root, "", repo_relative_path)
            .await?;
        Some((before, after))
    }

    async fn read_unstaged_diff_contents(
        &self,
        repo_root: &str,
        absolute_path: &str,
        repo_relative_path: &str,
    ) -> Option<(String, String)> {
        let before = self
            .read_git_blob_preview_content(repo_root, "", repo_relative_path)
            .await?;
        let after = read_working_tree_preview_content(absolute_path)?;
        Some((before, after))
    }

    async fn is_unmerged_path(&self, repo_root: &str, repo_relative_path: &str) -> bool {
        let literal = to_literal_pathspec(repo_relative_path);
        let result = self
            .run_args(
                repo_root,
                &["ls-files", "--unmerged", "-z", "--", &literal],
                GitRunKind::Command,
                &[],
            )
            .await;
        match result {
            Ok(result)
                if !result.timed_out && !result.output_truncated && result.exit_code == Some(0) =>
            {
                !result.stdout.is_empty()
            }
            Ok(result) => {
                tracing::warn!(
                    "git ls-files --unmerged failed; treat as not conflicted repoRoot={} exitCode={:?} timedOut={}",
                    repo_root,
                    result.exit_code,
                    result.timed_out
                );
                false
            }
            Err(_) => false,
        }
    }

    async fn compare_restored_branch_file(
        &self,
        repo_root: &str,
        absolute_path: &str,
        before_content: &str,
        numstat: bool,
    ) -> Result<GitCommandResult, Error> {
        let temp_dir =
            std::env::temp_dir().join(format!("git-branch-diff-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&temp_dir).map_err(|error| {
            plain_error(format!(
                "Failed to create temporary diff directory {}: {error}",
                temp_dir.display()
            ))
        })?;
        let before_path = temp_dir.join("before");
        let write_result = fs::write(&before_path, before_content.as_bytes());
        let result = match write_result {
            Ok(()) => {
                let before_string = before_path.to_string_lossy().into_owned();
                let mut args: Vec<String> = vec!["diff".to_owned(), "--no-index".to_owned()];
                if numstat {
                    args.push("--numstat".to_owned());
                    args.push("-z".to_owned());
                } else {
                    args.push("--no-color".to_owned());
                    args.push("--binary".to_owned());
                }
                args.push("--".to_owned());
                args.push(before_string);
                args.push(absolute_path.to_owned());
                self.run_owned(repo_root, args, GitRunKind::Diff, &[]).await
            }
            Err(error) => Err(plain_error(format!(
                "Failed to write temporary diff baseline: {error}"
            ))),
        };
        let _ = fs::remove_dir_all(&temp_dir);
        result
    }

    async fn resolve_branch_comparison_base(
        &self,
        repo_root: &str,
        tracking_branch_name: Option<&str>,
        branch_name: Option<&str>,
    ) -> Result<String, BranchComparisonError> {
        let Some(tracking) = tracking_branch_name.filter(|value| !value.is_empty()) else {
            let head = self
                .run_args(
                    repo_root,
                    &["rev-parse", "--verify", "--quiet", "HEAD"],
                    GitRunKind::Command,
                    &[],
                )
                .await?;
            ensure_git_command_succeeded("git rev-parse HEAD", &head, &[0, 1])?;
            if head.exit_code == Some(0) {
                return Ok(head.stdout.trim().to_owned());
            }
            let null_device = if cfg!(windows) { "NUL" } else { "/dev/null" };
            let empty_tree = self
                .run_args(
                    repo_root,
                    &["hash-object", "-t", "tree", null_device],
                    GitRunKind::Command,
                    &[],
                )
                .await?;
            ensure_git_command_succeeded("git hash-object empty tree", &empty_tree, &[0])?;
            return Ok(empty_tree.stdout.trim().to_owned());
        };

        let result = self
            .run_args(
                repo_root,
                &["merge-base", tracking, "HEAD"],
                GitRunKind::Command,
                &[],
            )
            .await?;
        if !result.timed_out
            && !result.output_truncated
            && result.exit_code == Some(1)
            && result.stdout.trim().is_empty()
            && result.stderr.trim().is_empty()
        {
            return Err(BranchComparisonError::NoCommonHistory {
                branch_name: branch_name.map(str::to_owned),
                tracking_branch_name: tracking.to_owned(),
            });
        }
        ensure_git_command_succeeded("git merge-base upstream HEAD", &result, &[0])?;
        Ok(result.stdout.trim().to_owned())
    }

    pub async fn get_diff(&self, params: &GitDiffQuery) -> Result<GitDiffResult, Error> {
        let resolution = self.resolve_repository(&params.workspace_path).await?;
        let absolute_path = if is_absolute_path_str(&params.path) {
            params.path.clone()
        } else {
            resolve_native(&params.workspace_path, &params.path)
        };
        if !resolution.is_git_available {
            return Ok(to_unavailable_diff(
                &absolute_path,
                "Git binary is not available in the current environment.",
            ));
        }
        if !resolution.is_repository {
            return Ok(to_unavailable_diff(
                &absolute_path,
                "Workspace is not inside a Git repository.",
            ));
        }
        let repo_relative_path = normalize_input_path(
            &resolution.repo_root,
            &resolution.workspace_path,
            &params.path,
        )?;

        if params.source_id.as_deref() == Some("branch") {
            let status = self.get_status(&params.workspace_path).await?;
            let base_ref = self
                .resolve_branch_comparison_base(
                    &resolution.repo_root,
                    status.summary.tracking_branch_name.as_deref(),
                    status.summary.branch_name.as_deref(),
                )
                .await
                .map_err(BranchComparisonError::into_rpc_error)?;
            let branch_diff_result = self
                .run_args(
                    &resolution.repo_root,
                    &[
                        "diff",
                        "--no-color",
                        "--binary",
                        "--find-renames",
                        &base_ref,
                        "--",
                        &repo_relative_path,
                    ],
                    GitRunKind::Diff,
                    &[],
                )
                .await?;
            let parsed_branch_diff = to_diff_result(
                &absolute_path,
                &branch_diff_result,
                &[0],
                "No branch comparison diff is available for this file.",
                "Binary diff is not previewable.",
            );
            let before_content = self
                .read_git_blob_preview_content(
                    &resolution.repo_root,
                    &base_ref,
                    &repo_relative_path,
                )
                .await;
            let after_content = read_working_tree_preview_content(&absolute_path);
            let is_untracked = status
                .entries
                .iter()
                .any(|entry| entry.path == repo_relative_path && entry.is_untracked);
            if is_untracked {
                if before_content.is_none() {
                    if !branch_diff_result.stdout.is_empty() {
                        return Ok(to_unavailable_diff(
                            &absolute_path,
                            "Branch base content is not previewable.",
                        ));
                    }
                    let fallback = GitDiffQuery {
                        workspace_path: params.workspace_path.clone(),
                        path: params.path.clone(),
                        staged: Some(false),
                        source_id: Some("unstaged".to_owned()),
                    };
                    return Box::pin(self.get_diff(&fallback)).await;
                }
                let before = before_content.unwrap_or_default();
                let restored_diff = self
                    .compare_restored_branch_file(
                        &resolution.repo_root,
                        &absolute_path,
                        &before,
                        false,
                    )
                    .await?;
                let parsed_restored = to_diff_result(
                    &absolute_path,
                    &restored_diff,
                    &[0, 1],
                    "No diff output available.",
                    "Binary diff is not previewable.",
                );
                let contents = after_content.map(|after| (before, after));
                return Ok(with_diff_contents(parsed_restored, contents));
            }
            let contents = before_content.zip(after_content);
            return Ok(with_diff_contents(parsed_branch_diff, contents));
        }

        let staged = params
            .staged
            .unwrap_or(params.source_id.as_deref() == Some("staged"));
        if !staged
            && self
                .is_unmerged_path(&resolution.repo_root, &repo_relative_path)
                .await
        {
            let literal = to_literal_pathspec(&repo_relative_path);
            let conflicted_result = self
                .run_args(
                    &resolution.repo_root,
                    &["diff", "HEAD", "--no-color", "--binary", "--", &literal],
                    GitRunKind::Diff,
                    &[],
                )
                .await?;
            let parsed = to_diff_result(
                &absolute_path,
                &conflicted_result,
                &[0],
                "No Git diff is available for this file.",
                "Binary diff is not previewable.",
            );
            let before = self
                .read_git_blob_preview_content(&resolution.repo_root, "HEAD", &repo_relative_path)
                .await;
            let after = read_working_tree_preview_content(&absolute_path);
            let contents = match (before, after) {
                (Some(before), Some(after)) => Some((before, after)),
                _ => None,
            };
            return Ok(with_diff_contents(parsed, contents));
        }

        let diff_result = if staged {
            self.run_args(
                &resolution.repo_root,
                &[
                    "diff",
                    "--cached",
                    "--no-color",
                    "--binary",
                    "--",
                    &repo_relative_path,
                ],
                GitRunKind::Diff,
                &[],
            )
            .await?
        } else {
            self.run_args(
                &resolution.repo_root,
                &["diff", "--no-color", "--binary", "--", &repo_relative_path],
                GitRunKind::Diff,
                &[],
            )
            .await?
        };
        let parsed_diff = to_diff_result(
            &absolute_path,
            &diff_result,
            &[0],
            "No Git diff is available for this file.",
            "Binary diff is not previewable.",
        );
        if parsed_diff.availability != GitDiffAvailability::Unavailable || staged {
            let contents = if staged {
                self.read_staged_diff_contents(&resolution.repo_root, &repo_relative_path)
                    .await
            } else {
                self.read_unstaged_diff_contents(
                    &resolution.repo_root,
                    &absolute_path,
                    &repo_relative_path,
                )
                .await
            };
            return Ok(with_diff_contents(parsed_diff, contents));
        }

        if !Path::new(&absolute_path).exists() {
            return Ok(parsed_diff);
        }

        if let Some(untracked_diff) = build_untracked_text_diff_result(
            &absolute_path,
            &repo_relative_path,
            DEFAULT_GIT_DIFF_BYTES,
        ) {
            return Ok(untracked_diff);
        }

        let null_device = if cfg!(windows) { "NUL" } else { "/dev/null" };
        let no_index_result = self
            .run_args(
                &resolution.repo_root,
                &[
                    "diff",
                    "--no-index",
                    "--no-color",
                    "--binary",
                    null_device,
                    &absolute_path,
                ],
                GitRunKind::Diff,
                &[],
            )
            .await?;
        Ok(to_diff_result(
            &absolute_path,
            &no_index_result,
            &[0, 1],
            "No previewable diff is available for this file.",
            "Binary diff is not previewable.",
        ))
    }

    // ── Branch comparison ────────────────────────────────────────────────

    async fn read_branch_records_for_paths(
        &self,
        repo_root: &str,
        base_ref: &str,
        paths: &[String],
    ) -> OrderedMap<LineStat> {
        let mut records = OrderedMap::new();
        for batch in paths.chunks(CONFLICTED_STATS_BATCH_SIZE) {
            let mut args: Vec<String> = vec![
                "diff".to_owned(),
                "--numstat".to_owned(),
                "-z".to_owned(),
                base_ref.to_owned(),
                "--".to_owned(),
            ];
            args.extend(batch.iter().map(|path| to_literal_pathspec(path)));
            let Ok(result) = self
                .run_owned(repo_root, args, GitRunKind::Command, &[])
                .await
            else {
                continue;
            };
            if result.timed_out || result.output_truncated || result.exit_code != Some(0) {
                tracing::warn!(
                    "branch records for untracked paths unavailable repoRoot={} exitCode={:?} timedOut={}",
                    repo_root,
                    result.exit_code,
                    result.timed_out
                );
                continue;
            }
            for (path, stat) in parse_numstat(&result.stdout).iter() {
                records.insert(path.clone(), stat.clone());
            }
        }
        records
    }

    async fn read_truncated_branch_total(
        &self,
        repo_root: &str,
        workspace_in_repo_path: &str,
        base_ref: &str,
        untracked_adjustment: (i64, i64, i64),
    ) -> Option<GitBranchComparisonTotal> {
        let mut args: Vec<String> = vec![
            "diff".to_owned(),
            "--shortstat".to_owned(),
            "--find-renames".to_owned(),
            base_ref.to_owned(),
            "--".to_owned(),
        ];
        args.extend(to_workspace_pathspec(workspace_in_repo_path));
        let result = self
            .run_owned(repo_root, args, GitRunKind::Command, &[])
            .await
            .ok()?;
        if result.timed_out || result.output_truncated || result.exit_code != Some(0) {
            tracing::warn!(
                "branch comparison total unavailable repoRoot={} exitCode={:?} timedOut={}",
                repo_root,
                result.exit_code,
                result.timed_out
            );
            return None;
        }
        let (files, added, removed) = parse_status_shortstat_or_default(&result.stdout);
        Some(GitBranchComparisonTotal {
            files: files + untracked_adjustment.0,
            added: added + untracked_adjustment.1,
            removed: removed + untracked_adjustment.2,
        })
    }

    pub async fn get_branch_comparison_from_status(
        &self,
        status: &GitStatusSnapshot,
    ) -> Result<GitBranchComparisonSnapshot, BranchComparisonError> {
        if !status.resolution.is_git_available || !status.resolution.is_repository {
            return Ok(GitBranchComparisonSnapshot {
                resolution: status.resolution.clone(),
                base_ref: status.summary.tracking_branch_name.clone(),
                head_ref: Some(
                    status
                        .summary
                        .branch_name
                        .clone()
                        .unwrap_or_else(|| "HEAD".to_owned()),
                ),
                comparison_label: None,
                changes: Vec::new(),
                truncation: None,
            });
        }

        let repo_root = status.resolution.repo_root.clone();
        let scope = status.resolution.workspace_in_repo_path.clone();
        let base_ref = self
            .resolve_branch_comparison_base(
                &repo_root,
                status.summary.tracking_branch_name.as_deref(),
                status.summary.branch_name.as_deref(),
            )
            .await?;

        let mut args: Vec<String> = vec![
            "diff".to_owned(),
            "--numstat".to_owned(),
            "-z".to_owned(),
            "--find-renames".to_owned(),
            base_ref.clone(),
            "--".to_owned(),
        ];
        args.extend(to_workspace_pathspec(&scope));
        let result = self
            .run_owned(&repo_root, args, GitRunKind::Command, &[])
            .await?;
        let truncated = result.output_truncated && !result.timed_out;
        if !truncated {
            ensure_git_command_succeeded("git diff --numstat merge-base", &result, &[0])?;
        }
        let source = if truncated {
            drop_incomplete_numstat_record(&result.stdout)
        } else {
            result.stdout.as_str()
        };
        let mut stats = parse_numstat(source);

        let extra_records = if truncated {
            let missing: Vec<String> = status
                .untracked_stats
                .keys()
                .filter(|path| {
                    !stats.contains_key(path) && is_path_in_workspace_scope(path, &scope)
                })
                .cloned()
                .collect();
            self.read_branch_records_for_paths(&repo_root, &base_ref, &missing)
                .await
        } else {
            OrderedMap::new()
        };

        let mut adjustment: (i64, i64, i64) = (0, 0, 0);
        let untracked_entries: Vec<(String, LineStat)> = status
            .untracked_stats
            .iter()
            .map(|(path, stat)| (path.clone(), stat.clone()))
            .collect();
        for (path, stat) in untracked_entries {
            let in_scope = is_path_in_workspace_scope(&path, &scope);
            let deleted_record = stats
                .get(&path)
                .cloned()
                .or_else(|| extra_records.get(&path).cloned());
            if let Some(deleted_record) = deleted_record {
                let before_content = self
                    .read_git_blob_preview_content(&repo_root, &base_ref, &path)
                    .await;
                let Some(before_content) = before_content else {
                    return Err(BranchComparisonError::Failed(plain_error(
                        "Cannot compare a restored file with unreadable branch base content.",
                    )));
                };
                let absolute = to_absolute_path(&repo_root, &path);
                let restored = self
                    .compare_restored_branch_file(&repo_root, &absolute, &before_content, true)
                    .await?;
                ensure_git_command_succeeded("git diff --no-index --numstat", &restored, &[0, 1])?;
                stats.remove(&path);
                let restored_stat = parse_numstat(&restored.stdout).first_value().cloned();
                if let Some(ref restored_stat) = restored_stat {
                    stats.insert(
                        path.clone(),
                        LineStat {
                            added: restored_stat.added,
                            removed: restored_stat.removed,
                            kind: None,
                            original_path: None,
                        },
                    );
                }
                if in_scope {
                    adjustment.1 +=
                        restored_stat.as_ref().map(|s| s.added).unwrap_or(0) - deleted_record.added;
                    adjustment.2 += restored_stat.as_ref().map(|s| s.removed).unwrap_or(0)
                        - deleted_record.removed;
                }
            } else {
                stats.insert(
                    path.clone(),
                    LineStat {
                        added: stat.added,
                        removed: stat.removed,
                        kind: Some(GitChangeKind::Added),
                        original_path: None,
                    },
                );
                if in_scope {
                    adjustment.0 += 1;
                    adjustment.1 += stat.added;
                    adjustment.2 += stat.removed;
                }
            }
        }

        let changes: Vec<GitBranchComparisonChange> = stats
            .iter()
            .map(|(path, stat)| GitBranchComparisonChange {
                path: path.clone(),
                original_path: stat.original_path.clone(),
                kind: infer_kind_from_numstat(stat),
                added: stat.added,
                removed: stat.removed,
            })
            .collect();

        let truncation = if truncated {
            Some(GitBranchComparisonTruncation {
                limit_bytes: DEFAULT_GIT_OUTPUT_BYTES as i64,
                total: self
                    .read_truncated_branch_total(&repo_root, &scope, &base_ref, adjustment)
                    .await,
            })
        } else {
            None
        };

        let comparison_label = status
            .summary
            .tracking_branch_name
            .as_deref()
            .map(|tracking| match status.summary.branch_name.as_deref() {
                Some(branch) => format!("{branch} -> {tracking}"),
                None => format!("HEAD -> {tracking}"),
            });

        Ok(GitBranchComparisonSnapshot {
            resolution: status.resolution.clone(),
            base_ref: status.summary.tracking_branch_name.clone(),
            head_ref: Some(
                status
                    .summary
                    .branch_name
                    .clone()
                    .unwrap_or_else(|| "HEAD".to_owned()),
            ),
            comparison_label,
            changes,
            truncation,
        })
    }

    pub async fn get_branch_comparison(
        &self,
        workspace_path: &str,
    ) -> Result<GitBranchComparisonSnapshot, BranchComparisonError> {
        let status = self.get_status(workspace_path).await?;
        self.get_branch_comparison_from_status(&status).await
    }

    // ── Working tree mutations ───────────────────────────────────────────

    async fn normalize_paths(
        &self,
        resolution: &GitResolvedRepository,
        paths: &[String],
    ) -> Result<Vec<String>, Error> {
        let mut normalized = Vec::new();
        for path in paths {
            normalized.push(normalize_input_path(
                &resolution.repo_root,
                &resolution.workspace_path,
                path,
            )?);
        }
        Ok(dedup_paths(&normalized))
    }

    pub async fn stage(&self, workspace_path: &str, paths: &[String]) -> Result<(), Error> {
        let resolution = self.resolve_repository(workspace_path).await?;
        ensure_repository_available(&resolution, "stage paths")?;
        let repo_paths = self.normalize_paths(&resolution, paths).await?;
        if repo_paths.is_empty() {
            return Ok(());
        }
        let mut args: Vec<String> = vec!["add".to_owned(), "--".to_owned()];
        args.extend(repo_paths);
        let result = self
            .run_owned(&resolution.repo_root, args, GitRunKind::Command, &[])
            .await?;
        ensure_git_command_succeeded("git add", &result, &[0])?;
        Ok(())
    }

    pub async fn unstage(&self, workspace_path: &str, paths: &[String]) -> Result<(), Error> {
        let resolution = self.resolve_repository(workspace_path).await?;
        ensure_repository_available(&resolution, "unstage paths")?;
        let repo_paths = self.normalize_paths(&resolution, paths).await?;
        if repo_paths.is_empty() {
            return Ok(());
        }
        let mut args: Vec<String> =
            vec!["restore".to_owned(), "--staged".to_owned(), "--".to_owned()];
        args.extend(repo_paths);
        let result = self
            .run_owned(&resolution.repo_root, args, GitRunKind::Command, &[])
            .await?;
        ensure_git_command_succeeded("git restore --staged", &result, &[0])?;
        Ok(())
    }

    pub async fn discard(
        &self,
        workspace_path: &str,
        paths: &[String],
        staged: bool,
    ) -> Result<(), Error> {
        let resolution = self.resolve_repository(workspace_path).await?;
        ensure_repository_available(&resolution, "discard paths")?;
        let repo_paths = self.normalize_paths(&resolution, paths).await?;
        if repo_paths.is_empty() {
            return Ok(());
        }
        let mut args: Vec<String> = if staged {
            vec![
                "restore".to_owned(),
                "--source=HEAD".to_owned(),
                "--staged".to_owned(),
                "--worktree".to_owned(),
                "--".to_owned(),
            ]
        } else {
            vec![
                "restore".to_owned(),
                "--worktree".to_owned(),
                "--".to_owned(),
            ]
        };
        args.extend(repo_paths);
        let result = self
            .run_owned(&resolution.repo_root, args, GitRunKind::Command, &[])
            .await?;
        ensure_git_command_succeeded("git restore", &result, &[0])?;
        Ok(())
    }

    pub async fn commit(
        &self,
        workspace_path: &str,
        message: &str,
        paths: Option<&[String]>,
        staged_only: Option<bool>,
    ) -> Result<String, Error> {
        let resolution = self.resolve_repository(workspace_path).await?;
        ensure_repository_available(&resolution, "commit changes")?;
        let trimmed_message = message.trim();
        if trimmed_message.is_empty() {
            return Err(plain_error("Commit message cannot be empty"));
        }
        let repo_paths = match paths {
            Some(paths) if !paths.is_empty() => self.normalize_paths(&resolution, paths).await?,
            _ => Vec::new(),
        };

        if staged_only == Some(true) && !repo_paths.is_empty() {
            return self
                .commit_selected_staged_paths(&resolution, trimmed_message, &repo_paths)
                .await;
        }

        let mut args: Vec<String> = vec![
            "commit".to_owned(),
            "-m".to_owned(),
            trimmed_message.to_owned(),
        ];
        if !repo_paths.is_empty() {
            args.push("--".to_owned());
            args.extend(repo_paths);
        }
        let commit_result = self
            .run_owned(&resolution.repo_root, args, GitRunKind::Command, &[])
            .await?;
        ensure_git_command_succeeded("git commit", &commit_result, &[0])?;

        let hash_result = self
            .run_args(
                &resolution.repo_root,
                &["rev-parse", "HEAD"],
                GitRunKind::Command,
                &[],
            )
            .await?;
        ensure_git_command_succeeded("git rev-parse HEAD", &hash_result, &[0])?;
        Ok(hash_result.stdout.trim().to_owned())
    }

    async fn commit_selected_staged_paths(
        &self,
        resolution: &GitResolvedRepository,
        trimmed_message: &str,
        repo_paths: &[String],
    ) -> Result<String, Error> {
        let repo_root = &resolution.repo_root;

        let mut scoped_status_args: Vec<String> = vec![
            "status".to_owned(),
            "--porcelain=v2".to_owned(),
            "-z".to_owned(),
            "--".to_owned(),
        ];
        scoped_status_args.extend(repo_paths.iter().cloned());
        let scoped_status_result = self
            .run_owned(repo_root, scoped_status_args, GitRunKind::Command, &[])
            .await?;
        ensure_git_command_succeeded("git status selected paths", &scoped_status_result, &[0])?;
        let scoped_parsed = parse_status_porcelain(&scoped_status_result.stdout);
        let mut cleanup_candidates: Vec<String> = repo_paths.to_vec();
        for entry in &scoped_parsed.entries {
            if repo_paths.iter().any(|path| path == &entry.path) {
                if let Some(original) = &entry.original_path {
                    cleanup_candidates.push(original.clone());
                }
            }
        }
        let cleanup_repo_paths = dedup_paths(&cleanup_candidates);

        let mut staged_entries_args: Vec<String> = vec![
            "ls-files".to_owned(),
            "--stage".to_owned(),
            "-z".to_owned(),
            "--".to_owned(),
        ];
        staged_entries_args.extend(repo_paths.iter().cloned());
        let staged_entries_result = self
            .run_owned(repo_root, staged_entries_args, GitRunKind::Command, &[])
            .await?;
        ensure_git_command_succeeded(
            "git ls-files selected staged entries",
            &staged_entries_result,
            &[0],
        )?;
        let staged_entries = parse_git_index_entries(&staged_entries_result.stdout)?;
        if staged_entries.iter().any(|entry| entry.stage != "0") {
            return Err(plain_error(
                "Cannot commit selected staged paths while index conflicts exist.",
            ));
        }

        let head_result = self
            .run_args(
                repo_root,
                &["rev-parse", "--verify", "HEAD"],
                GitRunKind::Command,
                &[],
            )
            .await?;
        let parent_hash = if head_result.exit_code == Some(0) {
            Some(head_result.stdout.trim().to_owned())
        } else {
            None
        };

        let temp_dir =
            std::env::temp_dir().join(format!("witcode-git-index-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&temp_dir).map_err(|error| {
            plain_error(format!(
                "Failed to create temporary Git index directory {}: {error}",
                temp_dir.display()
            ))
        })?;
        let temp_index_path = temp_dir.join("index").to_string_lossy().into_owned();
        let temp_env = vec![("GIT_INDEX_FILE".to_owned(), temp_index_path)];

        let result = async {
            let read_tree_args: Vec<String> = match &parent_hash {
                Some(parent) => vec!["read-tree".to_owned(), parent.clone()],
                None => vec!["read-tree".to_owned(), "--empty".to_owned()],
            };
            let read_tree_result = self
                .run_owned(repo_root, read_tree_args, GitRunKind::Command, &temp_env)
                .await?;
            ensure_git_command_succeeded(
                "git read-tree selected commit base",
                &read_tree_result,
                &[0],
            )?;

            if !cleanup_repo_paths.is_empty() {
                let mut remove_args: Vec<String> = vec![
                    "update-index".to_owned(),
                    "--force-remove".to_owned(),
                    "--".to_owned(),
                ];
                remove_args.extend(cleanup_repo_paths.iter().cloned());
                let remove_result = self
                    .run_owned(repo_root, remove_args, GitRunKind::Command, &temp_env)
                    .await?;
                ensure_git_command_succeeded(
                    "git update-index remove selected paths",
                    &remove_result,
                    &[0],
                )?;
            }

            for entry in &staged_entries {
                let add_result = self
                    .run_args(
                        repo_root,
                        &[
                            "update-index",
                            "--add",
                            "--cacheinfo",
                            &entry.mode,
                            &entry.object_hash,
                            &entry.path,
                        ],
                        GitRunKind::Command,
                        &temp_env,
                    )
                    .await?;
                ensure_git_command_succeeded(
                    "git update-index add selected paths",
                    &add_result,
                    &[0],
                )?;
            }

            let scoped_commit = self
                .run_args(
                    repo_root,
                    &["commit", "-m", trimmed_message],
                    GitRunKind::Command,
                    &temp_env,
                )
                .await?;
            ensure_git_command_succeeded("git commit selected staged paths", &scoped_commit, &[0])?;

            let hash_result = self
                .run_args(
                    repo_root,
                    &["rev-parse", "HEAD"],
                    GitRunKind::Command,
                    &temp_env,
                )
                .await?;
            ensure_git_command_succeeded("git rev-parse selected commit HEAD", &hash_result, &[0])?;
            let commit_hash = hash_result.stdout.trim().to_owned();

            let mut reset_args: Vec<String> = vec![
                "reset".to_owned(),
                "--quiet".to_owned(),
                "HEAD".to_owned(),
                "--".to_owned(),
            ];
            reset_args.extend(cleanup_repo_paths.iter().cloned());
            let reset_result = self
                .run_owned(repo_root, reset_args, GitRunKind::Command, &[])
                .await?;
            ensure_git_command_succeeded(
                "git reset selected committed paths",
                &reset_result,
                &[0],
            )?;
            Ok::<String, Error>(commit_hash)
        }
        .await;

        let _ = fs::remove_dir_all(&temp_dir);
        result
    }

    // ── Push ─────────────────────────────────────────────────────────────

    async fn read_optional_git_config(
        &self,
        repo_root: &str,
        key: &str,
    ) -> Result<Option<String>, Error> {
        let result = self
            .run_args(
                repo_root,
                &["config", "--get", key],
                GitRunKind::Command,
                &[],
            )
            .await?;
        if result.timed_out || result.output_truncated {
            ensure_git_command_succeeded(&format!("git config --get {key}"), &result, &[0])?;
        }
        if result.exit_code == Some(0) {
            let value = result.stdout.trim();
            return Ok(if value.is_empty() {
                None
            } else {
                Some(value.to_owned())
            });
        }
        if result.exit_code == Some(1) {
            return Ok(None);
        }
        ensure_git_command_succeeded(&format!("git config --get {key}"), &result, &[0])?;
        Ok(None)
    }

    async fn list_remotes(&self, repo_root: &str) -> Result<Vec<String>, Error> {
        let result = self
            .run_args(repo_root, &["remote"], GitRunKind::Command, &[])
            .await?;
        ensure_git_command_succeeded("git remote", &result, &[0])?;
        Ok(parse_remote_list(&result.stdout))
    }

    async fn resolve_push_remote(&self, status: &GitStatusSnapshot) -> Result<String, Error> {
        ensure_repository_available(&status.resolution, "push changes")?;
        let repo_root = &status.resolution.repo_root;
        let branch_name = status.summary.branch_name.as_deref().unwrap_or("").trim();
        if branch_name.is_empty() {
            return Err(plain_error(
                "Cannot resolve a Git push remote without a current branch.",
            ));
        }
        if let Some(remote) = self
            .read_optional_git_config(repo_root, &format!("branch.{branch_name}.remote"))
            .await?
            .filter(|value| !value.is_empty())
        {
            return Ok(remote);
        }
        if let Some(remote) = self
            .read_optional_git_config(repo_root, "remote.pushDefault")
            .await?
            .filter(|value| !value.is_empty())
        {
            return Ok(remote);
        }
        let remotes = self.list_remotes(repo_root).await?;
        if remotes.iter().any(|remote| remote == "origin") {
            return Ok("origin".to_owned());
        }
        if remotes.len() == 1 {
            return Ok(remotes[0].clone());
        }
        if remotes.is_empty() {
            return Err(plain_error(
                "No Git remote is configured for the current repository.",
            ));
        }
        Err(plain_error(
            "Multiple Git remotes are configured. Configure branch.<name>.remote or remote.pushDefault first.",
        ))
    }

    pub async fn push(&self, workspace_path: &str) -> Result<GitPushResult, Error> {
        let status = self.get_status(workspace_path).await?;
        ensure_repository_available(&status.resolution, "push changes")?;
        let repo_root = status.resolution.repo_root.clone();
        let branch_name = status
            .summary
            .branch_name
            .as_deref()
            .unwrap_or("")
            .trim()
            .to_owned();
        if status.summary.head_ref_type != GitHeadRefType::Branch || branch_name.is_empty() {
            return Err(plain_error("Cannot push while HEAD is detached."));
        }
        let tracking = status.summary.tracking_branch_name.clone();
        let has_tracking_branch = tracking.as_deref().is_some_and(|value| !value.is_empty());
        let remote_name = if has_tracking_branch {
            parse_tracking_remote_name(tracking.as_deref())
        } else {
            Some(self.resolve_push_remote(&status).await?)
        };
        let push_args: Vec<String> = if has_tracking_branch {
            vec!["push".to_owned()]
        } else {
            vec![
                "push".to_owned(),
                "--set-upstream".to_owned(),
                remote_name.clone().unwrap_or_else(|| "origin".to_owned()),
                branch_name.clone(),
            ]
        };
        let push_result = self
            .run_owned(&repo_root, push_args, GitRunKind::Push, &[])
            .await?;
        ensure_git_command_succeeded("git push", &push_result, &[0])?;

        let next_status = self.get_status(workspace_path).await?;
        let next_remote =
            parse_tracking_remote_name(next_status.summary.tracking_branch_name.as_deref());
        Ok(GitPushResult {
            branch_name: Some(branch_name),
            tracking_branch_name: next_status.summary.tracking_branch_name.clone(),
            remote_name: remote_name.or(next_remote),
            set_upstream: !has_tracking_branch,
            summary: next_status.summary,
        })
    }

    // ── Identity ─────────────────────────────────────────────────────────

    pub async fn get_identity(&self, workspace_path: &str) -> Result<GitIdentity, Error> {
        let resolution = self.resolve_repository(workspace_path).await?;
        if !resolution.is_git_available || !resolution.is_repository {
            return Ok(GitIdentity {
                user_name: None,
                user_email: None,
                name_source: None,
                email_source: None,
                scope_label: None,
            });
        }
        let repo_root = resolution.repo_root;
        let name_future = self.run_args(
            &repo_root,
            &[
                "config",
                "--show-scope",
                "--show-origin",
                "--get",
                "user.name",
            ],
            GitRunKind::Command,
            &[],
        );
        let email_future = self.run_args(
            &repo_root,
            &[
                "config",
                "--show-scope",
                "--show-origin",
                "--get",
                "user.email",
            ],
            GitRunKind::Command,
            &[],
        );
        let (name_result, email_result) = tokio::join!(name_future, email_future);
        let name = parse_git_config_value(&name_result?)?;
        let email = parse_git_config_value(&email_result?)?;
        Ok(GitIdentity {
            user_name: name.value,
            user_email: email.value,
            name_source: name.source,
            email_source: email.source,
            scope_label: name.scope.or(email.scope),
        })
    }
}

/// Returns current wall-clock milliseconds since the Unix epoch.
pub fn now_millis() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_millis() as i64)
        .unwrap_or(0)
}
