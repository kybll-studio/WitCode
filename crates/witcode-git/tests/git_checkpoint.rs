mod common;

use std::fs;
use std::path::Path;

use common::*;
use witcode_git::*;
use witcode_rpc::Error;

fn repo_request(dir: &Path) -> GitRepositoryRequest {
    GitRepositoryRequest {
        workspace_path: dir.to_string_lossy().into_owned(),
    }
}

fn find_file<'a>(
    files: &'a [GitCheckpointFileDiff],
    repo_relative_path: &str,
) -> &'a GitCheckpointFileDiff {
    files
        .iter()
        .find(|file| file.repo_relative_path == repo_relative_path)
        .unwrap_or_else(|| panic!("missing checkpoint diff for {repo_relative_path}: {files:?}"))
}

fn find_conflict<'a>(
    conflicts: &'a [GitCheckpointConflict],
    repo_relative_path: &str,
) -> &'a GitCheckpointConflict {
    conflicts
        .iter()
        .find(|conflict| conflict.repo_relative_path == repo_relative_path)
        .unwrap_or_else(|| panic!("missing conflict for {repo_relative_path}: {conflicts:?}"))
}

fn assert_error_is(error: Error, expected: &str) {
    let rpc = error.as_rpc().expect("structured RpcError");
    assert_eq!(rpc.name, "Error", "unexpected error: {rpc:?}");
    assert_eq!(rpc.message, expected, "unexpected error: {rpc:?}");
}

fn write_manifest(
    store_root: &Path,
    workspace_key: &str,
    checkpoint_id: &str,
    manifest: &serde_json::Value,
) {
    let directory = store_root.join(workspace_hash(workspace_key));
    fs::create_dir_all(&directory).unwrap();
    fs::write(
        directory.join(format!("{checkpoint_id}.json")),
        serde_json::to_string_pretty(manifest).unwrap(),
    )
    .unwrap();
}

#[tokio::test]
async fn create_diff_restore_delete_flow() {
    let temp = TestDir::new("checkpoint-flow");
    let data = temp.path().join("data");
    let repo = temp.path().join("repo");
    init_repo(&repo);
    write_file(&repo, "a.txt", "one\n");
    write_file(&repo, "b.txt", "b\n");
    write_file(&repo, "old.txt", "rename me\n");
    let base_head = commit_all(&repo, "chore: baseline");
    let workspace = repo.to_string_lossy().into_owned();

    let service = setup_checkpoint_service(&data);
    let meta1 = service
        .create_checkpoint(&repo_request(&repo))
        .await
        .unwrap();
    assert!(!meta1.checkpoint_id.is_empty());
    assert_eq!(meta1.workspace_path, workspace);
    assert_same_path(&meta1.repo_root, &repo);
    assert_eq!(meta1.workspace_in_repo_path, ".");
    assert!(meta1.created_at > 0);
    assert_eq!(meta1.scope, GitCheckpointScope::Workspace);
    assert_eq!(meta1.commit_oid.len(), 40);
    let hash = workspace_hash(&workspace);
    assert_eq!(hash.len(), 12);
    assert_eq!(
        meta1.ref_name,
        format!("refs/witcode/checkpoints/{hash}/{}", meta1.checkpoint_id)
    );
    assert_eq!(
        git_trimmed(&repo, &["rev-parse", "--verify", &meta1.ref_name]),
        meta1.commit_oid
    );

    // Manifest is stored on disk under the app config directory.
    let manifest_path = data
        .join(".witcode")
        .join("v2")
        .join("checkpoints")
        .join(&hash)
        .join(format!("{}.json", meta1.checkpoint_id));
    assert!(
        manifest_path.is_file(),
        "manifest missing at {manifest_path:?}"
    );
    let stored_manifest: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(&manifest_path).unwrap()).unwrap();
    assert_eq!(
        stored_manifest
            .get("checkpointId")
            .and_then(|value| value.as_str()),
        Some(meta1.checkpoint_id.as_str())
    );
    assert_eq!(
        stored_manifest
            .get("scope")
            .and_then(|value| value.as_str()),
        Some("workspace")
    );
    assert_eq!(
        stored_manifest
            .get("commitOid")
            .and_then(|value| value.as_str()),
        Some(meta1.commit_oid.as_str())
    );
    assert_eq!(
        service.store().load(&workspace, &meta1.checkpoint_id),
        Some(meta1.clone())
    );

    // Checkpoint creation neither moves HEAD nor touches the real index or branches.
    assert_eq!(git_trimmed(&repo, &["rev-parse", "HEAD"]), base_head);
    assert_eq!(git_trimmed(&repo, &["status", "--porcelain"]), "");
    assert_eq!(
        git_trimmed(&repo, &["branch", "--format=%(refname:short)"]),
        "main"
    );
    // Temporary checkpoint index directories are cleaned up.
    let index_root = data.join(".witcode").join("git-checkpoint-index");
    assert!(
        fs::read_dir(&index_root).unwrap().next().is_none(),
        "temporary checkpoint index directories must be removed"
    );

    // Mutate the workspace: modify, add, delete and rename.
    write_file(&repo, "a.txt", "one\ntwo\n");
    write_file(&repo, "new.txt", "new\n");
    fs::remove_file(repo.join("b.txt")).unwrap();
    fs::rename(repo.join("old.txt"), repo.join("renamed.txt")).unwrap();
    let meta2 = service
        .create_checkpoint(&repo_request(&repo))
        .await
        .unwrap();
    assert_ne!(meta1.checkpoint_id, meta2.checkpoint_id);
    assert_ne!(meta1.commit_oid, meta2.commit_oid);

    let diff = service
        .diff_checkpoints(&GitCheckpointDiffQuery {
            workspace_path: workspace.clone(),
            from_checkpoint_id: meta1.checkpoint_id.clone(),
            to_checkpoint_id: meta2.checkpoint_id.clone(),
        })
        .await
        .unwrap();
    assert_eq!(diff.from_checkpoint_id, meta1.checkpoint_id);
    assert_eq!(diff.to_checkpoint_id, meta2.checkpoint_id);
    assert_eq!(diff.files.len(), 4);

    let modified = find_file(&diff.files, "a.txt");
    assert_eq!(modified.kind, GitChangeKind::Modified);
    assert_eq!(modified.added, 1);
    assert_eq!(modified.removed, 0);
    assert_eq!(modified.workspace_relative_path, "a.txt");
    assert_same_path(&modified.path, &repo.join("a.txt"));
    assert_eq!(modified.original_path, None);

    let added = find_file(&diff.files, "new.txt");
    assert_eq!(added.kind, GitChangeKind::Added);
    assert_eq!(added.added, 1);
    assert_eq!(added.removed, 0);
    assert_same_path(&added.path, &repo.join("new.txt"));

    let deleted = find_file(&diff.files, "b.txt");
    assert_eq!(deleted.kind, GitChangeKind::Deleted);
    assert_eq!(deleted.added, 0);
    assert_eq!(deleted.removed, 1);
    assert_eq!(deleted.original_path, None);

    let renamed = find_file(&diff.files, "renamed.txt");
    assert_eq!(renamed.kind, GitChangeKind::Renamed);
    assert_eq!(renamed.added, 0);
    assert_eq!(renamed.removed, 0);
    assert_eq!(renamed.workspace_relative_path, "renamed.txt");
    assert_same_path(
        renamed
            .original_path
            .as_deref()
            .expect("rename original path"),
        &repo.join("old.txt"),
    );

    // Reverse comparison swaps added/deleted and rename direction.
    let reverse = service
        .diff_checkpoints(&GitCheckpointDiffQuery {
            workspace_path: workspace.clone(),
            from_checkpoint_id: meta2.checkpoint_id.clone(),
            to_checkpoint_id: meta1.checkpoint_id.clone(),
        })
        .await
        .unwrap();
    assert_eq!(reverse.files.len(), 4);
    let reverse_modified = find_file(&reverse.files, "a.txt");
    assert_eq!(reverse_modified.kind, GitChangeKind::Modified);
    assert_eq!(reverse_modified.added, 0);
    assert_eq!(reverse_modified.removed, 1);
    assert_eq!(
        find_file(&reverse.files, "new.txt").kind,
        GitChangeKind::Deleted
    );
    assert_eq!(
        find_file(&reverse.files, "b.txt").kind,
        GitChangeKind::Added
    );
    let reverse_renamed = find_file(&reverse.files, "old.txt");
    assert_eq!(reverse_renamed.kind, GitChangeKind::Renamed);
    assert_same_path(
        reverse_renamed
            .original_path
            .as_deref()
            .expect("reverse rename original"),
        &repo.join("renamed.txt"),
    );

    // Identical checkpoints produce no file changes and a no-op restore.
    let empty_diff = service
        .diff_checkpoints(&GitCheckpointDiffQuery {
            workspace_path: workspace.clone(),
            from_checkpoint_id: meta1.checkpoint_id.clone(),
            to_checkpoint_id: meta1.checkpoint_id.clone(),
        })
        .await
        .unwrap();
    assert!(empty_diff.files.is_empty());
    let noop_restore = service
        .restore_between_checkpoints(&GitCheckpointRestoreQuery {
            workspace_path: workspace.clone(),
            from_checkpoint_id: meta1.checkpoint_id.clone(),
            to_checkpoint_id: meta1.checkpoint_id.clone(),
            force: None,
        })
        .await
        .unwrap();
    assert!(noop_restore.success);
    assert_eq!(noop_restore.conflicts, None);
    assert_eq!(noop_restore.restored_paths, Some(Vec::new()));

    // Restore back to the checkpoint-1 baseline in the worktree, then apply 1 -> 2.
    git_ok(&repo, &["checkout", "--", "."]);
    fs::remove_file(repo.join("new.txt")).unwrap();
    fs::remove_file(repo.join("renamed.txt")).unwrap();
    assert_eq!(fs::read_to_string(repo.join("a.txt")).unwrap(), "one\n");

    let restored = service
        .restore_between_checkpoints(&GitCheckpointRestoreQuery {
            workspace_path: workspace.clone(),
            from_checkpoint_id: meta1.checkpoint_id.clone(),
            to_checkpoint_id: meta2.checkpoint_id.clone(),
            force: None,
        })
        .await
        .unwrap();
    assert!(restored.success);
    assert_eq!(restored.conflicts, None);
    let restored_paths = restored.restored_paths.expect("restored paths");
    assert_eq!(restored_paths.len(), 4);
    assert_same_path(
        restored_paths
            .iter()
            .find(|path| path.ends_with("a.txt"))
            .expect("restored a.txt"),
        &repo.join("a.txt"),
    );
    assert_eq!(
        fs::read_to_string(repo.join("a.txt")).unwrap(),
        "one\ntwo\n"
    );
    assert_eq!(fs::read_to_string(repo.join("new.txt")).unwrap(), "new\n");
    assert_eq!(
        fs::read_to_string(repo.join("renamed.txt")).unwrap(),
        "rename me\n"
    );
    assert!(
        !repo.join("b.txt").exists(),
        "deleted file must stay deleted"
    );
    assert!(
        !repo.join("old.txt").exists(),
        "renamed source must be removed"
    );

    // Without force, every deviation from `from` is reported and nothing is overwritten.
    let uri_workspace = workspace.clone();
    let blocked = service
        .restore_between_checkpoints(&GitCheckpointRestoreQuery {
            workspace_path: uri_workspace,
            from_checkpoint_id: meta1.checkpoint_id.clone(),
            to_checkpoint_id: meta2.checkpoint_id.clone(),
            force: None,
        })
        .await
        .unwrap();
    assert!(!blocked.success);
    assert_eq!(blocked.restored_paths, None);
    let conflicts = blocked.conflicts.expect("conflicts");
    assert_eq!(
        find_conflict(&conflicts, "a.txt").reason,
        GitCheckpointConflictReason::ContentMismatch
    );
    assert_same_path(
        &find_conflict(&conflicts, "a.txt").path,
        &repo.join("a.txt"),
    );
    assert_eq!(
        find_conflict(&conflicts, "a.txt").workspace_relative_path,
        "a.txt"
    );
    assert_eq!(
        find_conflict(&conflicts, "b.txt").reason,
        GitCheckpointConflictReason::MissingInWorktree
    );
    assert_eq!(
        find_conflict(&conflicts, "old.txt").reason,
        GitCheckpointConflictReason::MissingInWorktree
    );
    assert_eq!(
        find_conflict(&conflicts, "new.txt").reason,
        GitCheckpointConflictReason::UnexpectedFileInWorktree
    );
    assert_eq!(
        find_conflict(&conflicts, "renamed.txt").reason,
        GitCheckpointConflictReason::UnexpectedFileInWorktree
    );
    assert_eq!(
        fs::read_to_string(repo.join("a.txt")).unwrap(),
        "one\ntwo\n"
    );

    // Type mismatch: an expected file path is occupied by a directory.
    git_ok(&repo, &["checkout", "--", "."]);
    fs::remove_file(repo.join("new.txt")).unwrap();
    fs::remove_file(repo.join("renamed.txt")).unwrap();
    fs::remove_file(repo.join("a.txt")).unwrap();
    fs::create_dir_all(repo.join("a.txt")).unwrap();
    fs::write(repo.join("a.txt/inner.txt"), "inner\n").unwrap();
    let type_mismatch = service
        .restore_between_checkpoints(&GitCheckpointRestoreQuery {
            workspace_path: workspace.clone(),
            from_checkpoint_id: meta1.checkpoint_id.clone(),
            to_checkpoint_id: meta2.checkpoint_id.clone(),
            force: None,
        })
        .await
        .unwrap();
    assert!(!type_mismatch.success);
    let type_conflicts = type_mismatch.conflicts.expect("conflicts");
    assert_eq!(
        find_conflict(&type_conflicts, "a.txt").reason,
        GitCheckpointConflictReason::TypeMismatch
    );
    fs::remove_dir_all(repo.join("a.txt")).unwrap();
    git_ok(&repo, &["checkout", "--", "a.txt"]);

    // force=true overwrites conflicting worktree content.
    write_file(&repo, "a.txt", "dirty\n");
    write_file(&repo, "b.txt", "dirty b\n");
    write_file(&repo, "new.txt", "dirty new\n");
    fs::write(repo.join("renamed.txt"), "dirty rename\n").unwrap();
    let forced = service
        .restore_between_checkpoints(&GitCheckpointRestoreQuery {
            workspace_path: workspace.clone(),
            from_checkpoint_id: meta1.checkpoint_id.clone(),
            to_checkpoint_id: meta2.checkpoint_id.clone(),
            force: Some(true),
        })
        .await
        .unwrap();
    assert!(forced.success);
    assert_eq!(forced.conflicts, None);
    assert_eq!(
        fs::read_to_string(repo.join("a.txt")).unwrap(),
        "one\ntwo\n"
    );
    assert_eq!(fs::read_to_string(repo.join("new.txt")).unwrap(), "new\n");
    assert_eq!(
        fs::read_to_string(repo.join("renamed.txt")).unwrap(),
        "rename me\n"
    );
    assert!(!repo.join("b.txt").exists());
    assert!(!repo.join("old.txt").exists());

    // Deleting checkpoints removes hidden refs and manifests.
    service
        .delete_checkpoint(&GitCheckpointRequest {
            workspace_path: workspace.clone(),
            checkpoint_id: meta2.checkpoint_id.clone(),
        })
        .await
        .unwrap();
    assert!(
        !git_output(&repo, &["rev-parse", "--verify", &meta2.ref_name])
            .status
            .success()
    );
    assert_eq!(service.store().load(&workspace, &meta2.checkpoint_id), None);
    assert_error_is(
        service
            .diff_checkpoints(&GitCheckpointDiffQuery {
                workspace_path: workspace.clone(),
                from_checkpoint_id: meta1.checkpoint_id.clone(),
                to_checkpoint_id: meta2.checkpoint_id.clone(),
            })
            .await
            .unwrap_err(),
        &format!("Checkpoint does not exist: {}", meta2.checkpoint_id),
    );
    assert_error_is(
        service
            .delete_checkpoint(&GitCheckpointRequest {
                workspace_path: workspace.clone(),
                checkpoint_id: meta2.checkpoint_id.clone(),
            })
            .await
            .unwrap_err(),
        &format!("Checkpoint does not exist: {}", meta2.checkpoint_id),
    );

    service
        .delete_checkpoint(&GitCheckpointRequest {
            workspace_path: workspace.clone(),
            checkpoint_id: meta1.checkpoint_id.clone(),
        })
        .await
        .unwrap();
    assert!(
        !git_output(&repo, &["rev-parse", "--verify", &meta1.ref_name])
            .status
            .success()
    );
}

#[tokio::test]
async fn subdirectory_workspace_scope_and_nested_paths() {
    let temp = TestDir::new("checkpoint-scope");
    let data = temp.path().join("data");
    let repo = temp.path().join("repo");
    init_repo(&repo);
    write_file(&repo, "root.txt", "root\n");
    write_file(&repo, "pkg/inner.txt", "inner\n");
    write_file(&repo, "pkg/nested/deep.txt", "deep\n");
    commit_all(&repo, "chore: seed");

    let workspace_dir = repo.join("pkg");
    let workspace = workspace_dir.to_string_lossy().into_owned();
    let service = setup_checkpoint_service(&data);

    let meta1 = service
        .create_checkpoint(&repo_request(&workspace_dir))
        .await
        .unwrap();
    assert_same_path(&meta1.repo_root, &repo);
    assert_eq!(meta1.workspace_in_repo_path, "pkg");

    write_file(&repo, "root.txt", "root changed\n");
    write_file(&repo, "pkg/inner.txt", "inner changed\n");
    write_file(&repo, "pkg/nested/deep.txt", "deep\nmore\n");
    write_file(&repo, "pkg/added/nested.txt", "nested new\n");
    let meta2 = service
        .create_checkpoint(&repo_request(&workspace_dir))
        .await
        .unwrap();

    let diff = service
        .diff_checkpoints(&GitCheckpointDiffQuery {
            workspace_path: workspace.clone(),
            from_checkpoint_id: meta1.checkpoint_id.clone(),
            to_checkpoint_id: meta2.checkpoint_id.clone(),
        })
        .await
        .unwrap();
    let repo_paths: Vec<&str> = diff
        .files
        .iter()
        .map(|file| file.repo_relative_path.as_str())
        .collect();
    assert_eq!(repo_paths.len(), 3);
    assert!(repo_paths.contains(&"pkg/inner.txt"));
    assert!(repo_paths.contains(&"pkg/nested/deep.txt"));
    assert!(repo_paths.contains(&"pkg/added/nested.txt"));
    assert!(!repo_paths.contains(&"root.txt"));

    let inner = find_file(&diff.files, "pkg/inner.txt");
    assert_eq!(inner.workspace_relative_path, "inner.txt");
    assert_same_path(&inner.path, &workspace_dir.join("inner.txt"));
    assert_eq!(inner.kind, GitChangeKind::Modified);
    assert_eq!(inner.added, 1);
    assert_eq!(inner.removed, 1);
    let nested = find_file(&diff.files, "pkg/nested/deep.txt");
    assert_eq!(nested.workspace_relative_path, "nested/deep.txt");
    assert_eq!(nested.added, 1);
    assert_eq!(nested.removed, 0);
    let added = find_file(&diff.files, "pkg/added/nested.txt");
    assert_eq!(added.workspace_relative_path, "added/nested.txt");
    assert_eq!(added.kind, GitChangeKind::Added);
    assert_eq!(added.added, 1);
    assert_eq!(added.removed, 0);

    // Restore from checkpoint 1 back to the checkpoint-1 state, then apply 1 -> 2.
    write_file(&repo, "pkg/inner.txt", "inner\n");
    write_file(&repo, "pkg/nested/deep.txt", "deep\n");
    fs::remove_dir_all(repo.join("pkg/added")).unwrap();
    let restored = service
        .restore_between_checkpoints(&GitCheckpointRestoreQuery {
            workspace_path: workspace.clone(),
            from_checkpoint_id: meta1.checkpoint_id.clone(),
            to_checkpoint_id: meta2.checkpoint_id.clone(),
            force: None,
        })
        .await
        .unwrap();
    assert!(restored.success);
    assert_eq!(
        fs::read_to_string(repo.join("pkg/inner.txt")).unwrap(),
        "inner changed\n"
    );
    assert_eq!(
        fs::read_to_string(repo.join("pkg/nested/deep.txt")).unwrap(),
        "deep\nmore\n"
    );
    assert_eq!(
        fs::read_to_string(repo.join("pkg/added/nested.txt")).unwrap(),
        "nested new\n"
    );
    assert_eq!(
        fs::read_to_string(repo.join("root.txt")).unwrap(),
        "root changed\n"
    );

    // Root-scope checkpoint over the whole repo sees the root change too.
    let root_service_workspace = repo.to_string_lossy().into_owned();
    let root_meta1 = service
        .create_checkpoint(&repo_request(&repo))
        .await
        .unwrap();
    assert_eq!(root_meta1.workspace_in_repo_path, ".");
    assert_eq!(root_meta1.workspace_path, root_service_workspace);
    assert_ne!(
        workspace_hash(&root_service_workspace),
        workspace_hash(&workspace),
        "store directories are scoped per workspace path"
    );
}

#[tokio::test]
async fn checkpoint_errors_invalid_ids_and_store_validation() {
    let temp = TestDir::new("checkpoint-errors");
    let data = temp.path().join("data");
    let repo = temp.path().join("repo");
    init_basic_repo(&repo);
    let workspace = repo.to_string_lossy().into_owned();
    let service = setup_checkpoint_service(&data);

    // Non-repository workspace.
    let plain = temp.path().join("plain");
    fs::create_dir_all(&plain).unwrap();
    assert_error_is(
        service
            .create_checkpoint(&repo_request(&plain))
            .await
            .unwrap_err(),
        "Workspace is not inside a Git repository.",
    );
    // Missing workspace directory behaves the same.
    assert_error_is(
        service
            .create_checkpoint(&repo_request(&temp.path().join("missing")))
            .await
            .unwrap_err(),
        "Workspace is not inside a Git repository.",
    );

    // Git binary unavailable.
    let unavailable = setup_checkpoint_service_with_options(
        &data,
        GitCheckpointServiceOptions {
            git_binary_candidates: Some(vec!["witcode-git-missing-binary".to_owned()]),
            ..GitCheckpointServiceOptions::default()
        },
    );
    assert_error_is(
        unavailable
            .create_checkpoint(&repo_request(&repo))
            .await
            .unwrap_err(),
        "Git binary is not available in the current environment.",
    );

    // Path traversal or malformed checkpoint ids never touch the filesystem.
    let meta = service
        .create_checkpoint(&repo_request(&repo))
        .await
        .unwrap();
    for bad_id in ["../../evil", "..", "a/b", "a\\b", "checkpoint.json", ""] {
        assert_error_is(
            service
                .delete_checkpoint(&GitCheckpointRequest {
                    workspace_path: workspace.clone(),
                    checkpoint_id: bad_id.to_owned(),
                })
                .await
                .unwrap_err(),
            &format!("Checkpoint does not exist: {bad_id}"),
        );
        assert_error_is(
            service
                .diff_checkpoints(&GitCheckpointDiffQuery {
                    workspace_path: workspace.clone(),
                    from_checkpoint_id: meta.checkpoint_id.clone(),
                    to_checkpoint_id: bad_id.to_owned(),
                })
                .await
                .unwrap_err(),
            &format!("Checkpoint does not exist: {bad_id}"),
        );
        assert_error_is(
            service
                .restore_between_checkpoints(&GitCheckpointRestoreQuery {
                    workspace_path: workspace.clone(),
                    from_checkpoint_id: bad_id.to_owned(),
                    to_checkpoint_id: meta.checkpoint_id.clone(),
                    force: None,
                })
                .await
                .unwrap_err(),
            &format!("Checkpoint does not exist: {bad_id}"),
        );
    }

    // Unknown id in a valid workspace.
    assert_error_is(
        service
            .delete_checkpoint(&GitCheckpointRequest {
                workspace_path: workspace.clone(),
                checkpoint_id: "unknown-id".to_owned(),
            })
            .await
            .unwrap_err(),
        "Checkpoint does not exist: unknown-id",
    );

    // Workspace mismatch: manifest is reachable for this workspace path but records another.
    let store_root = data.join(".witcode").join("v2").join("checkpoints");
    let second = temp.path().join("second");
    let second_workspace = second.to_string_lossy().into_owned();
    write_manifest(
        &store_root,
        &second_workspace,
        "mismatch-id",
        &serde_json::json!({
            "checkpointId": "mismatch-id",
            "workspacePath": workspace.clone(),
            "repoRoot": meta.repo_root.clone(),
            "workspaceInRepoPath": ".",
            "createdAt": 1,
            "refName": "refs/witcode/checkpoints/aaaaaaaaaaaa/mismatch-id",
            "commitOid": meta.commit_oid.clone(),
            "scope": "workspace"
        }),
    );
    assert_error_is(
        service
            .delete_checkpoint(&GitCheckpointRequest {
                workspace_path: second_workspace.clone(),
                checkpoint_id: "mismatch-id".to_owned(),
            })
            .await
            .unwrap_err(),
        "Checkpoint workspace mismatch: mismatch-id",
    );

    // Invalid manifest shape is treated as missing.
    write_manifest(
        &store_root,
        &workspace,
        "corrupt-id",
        &serde_json::json!({ "checkpointId": "corrupt-id", "scope": "global" }),
    );
    assert_error_is(
        service
            .delete_checkpoint(&GitCheckpointRequest {
                workspace_path: workspace.clone(),
                checkpoint_id: "corrupt-id".to_owned(),
            })
            .await
            .unwrap_err(),
        "Checkpoint does not exist: corrupt-id",
    );

    // RepoRoot mismatch between comparable checkpoints.
    write_manifest(
        &store_root,
        &workspace,
        "foreign-repo",
        &serde_json::json!({
            "checkpointId": "foreign-repo",
            "workspacePath": workspace.clone(),
            "repoRoot": second.to_string_lossy(),
            "workspaceInRepoPath": ".",
            "createdAt": 1,
            "refName": meta.ref_name.clone(),
            "commitOid": meta.commit_oid.clone(),
            "scope": "workspace"
        }),
    );
    assert_error_is(
        service
            .diff_checkpoints(&GitCheckpointDiffQuery {
                workspace_path: workspace.clone(),
                from_checkpoint_id: meta.checkpoint_id.clone(),
                to_checkpoint_id: "foreign-repo".to_owned(),
            })
            .await
            .unwrap_err(),
        "Checkpoint repoRoot mismatch.",
    );

    // Workspace scope mismatch between comparable checkpoints.
    write_manifest(
        &store_root,
        &workspace,
        "other-scope",
        &serde_json::json!({
            "checkpointId": "other-scope",
            "workspacePath": workspace.clone(),
            "repoRoot": meta.repo_root.clone(),
            "workspaceInRepoPath": "sub",
            "createdAt": 1,
            "refName": meta.ref_name.clone(),
            "commitOid": meta.commit_oid.clone(),
            "scope": "workspace"
        }),
    );
    assert_error_is(
        service
            .diff_checkpoints(&GitCheckpointDiffQuery {
                workspace_path: workspace.clone(),
                from_checkpoint_id: meta.checkpoint_id.clone(),
                to_checkpoint_id: "other-scope".to_owned(),
            })
            .await
            .unwrap_err(),
        "Checkpoint workspace scope mismatch.",
    );

    // Store helpers: invalid ids are rejected on save without touching disk.
    let bad_meta = GitCheckpointMeta {
        checkpoint_id: "../escape".to_owned(),
        workspace_path: workspace.clone(),
        repo_root: meta.repo_root.clone(),
        workspace_in_repo_path: ".".to_owned(),
        created_at: 1,
        ref_name: "refs/witcode/checkpoints/aaaaaaaaaaaa/escape".to_owned(),
        commit_oid: meta.commit_oid.clone(),
        scope: GitCheckpointScope::Workspace,
    };
    assert!(service.store().save(&bad_meta).is_err());
    assert_eq!(service.store().load(&workspace, "../escape"), None);

    // Delete ignores missing manifests and invalid ids on the store layer.
    service.store().delete(&workspace, "missing-id").unwrap();
    service.store().delete(&workspace, "../escape").unwrap();
}

#[tokio::test]
async fn checkpoint_in_empty_repository_without_head() {
    let temp = TestDir::new("checkpoint-unborn");
    let data = temp.path().join("data");
    let repo = temp.path().join("repo");
    init_repo(&repo);
    write_file(&repo, "first.txt", "first\n");
    let workspace = repo.to_string_lossy().into_owned();
    let service = setup_checkpoint_service(&data);

    let meta1 = service
        .create_checkpoint(&repo_request(&repo))
        .await
        .unwrap();
    assert_eq!(meta1.commit_oid.len(), 40);
    assert_eq!(
        git_trimmed(&repo, &["rev-parse", "--verify", &meta1.ref_name]),
        meta1.commit_oid
    );
    // User history still has no commits and the index is untouched.
    assert!(!git_output(&repo, &["rev-parse", "--verify", "HEAD"])
        .status
        .success());
    assert_eq!(
        git_trimmed(&repo, &["status", "--porcelain"]),
        "?? first.txt"
    );

    write_file(&repo, "first.txt", "first\nsecond\n");
    write_file(&repo, "second.txt", "second\n");
    let meta2 = service
        .create_checkpoint(&repo_request(&repo))
        .await
        .unwrap();
    let diff = service
        .diff_checkpoints(&GitCheckpointDiffQuery {
            workspace_path: workspace.clone(),
            from_checkpoint_id: meta1.checkpoint_id.clone(),
            to_checkpoint_id: meta2.checkpoint_id.clone(),
        })
        .await
        .unwrap();
    assert_eq!(diff.files.len(), 2);
    let first = find_file(&diff.files, "first.txt");
    assert_eq!(first.kind, GitChangeKind::Modified);
    assert_eq!(first.added, 1);
    assert_eq!(first.removed, 0);
    let second = find_file(&diff.files, "second.txt");
    assert_eq!(second.kind, GitChangeKind::Added);
    assert_eq!(second.added, 1);
    assert_eq!(second.removed, 0);

    service
        .delete_checkpoint(&GitCheckpointRequest {
            workspace_path: workspace,
            checkpoint_id: meta1.checkpoint_id,
        })
        .await
        .unwrap();
}
