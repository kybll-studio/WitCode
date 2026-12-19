mod common;

use std::path::Path;
use std::sync::Arc;

use common::*;
use serde_json::{json, Value as Json};
use witcode_worktrees::{
    is_path_inside, is_same_path, resolve_managed_worktree_root, ManagedWorktreeOptions,
    ManagedWorktreeServices, ManagedWorktreeState, RemoveManagedWorktreeResult,
    ScriptedWorktreeAgentPort, StartNewTaskParams,
};

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn create_list_measure_remove_worktree_end_to_end() {
    let temp = TempDir::new("lifecycle");
    let paths = data_paths(temp.path());
    let repo = temp.path().join("repo");
    let head = init_repo(&repo);
    let repo_str = path_string(&repo);
    let project_id = create_project(&paths, &[&repo], "Repo");

    let agent = Arc::new(ScriptedWorktreeAgentPort::supported());
    let activity = ActivityHistory::new();
    let after_change = Counter::new();
    let settle_log = EventLog::new();
    let creations_log = EventLog::new();
    let inventory_log = EventLog::new();

    let options = ManagedWorktreeOptions::new(paths.clone())
        .with_agent(agent.clone())
        .with_report_activity(activity.reporter())
        .with_after_change({
            let counter = after_change.clone();
            move || counter.increment()
        });
    let services = ManagedWorktreeServices::with_options(options);

    let _creations_sub = services
        .worktrees
        .subscribe_creations(creations_log.listener());
    let _settle_sub = services
        .worktrees
        .subscribe_settlement(settle_log.listener());
    let _inventory_sub = services
        .inventory
        .subscribe_changes(inventory_log.listener());

    // Subscribing replays the current creation snapshot (initially empty).
    assert_eq!(creations_log.values().first(), Some(&json!([])));
    // The inventory subscription sends an initial notification.
    assert_eq!(inventory_log.len(), 1);
    assert_eq!(inventory_log.values()[0], Json::Null);

    let started = services
        .worktrees
        .start_new_task(StartNewTaskParams {
            workspace_path: repo_str.clone(),
            workspace_identity: None,
            start_ref: None,
            project_id: project_id.clone(),
            envelope: envelope_new_task("cmd-create-1", "hello prompt"),
        })
        .await
        .expect("startNewTask should not reject");
    let creation_id = match started {
        witcode_worktrees::StartManagedWorktreeCreationResult::Ok { creation_id } => creation_id,
        other => panic!("expected ok, got {other:?}"),
    };

    let settlement = wait_for_settlement(&settle_log).await;
    assert_eq!(settlement["outcome"], "session-started");
    assert_eq!(settlement["creationId"], creation_id);
    assert_eq!(settlement["workspacePath"], repo_str);
    assert!(settlement.get("workspaceIdentity").is_none());
    let session_id = settlement["sessionId"].as_str().unwrap().to_owned();
    assert!(session_id.starts_with("sess_"));

    // Creation snapshots: initial [], then records with progress, then [] after settle.
    let starting = wait_for_event(&creations_log, 10_000, |snapshot| {
        snapshot.as_array().is_some_and(|items| {
            items.iter().any(|item| {
                item["id"] == creation_id.as_str()
                    && item["phase"] == "starting-session"
                    && item["worktreePath"].is_string()
            })
        })
    })
    .await;
    let record = starting
        .as_array()
        .unwrap()
        .iter()
        .find(|item| item["id"] == creation_id.as_str())
        .unwrap()
        .clone();
    assert_eq!(record["kind"], "new-task");
    assert_eq!(record["projectId"], project_id);
    assert_eq!(record["workspacePath"], repo_str);
    assert!(record.get("workspaceIdentity").is_none());
    assert_eq!(record["ref"], Json::Null);
    assert_eq!(record["promptText"], "hello prompt");
    assert_eq!(record["parentSessionId"], Json::Null);
    assert!(record["error"].is_null());
    assert!(record["output"]
        .as_str()
        .unwrap()
        .contains("Worktree created at"));
    let worktree_path = record["worktreePath"].as_str().unwrap().to_owned();
    wait_for_true(10_000, || async {
        creations_log.last() == Some(json!([]))
            && services
                .worktrees
                .list_creations()
                .await
                .unwrap()
                .is_empty()
    })
    .await;

    // The worktree is a real git worktree inside the managed layout.
    let managed_root = resolve_managed_worktree_root(paths.data_base_dir());
    assert!(is_path_inside(&managed_root, Path::new(&worktree_path)));
    assert!(Path::new(&worktree_path).join(".git").is_file());
    assert_eq!(
        std::fs::read_to_string(Path::new(&worktree_path).join("hello.txt")).unwrap(),
        "hello\n"
    );
    assert!(Path::new(&worktree_path).is_dir());
    let worktree_dir_name = Path::new(&worktree_path)
        .file_name()
        .unwrap()
        .to_string_lossy()
        .into_owned();
    assert_eq!(worktree_dir_name, "repo");
    let bucket = Path::new(&worktree_path)
        .parent()
        .unwrap()
        .file_name()
        .unwrap()
        .to_string_lossy()
        .into_owned();
    assert_eq!(bucket.len(), 4);
    assert!(bucket
        .bytes()
        .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte)));

    // Host-trusted command sent to the CLI.
    let sent = agent.sent_commands();
    assert_eq!(sent.len(), 1);
    let command = &sent[0];
    assert_eq!(command.workspace_path, repo_str);
    assert!(command.workspace_identity.is_none());
    assert_eq!(command.project_id.as_deref(), Some(project_id.as_str()));
    assert_eq!(command.envelope["commandId"], "cmd-create-1");
    assert_eq!(command.envelope["type"], "createSession");
    let payload = &command.envelope["payload"];
    assert_eq!(payload["sessionId"], session_id.as_str());
    assert!(is_same_path(
        Path::new(payload["cwd"].as_str().unwrap()),
        Path::new(&worktree_path)
    ));
    assert_eq!(payload["worktreeCreation"]["path"], worktree_path.as_str());
    assert_eq!(payload["worktreeCreation"]["sha"], head.as_str());
    assert_eq!(payload["worktreeCreation"]["ref"], Json::Null);
    assert!(payload["worktreeCreation"]["output"]
        .as_str()
        .unwrap()
        .contains("Worktree created at"));
    assert_eq!(payload["firstInput"]["text"], "hello prompt");

    // Inventory list entry.
    wait_for_true(5_000, || async {
        services
            .inventory
            .list_worktrees()
            .await
            .unwrap()
            .iter()
            .any(|entry| is_same_path(Path::new(&entry.path), Path::new(&worktree_path)))
    })
    .await;
    let entries = services.inventory.list_worktrees().await.unwrap();
    let entry = entries
        .iter()
        .find(|entry| is_same_path(Path::new(&entry.path), Path::new(&worktree_path)))
        .expect("created worktree in inventory");
    assert_eq!(entry.state, ManagedWorktreeState::Ok);
    assert_eq!(entry.bucket, bucket);
    assert_eq!(entry.name, "repo");
    assert!(entry
        .source_root
        .as_deref()
        .is_some_and(|root| is_same_path(Path::new(root), &repo)));
    assert_eq!(entry.head.as_deref(), Some(head.as_str()));
    assert_eq!(entry.branch_name, None);
    assert_eq!(entry.commit_subject.as_deref(), Some("initial commit"));
    assert_eq!(entry.dirty, Some(false));
    assert!(entry.created_at.is_some());
    assert!(entry.supports_confirmed_task_removal);
    assert!(!entry.creating);
    assert_eq!(entry.removal, None);
    let project = entry.project.as_ref().expect("project owner");
    assert_eq!(project.id, project_id);
    assert_eq!(project.name, "Repo");
    assert_eq!(entry.tasks.len(), 1);
    assert_eq!(entry.tasks[0].task_id, session_id);
    assert_eq!(entry.tasks[0].workspace_path, repo_str);
    assert_eq!(entry.tasks[0].title, "");
    assert!(!entry.tasks[0].archived);
    assert_eq!(entry.tasks[0].created_at, 0);

    // Measurement uses the real directory traversal.
    let usage = services
        .inventory
        .measure_worktree(witcode_worktrees::MeasureWorktreeParams {
            path: worktree_path.clone(),
        })
        .await
        .unwrap()
        .expect("managed path should be measured");
    assert!(usage.bytes > 0);
    assert!(usage.last_modified_at.is_some());

    // Start refs & availability & capability.
    let refs = services
        .worktrees
        .list_start_refs(witcode_worktrees::ListStartRefsParams {
            project_id: project_id.clone(),
            workspace_identity: None,
        })
        .await
        .unwrap()
        .expect("start refs for repo");
    let head_ref = refs.head.expect("head ref");
    assert_eq!(head_ref.sha, head);
    assert_eq!(head_ref.branch_name.as_deref(), Some("main"));
    assert_eq!(refs.local_branches, vec!["main".to_owned()]);
    assert!(refs.remote_branches.is_empty());

    assert!(services
        .worktrees
        .is_worktree_available(witcode_worktrees::IsWorktreeAvailableParams {
            worktree_root: worktree_path.clone(),
            workspace_identity: None,
        })
        .await
        .unwrap());
    assert!(!services
        .worktrees
        .is_worktree_available(witcode_worktrees::IsWorktreeAvailableParams {
            worktree_root: path_string(&temp.path().join("not-a-worktree")),
            workspace_identity: None,
        })
        .await
        .unwrap());
    assert!(services
        .worktrees
        .supports_worktree_cwd(witcode_worktrees::SupportsWorktreeCwdParams {
            workspace_path: repo_str.clone(),
            workspace_identity: None,
        })
        .await
        .unwrap());

    // Activity: creating was reported, and the settled state is empty.
    let history = activity.values();
    assert!(history.iter().any(|activities| {
        activities.as_array().is_some_and(|items| {
            items.iter().any(|item| {
                item["kind"] == "worktree-creating"
                    && (item["path"] == worktree_path.as_str() || item["path"] == repo_str.as_str())
            })
        })
    }));
    assert_eq!(history.last(), Some(&json!([])));
    assert!(after_change.value() >= 1);
    assert!(inventory_log.len() >= 2);

    // Remove without force: no task confirmation needed when not discarding changes.
    let remove_result = services
        .inventory
        .remove_worktree(witcode_worktrees::RemoveWorktreeParams {
            path: worktree_path.clone(),
            force: false,
            confirmed_task_ids: Vec::new(),
        })
        .await
        .unwrap();
    assert!(matches!(remove_result, RemoveManagedWorktreeResult::Ok));
    assert!(activity.values().iter().any(|activities| {
        activities.as_array().is_some_and(|items| {
            items.iter().any(|item| {
                item["kind"] == "worktree-removing" && item["path"] == worktree_path.as_str()
            })
        })
    }));
    wait_until(30_000, || !Path::new(&worktree_path).exists()).await;
    wait_for_true(10_000, || async {
        !services
            .inventory
            .list_worktrees()
            .await
            .unwrap()
            .iter()
            .any(|entry| is_same_path(Path::new(&entry.path), Path::new(&worktree_path)))
    })
    .await;
    wait_until(5_000, || activity.values().last() == Some(&json!([]))).await;
    assert!(after_change.value() >= 2);
    assert!(!Path::new(&worktree_path).exists());
    let source_list = run_git(&repo, &["worktree", "list", "--porcelain"]);
    assert!(!source_list
        .to_lowercase()
        .contains(&worktree_path.to_lowercase()));

    assert!(!services
        .worktrees
        .is_worktree_available(witcode_worktrees::IsWorktreeAvailableParams {
            worktree_root: worktree_path.clone(),
            workspace_identity: None,
        })
        .await
        .unwrap());
    assert!(services
        .inventory
        .measure_worktree(witcode_worktrees::MeasureWorktreeParams {
            path: worktree_path.clone(),
        })
        .await
        .unwrap()
        .is_none());
    let second_remove = services
        .inventory
        .remove_worktree(witcode_worktrees::RemoveWorktreeParams {
            path: worktree_path.clone(),
            force: true,
            confirmed_task_ids: Vec::new(),
        })
        .await
        .unwrap();
    match second_remove {
        RemoveManagedWorktreeResult::Err { error } => {
            assert_eq!(error.code.as_str(), "not-managed");
        }
        other => panic!("expected not-managed, got {other:?}"),
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn list_start_refs_and_subdirectory_project() {
    let temp = TempDir::new("subdir");
    let paths = data_paths(temp.path());
    let repo = temp.path().join("repo");
    init_repo(&repo);
    let sub = repo.join("packages").join("app");
    std::fs::create_dir_all(&sub).unwrap();
    std::fs::write(sub.join("app.txt"), "app\n").unwrap();
    run_git(&repo, &["add", "packages/app/app.txt"]);
    run_git(&repo, &["commit", "-q", "-m", "add app"]);
    let head = run_git(&repo, &["rev-parse", "HEAD"]).trim().to_owned();
    run_git(&repo, &["branch", "feature"]);
    run_git(&repo, &["update-ref", "refs/remotes/origin/main", &head]);
    run_git(&repo, &["update-ref", "refs/remotes/origin/release", &head]);
    run_git(
        &repo,
        &[
            "symbolic-ref",
            "refs/remotes/origin/HEAD",
            "refs/remotes/origin/main",
        ],
    );

    let sub_str = path_string(&sub);
    let project_id = create_project(&paths, &[&sub], "App");

    let agent = Arc::new(ScriptedWorktreeAgentPort::supported());
    let settle_log = EventLog::new();
    let services = ManagedWorktreeServices::with_options(
        ManagedWorktreeOptions::new(paths.clone()).with_agent(agent.clone()),
    );
    let _settle_sub = services
        .worktrees
        .subscribe_settlement(settle_log.listener());

    let refs = services
        .worktrees
        .list_start_refs(witcode_worktrees::ListStartRefsParams {
            project_id: project_id.clone(),
            workspace_identity: Some("some-remote-device".to_owned()),
        })
        .await
        .unwrap()
        .expect("start refs");
    let head_ref = refs.head.expect("head");
    assert_eq!(head_ref.sha, head);
    assert_eq!(head_ref.branch_name.as_deref(), Some("main"));
    let locals: std::collections::BTreeSet<String> = refs.local_branches.iter().cloned().collect();
    assert!(locals.contains("main"));
    assert!(locals.contains("feature"));
    let remotes: std::collections::BTreeSet<String> =
        refs.remote_branches.iter().cloned().collect();
    assert!(remotes.contains("origin/main"));
    assert!(remotes.contains("origin/release"));
    assert!(!remotes.iter().any(|name| name.ends_with("/HEAD")));

    // Creating a worktree for a project rooted in a repository subdirectory uses
    // the subdirectory as the task cwd inside the new worktree.
    let started = services
        .worktrees
        .start_new_task(StartNewTaskParams {
            workspace_path: sub_str.clone(),
            workspace_identity: None,
            start_ref: None,
            project_id: project_id.clone(),
            envelope: envelope_new_task("cmd-sub-1", "sub prompt"),
        })
        .await
        .unwrap();
    let creation_id = match started {
        witcode_worktrees::StartManagedWorktreeCreationResult::Ok { creation_id } => creation_id,
        other => panic!("expected ok, got {other:?}"),
    };
    let settlement = wait_for_settlement(&settle_log).await;
    assert_eq!(settlement["creationId"], creation_id);
    assert_eq!(settlement["workspacePath"], sub_str);
    let sent = agent.sent_commands();
    assert_eq!(sent.len(), 1);
    let payload = &sent[0].envelope["payload"];
    let worktree_path = payload["worktreeCreation"]["path"]
        .as_str()
        .unwrap()
        .to_owned();
    let expected_cwd = Path::new(&worktree_path).join("packages").join("app");
    assert!(is_same_path(
        Path::new(payload["cwd"].as_str().unwrap()),
        &expected_cwd
    ));
    assert!(Path::new(&worktree_path).join("hello.txt").is_file());
    assert!(expected_cwd.join("app.txt").is_file());

    // A non-primary workspace path is rejected.
    let err = services
        .worktrees
        .start_new_task(StartNewTaskParams {
            workspace_path: path_string(&repo),
            workspace_identity: None,
            start_ref: None,
            project_id: project_id.clone(),
            envelope: envelope_new_task("cmd-sub-2", "wrong root"),
        })
        .await
        .unwrap_err();
    assert_eq!(err.message(), "worktree.not-primary-root");

    // Unknown project is project.not-found.
    let err = services
        .worktrees
        .list_start_refs(witcode_worktrees::ListStartRefsParams {
            project_id: "missing-project".to_owned(),
            workspace_identity: None,
        })
        .await
        .unwrap_err();
    assert_eq!(err.message(), "project.not-found");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn fork_carries_changes_and_copies_worktreeinclude_files() {
    let temp = TempDir::new("fork");
    let paths = data_paths(temp.path());
    let repo = temp.path().join("repo");
    init_repo(&repo);
    std::fs::write(repo.join(".gitignore"), "*.log\nlocal/\n").unwrap();
    std::fs::write(repo.join(".worktreeinclude"), "ignored.log\nlocal/\n").unwrap();
    run_git(&repo, &["add", ".gitignore", ".worktreeinclude"]);
    run_git(&repo, &["commit", "-q", "-m", "ignore manifests"]);
    let head = run_git(&repo, &["rev-parse", "HEAD"]).trim().to_owned();

    // Uncommitted state in the source checkout.
    std::fs::write(repo.join("hello.txt"), "hello changed\n").unwrap();
    std::fs::write(repo.join("staged.txt"), "staged content\n").unwrap();
    run_git(&repo, &["add", "staged.txt"]);
    std::fs::write(repo.join("untracked.txt"), "untracked content\n").unwrap();
    std::fs::write(repo.join("ignored.log"), "ignored log\n").unwrap();
    std::fs::write(repo.join("other.log"), "other log\n").unwrap();
    std::fs::create_dir_all(repo.join("local")).unwrap();
    std::fs::write(repo.join("local").join("cache.dat"), "cache\n").unwrap();

    let repo_str = path_string(&repo);
    let project_id = "proj-fork";
    let repository = Arc::new(witcode_worktrees::InMemoryWorktreeProjectRepository::new());
    repository.insert_project(memory_project(&repo, project_id, "Fork Project"));
    let parent = witcode_worktrees::worktree_task_ref(repo_str.clone(), None, "parent-session-1");
    repository.insert_task(
        &parent,
        Some(project_id),
        &repo_str,
        None,
        Some("Parent Task"),
        false,
        100,
        Some(100),
    );

    let agent = Arc::new(ScriptedWorktreeAgentPort::supported());
    let settle_log = EventLog::new();
    let creations_log = EventLog::new();
    let services = ManagedWorktreeServices::with_options(
        ManagedWorktreeOptions::new(paths.clone())
            .with_repository(repository.clone())
            .with_agent(agent.clone()),
    );
    let _creations_sub = services
        .worktrees
        .subscribe_creations(creations_log.listener());
    let _settle_sub = services
        .worktrees
        .subscribe_settlement(settle_log.listener());

    let started = services
        .worktrees
        .fork_to_worktree(witcode_worktrees::ForkToWorktreeParams {
            workspace_path: repo_str.clone(),
            workspace_identity: None,
            envelope: envelope_fork("cmd-fork-1", "parent-session-1"),
        })
        .await
        .unwrap();
    let creation_id = match started {
        witcode_worktrees::StartManagedWorktreeCreationResult::Ok { creation_id } => creation_id,
        other => panic!("expected ok, got {other:?}"),
    };

    let settlement = wait_for_settlement(&settle_log).await;
    assert_eq!(settlement["outcome"], "session-started");
    assert_eq!(settlement["creationId"], creation_id);
    assert_eq!(settlement["workspacePath"], repo_str);
    let child_session_id = settlement["sessionId"].as_str().unwrap().to_owned();
    assert!(child_session_id.starts_with("sess_"));
    assert_ne!(child_session_id, "parent-session-1");

    let snapshot = wait_for_event(&creations_log, 10_000, |snapshot| {
        snapshot.as_array().is_some_and(|items| {
            items.iter().any(|item| {
                item["id"] == creation_id.as_str() && item["phase"] == "starting-session"
            })
        })
    })
    .await;
    let record = snapshot
        .as_array()
        .unwrap()
        .iter()
        .find(|item| item["id"] == creation_id.as_str())
        .unwrap()
        .clone();
    assert_eq!(record["kind"], "fork");
    assert_eq!(record["promptText"], Json::Null);
    assert_eq!(record["parentSessionId"], "parent-session-1");
    assert_eq!(record["ref"], Json::Null);
    let output = record["output"].as_str().unwrap();
    assert!(
        output.contains("Carried 3 changed files"),
        "output: {output}"
    );
    assert!(
        output.contains("Copied 2 files from .worktreeinclude"),
        "output: {output}"
    );

    let sent = agent.sent_commands();
    assert_eq!(sent.len(), 1);
    let command = &sent[0];
    assert_eq!(command.workspace_path, repo_str);
    assert_eq!(command.project_id, None);
    assert_eq!(command.envelope["commandId"], "cmd-fork-1");
    assert_eq!(command.envelope["type"], "forkAssistant");
    assert_eq!(command.envelope["sessionId"], "parent-session-1");
    let target = &command.envelope["payload"]["targetCwd"];
    assert_eq!(target["childSessionId"], child_session_id.as_str());
    let worktree_path = target["worktreeCreation"]["path"]
        .as_str()
        .unwrap()
        .to_owned();
    assert!(is_same_path(
        Path::new(target["cwd"].as_str().unwrap()),
        Path::new(&worktree_path)
    ));
    assert_eq!(target["worktreeCreation"]["sha"], head.as_str());
    assert_eq!(target["worktreeCreation"]["ref"], Json::Null);

    let wt = Path::new(&worktree_path);
    assert_eq!(
        std::fs::read_to_string(wt.join("hello.txt")).unwrap(),
        "hello changed\n"
    );
    assert_eq!(
        std::fs::read_to_string(wt.join("staged.txt")).unwrap(),
        "staged content\n"
    );
    assert_eq!(
        std::fs::read_to_string(wt.join("untracked.txt")).unwrap(),
        "untracked content\n"
    );
    assert_eq!(
        std::fs::read_to_string(wt.join("ignored.log")).unwrap(),
        "ignored log\n"
    );
    assert_eq!(
        std::fs::read_to_string(wt.join("local").join("cache.dat")).unwrap(),
        "cache\n"
    );
    assert!(!wt.join("other.log").exists());
    let status = run_git(wt, &["status", "--porcelain"]);
    assert!(status.contains("A  staged.txt"), "status: {status}");
    assert!(status.contains(" M hello.txt"), "status: {status}");
    assert!(status.contains("?? untracked.txt"), "status: {status}");
    assert!(!status.contains("ignored.log"), "status: {status}");

    // Source checkout remains untouched.
    assert_eq!(
        std::fs::read_to_string(repo.join("hello.txt")).unwrap(),
        "hello changed\n"
    );
    assert!(repo.join("staged.txt").exists());
    assert!(repo.join("untracked.txt").exists());

    // The reserved task row is visible through the inventory tasks list.
    let entries = services.inventory.list_worktrees().await.unwrap();
    let entry = entries
        .iter()
        .find(|entry| is_same_path(Path::new(&entry.path), wt))
        .expect("forked worktree in inventory");
    assert_eq!(entry.tasks.len(), 1);
    assert_eq!(entry.tasks[0].task_id, child_session_id);
    assert_eq!(
        entry.project.as_ref().map(|project| project.id.as_str()),
        Some(project_id)
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn unborn_head_fails_then_retry_with_initialize_branch_creates_initial_commit() {
    let temp = TempDir::new("unborn");
    let paths = data_paths(temp.path());
    let repo = temp.path().join("repo");
    init_unborn_repo(&repo);
    let repo_str = path_string(&repo);
    let project_id = create_project(&paths, &[&repo], "Unborn");

    let agent = Arc::new(ScriptedWorktreeAgentPort::supported());
    let settle_log = EventLog::new();
    let creations_log = EventLog::new();
    let services = ManagedWorktreeServices::with_options(
        ManagedWorktreeOptions::new(paths.clone()).with_agent(agent.clone()),
    );
    let _creations_sub = services
        .worktrees
        .subscribe_creations(creations_log.listener());
    let _settle_sub = services
        .worktrees
        .subscribe_settlement(settle_log.listener());

    let started = services
        .worktrees
        .start_new_task(StartNewTaskParams {
            workspace_path: repo_str.clone(),
            workspace_identity: None,
            start_ref: None,
            project_id: project_id.clone(),
            envelope: envelope_new_task("cmd-unborn-1", "first"),
        })
        .await
        .unwrap();
    let creation_id = match started {
        witcode_worktrees::StartManagedWorktreeCreationResult::Ok { creation_id } => creation_id,
        other => panic!("expected ok, got {other:?}"),
    };
    let failed = wait_for_failed_creation(&creations_log, &creation_id).await;
    assert_eq!(failed["error"]["code"], "unborn-head");
    assert_eq!(failed["error"]["unbornBranch"], "refs/heads/main");
    assert!(failed["worktreePath"].is_null());
    assert!(agent.sent_commands().is_empty());

    // Wrong branch name is rejected.
    let err = services
        .worktrees
        .retry_creation(witcode_worktrees::RetryCreationParams {
            creation_id: creation_id.clone(),
            initialize_branch: Some("refs/heads/other".to_owned()),
        })
        .await
        .unwrap_err();
    assert_eq!(err.message(), "worktree.invalid-command");

    // Retrying with the reported unborn branch initializes the repository.
    services
        .worktrees
        .retry_creation(witcode_worktrees::RetryCreationParams {
            creation_id: creation_id.clone(),
            initialize_branch: Some("refs/heads/main".to_owned()),
        })
        .await
        .unwrap();
    let settlement = wait_for_settlement(&settle_log).await;
    assert_eq!(settlement["outcome"], "session-started");
    assert_eq!(settlement["creationId"], creation_id);
    let session_id = settlement["sessionId"].as_str().unwrap().to_owned();

    let new_head = run_git(&repo, &["rev-parse", "HEAD"]).trim().to_owned();
    assert_eq!(
        run_git(&repo, &["log", "-1", "--format=%s", "HEAD"]).trim(),
        "Initial commit"
    );
    assert_eq!(
        run_git(&repo, &["rev-parse", "refs/heads/main"]).trim(),
        new_head
    );
    let sent = agent.sent_commands();
    assert_eq!(sent.len(), 1);
    let payload = &sent[0].envelope["payload"];
    let worktree_path = payload["worktreeCreation"]["path"]
        .as_str()
        .unwrap()
        .to_owned();
    assert_eq!(payload["worktreeCreation"]["sha"], new_head.as_str());
    assert_eq!(payload["sessionId"], session_id.as_str());
    assert!(payload["worktreeCreation"]["output"]
        .as_str()
        .unwrap()
        .contains("[info] Created empty initial commit"));
    assert_eq!(
        run_git(
            Path::new(&worktree_path),
            &["log", "-1", "--format=%s", "HEAD"]
        )
        .trim(),
        "Initial commit"
    );
    assert!(!Path::new(&worktree_path).join("hello.txt").exists());

    let err = services
        .worktrees
        .retry_creation(witcode_worktrees::RetryCreationParams {
            creation_id,
            initialize_branch: None,
        })
        .await
        .unwrap_err();
    assert_eq!(err.message(), "worktree.creation-not-found");
}
