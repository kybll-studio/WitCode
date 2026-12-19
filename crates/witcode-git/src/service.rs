//! `GitService`: the public Rust API behind the `git` ServiceChannel.

use std::path::PathBuf;
use std::sync::Arc;

use witcode_rpc::Error;
use witcode_storage::paths::WitcodePaths;

use crate::command::GitCommandProvider;
use crate::commit_message::{
    filter_commit_message_files_by_current_session, CommitMessageGenerationError,
    CommitMessageGenerator, GitCommitMessageInput,
};
use crate::error::plain_error;
use crate::repo::{get_changes_for_source, to_branch_comparison, BranchComparisonError, GitRepo};
use crate::types::*;

const COMMIT_MESSAGE_DIFF_FILE_LIMIT: usize = 8;

#[derive(Default)]
pub struct GitServiceOptions {
    pub paths: Option<WitcodePaths>,
    /// When set, only these binary candidates are probed (in order). When
    /// `None`, the upstream candidate list (`WITCODE_GIT_BINARY`, `git`,
    /// Windows Program Files fallbacks) is used.
    pub git_binary_candidates: Option<Vec<String>>,
    pub commit_message_generator: Option<Arc<dyn CommitMessageGenerator>>,
}

pub struct GitService {
    #[allow(dead_code)]
    paths: WitcodePaths,
    repo: Arc<GitRepo>,
    commit_message_generator: Option<Arc<dyn CommitMessageGenerator>>,
}

impl GitService {
    /// Creates a service using the default git binary discovery and the
    /// supplied WitCode data paths.
    pub fn new(paths: WitcodePaths) -> Self {
        Self::with_options(GitServiceOptions {
            paths: Some(paths),
            ..GitServiceOptions::default()
        })
    }

    /// Convenience constructor for tests / embedded hosts.
    pub fn with_data_dir(base_dir: impl Into<PathBuf>) -> Self {
        Self::new(WitcodePaths::with_base_dir(base_dir))
    }

    pub fn with_options(options: GitServiceOptions) -> Self {
        let candidates = match options.git_binary_candidates {
            Some(candidates) => candidates,
            None => crate::config::default_git_binary_candidates(),
        };
        let provider = Arc::new(GitCommandProvider::new(candidates));
        let paths = options
            .paths
            .unwrap_or_else(|| WitcodePaths::with_base_dir(std::env::temp_dir()));
        Self {
            paths,
            repo: Arc::new(GitRepo::new(provider)),
            commit_message_generator: options.commit_message_generator,
        }
    }

    pub fn paths(&self) -> &WitcodePaths {
        &self.paths
    }

    pub async fn get_repository_summary(
        &self,
        request: &GitRepositoryRequest,
    ) -> Result<GitRepositorySummary, Error> {
        let status = self.repo.get_status(&request.workspace_path).await?;
        Ok(status.summary)
    }

    pub async fn get_workspace_repository_info(
        &self,
        request: &GitRepositoryRequest,
    ) -> Result<GitWorkspaceRepositoryInfo, Error> {
        self.repo
            .get_workspace_repository_info(&request.workspace_path)
            .await
    }

    pub async fn get_local_branches(
        &self,
        request: &GitRepositoryRequest,
    ) -> Result<GitLocalBranchListResult, Error> {
        self.repo.list_local_branches(&request.workspace_path).await
    }

    pub async fn get_commit_graph(
        &self,
        request: &GitCommitGraphRequest,
    ) -> Result<GitCommitGraphResult, Error> {
        self.repo
            .get_commit_graph(&request.workspace_path, request.max_count, request.skip)
            .await
    }

    pub async fn switch_branch(
        &self,
        request: &GitSwitchBranchRequest,
    ) -> Result<GitBranchMutationResult, Error> {
        self.repo
            .switch_branch(&request.workspace_path, &request.target_branch_name)
            .await
    }

    pub async fn create_branch_and_switch(
        &self,
        request: &GitCreateBranchRequest,
    ) -> Result<GitBranchMutationResult, Error> {
        self.repo
            .create_branch_and_switch(
                &request.workspace_path,
                &request.branch_name,
                request.start_point.as_deref(),
            )
            .await
    }

    pub async fn get_changes(
        &self,
        request: &GitChangesRequest,
    ) -> Result<Vec<GitFileChange>, Error> {
        let status = self.repo.get_status(&request.workspace_path).await?;
        Ok(get_changes_for_source(&status, &request.source_id))
    }

    pub async fn get_ignored_paths(
        &self,
        request: &GitIgnoredPathsRequest,
    ) -> Result<Vec<String>, Error> {
        self.repo
            .get_ignored_paths(&request.workspace_path, &request.paths)
            .await
    }

    pub async fn get_diff(&self, request: &GitDiffQuery) -> Result<GitDiffResult, Error> {
        self.repo.get_diff(request).await
    }

    pub async fn get_branch_comparison(
        &self,
        request: &GitRepositoryRequest,
    ) -> Result<GitBranchComparison, Error> {
        let snapshot = self
            .repo
            .get_branch_comparison(&request.workspace_path)
            .await
            .map_err(BranchComparisonError::into_rpc_error)?;
        Ok(to_branch_comparison(&snapshot))
    }

    pub async fn stage_paths(&self, request: &GitPathMutationRequest) -> Result<(), Error> {
        self.repo
            .stage(&request.workspace_path, &request.paths)
            .await
    }

    pub async fn unstage_paths(&self, request: &GitPathMutationRequest) -> Result<(), Error> {
        self.repo
            .unstage(&request.workspace_path, &request.paths)
            .await
    }

    pub async fn discard_paths(&self, request: &GitDiscardPathsRequest) -> Result<(), Error> {
        self.repo
            .discard(
                &request.workspace_path,
                &request.paths,
                request.staged.unwrap_or(false),
            )
            .await
    }

    pub async fn generate_commit_message(
        &self,
        request: &GitGenerateCommitMessageRequest,
    ) -> Result<GitGenerateCommitMessageResult, Error> {
        let Some(generator) = &self.commit_message_generator else {
            return Err(plain_error("Commit message generation is not available."));
        };
        let include_unstaged = request.include_unstaged.unwrap_or(true);
        let status = self.repo.get_status(&request.workspace_path).await?;
        let mut files: Vec<GitFileChange> = Vec::new();
        if include_unstaged {
            files.extend(get_changes_for_source(&status, "unstaged"));
        }
        files.extend(get_changes_for_source(&status, "staged"));
        let files = filter_commit_message_files_by_current_session(
            &files,
            &request.workspace_path,
            &status.resolution.repo_root,
            &status.resolution.workspace_in_repo_path,
            request.current_session_file_paths.as_deref(),
        );
        if files.is_empty() {
            return Err(plain_error("There are no changes available to commit."));
        }

        let mut diff_queries: Vec<(String, &'static str)> = Vec::new();
        for file in files.iter().take(COMMIT_MESSAGE_DIFF_FILE_LIMIT) {
            if file.section == GitChangeSectionId::Staged {
                diff_queries.push((file.path.clone(), "staged"));
                continue;
            }
            if !include_unstaged {
                continue;
            }
            diff_queries.push((file.path.clone(), "unstaged"));
        }
        let mut diffs: Vec<GitDiffResult> = Vec::new();
        for (path, source_id) in diff_queries {
            let query = GitDiffQuery {
                workspace_path: request.workspace_path.clone(),
                path,
                staged: None,
                source_id: Some(source_id.to_owned()),
            };
            if let Ok(result) = self.repo.get_diff(&query).await {
                let has_patch = result
                    .patch
                    .as_deref()
                    .is_some_and(|value| !value.is_empty());
                let has_summary = result
                    .summary
                    .as_deref()
                    .is_some_and(|value| !value.is_empty());
                if has_patch || has_summary {
                    diffs.push(result);
                }
            }
        }

        let input = GitCommitMessageInput {
            workspace_path: request.workspace_path.clone(),
            workspace_identity: request.workspace_identity.clone(),
            locale: request.locale.clone(),
            branch_name: status.summary.branch_name.clone(),
            files,
            diffs,
            conversation_context: request.conversation_context.clone(),
        };
        generator
            .generate(input)
            .await
            .map_err(CommitMessageGenerationError::into_rpc_error)
    }

    pub async fn commit(&self, request: &GitCommitRequest) -> Result<GitCommitResult, Error> {
        let commit_hash = self
            .repo
            .commit(
                &request.workspace_path,
                &request.message,
                request.paths.as_deref(),
                request.staged_only,
            )
            .await?;
        let status = self.repo.get_status(&request.workspace_path).await?;
        Ok(GitCommitResult {
            commit_hash,
            summary: status.summary,
        })
    }

    pub async fn push(&self, request: &GitPushRequest) -> Result<GitPushResult, Error> {
        self.repo.push(&request.workspace_path).await
    }

    pub async fn get_identity(&self, request: &GitRepositoryRequest) -> Result<GitIdentity, Error> {
        self.repo.get_identity(&request.workspace_path).await
    }

    pub async fn refresh(&self, request: &GitRefreshRequest) -> Result<GitRefreshResult, Error> {
        let status = self.repo.get_status(&request.workspace_path).await?;
        let identity = if request.include_identity.unwrap_or(false) {
            Some(self.repo.get_identity(&request.workspace_path).await?)
        } else {
            None
        };
        let (branch_comparison, branch_comparison_error) = if request
            .include_branch_comparison
            .unwrap_or(false)
        {
            match self.repo.get_branch_comparison_from_status(&status).await {
                Ok(snapshot) => (Some(to_branch_comparison(&snapshot)), None),
                Err(error) => {
                    let failure = error.failure();
                    if matches!(failure, GitBranchComparisonFailure::NoCommonHistory { .. }) {
                        tracing::debug!(
                                "branch comparison failed; isolated from refresh snapshot workspace={} code=no-common-history error={}",
                                request.workspace_path,
                                error.message()
                            );
                    } else {
                        tracing::warn!(
                                "branch comparison failed; isolated from refresh snapshot workspace={} code=failed error={}",
                                request.workspace_path,
                                error.message()
                            );
                    }
                    (None, Some(failure))
                }
            }
        } else {
            (None, None)
        };
        Ok(GitRefreshResult {
            summary: status.summary.clone(),
            identity,
            unstaged_changes: get_changes_for_source(&status, "unstaged"),
            staged_changes: get_changes_for_source(&status, "staged"),
            branch_comparison,
            branch_comparison_error,
        })
    }
}
