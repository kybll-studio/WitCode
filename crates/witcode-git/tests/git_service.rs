mod common;

use std::fs;
use std::sync::Arc;

use common::*;
use witcode_git::*;
use witcode_rpc::Error;

fn repo_request(dir: &std::path::Path) -> GitRepositoryRequest {
    GitRepositoryRequest {
        workspace_path: dir.to_string_lossy().into_owned(),
    }
}

fn find_change<'a>(changes: &'a [GitFileChange], repo_relative_path: &str) -> &'a GitFileChange {
    changes
        .iter()
        .find(|change| change.repo_relative_path == repo_relative_path)
        .unwrap_or_else(|| panic!("missing change for {repo_relative_path}; got {:?}", changes))
}

fn assert_error_is(error: Error, expected: &str) {
    let rpc = error.as_rpc().expect("structured RpcError");
    assert_eq!(rpc.name, "Error", "unexpected error: {rpc:?}");
    assert_eq!(rpc.message, expected, "unexpected error: {rpc:?}");
}

#[tokio::test]
async fn non_repository_and_git_unavailable_behaviour() {
    let temp = TestDir::new("non-repo");
    let data = temp.path().join("data");
    let service = setup_git_service(&data);

    // Existing directory outside any Git repository.
    let outside = temp.path().join("plain");
    fs::create_dir_all(&outside).unwrap();
    let summary = service
        .get_repository_summary(&repo_request(&outside))
        .await
        .unwrap();
    assert_eq!(summary.workspace_path, outside.to_string_lossy());
    assert_eq!(summary.workspace_in_repo_path, ".");
    assert!(summary.is_git_available);
    assert!(!summary.is_repository);
    assert!(!summary.is_dirty);
    assert_eq!(summary.head_ref_type, GitHeadRefType::Branch);
    assert_eq!(summary.branch_name, None);
    assert_eq!(summary.tracking_branch_name, None);
    assert!(summary.auto_refresh_watch_paths.is_empty());

    // Missing directory degrades the same way instead of throwing.
    let missing = temp.path().join("does-not-exist");
    let missing_summary = service
        .get_repository_summary(&repo_request(&missing))
        .await
        .unwrap();
    assert!(missing_summary.is_git_available);
    assert!(!missing_summary.is_repository);

    let info = service
        .get_workspace_repository_info(&repo_request(&outside))
        .await
        .unwrap();
    assert_eq!(info.kind, GitWorkspaceRepositoryKind::NotRepository);
    assert!(info.is_git_available);
    assert_eq!(info.workspace_path, outside.to_string_lossy());

    let branches = service
        .get_local_branches(&repo_request(&outside))
        .await
        .unwrap();
    assert!(branches.branches.is_empty());
    assert_eq!(branches.head_ref_type, GitHeadRefType::Branch);
    assert_eq!(branches.current_branch_name, None);

    let graph = service
        .get_commit_graph(&GitCommitGraphRequest {
            workspace_path: outside.to_string_lossy().into_owned(),
            max_count: None,
            skip: None,
        })
        .await
        .unwrap();
    assert!(graph.commits.is_empty());
    assert!(!graph.has_more);

    let unstaged = service
        .get_changes(&GitChangesRequest {
            workspace_path: outside.to_string_lossy().into_owned(),
            source_id: "unstaged".to_owned(),
        })
        .await
        .unwrap();
    assert!(unstaged.is_empty());

    let ignored = service
        .get_ignored_paths(&GitIgnoredPathsRequest {
            workspace_path: outside.to_string_lossy().into_owned(),
            paths: vec!["ignored.txt".to_owned()],
        })
        .await
        .unwrap();
    assert!(ignored.is_empty());

    let diff = service
        .get_diff(&GitDiffQuery {
            workspace_path: outside.to_string_lossy().into_owned(),
            path: "file.txt".to_owned(),
            staged: None,
            source_id: None,
        })
        .await
        .unwrap();
    assert_eq!(diff.availability, GitDiffAvailability::Unavailable);
    assert_eq!(
        diff.summary.as_deref(),
        Some("Workspace is not inside a Git repository.")
    );

    let identity = service.get_identity(&repo_request(&outside)).await.unwrap();
    assert_eq!(identity.user_name, None);
    assert_eq!(identity.scope_label, None);

    let comparison = service
        .get_branch_comparison(&repo_request(&outside))
        .await
        .unwrap();
    assert!(comparison.changes.is_empty());
    assert_eq!(comparison.comparison_label, None);

    let refresh = service
        .refresh(&GitRefreshRequest {
            workspace_path: outside.to_string_lossy().into_owned(),
            include_identity: Some(true),
            include_branch_comparison: Some(true),
        })
        .await
        .unwrap();
    assert!(!refresh.summary.is_repository);
    assert_eq!(refresh.identity.unwrap().user_name, None);
    assert!(refresh.branch_comparison.unwrap().changes.is_empty());
    assert_eq!(refresh.branch_comparison_error, None);

    // Mutations and branch mutations report explicit errors outside a repository.
    assert_error_is(
        service
            .stage_paths(&GitPathMutationRequest {
                workspace_path: outside.to_string_lossy().into_owned(),
                paths: vec!["file.txt".to_owned()],
            })
            .await
            .unwrap_err(),
        "Cannot stage paths: workspace is not inside a Git repository",
    );
    assert_error_is(
        service
            .unstage_paths(&GitPathMutationRequest {
                workspace_path: outside.to_string_lossy().into_owned(),
                paths: vec!["file.txt".to_owned()],
            })
            .await
            .unwrap_err(),
        "Cannot unstage paths: workspace is not inside a Git repository",
    );
    assert_error_is(
        service
            .discard_paths(&GitDiscardPathsRequest {
                workspace_path: outside.to_string_lossy().into_owned(),
                paths: vec!["file.txt".to_owned()],
                staged: None,
            })
            .await
            .unwrap_err(),
        "Cannot discard paths: workspace is not inside a Git repository",
    );
    assert_error_is(
        service
            .commit(&GitCommitRequest {
                workspace_path: outside.to_string_lossy().into_owned(),
                message: "feat: nope".to_owned(),
                paths: None,
                staged_only: None,
            })
            .await
            .unwrap_err(),
        "Cannot commit changes: workspace is not inside a Git repository",
    );
    assert_error_is(
        service
            .push(&GitPushRequest {
                workspace_path: outside.to_string_lossy().into_owned(),
            })
            .await
            .unwrap_err(),
        "Cannot push changes: workspace is not inside a Git repository",
    );
    assert_error_is(
        service
            .switch_branch(&GitSwitchBranchRequest {
                workspace_path: outside.to_string_lossy().into_owned(),
                target_branch_name: "main".to_owned(),
            })
            .await
            .unwrap_err(),
        "Cannot switch branches: workspace is not inside a Git repository",
    );
    assert_error_is(
        service
            .create_branch_and_switch(&GitCreateBranchRequest {
                workspace_path: outside.to_string_lossy().into_owned(),
                branch_name: "feature".to_owned(),
                start_point: None,
            })
            .await
            .unwrap_err(),
        "Cannot create and switch branches: workspace is not inside a Git repository",
    );
    assert_error_is(
        service
            .generate_commit_message(&GitGenerateCommitMessageRequest {
                workspace_path: outside.to_string_lossy().into_owned(),
                workspace_identity: None,
                locale: None,
                include_unstaged: None,
                current_session_file_paths: None,
                conversation_context: None,
            })
            .await
            .unwrap_err(),
        "Commit message generation is not available.",
    );

    // Git binary is unavailable: every git-backed result degrades, mutations fail clearly.
    let unavailable = setup_git_service_with_options(
        &data,
        GitServiceOptions {
            git_binary_candidates: Some(vec!["witcode-git-missing-binary".to_owned()]),
            ..GitServiceOptions::default()
        },
    );
    assert_eq!(
        unavailable.paths().data_root_dir(),
        std::path::PathBuf::from(&data).join(".witcode")
    );
    let repo = temp.path().join("repo");
    init_basic_repo(&repo);
    let unavailable_summary = unavailable
        .get_repository_summary(&repo_request(&repo))
        .await
        .unwrap();
    assert!(!unavailable_summary.is_git_available);
    assert!(!unavailable_summary.is_repository);
    let unavailable_info = unavailable
        .get_workspace_repository_info(&repo_request(&repo))
        .await
        .unwrap();
    assert!(!unavailable_info.is_git_available);
    assert_eq!(
        unavailable_info.kind,
        GitWorkspaceRepositoryKind::NotRepository
    );
    let unavailable_diff = unavailable
        .get_diff(&GitDiffQuery {
            workspace_path: repo.to_string_lossy().into_owned(),
            path: "a.txt".to_owned(),
            staged: None,
            source_id: None,
        })
        .await
        .unwrap();
    assert_eq!(
        unavailable_diff.availability,
        GitDiffAvailability::Unavailable
    );
    assert_eq!(
        unavailable_diff.summary.as_deref(),
        Some("Git binary is not available in the current environment.")
    );
    assert_error_is(
        unavailable
            .stage_paths(&GitPathMutationRequest {
                workspace_path: repo.to_string_lossy().into_owned(),
                paths: vec!["a.txt".to_owned()],
            })
            .await
            .unwrap_err(),
        "Cannot stage paths: Git binary is not available",
    );
    assert_error_is(
        unavailable
            .push(&GitPushRequest {
                workspace_path: repo.to_string_lossy().into_owned(),
            })
            .await
            .unwrap_err(),
        "Cannot push changes: Git binary is not available",
    );
    let unavailable_identity = unavailable
        .get_identity(&repo_request(&repo))
        .await
        .unwrap();
    assert_eq!(unavailable_identity.user_name, None);
}

#[tokio::test]
async fn empty_repository_flow_from_untracked_to_first_commit() {
    let temp = TestDir::new("empty-repo");
    let data = temp.path().join("data");
    let repo = temp.path().join("repo");
    init_repo(&repo);
    let service = setup_git_service(&data);
    let request = repo_request(&repo);

    let summary = service.get_repository_summary(&request).await.unwrap();
    assert!(summary.is_git_available);
    assert!(summary.is_repository);
    assert_same_path(&summary.repo_root, &repo);
    assert_eq!(summary.workspace_in_repo_path, ".");
    assert_eq!(summary.head_ref_type, GitHeadRefType::Branch);
    assert_eq!(summary.branch_name.as_deref(), Some("main"));
    assert_eq!(summary.tracking_branch_name, None);
    assert_eq!(summary.ahead, 0);
    assert_eq!(summary.behind, 0);
    assert!(!summary.is_dirty);
    assert!(
        !summary.auto_refresh_watch_paths.is_empty(),
        "watch paths must include the git dir"
    );
    assert!(summary
        .auto_refresh_watch_paths
        .iter()
        .all(|entry| entry.recursive));

    let info = service
        .get_workspace_repository_info(&request)
        .await
        .unwrap();
    assert_eq!(info.kind, GitWorkspaceRepositoryKind::MainTree);
    assert!(info.is_git_available);

    let branches = service.get_local_branches(&request).await.unwrap();
    assert_eq!(branches.head_ref_type, GitHeadRefType::Branch);
    assert_eq!(branches.current_branch_name.as_deref(), Some("main"));
    assert!(branches.branches.is_empty());

    let graph = service
        .get_commit_graph(&GitCommitGraphRequest {
            workspace_path: repo.to_string_lossy().into_owned(),
            max_count: None,
            skip: None,
        })
        .await
        .unwrap();
    assert!(graph.commits.is_empty());
    assert!(!graph.has_more);

    let comparison = service.get_branch_comparison(&request).await.unwrap();
    assert_eq!(comparison.base_ref, None);
    assert_eq!(comparison.head_ref.as_deref(), Some("main"));
    assert_eq!(comparison.comparison_label, None);
    assert!(comparison.changes.is_empty());
    assert_eq!(comparison.truncation, None);

    // Untracked file shows up in unstaged changes and branch comparison.
    write_file(&repo, "draft.txt", "one\ntwo\n");
    let summary = service.get_repository_summary(&request).await.unwrap();
    assert!(summary.is_dirty);

    let changes = service
        .get_changes(&GitChangesRequest {
            workspace_path: repo.to_string_lossy().into_owned(),
            source_id: "unstaged".to_owned(),
        })
        .await
        .unwrap();
    assert_eq!(changes.len(), 1);
    let draft = &changes[0];
    assert_eq!(draft.repo_relative_path, "draft.txt");
    assert_eq!(draft.workspace_relative_path, "draft.txt");
    assert_same_path(&draft.path, &repo.join("draft.txt"));
    assert_eq!(draft.kind, GitChangeKind::Added);
    assert_eq!(draft.section, GitChangeSectionId::Untracked);
    assert_eq!(draft.added, 2);
    assert_eq!(draft.removed, 0);
    assert!(draft.is_untracked);
    assert!(!draft.is_staged);
    assert!(!draft.is_conflicted);
    assert_eq!(draft.x, None);
    assert_eq!(draft.y.as_deref(), Some("?"));

    let staged = service
        .get_changes(&GitChangesRequest {
            workspace_path: repo.to_string_lossy().into_owned(),
            source_id: "staged".to_owned(),
        })
        .await
        .unwrap();
    assert!(staged.is_empty());

    let comparison = service.get_branch_comparison(&request).await.unwrap();
    assert_eq!(comparison.base_ref, None);
    assert_eq!(comparison.comparison_label, None);
    assert_eq!(comparison.changes.len(), 1);
    let comparison_change = &comparison.changes[0];
    assert_eq!(comparison_change.repo_relative_path, "draft.txt");
    assert_eq!(comparison_change.kind, GitChangeKind::Added);
    assert_eq!(comparison_change.section, GitChangeSectionId::Branch);
    assert_eq!(comparison_change.added, 2);
    assert_eq!(comparison_change.removed, 0);

    // Diff of an untracked text file is synthesized as a /dev/null patch.
    let diff = service
        .get_diff(&GitDiffQuery {
            workspace_path: repo.to_string_lossy().into_owned(),
            path: "draft.txt".to_owned(),
            staged: None,
            source_id: None,
        })
        .await
        .unwrap();
    assert_eq!(diff.availability, GitDiffAvailability::Patch);
    let patch = diff.patch.as_deref().unwrap();
    assert!(patch.contains("--- /dev/null"), "patch was {patch}");
    assert!(patch.contains("+++ b/draft.txt"), "patch was {patch}");
    assert!(patch.contains("+one"), "patch was {patch}");
    assert!(patch.contains("+two"), "patch was {patch}");
    assert_eq!(diff.before_content.as_deref(), Some(""));
    assert_eq!(diff.after_content.as_deref(), Some("one\ntwo\n"));

    // Stage relative path, inspect staged change, then commit.
    service
        .stage_paths(&GitPathMutationRequest {
            workspace_path: repo.to_string_lossy().into_owned(),
            paths: vec!["draft.txt".to_owned()],
        })
        .await
        .unwrap();
    let staged = service
        .get_changes(&GitChangesRequest {
            workspace_path: repo.to_string_lossy().into_owned(),
            source_id: "staged".to_owned(),
        })
        .await
        .unwrap();
    assert_eq!(staged.len(), 1);
    assert_eq!(staged[0].section, GitChangeSectionId::Staged);
    assert_eq!(staged[0].kind, GitChangeKind::Added);
    assert!(staged[0].is_staged);
    assert!(!staged[0].is_untracked);
    assert_eq!(staged[0].added, 2);
    assert_eq!(staged[0].removed, 0);
    assert_eq!(staged[0].x.as_deref(), Some("A"));
    assert_eq!(staged[0].y.as_deref(), Some("."));

    let unstaged = service
        .get_changes(&GitChangesRequest {
            workspace_path: repo.to_string_lossy().into_owned(),
            source_id: "unstaged".to_owned(),
        })
        .await
        .unwrap();
    assert!(unstaged.is_empty());

    let staged_diff = service
        .get_diff(&GitDiffQuery {
            workspace_path: repo.to_string_lossy().into_owned(),
            path: "draft.txt".to_owned(),
            staged: Some(true),
            source_id: None,
        })
        .await
        .unwrap();
    assert_eq!(staged_diff.availability, GitDiffAvailability::Patch);
    assert!(staged_diff.patch.as_deref().unwrap().contains("+two"));
    // Unborn HEAD has no baseline blob, so side-by-side contents are omitted.
    assert_eq!(staged_diff.before_content, None);
    assert_eq!(staged_diff.after_content, None);

    let commit = service
        .commit(&GitCommitRequest {
            workspace_path: repo.to_string_lossy().into_owned(),
            message: "feat: add draft".to_owned(),
            paths: None,
            staged_only: None,
        })
        .await
        .unwrap();
    assert_eq!(commit.commit_hash.len(), 40);
    assert!(!commit.summary.is_dirty);
    assert_eq!(commit.summary.branch_name.as_deref(), Some("main"));
    assert_eq!(
        git_trimmed(&repo, &["log", "-1", "--format=%s"]),
        "feat: add draft"
    );
    assert_eq!(
        git_trimmed(&repo, &["rev-parse", "HEAD"]),
        commit.commit_hash
    );

    let branches = service.get_local_branches(&request).await.unwrap();
    assert_eq!(branches.branches.len(), 1);
    let main_branch = &branches.branches[0];
    assert_eq!(main_branch.name, "main");
    assert!(main_branch.is_current);
    assert_eq!(
        main_branch.commit_hash.as_deref(),
        Some(commit.commit_hash.as_str())
    );
    assert!(main_branch.commit_timestamp_ms.unwrap_or(0) > 0);
    assert_eq!(main_branch.upstream_name, None);

    let graph = service
        .get_commit_graph(&GitCommitGraphRequest {
            workspace_path: repo.to_string_lossy().into_owned(),
            max_count: Some(10.0),
            skip: None,
        })
        .await
        .unwrap();
    assert!(!graph.has_more);
    assert_eq!(graph.commits.len(), 1);
    let graph_commit = &graph.commits[0];
    assert_eq!(graph_commit.hash, commit.commit_hash);
    assert!(graph_commit.parents.is_empty());
    assert_eq!(graph_commit.subject, "feat: add draft");
    assert_eq!(graph_commit.author_name.as_deref(), Some("WitCode Test"));
    assert!(graph_commit.authored_at_ms.unwrap_or(0) > 0);
    assert!(
        graph_commit
            .refs
            .iter()
            .any(|reference| reference.kind == GitCommitGraphRefKind::Head
                && reference.name == "HEAD")
    );
    assert!(graph_commit.refs.iter().any(|reference| reference.kind
        == GitCommitGraphRefKind::Branch
        && reference.name == "main"));
}

#[tokio::test]
async fn changes_diff_stage_unstage_and_discard() {
    let temp = TestDir::new("changes");
    let data = temp.path().join("data");
    let repo = temp.path().join("repo");
    init_basic_repo(&repo);
    let service = setup_git_service(&data);
    let workspace = repo.to_string_lossy().into_owned();
    let request = repo_request(&repo);

    // Unstaged modification.
    write_file(&repo, "a.txt", "line1\nchanged\nline3\n");
    let changes = service
        .get_changes(&GitChangesRequest {
            workspace_path: workspace.clone(),
            source_id: "unstaged".to_owned(),
        })
        .await
        .unwrap();
    assert_eq!(changes.len(), 1);
    let a_change = &changes[0];
    assert_eq!(a_change.repo_relative_path, "a.txt");
    assert_eq!(a_change.workspace_relative_path, "a.txt");
    assert_same_path(&a_change.path, &repo.join("a.txt"));
    assert_eq!(a_change.kind, GitChangeKind::Modified);
    assert_eq!(a_change.section, GitChangeSectionId::Unstaged);
    assert_eq!(a_change.x.as_deref(), Some("."));
    assert_eq!(a_change.y.as_deref(), Some("M"));
    assert_eq!(a_change.added, 2);
    assert_eq!(a_change.removed, 1);
    assert!(!a_change.is_staged);
    assert!(!a_change.is_untracked);

    let diff = service
        .get_diff(&GitDiffQuery {
            workspace_path: workspace.clone(),
            path: "a.txt".to_owned(),
            staged: None,
            source_id: None,
        })
        .await
        .unwrap();
    assert_eq!(diff.availability, GitDiffAvailability::Patch);
    let patch = diff.patch.as_deref().unwrap();
    assert!(patch.contains("-line2"), "patch was {patch}");
    assert!(patch.contains("+changed"), "patch was {patch}");
    assert!(patch.contains("+line3"), "patch was {patch}");
    assert_eq!(diff.before_content.as_deref(), Some("line1\nline2\n"));
    assert_eq!(
        diff.after_content.as_deref(),
        Some("line1\nchanged\nline3\n")
    );

    // Stage through the absolute path reported by getChanges.
    service
        .stage_paths(&GitPathMutationRequest {
            workspace_path: workspace.clone(),
            paths: vec![a_change.path.clone()],
        })
        .await
        .unwrap();
    let staged = service
        .get_changes(&GitChangesRequest {
            workspace_path: workspace.clone(),
            source_id: "staged".to_owned(),
        })
        .await
        .unwrap();
    assert_eq!(staged.len(), 1);
    assert_eq!(staged[0].section, GitChangeSectionId::Staged);
    assert_eq!(staged[0].x.as_deref(), Some("M"));
    assert_eq!(staged[0].y.as_deref(), Some("."));
    assert_eq!(staged[0].added, 2);
    assert_eq!(staged[0].removed, 1);

    let staged_diff = service
        .get_diff(&GitDiffQuery {
            workspace_path: workspace.clone(),
            path: "a.txt".to_owned(),
            staged: Some(true),
            source_id: None,
        })
        .await
        .unwrap();
    assert_eq!(staged_diff.availability, GitDiffAvailability::Patch);
    assert!(staged_diff.patch.as_deref().unwrap().contains("+changed"));
    assert_eq!(
        staged_diff.before_content.as_deref(),
        Some("line1\nline2\n")
    );
    assert_eq!(
        staged_diff.after_content.as_deref(),
        Some("line1\nchanged\nline3\n")
    );

    // The same diff can be requested via sourceId "staged".
    let staged_diff_via_source = service
        .get_diff(&GitDiffQuery {
            workspace_path: workspace.clone(),
            path: "a.txt".to_owned(),
            staged: None,
            source_id: Some("staged".to_owned()),
        })
        .await
        .unwrap();
    assert_eq!(
        staged_diff_via_source.availability,
        GitDiffAvailability::Patch
    );

    // Unstage returns the change to the unstaged list.
    service
        .unstage_paths(&GitPathMutationRequest {
            workspace_path: workspace.clone(),
            paths: vec!["a.txt".to_owned()],
        })
        .await
        .unwrap();
    let staged = service
        .get_changes(&GitChangesRequest {
            workspace_path: workspace.clone(),
            source_id: "staged".to_owned(),
        })
        .await
        .unwrap();
    assert!(staged.is_empty());
    let unstaged = service
        .get_changes(&GitChangesRequest {
            workspace_path: workspace.clone(),
            source_id: "unstaged".to_owned(),
        })
        .await
        .unwrap();
    assert_eq!(unstaged.len(), 1);
    assert_eq!(unstaged[0].section, GitChangeSectionId::Unstaged);

    // Discard only the unstaged worktree edit.
    service
        .discard_paths(&GitDiscardPathsRequest {
            workspace_path: workspace.clone(),
            paths: vec!["a.txt".to_owned()],
            staged: None,
        })
        .await
        .unwrap();
    assert_eq!(
        fs::read_to_string(repo.join("a.txt")).unwrap(),
        "line1\nline2\n"
    );
    let summary = service.get_repository_summary(&request).await.unwrap();
    assert!(!summary.is_dirty);

    // Discard a staged change restores both index and worktree.
    write_file(&repo, "b.txt", "b-staged\n");
    service
        .stage_paths(&GitPathMutationRequest {
            workspace_path: workspace.clone(),
            paths: vec!["b.txt".to_owned()],
        })
        .await
        .unwrap();
    write_file(&repo, "b.txt", "b-staged-and-edited\n");
    service
        .discard_paths(&GitDiscardPathsRequest {
            workspace_path: workspace.clone(),
            paths: vec!["b.txt".to_owned()],
            staged: Some(true),
        })
        .await
        .unwrap();
    assert_eq!(fs::read_to_string(repo.join("b.txt")).unwrap(), "b\n");
    assert!(
        !service
            .get_repository_summary(&request)
            .await
            .unwrap()
            .is_dirty
    );

    // Deleted tracked file.
    fs::remove_file(repo.join("b.txt")).unwrap();
    let unstaged = service
        .get_changes(&GitChangesRequest {
            workspace_path: workspace.clone(),
            source_id: "unstaged".to_owned(),
        })
        .await
        .unwrap();
    assert_eq!(unstaged.len(), 1);
    assert_eq!(unstaged[0].kind, GitChangeKind::Deleted);
    assert_eq!(unstaged[0].y.as_deref(), Some("D"));
    assert_eq!(unstaged[0].removed, 1);
    let deleted_diff = service
        .get_diff(&GitDiffQuery {
            workspace_path: workspace.clone(),
            path: "b.txt".to_owned(),
            staged: None,
            source_id: None,
        })
        .await
        .unwrap();
    assert_eq!(deleted_diff.availability, GitDiffAvailability::Patch);
    assert!(deleted_diff.patch.as_deref().unwrap().contains("-b"));
    git_ok(&repo, &["restore", "b.txt"]);

    // Untracked binary file reports binary availability.
    write_bytes(&repo, "binary.dat", &[0u8, 1, 2, 0, 3]);
    let binary_diff = service
        .get_diff(&GitDiffQuery {
            workspace_path: workspace.clone(),
            path: "binary.dat".to_owned(),
            staged: None,
            source_id: None,
        })
        .await
        .unwrap();
    assert_eq!(binary_diff.availability, GitDiffAvailability::Binary);
    assert_eq!(binary_diff.patch, None);
    assert_eq!(
        binary_diff.summary.as_deref(),
        Some("Binary diff is not previewable.")
    );
}

#[tokio::test]
async fn rejects_paths_outside_repository_scope() {
    let temp = TestDir::new("scope");
    let data = temp.path().join("data");
    let repo = temp.path().join("repo");
    init_basic_repo(&repo);
    let service = setup_git_service(&data);
    let workspace = repo.to_string_lossy().into_owned();
    let outside = temp.path().join("outside.txt");
    fs::write(&outside, "outside\n").unwrap();
    let outside_string = outside.to_string_lossy().into_owned();

    for input in [
        "../outside.txt",
        "sub/../../outside.txt",
        outside_string.as_str(),
    ] {
        let error = service
            .stage_paths(&GitPathMutationRequest {
                workspace_path: workspace.clone(),
                paths: vec![input.to_owned()],
            })
            .await
            .unwrap_err();
        assert_error_is(error, &format!("Path is outside repository scope: {input}"));
        let error = service
            .discard_paths(&GitDiscardPathsRequest {
                workspace_path: workspace.clone(),
                paths: vec![input.to_owned()],
                staged: Some(false),
            })
            .await
            .unwrap_err();
        assert_error_is(error, &format!("Path is outside repository scope: {input}"));
        let error = service
            .get_diff(&GitDiffQuery {
                workspace_path: workspace.clone(),
                path: input.to_owned(),
                staged: None,
                source_id: None,
            })
            .await
            .unwrap_err();
        assert_error_is(error, &format!("Path is outside repository scope: {input}"));
        let error = service
            .commit(&GitCommitRequest {
                workspace_path: workspace.clone(),
                message: "feat: escape".to_owned(),
                paths: Some(vec![input.to_owned()]),
                staged_only: None,
            })
            .await
            .unwrap_err();
        assert_error_is(error, &format!("Path is outside repository scope: {input}"));
    }

    // Empty path is rejected as well.
    let error = service
        .stage_paths(&GitPathMutationRequest {
            workspace_path: workspace.clone(),
            paths: vec![String::new()],
        })
        .await
        .unwrap_err();
    assert!(error
        .as_rpc()
        .unwrap()
        .message
        .starts_with("Path is outside repository scope:"));

    // Nothing was staged or committed.
    let summary = service
        .get_repository_summary(&repo_request(&repo))
        .await
        .unwrap();
    assert!(!summary.is_dirty);
    assert_eq!(git_trimmed(&repo, &["rev-list", "--count", "HEAD"]), "1");
}

#[tokio::test]
async fn ignored_paths_respect_scope_and_input_order() {
    let temp = TestDir::new("ignored");
    let data = temp.path().join("data");
    let repo = temp.path().join("repo");
    init_repo(&repo);
    write_file(&repo, ".gitignore", "ignored.txt\nbuild/\n*.log\n");
    write_file(&repo, "keep.txt", "keep\n");
    commit_all(&repo, "chore: ignore rules");
    write_file(&repo, "ignored.txt", "ignored\n");
    write_file(&repo, "build/out.js", "built\n");
    write_file(&repo, "logs/app.log", "log\n");
    write_file(&repo, "keep.txt", "keep changed\n");

    let service = setup_git_service(&data);
    let workspace = repo.to_string_lossy().into_owned();
    let outside = temp.path().join("outside.txt");
    fs::write(&outside, "x").unwrap();
    let ignored_abs = repo.join("ignored.txt").to_string_lossy().into_owned();
    let keep_abs = repo.join("keep.txt").to_string_lossy().into_owned();
    let outside_abs = outside.to_string_lossy().into_owned();

    let result = service
        .get_ignored_paths(&GitIgnoredPathsRequest {
            workspace_path: workspace.clone(),
            paths: vec![
                ignored_abs.clone(),
                "build/out.js".to_owned(),
                keep_abs.clone(),
                "logs/app.log".to_owned(),
                "../outside.txt".to_owned(),
                outside_abs.clone(),
            ],
        })
        .await
        .unwrap();
    assert_eq!(result.len(), 3);
    assert_same_path(&result[0], &repo.join("ignored.txt"));
    assert_eq!(
        result[1].replace('\\', "/"),
        format!("{}/build/out.js", workspace.replace('\\', "/"))
    );
    assert_eq!(
        result[2].replace('\\', "/"),
        format!("{}/logs/app.log", workspace.replace('\\', "/"))
    );

    // No ignored paths exits cleanly with an empty list.
    let none = service
        .get_ignored_paths(&GitIgnoredPathsRequest {
            workspace_path: workspace.clone(),
            paths: vec![keep_abs],
        })
        .await
        .unwrap();
    assert!(none.is_empty());

    let empty = service
        .get_ignored_paths(&GitIgnoredPathsRequest {
            workspace_path: workspace.clone(),
            paths: Vec::new(),
        })
        .await
        .unwrap();
    assert!(empty.is_empty());
}

#[tokio::test]
async fn subdirectory_workspace_filters_changes_and_resolves_relative_paths() {
    let temp = TestDir::new("subdir");
    let data = temp.path().join("data");
    let repo = temp.path().join("repo");
    init_repo(&repo);
    write_file(&repo, "root.txt", "root\n");
    write_file(&repo, "pkg/inner.txt", "inner\n");
    write_file(&repo, "pkg/nested/deep.txt", "deep\n");
    write_file(&repo, "pkg/.gitignore", "*.log\n");
    commit_all(&repo, "chore: seed");

    let workspace_dir = repo.join("pkg");
    let workspace = workspace_dir.to_string_lossy().into_owned();
    let service = setup_git_service(&data);

    let summary = service
        .get_repository_summary(&repo_request(&workspace_dir))
        .await
        .unwrap();
    assert_same_path(&summary.repo_root, &repo);
    assert_eq!(summary.workspace_in_repo_path, "pkg");
    assert!(summary.is_repository);

    write_file(&repo, "root.txt", "root changed\n");
    write_file(&repo, "root-new.txt", "root new\n");
    write_file(&repo, "pkg/inner.txt", "inner changed\n");
    write_file(&repo, "pkg/nested/deep.txt", "deep changed\n");
    write_file(&repo, "pkg/new.txt", "n1\n");
    write_file(&repo, "pkg/debug.log", "log\n");

    let unstaged = service
        .get_changes(&GitChangesRequest {
            workspace_path: workspace.clone(),
            source_id: "unstaged".to_owned(),
        })
        .await
        .unwrap();
    let paths: Vec<&str> = unstaged
        .iter()
        .map(|change| change.repo_relative_path.as_str())
        .collect();
    assert!(paths.contains(&"pkg/inner.txt"));
    assert!(paths.contains(&"pkg/nested/deep.txt"));
    assert!(paths.contains(&"pkg/new.txt"));
    assert!(!paths.contains(&"root.txt"));
    assert!(!paths.contains(&"root-new.txt"));
    let nested = find_change(&unstaged, "pkg/nested/deep.txt");
    assert_eq!(nested.workspace_relative_path, "nested/deep.txt");
    let new_file = find_change(&unstaged, "pkg/new.txt");
    assert_eq!(new_file.workspace_relative_path, "new.txt");
    assert_eq!(new_file.section, GitChangeSectionId::Untracked);

    // Diff resolves workspace-relative paths.
    let diff = service
        .get_diff(&GitDiffQuery {
            workspace_path: workspace.clone(),
            path: "inner.txt".to_owned(),
            staged: None,
            source_id: None,
        })
        .await
        .unwrap();
    assert_eq!(diff.availability, GitDiffAvailability::Patch);
    assert_same_path(&diff.path, &workspace_dir.join("inner.txt"));
    assert!(diff.patch.as_deref().unwrap().contains("+inner changed"));

    // Escaping the workspace through `..` is rejected even though it stays in the repo.
    let error = service
        .stage_paths(&GitPathMutationRequest {
            workspace_path: workspace.clone(),
            paths: vec!["../root.txt".to_owned()],
        })
        .await
        .unwrap_err();
    assert_error_is(error, "Path is outside repository scope: ../root.txt");

    let ignored = service
        .get_ignored_paths(&GitIgnoredPathsRequest {
            workspace_path: workspace.clone(),
            paths: vec![
                "debug.log".to_owned(),
                "inner.txt".to_owned(),
                workspace_dir
                    .join("debug.log")
                    .to_string_lossy()
                    .into_owned(),
            ],
        })
        .await
        .unwrap();
    assert_eq!(ignored.len(), 2);
    assert!(ignored[0].replace('\\', "/").ends_with("pkg/debug.log"));
    assert!(ignored[1].replace('\\', "/").ends_with("pkg/debug.log"));

    // Workspace-relative staging only affects the staged pkg files.
    service
        .stage_paths(&GitPathMutationRequest {
            workspace_path: workspace.clone(),
            paths: vec!["inner.txt".to_owned(), "new.txt".to_owned()],
        })
        .await
        .unwrap();
    let staged = service
        .get_changes(&GitChangesRequest {
            workspace_path: workspace.clone(),
            source_id: "staged".to_owned(),
        })
        .await
        .unwrap();
    let staged_paths: Vec<&str> = staged
        .iter()
        .map(|change| change.repo_relative_path.as_str())
        .collect();
    assert_eq!(staged_paths.len(), 2);
    assert!(staged_paths.contains(&"pkg/inner.txt"));
    assert!(staged_paths.contains(&"pkg/new.txt"));

    let commit = service
        .commit(&GitCommitRequest {
            workspace_path: workspace.clone(),
            message: "feat: package work".to_owned(),
            paths: None,
            staged_only: None,
        })
        .await
        .unwrap();
    assert_eq!(commit.commit_hash.len(), 40);
    assert!(commit.summary.is_dirty, "root changes remain dirty");
    let remaining = service
        .get_changes(&GitChangesRequest {
            workspace_path: workspace.clone(),
            source_id: "unstaged".to_owned(),
        })
        .await
        .unwrap();
    let remaining_paths: Vec<&str> = remaining
        .iter()
        .map(|change| change.repo_relative_path.as_str())
        .collect();
    assert!(remaining_paths.contains(&"pkg/nested/deep.txt"));
    assert!(!remaining_paths.contains(&"pkg/inner.txt"));
    assert!(!remaining_paths.contains(&"root.txt"));
}

#[tokio::test]
async fn local_branches_graph_and_branch_mutations() {
    let temp = TestDir::new("branches");
    let data = temp.path().join("data");
    let repo = temp.path().join("repo");
    init_repo(&repo);
    write_file(&repo, "file.txt", "one\n");
    let first = commit_all(&repo, "feat: first");
    git_ok(&repo, &["tag", "v1.0"]);
    write_file(&repo, "file.txt", "two\n");
    let second = commit_all(&repo, "fix: second");
    git_ok(&repo, &["branch", "feature"]);
    write_file(&repo, "file.txt", "three\n");
    let third = commit_all(&repo, "docs: third");

    let service = setup_git_service(&data);
    let workspace = repo.to_string_lossy().into_owned();
    let request = repo_request(&repo);

    let graph = service
        .get_commit_graph(&GitCommitGraphRequest {
            workspace_path: workspace.clone(),
            max_count: Some(2.0),
            skip: None,
        })
        .await
        .unwrap();
    assert!(graph.has_more);
    assert_eq!(graph.commits.len(), 2);
    assert_eq!(graph.commits[0].hash, third);
    assert_eq!(graph.commits[0].parents, vec![second.clone()]);
    assert_eq!(graph.commits[0].subject, "docs: third");
    assert_eq!(graph.commits[1].hash, second);
    assert_eq!(graph.commits[1].parents, vec![first.clone()]);
    assert!(graph.commits[1]
        .refs
        .iter()
        .any(|reference| reference.kind == GitCommitGraphRefKind::Branch
            && reference.name == "feature"));

    let page = service
        .get_commit_graph(&GitCommitGraphRequest {
            workspace_path: workspace.clone(),
            max_count: Some(2.0),
            skip: Some(1.0),
        })
        .await
        .unwrap();
    assert!(!page.has_more);
    assert_eq!(page.commits.len(), 2);
    assert_eq!(page.commits[0].hash, second);
    assert_eq!(page.commits[1].hash, first);
    assert!(page.commits[1]
        .refs
        .iter()
        .any(|reference| reference.kind == GitCommitGraphRefKind::Tag && reference.name == "v1.0"));

    let branches = service.get_local_branches(&request).await.unwrap();
    assert_eq!(branches.head_ref_type, GitHeadRefType::Branch);
    assert_eq!(branches.current_branch_name.as_deref(), Some("main"));
    assert_eq!(branches.branches.len(), 2);
    let main_branch = branches
        .branches
        .iter()
        .find(|branch| branch.name == "main")
        .unwrap();
    assert!(main_branch.is_current);
    assert_eq!(main_branch.commit_hash.as_deref(), Some(third.as_str()));
    let feature_branch = branches
        .branches
        .iter()
        .find(|branch| branch.name == "feature")
        .unwrap();
    assert!(!feature_branch.is_current);
    assert_eq!(feature_branch.commit_hash.as_deref(), Some(second.as_str()));

    // Switch to existing branch.
    let switched = service
        .switch_branch(&GitSwitchBranchRequest {
            workspace_path: workspace.clone(),
            target_branch_name: "feature".to_owned(),
        })
        .await
        .unwrap();
    assert!(switched.ok);
    assert_eq!(switched.action, GitBranchMutationAction::Switch);
    assert_eq!(switched.branch_name.as_deref(), Some("feature"));
    assert!(switched.did_change);
    assert!(!switched.created);
    assert!(switched.issues.is_empty());
    assert_eq!(switched.summary.branch_name.as_deref(), Some("feature"));
    assert_eq!(fs::read_to_string(repo.join("file.txt")).unwrap(), "two\n");

    // Switching to the current branch is a no-op success.
    let same = service
        .switch_branch(&GitSwitchBranchRequest {
            workspace_path: workspace.clone(),
            target_branch_name: "feature".to_owned(),
        })
        .await
        .unwrap();
    assert!(same.ok);
    assert!(!same.did_change);
    assert!(!same.created);

    // Missing branch yields target-branch-not-found.
    let missing = service
        .switch_branch(&GitSwitchBranchRequest {
            workspace_path: workspace.clone(),
            target_branch_name: "does-not-exist".to_owned(),
        })
        .await
        .unwrap();
    assert!(!missing.ok);
    assert!(!missing.did_change);
    assert_eq!(
        missing.issues[0].code,
        GitBranchMutationIssueCode::TargetBranchNotFound
    );

    // Invalid branch name yields invalid-branch-name.
    let invalid = service
        .switch_branch(&GitSwitchBranchRequest {
            workspace_path: workspace.clone(),
            target_branch_name: "bad..name".to_owned(),
        })
        .await
        .unwrap();
    assert!(!invalid.ok);
    assert_eq!(
        invalid.issues[0].code,
        GitBranchMutationIssueCode::InvalidBranchName
    );
    assert_eq!(invalid.issues[0].message, "Branch name is invalid.");

    let empty_name = service
        .switch_branch(&GitSwitchBranchRequest {
            workspace_path: workspace.clone(),
            target_branch_name: "   ".to_owned(),
        })
        .await
        .unwrap();
    assert!(!empty_name.ok);
    assert_eq!(empty_name.branch_name, None);
    assert_eq!(
        empty_name.issues[0].code,
        GitBranchMutationIssueCode::InvalidBranchName
    );

    // Creating an existing branch reports branch-already-exists.
    let duplicate = service
        .create_branch_and_switch(&GitCreateBranchRequest {
            workspace_path: workspace.clone(),
            branch_name: "main".to_owned(),
            start_point: None,
        })
        .await
        .unwrap();
    assert!(!duplicate.ok);
    assert!(!duplicate.created);
    assert_eq!(
        duplicate.issues[0].code,
        GitBranchMutationIssueCode::BranchAlreadyExists
    );
    assert_eq!(duplicate.action, GitBranchMutationAction::CreateAndSwitch);

    // Invalid name on create.
    let invalid_create = service
        .create_branch_and_switch(&GitCreateBranchRequest {
            workspace_path: workspace.clone(),
            branch_name: "bad name".to_owned(),
            start_point: None,
        })
        .await
        .unwrap();
    assert!(!invalid_create.ok);
    assert_eq!(
        invalid_create.issues[0].code,
        GitBranchMutationIssueCode::InvalidBranchName
    );

    // Create from an explicit start point.
    let created = service
        .create_branch_and_switch(&GitCreateBranchRequest {
            workspace_path: workspace.clone(),
            branch_name: "topic".to_owned(),
            start_point: Some("main".to_owned()),
        })
        .await
        .unwrap();
    assert!(created.ok);
    assert_eq!(created.action, GitBranchMutationAction::CreateAndSwitch);
    assert_eq!(created.branch_name.as_deref(), Some("topic"));
    assert!(created.did_change);
    assert!(created.created);
    assert!(created.issues.is_empty());
    assert_eq!(created.summary.branch_name.as_deref(), Some("topic"));
    assert_eq!(git_trimmed(&repo, &["rev-parse", "topic"]), third);

    // Create from a non-branch start point fails with an issue.
    let bad_start = service
        .create_branch_and_switch(&GitCreateBranchRequest {
            workspace_path: workspace.clone(),
            branch_name: "orphan".to_owned(),
            start_point: Some("does-not-exist".to_owned()),
        })
        .await
        .unwrap();
    assert!(!bad_start.ok);
    assert!(!bad_start.issues.is_empty());
}

#[tokio::test]
async fn commit_normal_partial_and_staged_only_selected_paths() {
    let temp = TestDir::new("commit");
    let data = temp.path().join("data");
    let repo = temp.path().join("repo");
    init_basic_repo(&repo);
    let service = setup_git_service(&data);
    let workspace = repo.to_string_lossy().into_owned();
    let request = repo_request(&repo);

    // Empty / whitespace messages are rejected.
    let error = service
        .commit(&GitCommitRequest {
            workspace_path: workspace.clone(),
            message: "  \n ".to_owned(),
            paths: None,
            staged_only: None,
        })
        .await
        .unwrap_err();
    assert_error_is(error, "Commit message cannot be empty");

    // Only staged changes are committed when no paths are given.
    write_file(&repo, "a.txt", "a staged\n");
    write_file(&repo, "b.txt", "b unstaged\n");
    service
        .stage_paths(&GitPathMutationRequest {
            workspace_path: workspace.clone(),
            paths: vec!["a.txt".to_owned()],
        })
        .await
        .unwrap();
    let partial = service
        .commit(&GitCommitRequest {
            workspace_path: workspace.clone(),
            message: "feat: partial".to_owned(),
            paths: None,
            staged_only: None,
        })
        .await
        .unwrap();
    assert_eq!(partial.commit_hash.len(), 40);
    assert!(partial.summary.is_dirty);
    assert_eq!(git_trimmed(&repo, &["show", "HEAD:a.txt"]), "a staged");
    assert_eq!(
        fs::read_to_string(repo.join("b.txt")).unwrap(),
        "b unstaged\n"
    );
    let staged = service
        .get_changes(&GitChangesRequest {
            workspace_path: workspace.clone(),
            source_id: "staged".to_owned(),
        })
        .await
        .unwrap();
    assert!(staged.is_empty());
    let unstaged = service
        .get_changes(&GitChangesRequest {
            workspace_path: workspace.clone(),
            source_id: "unstaged".to_owned(),
        })
        .await
        .unwrap();
    assert_eq!(unstaged.len(), 1);
    assert_eq!(unstaged[0].repo_relative_path, "b.txt");

    // stagedOnly + paths commits the staged version only, leaving newer worktree edits.
    write_file(&repo, "a.txt", "a staged v1\n");
    service
        .stage_paths(&GitPathMutationRequest {
            workspace_path: workspace.clone(),
            paths: vec!["a.txt".to_owned()],
        })
        .await
        .unwrap();
    write_file(&repo, "a.txt", "a worktree v2\n");
    let selected = service
        .commit(&GitCommitRequest {
            workspace_path: workspace.clone(),
            message: "feat: selected staged".to_owned(),
            paths: Some(vec!["a.txt".to_owned()]),
            staged_only: Some(true),
        })
        .await
        .unwrap();
    assert_eq!(selected.commit_hash.len(), 40);
    assert_eq!(git_trimmed(&repo, &["show", "HEAD:a.txt"]), "a staged v1");
    assert_eq!(
        fs::read_to_string(repo.join("a.txt")).unwrap(),
        "a worktree v2\n"
    );
    assert_eq!(
        fs::read_to_string(repo.join("b.txt")).unwrap(),
        "b unstaged\n"
    );
    let unstaged = service
        .get_changes(&GitChangesRequest {
            workspace_path: workspace.clone(),
            source_id: "unstaged".to_owned(),
        })
        .await
        .unwrap();
    let paths: Vec<&str> = unstaged
        .iter()
        .map(|change| change.repo_relative_path.as_str())
        .collect();
    assert!(paths.contains(&"a.txt"));
    assert!(paths.contains(&"b.txt"));
    let staged = service
        .get_changes(&GitChangesRequest {
            workspace_path: workspace.clone(),
            source_id: "staged".to_owned(),
        })
        .await
        .unwrap();
    assert!(
        staged.is_empty(),
        "selected path index must be reset: {staged:?}"
    );

    // Path-scoped commit without stagedOnly commits the worktree content of those paths.
    let path_commit = service
        .commit(&GitCommitRequest {
            workspace_path: workspace.clone(),
            message: "fix: path commit".to_owned(),
            paths: Some(vec![repo.join("a.txt").to_string_lossy().into_owned()]),
            staged_only: None,
        })
        .await
        .unwrap();
    assert_eq!(path_commit.commit_hash.len(), 40);
    assert_eq!(git_trimmed(&repo, &["show", "HEAD:a.txt"]), "a worktree v2");
    let unstaged = service
        .get_changes(&GitChangesRequest {
            workspace_path: workspace.clone(),
            source_id: "unstaged".to_owned(),
        })
        .await
        .unwrap();
    assert_eq!(unstaged.len(), 1);
    assert_eq!(unstaged[0].repo_relative_path, "b.txt");

    // Identity is read from repo-local configuration.
    let identity = service.get_identity(&request).await.unwrap();
    assert_eq!(identity.user_name.as_deref(), Some("WitCode Test"));
    assert_eq!(identity.user_email.as_deref(), Some("test@witcode.local"));
    assert_eq!(identity.scope_label.as_deref(), Some("local"));
    assert!(identity
        .name_source
        .as_deref()
        .unwrap_or("")
        .replace('\\', "/")
        .ends_with(".git/config"));

    // Refresh includes identity and branch comparison only when requested.
    let refresh = service
        .refresh(&GitRefreshRequest {
            workspace_path: workspace.clone(),
            include_identity: Some(true),
            include_branch_comparison: Some(true),
        })
        .await
        .unwrap();
    assert!(refresh.summary.is_dirty);
    assert_eq!(
        refresh.identity.unwrap().user_name.as_deref(),
        Some("WitCode Test")
    );
    assert_eq!(refresh.unstaged_changes.len(), 1);
    assert_eq!(refresh.staged_changes.len(), 0);
    let comparison = refresh.branch_comparison.unwrap();
    assert_eq!(comparison.base_ref, None);
    assert_eq!(comparison.changes.len(), 1);
    assert_eq!(comparison.changes[0].repo_relative_path, "b.txt");
    assert_eq!(comparison.changes[0].section, GitChangeSectionId::Branch);
    assert_eq!(refresh.branch_comparison_error, None);

    let minimal = service
        .refresh(&GitRefreshRequest {
            workspace_path: workspace.clone(),
            include_identity: None,
            include_branch_comparison: None,
        })
        .await
        .unwrap();
    assert_eq!(minimal.identity, None);
    assert_eq!(minimal.branch_comparison, None);
    assert_eq!(minimal.branch_comparison_error, None);
}

#[tokio::test]
async fn push_to_local_bare_remote_and_branch_comparison() {
    let temp = TestDir::new("push");
    let data = temp.path().join("data");
    let bare = temp.path().join("remote.git");
    init_bare_remote(&bare);
    let repo = temp.path().join("repo");
    init_repo(&repo);
    write_file(&repo, "a.txt", "one\n");
    commit_all(&repo, "chore: c1");
    git_ok(
        &repo,
        &[
            "remote",
            "add",
            "origin",
            &forward_slash(&bare.to_string_lossy()),
        ],
    );

    let service = setup_git_service(&data);
    let workspace = repo.to_string_lossy().into_owned();
    let request = repo_request(&repo);

    // First push resolves origin and sets upstream.
    let first_push = service
        .push(&GitPushRequest {
            workspace_path: workspace.clone(),
        })
        .await
        .unwrap();
    assert_eq!(first_push.branch_name.as_deref(), Some("main"));
    assert_eq!(first_push.remote_name.as_deref(), Some("origin"));
    assert!(first_push.set_upstream);
    assert_eq!(
        first_push.tracking_branch_name.as_deref(),
        Some("origin/main")
    );
    assert_eq!(
        first_push.summary.tracking_branch_name.as_deref(),
        Some("origin/main")
    );
    assert_eq!(first_push.summary.ahead, 0);
    assert_eq!(first_push.summary.behind, 0);
    let remote_head = git_trimmed(&bare, &["rev-parse", "refs/heads/main"]);
    assert_eq!(remote_head, git_trimmed(&repo, &["rev-parse", "HEAD"]));

    // Local commit makes the branch ahead by one; comparison shows the change.
    write_file(&repo, "a.txt", "one\ntwo\n");
    let local_head = commit_all(&repo, "feat: c2");
    let summary = service.get_repository_summary(&request).await.unwrap();
    assert_eq!(summary.branch_name.as_deref(), Some("main"));
    assert_eq!(summary.tracking_branch_name.as_deref(), Some("origin/main"));
    assert_eq!(summary.ahead, 1);
    assert_eq!(summary.behind, 0);

    let comparison = service.get_branch_comparison(&request).await.unwrap();
    assert_eq!(comparison.base_ref.as_deref(), Some("origin/main"));
    assert_eq!(comparison.head_ref.as_deref(), Some("main"));
    assert_eq!(
        comparison.comparison_label.as_deref(),
        Some("main -> origin/main")
    );
    assert_eq!(comparison.truncation, None);
    assert_eq!(comparison.changes.len(), 1);
    let compared = &comparison.changes[0];
    assert_eq!(compared.repo_relative_path, "a.txt");
    // Branch comparison infers kind from numstat alone (upstream parity):
    // pure additions are reported as `added`.
    assert_eq!(compared.kind, GitChangeKind::Added);
    assert_eq!(compared.section, GitChangeSectionId::Branch);
    assert_eq!(compared.added, 1);
    assert_eq!(compared.removed, 0);

    // Branch-source diff compares the merge base against the working tree.
    let branch_diff = service
        .get_diff(&GitDiffQuery {
            workspace_path: workspace.clone(),
            path: "a.txt".to_owned(),
            staged: None,
            source_id: Some("branch".to_owned()),
        })
        .await
        .unwrap();
    assert_eq!(branch_diff.availability, GitDiffAvailability::Patch);
    assert!(branch_diff.patch.as_deref().unwrap().contains("+two"));
    assert_eq!(branch_diff.before_content.as_deref(), Some("one\n"));
    assert_eq!(branch_diff.after_content.as_deref(), Some("one\ntwo\n"));

    // Untracked branch files fall back to the synthesized single-file patch.
    write_file(&repo, "brand-new.txt", "brand new\n");
    let untracked_branch_diff = service
        .get_diff(&GitDiffQuery {
            workspace_path: workspace.clone(),
            path: "brand-new.txt".to_owned(),
            staged: None,
            source_id: Some("branch".to_owned()),
        })
        .await
        .unwrap();
    assert_eq!(
        untracked_branch_diff.availability,
        GitDiffAvailability::Patch
    );
    assert!(untracked_branch_diff
        .patch
        .as_deref()
        .unwrap()
        .contains("+brand new"));
    fs::remove_file(repo.join("brand-new.txt")).unwrap();

    // Second push reuses the tracking branch.
    let second_push = service
        .push(&GitPushRequest {
            workspace_path: workspace.clone(),
        })
        .await
        .unwrap();
    assert!(!second_push.set_upstream);
    assert_eq!(second_push.remote_name.as_deref(), Some("origin"));
    assert_eq!(
        second_push.tracking_branch_name.as_deref(),
        Some("origin/main")
    );
    assert_eq!(
        git_trimmed(&bare, &["rev-parse", "refs/heads/main"]),
        local_head
    );
    let after_push = service
        .refresh(&GitRefreshRequest {
            workspace_path: workspace.clone(),
            include_identity: None,
            include_branch_comparison: Some(true),
        })
        .await
        .unwrap();
    assert_eq!(after_push.summary.ahead, 0);
    assert_eq!(after_push.summary.behind, 0);
    assert!(after_push.branch_comparison.unwrap().changes.is_empty());

    // Another clone pushes a commit; after fetch the local repo is behind.
    let other = temp.path().join("other");
    git_ok(
        temp.path(),
        &[
            "clone",
            "-b",
            "main",
            &forward_slash(&bare.to_string_lossy()),
            &forward_slash(&other.to_string_lossy()),
        ],
    );
    configure_repo(&other);
    write_file(&other, "remote.txt", "from remote\n");
    commit_all(&other, "feat: remote change");
    git_ok(&other, &["push", "origin", "main"]);
    git_ok(&repo, &["fetch", "origin"]);
    let behind = service.get_repository_summary(&request).await.unwrap();
    assert_eq!(behind.ahead, 0);
    assert_eq!(behind.behind, 1);

    // Detached HEAD cannot push.
    git_ok(&repo, &["checkout", "--detach", "HEAD"]);
    let detached_summary = service.get_repository_summary(&request).await.unwrap();
    assert_eq!(detached_summary.head_ref_type, GitHeadRefType::Detached);
    assert_eq!(detached_summary.branch_name, None);
    assert_error_is(
        service
            .push(&GitPushRequest {
                workspace_path: workspace.clone(),
            })
            .await
            .unwrap_err(),
        "Cannot push while HEAD is detached.",
    );
    git_ok(&repo, &["switch", "main"]);
}

#[tokio::test]
async fn push_errors_and_no_common_history_branch_comparison() {
    let temp = TestDir::new("push-errors");
    let data = temp.path().join("data");
    let service = setup_git_service(&data);

    // Repository without remotes.
    let no_remote = temp.path().join("no-remote");
    init_repo(&no_remote);
    write_file(&no_remote, "a.txt", "a\n");
    commit_all(&no_remote, "chore: init");
    let error = service
        .push(&GitPushRequest {
            workspace_path: no_remote.to_string_lossy().into_owned(),
        })
        .await
        .unwrap_err();
    assert_error_is(
        error,
        "No Git remote is configured for the current repository.",
    );

    // Multiple remotes without origin and without branch.<name>.remote.
    let multi = temp.path().join("multi-remote");
    init_repo(&multi);
    write_file(&multi, "a.txt", "a\n");
    commit_all(&multi, "chore: init");
    git_ok(
        &multi,
        &["remote", "add", "upstream", "https://example.invalid/a.git"],
    );
    git_ok(
        &multi,
        &["remote", "add", "fork", "https://example.invalid/b.git"],
    );
    let error = service
        .push(&GitPushRequest {
            workspace_path: multi.to_string_lossy().into_owned(),
        })
        .await
        .unwrap_err();
    assert!(error
        .as_rpc()
        .unwrap()
        .message
        .starts_with("Multiple Git remotes are configured."));

    // Two unrelated histories with a configured tracking branch.
    let repo_a = temp.path().join("repo-a");
    init_repo(&repo_a);
    write_file(&repo_a, "a.txt", "a\n");
    commit_all(&repo_a, "chore: a");
    let repo_b = temp.path().join("repo-b");
    init_repo(&repo_b);
    write_file(&repo_b, "b.txt", "b\n");
    commit_all(&repo_b, "chore: b");
    git_ok(
        &repo_a,
        &[
            "remote",
            "add",
            "origin",
            &forward_slash(&repo_b.to_string_lossy()),
        ],
    );
    git_ok(&repo_a, &["fetch", "origin"]);
    git_ok(
        &repo_a,
        &["branch", "--set-upstream-to=origin/main", "main"],
    );
    let workspace_a = repo_a.to_string_lossy().into_owned();
    let request_a = repo_request(&repo_a);

    let error = service.get_branch_comparison(&request_a).await.unwrap_err();
    let rpc = error.as_rpc().unwrap();
    assert_eq!(rpc.name, "GitBranchComparisonError");
    assert_eq!(
        rpc.message,
        "branch has no common history with upstream origin/main"
    );

    // refresh isolates the comparison failure.
    let refresh = service
        .refresh(&GitRefreshRequest {
            workspace_path: workspace_a,
            include_identity: Some(false),
            include_branch_comparison: Some(true),
        })
        .await
        .unwrap();
    assert_eq!(refresh.branch_comparison, None);
    assert_eq!(
        refresh.branch_comparison_error,
        Some(GitBranchComparisonFailure::NoCommonHistory {
            branch_name: Some("main".to_owned()),
            tracking_branch_name: "origin/main".to_owned(),
        })
    );
    let summary = service.get_repository_summary(&request_a).await.unwrap();
    assert_eq!(summary.tracking_branch_name.as_deref(), Some("origin/main"));
}

#[tokio::test]
async fn linked_worktree_info_is_reported() {
    let temp = TestDir::new("worktree");
    let data = temp.path().join("data");
    let repo = temp.path().join("repo");
    init_basic_repo(&repo);
    let worktree = temp.path().join("linked");
    git_ok(
        &repo,
        &[
            "worktree",
            "add",
            "-b",
            "wt-branch",
            &forward_slash(&worktree.to_string_lossy()),
        ],
    );
    let service = setup_git_service(&data);
    let info = service
        .get_workspace_repository_info(&repo_request(&worktree))
        .await
        .unwrap();
    assert_eq!(info.kind, GitWorkspaceRepositoryKind::LinkedWorktree);
    assert!(info.is_git_available);
    let summary = service
        .get_repository_summary(&repo_request(&worktree))
        .await
        .unwrap();
    assert_same_path(&summary.repo_root, &worktree);
    assert_eq!(summary.branch_name.as_deref(), Some("wt-branch"));
    assert!(summary.is_repository);
    assert!(!summary.auto_refresh_watch_paths.is_empty());
}

#[tokio::test]
async fn empty_service_returns_concrete_service_types() {
    let temp = TestDir::new("service-shape");
    let service: Arc<GitService> = Arc::new(GitService::with_data_dir(temp.path().join("data")));
    assert!(service.paths().app_config_dir().ends_with("v2"));
}
