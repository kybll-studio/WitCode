mod common;

use std::fs;
use std::sync::Arc;

use common::*;
use witcode_git::{
    register_all, register_git_channel, register_git_checkpoint_channel, GitChannel,
    GitCheckpointChannel,
};
use witcode_rpc::{ServerChannel, Value};

fn assert_no_snake_case(value: &Value, context: &str) {
    match value {
        Value::Array(items) => {
            for item in items {
                assert_no_snake_case(item, context);
            }
        }
        Value::Object(entries) => {
            for (key, entry) in entries {
                assert!(
                    !key.contains('_'),
                    "unexpected snake_case key '{key}' in {context}: {value:?}"
                );
                assert_no_snake_case(entry, context);
            }
        }
        _ => {}
    }
}

#[tokio::test]
async fn git_channel_rpc_dispatch_covers_all_methods() {
    let temp = TestDir::new("rpc-git");
    let data = temp.path().join("data");
    let bare = temp.path().join("remote.git");
    init_bare_remote(&bare);
    let repo = temp.path().join("repo");
    init_repo(&repo);
    write_file(&repo, ".gitignore", "ignored.txt\n");
    write_file(&repo, "a.txt", "line1\nline2\n");
    write_file(&repo, "b.txt", "b\n");
    commit_all(&repo, "chore: initial commit");
    git_ok(
        &repo,
        &[
            "remote",
            "add",
            "origin",
            &forward_slash(&bare.to_string_lossy()),
        ],
    );
    let workspace = repo.to_string_lossy().into_owned();

    let git_service = setup_git_service(&data);
    let checkpoint_service = setup_checkpoint_service(&data);
    let harness = Harness::new().await;
    register_all(
        &harness.server,
        git_service.clone(),
        checkpoint_service.clone(),
    );
    let git = harness.channel("git");

    let workspace_field = || ("workspacePath", s(&workspace));

    // 1. getRepositorySummary
    let summary = git
        .call(
            "getRepositorySummary",
            call_args(obj(vec![workspace_field()])),
        )
        .await
        .unwrap();
    assert_no_snake_case(&summary, "repository summary");
    assert_eq!(get_str(&summary, "workspacePath"), workspace);
    assert_eq!(get_str(&summary, "workspaceInRepoPath"), ".");
    assert!(summary.get("repoRoot").is_some());
    assert!(summary.get("autoRefreshWatchPaths").is_some());
    assert_eq!(get_str(&summary, "branchName"), "main");
    assert_eq!(summary.get("trackingBranchName"), Some(&Value::Null));
    assert_eq!(get_str(&summary, "headRefType"), "branch");
    assert_eq!(get_i64(&summary, "ahead"), 0);
    assert_eq!(get_i64(&summary, "behind"), 0);
    assert!(!get_bool(&summary, "isDirty"));
    assert!(get_bool(&summary, "isGitAvailable"));
    assert!(get_bool(&summary, "isRepository"));

    // 2. getWorkspaceRepositoryInfo
    let info = git
        .call(
            "getWorkspaceRepositoryInfo",
            call_args(obj(vec![workspace_field()])),
        )
        .await
        .unwrap();
    assert_eq!(get_str(&info, "workspacePath"), workspace);
    assert_eq!(get_str(&info, "kind"), "main-tree");
    assert!(get_bool(&info, "isGitAvailable"));

    // 3. getLocalBranches
    let branches = git
        .call("getLocalBranches", call_args(obj(vec![workspace_field()])))
        .await
        .unwrap();
    assert_no_snake_case(&branches, "local branches");
    assert_eq!(get_str(&branches, "headRefType"), "branch");
    assert_eq!(get_str(&branches, "currentBranchName"), "main");
    let branch_list = get_array(&branches, "branches");
    assert_eq!(branch_list.len(), 1);
    assert_eq!(get_str(&branch_list[0], "name"), "main");
    assert!(get_bool(&branch_list[0], "isCurrent"));
    assert_eq!(branch_list[0].get("upstreamName"), Some(&Value::Null));
    assert_eq!(get_str(&branch_list[0], "commitHash").len(), 40);
    assert!(get_i64(&branch_list[0], "commitTimestampMs") > 0);

    // 4. getCommitGraph
    let graph = git
        .call(
            "getCommitGraph",
            call_args(obj(vec![
                workspace_field(),
                ("maxCount", Value::Int(5)),
                ("skip", Value::Int(0)),
            ])),
        )
        .await
        .unwrap();
    assert_no_snake_case(&graph, "commit graph");
    assert!(!get_bool(&graph, "hasMore"));
    let commits = get_array(&graph, "commits");
    assert_eq!(commits.len(), 1);
    assert_eq!(get_str(&commits[0], "subject"), "chore: initial commit");
    assert_eq!(get_str(&commits[0], "authorName"), "WitCode Test");
    assert!(commits[0]
        .get("parents")
        .and_then(Value::as_array)
        .unwrap()
        .is_empty());
    let refs = get_array(&commits[0], "refs");
    assert!(refs
        .iter()
        .any(|reference| get_str(reference, "name") == "main"
            && get_str(reference, "kind") == "branch"));
    assert!(refs
        .iter()
        .any(|reference| get_str(reference, "name") == "HEAD"
            && get_str(reference, "kind") == "head"));

    // Prepare worktree state and verify getChanges / getDiff / getIgnoredPaths / getIdentity /
    // getBranchComparison / refresh.
    write_file(&repo, "a.txt", "line1\nchanged\n");
    write_file(&repo, "u.txt", "untracked\n");
    write_file(&repo, "ignored.txt", "ignored\n");
    write_file(&repo, "b.txt", "b modified\n");

    // 5. getChanges
    let changes = git
        .call(
            "getChanges",
            call_args(obj(vec![workspace_field(), ("sourceId", s("unstaged"))])),
        )
        .await
        .unwrap();
    assert_no_snake_case(&changes, "changes");
    let change_list = changes.as_array().unwrap();
    let paths: Vec<&str> = change_list
        .iter()
        .map(|change| get_str(change, "repoRelativePath"))
        .collect();
    assert!(paths.contains(&"a.txt"));
    assert!(paths.contains(&"b.txt"));
    assert!(paths.contains(&"u.txt"));
    assert!(!paths.contains(&"ignored.txt"));
    let a_change = change_list
        .iter()
        .find(|change| get_str(change, "repoRelativePath") == "a.txt")
        .unwrap();
    assert_eq!(get_str(a_change, "workspaceRelativePath"), "a.txt");
    assert_eq!(get_str(a_change, "kind"), "modified");
    assert_eq!(get_str(a_change, "section"), "unstaged");
    assert_eq!(get_str(a_change, "x"), ".");
    assert_eq!(get_str(a_change, "y"), "M");
    assert_eq!(get_i64(a_change, "added"), 1);
    assert_eq!(get_i64(a_change, "removed"), 1);
    assert!(!get_bool(a_change, "isStaged"));
    assert!(!get_bool(a_change, "isUntracked"));
    assert!(!get_bool(a_change, "isConflicted"));
    let u_change = change_list
        .iter()
        .find(|change| get_str(change, "repoRelativePath") == "u.txt")
        .unwrap();
    assert_eq!(get_str(u_change, "section"), "untracked");
    assert_eq!(get_str(u_change, "kind"), "added");
    assert!(get_bool(u_change, "isUntracked"));
    assert!(u_change.get("x").is_none(), "untracked x must be omitted");
    assert_eq!(get_str(u_change, "y"), "?");

    // 6. getDiff
    let diff = git
        .call(
            "getDiff",
            call_args(obj(vec![
                workspace_field(),
                ("path", s("a.txt")),
                ("staged", Value::Bool(false)),
            ])),
        )
        .await
        .unwrap();
    assert_no_snake_case(&diff, "diff");
    assert!(diff
        .get("path")
        .and_then(Value::as_str)
        .unwrap()
        .ends_with("a.txt"));
    assert_eq!(get_str(&diff, "availability"), "patch");
    assert!(get_str(&diff, "patch").contains("+changed"));
    assert_eq!(get_str(&diff, "beforeContent"), "line1\nline2\n");
    assert_eq!(get_str(&diff, "afterContent"), "line1\nchanged\n");
    assert_eq!(diff.get("summary"), Some(&Value::Null));

    // 7. getIgnoredPaths
    let ignored_path = repo.join("ignored.txt").to_string_lossy().into_owned();
    let kept_path = repo.join("a.txt").to_string_lossy().into_owned();
    let ignored = git
        .call(
            "getIgnoredPaths",
            call_args(obj(vec![
                workspace_field(),
                ("paths", Value::Array(vec![s(&ignored_path), s(&kept_path)])),
            ])),
        )
        .await
        .unwrap();
    let ignored_list = ignored.as_array().unwrap();
    assert_eq!(ignored_list.len(), 1);
    assert_eq!(
        ignored_list[0].as_str().unwrap().replace('\\', "/"),
        ignored_path.replace('\\', "/")
    );

    // 8. getIdentity
    let identity = git
        .call("getIdentity", call_args(obj(vec![workspace_field()])))
        .await
        .unwrap();
    assert_no_snake_case(&identity, "identity");
    assert_eq!(get_str(&identity, "userName"), "WitCode Test");
    assert_eq!(get_str(&identity, "userEmail"), "test@witcode.local");
    assert_eq!(get_str(&identity, "scopeLabel"), "local");
    assert!(get_str(&identity, "nameSource").contains("config"));

    // 9. getBranchComparison
    let comparison = git
        .call(
            "getBranchComparison",
            call_args(obj(vec![workspace_field()])),
        )
        .await
        .unwrap();
    assert_no_snake_case(&comparison, "branch comparison");
    assert_eq!(comparison.get("baseRef"), Some(&Value::Null));
    assert_eq!(get_str(&comparison, "headRef"), "main");
    assert_eq!(comparison.get("comparisonLabel"), Some(&Value::Null));
    assert_eq!(comparison.get("truncation"), Some(&Value::Null));
    let comparison_changes = get_array(&comparison, "changes");
    assert_eq!(comparison_changes.len(), 3);
    assert!(comparison_changes
        .iter()
        .all(|change| get_str(change, "section") == "branch"));

    // 10. refresh
    let refresh = git
        .call(
            "refresh",
            call_args(obj(vec![
                workspace_field(),
                ("includeIdentity", Value::Bool(true)),
                ("includeBranchComparison", Value::Bool(true)),
            ])),
        )
        .await
        .unwrap();
    assert_no_snake_case(&refresh, "refresh");
    assert!(get_bool(refresh.get("summary").unwrap(), "isDirty"));
    assert_eq!(
        get_str(refresh.get("identity").unwrap(), "userName"),
        "WitCode Test"
    );
    assert_eq!(get_array(&refresh, "unstagedChanges").len(), 3);
    assert!(get_array(&refresh, "stagedChanges").is_empty());
    assert_eq!(
        get_array(refresh.get("branchComparison").unwrap(), "changes").len(),
        3
    );
    assert_eq!(refresh.get("branchComparisonError"), Some(&Value::Null));

    // 11. stagePaths
    let staged_void = git
        .call(
            "stagePaths",
            call_args(obj(vec![
                workspace_field(),
                ("paths", Value::Array(vec![s("a.txt"), s("u.txt")])),
            ])),
        )
        .await
        .unwrap();
    assert_eq!(staged_void, Value::Undefined);

    let staged_changes = git
        .call(
            "getChanges",
            call_args(obj(vec![workspace_field(), ("sourceId", s("staged"))])),
        )
        .await
        .unwrap();
    let staged_list = staged_changes.as_array().unwrap();
    assert_eq!(staged_list.len(), 2);
    assert!(staged_list
        .iter()
        .all(|change| get_str(change, "section") == "staged" && get_bool(change, "isStaged")));

    // 12. unstagePaths
    let unstaged_void = git
        .call(
            "unstagePaths",
            call_args(obj(vec![
                workspace_field(),
                ("paths", Value::Array(vec![s("a.txt")])),
            ])),
        )
        .await
        .unwrap();
    assert_eq!(unstaged_void, Value::Undefined);
    let after_unstage = git
        .call(
            "getChanges",
            call_args(obj(vec![workspace_field(), ("sourceId", s("staged"))])),
        )
        .await
        .unwrap();
    assert_eq!(after_unstage.as_array().unwrap().len(), 1);
    assert_eq!(
        get_str(&after_unstage.as_array().unwrap()[0], "repoRelativePath"),
        "u.txt"
    );

    // 13. discardPaths
    let discard_void = git
        .call(
            "discardPaths",
            call_args(obj(vec![
                workspace_field(),
                ("paths", Value::Array(vec![s("b.txt")])),
                ("staged", Value::Bool(false)),
            ])),
        )
        .await
        .unwrap();
    assert_eq!(discard_void, Value::Undefined);
    assert_eq!(fs::read_to_string(repo.join("b.txt")).unwrap(), "b\n");

    // 14. generateCommitMessage (no generator attached)
    let generation_error = git
        .call(
            "generateCommitMessage",
            call_args(obj(vec![workspace_field(), ("locale", s("zh-CN"))])),
        )
        .await
        .unwrap_err();
    assert_error_message(
        &generation_error,
        "Commit message generation is not available.",
    );

    // 15. commit
    let committed = git
        .call(
            "commit",
            call_args(obj(vec![
                workspace_field(),
                ("message", s("feat: rpc commit")),
            ])),
        )
        .await
        .unwrap();
    assert_no_snake_case(&committed, "commit result");
    assert_eq!(get_str(&committed, "commitHash").len(), 40);
    assert!(get_bool(committed.get("summary").unwrap(), "isDirty"));
    assert_eq!(git_trimmed(&repo, &["show", "HEAD:u.txt"]), "untracked");

    // Clean up the remaining unstaged edit.
    git.call(
        "discardPaths",
        call_args(obj(vec![
            workspace_field(),
            ("paths", Value::Array(vec![s("a.txt")])),
            ("staged", Value::Bool(false)),
        ])),
    )
    .await
    .unwrap();
    let clean_summary = git
        .call(
            "getRepositorySummary",
            call_args(obj(vec![workspace_field()])),
        )
        .await
        .unwrap();
    assert!(!get_bool(&clean_summary, "isDirty"));

    // 16. createBranchAndSwitch
    let created = git
        .call(
            "createBranchAndSwitch",
            call_args(obj(vec![
                workspace_field(),
                ("branchName", s("feature")),
                ("startPoint", s("main")),
            ])),
        )
        .await
        .unwrap();
    assert_no_snake_case(&created, "create branch result");
    assert!(get_bool(&created, "ok"));
    assert_eq!(get_str(&created, "action"), "create-and-switch");
    assert_eq!(get_str(&created, "branchName"), "feature");
    assert!(get_bool(&created, "didChange"));
    assert!(get_bool(&created, "created"));
    assert!(get_array(&created, "issues").is_empty());
    assert_eq!(
        get_str(created.get("summary").unwrap(), "branchName"),
        "feature"
    );

    // 17. switchBranch
    let switched = git
        .call(
            "switchBranch",
            call_args(obj(vec![
                workspace_field(),
                ("targetBranchName", s("main")),
            ])),
        )
        .await
        .unwrap();
    assert_no_snake_case(&switched, "switch branch result");
    assert!(get_bool(&switched, "ok"));
    assert_eq!(get_str(&switched, "action"), "switch");
    assert_eq!(get_str(&switched, "branchName"), "main");
    assert!(get_bool(&switched, "didChange"));
    assert!(!get_bool(&switched, "created"));

    let failed_switch = git
        .call(
            "switchBranch",
            call_args(obj(vec![
                workspace_field(),
                ("targetBranchName", s("missing-branch")),
            ])),
        )
        .await
        .unwrap();
    assert!(!get_bool(&failed_switch, "ok"));
    let issues = get_array(&failed_switch, "issues");
    assert_eq!(issues.len(), 1);
    assert_eq!(get_str(&issues[0], "code"), "target-branch-not-found");

    // 18. push
    let pushed = git
        .call("push", call_args(obj(vec![workspace_field()])))
        .await
        .unwrap();
    assert_no_snake_case(&pushed, "push result");
    assert_eq!(get_str(&pushed, "branchName"), "main");
    assert_eq!(get_str(&pushed, "trackingBranchName"), "origin/main");
    assert_eq!(get_str(&pushed, "remoteName"), "origin");
    assert!(get_bool(&pushed, "setUpstream"));
    assert_eq!(
        get_str(pushed.get("summary").unwrap(), "trackingBranchName"),
        "origin/main"
    );

    // Unknown method and malformed parameters.
    let unknown = git.call("notAMethod", args(vec![])).await.unwrap_err();
    assert_error_message(&unknown, "Method not found: notAMethod");

    let missing = git
        .call("getRepositorySummary", args(vec![]))
        .await
        .unwrap_err();
    assert_eq!(rpc_error(&missing).name, "Error");
    assert_eq!(
        rpc_error(&missing).message,
        "Invalid params for getRepositorySummary: missing argument object"
    );

    let wrong_field = git
        .call(
            "getRepositorySummary",
            call_args(obj(vec![("workspacePath", Value::Int(42))])),
        )
        .await
        .unwrap_err();
    assert!(rpc_error(&wrong_field)
        .message
        .starts_with("Invalid params for getRepositorySummary:"));

    let non_object = git
        .call("getRepositorySummary", call_args(Value::Bool(true)))
        .await
        .unwrap_err();
    assert_error_message(
        &non_object,
        "Invalid params for getRepositorySummary: expected an object argument",
    );

    let non_array = git
        .call("getRepositorySummary", Value::String("oops".to_owned()))
        .await
        .unwrap_err();
    assert_error_message(
        &non_array,
        "Invalid RPC arguments: expected an array of method arguments",
    );
}

fn assert_error_message(error: &witcode_rpc::Error, expected: &str) {
    let rpc = rpc_error(error);
    assert_eq!(rpc.name, "Error", "unexpected error: {rpc:?}");
    assert_eq!(rpc.message, expected, "unexpected error: {rpc:?}");
}

#[tokio::test]
async fn git_checkpoint_channel_rpc_dispatch_covers_all_methods() {
    let temp = TestDir::new("rpc-checkpoint");
    let data = temp.path().join("data");
    let repo = temp.path().join("repo");
    init_repo(&repo);
    write_file(&repo, "a.txt", "one\n");
    write_file(&repo, "b.txt", "b\n");
    commit_all(&repo, "chore: baseline");
    let workspace = repo.to_string_lossy().into_owned();

    let git_service = setup_git_service(&data);
    let checkpoint_service = setup_checkpoint_service(&data);
    let harness = Harness::new().await;
    register_all(&harness.server, git_service, checkpoint_service);
    let checkpoint = harness.channel("git-checkpoint");

    // 1. createCheckpoint
    let meta1 = checkpoint
        .call(
            "createCheckpoint",
            call_args(obj(vec![("workspacePath", s(&workspace))])),
        )
        .await
        .unwrap();
    assert_no_snake_case(&meta1, "checkpoint meta");
    let id1 = get_str(&meta1, "checkpointId").to_owned();
    assert!(!id1.is_empty());
    assert_eq!(get_str(&meta1, "workspacePath"), workspace);
    assert_eq!(get_str(&meta1, "workspaceInRepoPath"), ".");
    assert!(get_i64(&meta1, "createdAt") > 0);
    assert!(get_str(&meta1, "refName").starts_with("refs/witcode/checkpoints/"));
    assert_eq!(get_str(&meta1, "commitOid").len(), 40);
    assert_eq!(get_str(&meta1, "scope"), "workspace");

    write_file(&repo, "a.txt", "one\ntwo\n");
    write_file(&repo, "new.txt", "new\n");
    let meta2 = checkpoint
        .call(
            "createCheckpoint",
            call_args(obj(vec![("workspacePath", s(&workspace))])),
        )
        .await
        .unwrap();
    let id2 = get_str(&meta2, "checkpointId").to_owned();
    assert_ne!(id1, id2);

    // 2. diffCheckpoints
    let diff = checkpoint
        .call(
            "diffCheckpoints",
            call_args(obj(vec![
                ("workspacePath", s(&workspace)),
                ("fromCheckpointId", s(&id1)),
                ("toCheckpointId", s(&id2)),
            ])),
        )
        .await
        .unwrap();
    assert_no_snake_case(&diff, "checkpoint diff");
    assert_eq!(get_str(&diff, "fromCheckpointId"), id1);
    assert_eq!(get_str(&diff, "toCheckpointId"), id2);
    let files = get_array(&diff, "files");
    assert_eq!(files.len(), 2);
    let a_file = files
        .iter()
        .find(|file| get_str(file, "repoRelativePath") == "a.txt")
        .unwrap();
    assert_eq!(get_str(a_file, "workspaceRelativePath"), "a.txt");
    assert_eq!(get_str(a_file, "kind"), "modified");
    assert_eq!(get_i64(a_file, "added"), 1);
    assert_eq!(get_i64(a_file, "removed"), 0);
    assert_eq!(a_file.get("originalPath"), Some(&Value::Null));
    assert!(a_file
        .get("path")
        .and_then(Value::as_str)
        .unwrap()
        .ends_with("a.txt"));
    let new_file = files
        .iter()
        .find(|file| get_str(file, "repoRelativePath") == "new.txt")
        .unwrap();
    assert_eq!(get_str(new_file, "kind"), "added");
    assert_eq!(get_i64(new_file, "added"), 1);
    assert_eq!(get_i64(new_file, "removed"), 0);

    // 3. restoreBetweenCheckpoints: conflict path first (worktree differs from `from`).
    let blocked = checkpoint
        .call(
            "restoreBetweenCheckpoints",
            call_args(obj(vec![
                ("workspacePath", s(&workspace)),
                ("fromCheckpointId", s(&id1)),
                ("toCheckpointId", s(&id2)),
            ])),
        )
        .await
        .unwrap();
    assert_no_snake_case(&blocked, "checkpoint restore conflict");
    assert!(!get_bool(&blocked, "success"));
    assert!(blocked.get("restoredPaths").is_none());
    let conflicts = get_array(&blocked, "conflicts");
    assert!(!conflicts.is_empty());
    let new_conflict = conflicts
        .iter()
        .find(|conflict| get_str(conflict, "repoRelativePath") == "new.txt")
        .unwrap();
    assert_eq!(
        get_str(new_conflict, "reason"),
        "unexpected-file-in-worktree"
    );
    assert_eq!(get_str(new_conflict, "workspaceRelativePath"), "new.txt");
    assert!(get_str(new_conflict, "path").ends_with("new.txt"));

    // Move worktree back to checkpoint-1 state, then restore 1 -> 2 successfully.
    git_ok(&repo, &["checkout", "--", "."]);
    fs::remove_file(repo.join("new.txt")).unwrap();
    let restored = checkpoint
        .call(
            "restoreBetweenCheckpoints",
            call_args(obj(vec![
                ("workspacePath", s(&workspace)),
                ("fromCheckpointId", s(&id1)),
                ("toCheckpointId", s(&id2)),
                ("force", Value::Bool(false)),
            ])),
        )
        .await
        .unwrap();
    assert!(get_bool(&restored, "success"));
    assert!(restored.get("conflicts").is_none());
    let restored_paths = get_array(&restored, "restoredPaths");
    assert_eq!(restored_paths.len(), 2);
    assert_eq!(
        fs::read_to_string(repo.join("a.txt")).unwrap(),
        "one\ntwo\n"
    );
    assert_eq!(fs::read_to_string(repo.join("new.txt")).unwrap(), "new\n");

    // force=true is accepted through the wire.
    let forced = checkpoint
        .call(
            "restoreBetweenCheckpoints",
            call_args(obj(vec![
                ("workspacePath", s(&workspace)),
                ("fromCheckpointId", s(&id1)),
                ("toCheckpointId", s(&id2)),
                ("force", Value::Bool(true)),
            ])),
        )
        .await
        .unwrap();
    assert!(get_bool(&forced, "success"));

    // 4. deleteCheckpoint
    let deleted = checkpoint
        .call(
            "deleteCheckpoint",
            call_args(obj(vec![
                ("workspacePath", s(&workspace)),
                ("checkpointId", s(&id2)),
            ])),
        )
        .await
        .unwrap();
    assert_eq!(deleted, Value::Undefined);
    let missing = checkpoint
        .call(
            "diffCheckpoints",
            call_args(obj(vec![
                ("workspacePath", s(&workspace)),
                ("fromCheckpointId", s(&id1)),
                ("toCheckpointId", s(&id2)),
            ])),
        )
        .await
        .unwrap_err();
    assert_error_message(&missing, &format!("Checkpoint does not exist: {id2}"));

    // Unknown method, invalid params and events.
    let unknown = checkpoint.call("nope", args(vec![])).await.unwrap_err();
    assert_error_message(&unknown, "Method not found: nope");
    let invalid = checkpoint
        .call("createCheckpoint", args(vec![]))
        .await
        .unwrap_err();
    assert_eq!(rpc_error(&invalid).name, "Error");
    assert_eq!(
        rpc_error(&invalid).message,
        "Invalid params for createCheckpoint: missing argument object"
    );
}

#[tokio::test]
async fn channels_reject_unknown_events_and_individual_registration_works() {
    let temp = TestDir::new("rpc-events");
    let data = temp.path().join("data");
    let git_service = setup_git_service(&data);
    let checkpoint_service = setup_checkpoint_service(&data);

    // Direct ServerChannel::listen dispatch must return `Event not found`.
    let git_channel = GitChannel::new(git_service.clone());
    let git_listen_error = ServerChannel::<String>::listen(
        &git_channel,
        Arc::new("ctx".to_owned()),
        "onDidChange",
        Value::Undefined,
        Arc::new(|_| {}),
    )
    .err()
    .expect("unknown git event must fail");
    assert_error_message(&git_listen_error, "Event not found: onDidChange");

    let checkpoint_channel = GitCheckpointChannel::new(checkpoint_service.clone());
    for event in ["onDidCheckpoint", "onDidChange"] {
        let error = ServerChannel::<String>::listen(
            &checkpoint_channel,
            Arc::new("ctx".to_owned()),
            event,
            Value::Undefined,
            Arc::new(|_| {}),
        )
        .err()
        .expect("unknown checkpoint event must fail");
        assert_error_message(&error, &format!("Event not found: {event}"));
    }

    // Registering channels individually works just like register_all.
    let harness = Harness::new().await;
    register_git_channel(&harness.server, git_service);
    register_git_checkpoint_channel(&harness.server, checkpoint_service);
    let plain = temp.path().join("plain");
    fs::create_dir_all(&plain).unwrap();
    let summary = harness
        .channel("git")
        .call(
            "getRepositorySummary",
            call_args(obj(vec![("workspacePath", s(&plain.to_string_lossy()))])),
        )
        .await
        .unwrap();
    assert!(!get_bool(&summary, "isRepository"));

    let error = harness
        .channel("git-checkpoint")
        .call(
            "createCheckpoint",
            call_args(obj(vec![("workspacePath", s(&plain.to_string_lossy()))])),
        )
        .await
        .unwrap_err();
    assert_error_message(&error, "Workspace is not inside a Git repository.");
}
