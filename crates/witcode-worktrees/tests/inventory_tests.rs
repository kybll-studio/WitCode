mod common;

use std::path::{Path, PathBuf};
use std::sync::Arc;

use common::*;
use serde_json::json;
use witcode_worktrees::{
    is_same_path, resolve_managed_worktree_root, ManagedWorktreeErrorCode, ManagedWorktreeOptions,
    ManagedWorktreeRemoval, ManagedWorktreeServices, ManagedWorktreeState, PruneWorktreesParams,
    RemoveManagedWorktreeResult, RemoveWorktreeParams, ScriptedWorktreeAgentPort,
    ScriptedWorktreeRuntimePort, StartNewTaskParams,
};

async fn start_task(
    services: &ManagedWorktreeServices,
    settle_log: &EventLog,
    repo_str: &str,
    project_id: &str,
    command_id: &str,
) -> (String, String, String) {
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
        other => panic!("expected ok, got {other:?}"),
    };
    let settlement = wait_for_settlement(settle_log).await;
    assert_eq!(settlement["outcome"], "session-started");
    assert_eq!(settlement["creationId"], creation_id);
    let session_id = settlement["sessionId"].as_str().unwrap().to_owned();
    (creation_id, session_id, String::new())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn removal_checks_dirty_tasks_and_confirmed_force() {
    let temp = TempDir::new("remove-checks");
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

    let (_creation_id, session_id, _) =
        start_task(&services, &settle_log, &repo_str, &project_id, "cmd-rm-1").await;
    let worktree_path = agent.sent_commands()[0].envelope["payload"]["worktreeCreation"]["path"]
        .as_str()
        .unwrap()
        .to_owned();
    std::fs::write(Path::new(&worktree_path).join("hello.txt"), "dirty\n").unwrap();

    let entries = services.inventory.list_worktrees().await.unwrap();
    let entry = entries
        .iter()
        .find(|entry| is_same_path(Path::new(&entry.path), Path::new(&worktree_path)))
        .unwrap();
    assert_eq!(entry.dirty, Some(true));

    let dirty = services
        .inventory
        .remove_worktree(RemoveWorktreeParams {
            path: worktree_path.clone(),
            force: false,
            confirmed_task_ids: Vec::new(),
        })
        .await
        .unwrap();
    match dirty {
        RemoveManagedWorktreeResult::Err { error } => {
            assert_eq!(error.code, ManagedWorktreeErrorCode::WorktreeDirty);
            assert!(error.detail.is_none());
        }
        other => panic!("expected worktree-dirty, got {other:?}"),
    }
    assert!(Path::new(&worktree_path).exists());

    // Force requires every task using the worktree to be confirmed.
    for confirmed in [Vec::new(), vec!["some-other-task".to_owned()]] {
        let rejected = services
            .inventory
            .remove_worktree(RemoveWorktreeParams {
                path: worktree_path.clone(),
                force: true,
                confirmed_task_ids: confirmed,
            })
            .await
            .unwrap();
        match rejected {
            RemoveManagedWorktreeResult::Err { error } => {
                assert_eq!(error.code, ManagedWorktreeErrorCode::WorktreeInUse);
                assert_eq!(error.detail.as_deref(), Some("tasks"));
            }
            other => panic!("expected worktree-in-use, got {other:?}"),
        }
        assert!(Path::new(&worktree_path).exists());
    }

    let confirmed = services
        .inventory
        .remove_worktree(RemoveWorktreeParams {
            path: worktree_path.clone(),
            force: true,
            confirmed_task_ids: vec![session_id],
        })
        .await
        .unwrap();
    assert!(matches!(confirmed, RemoveManagedWorktreeResult::Ok));
    wait_until(30_000, || !Path::new(&worktree_path).exists()).await;
    let entries = services.inventory.list_worktrees().await.unwrap();
    assert!(!entries
        .iter()
        .any(|entry| is_same_path(Path::new(&entry.path), Path::new(&worktree_path))));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn removal_runtime_guards_terminal_busy_release_and_released_sessions() {
    let temp = TempDir::new("remove-runtime");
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
    let (_creation_id, session_id, _) =
        start_task(&services, &settle_log, &repo_str, &project_id, "cmd-rt-1").await;
    let worktree_path = agent.sent_commands()[0].envelope["payload"]["worktreeCreation"]["path"]
        .as_str()
        .unwrap()
        .to_owned();
    assert!(Path::new(&worktree_path).exists());

    // Terminal inside the worktree.
    let runtime = Arc::new(
        ScriptedWorktreeRuntimePort::new()
            .with_terminals(vec![path_string(&Path::new(&worktree_path).join("term"))]),
    );
    let guard_services = ManagedWorktreeServices::with_options(
        ManagedWorktreeOptions::new(paths.clone()).with_runtime(runtime),
    );
    let rejected = guard_services
        .inventory
        .remove_worktree(RemoveWorktreeParams {
            path: worktree_path.clone(),
            force: true,
            confirmed_task_ids: vec![session_id.clone()],
        })
        .await
        .unwrap();
    match rejected {
        RemoveManagedWorktreeResult::Err { error } => {
            assert_eq!(error.code, ManagedWorktreeErrorCode::WorktreeInUse);
            assert_eq!(error.detail.as_deref(), Some("terminal"));
        }
        other => panic!("expected terminal rejection, got {other:?}"),
    }
    assert!(Path::new(&worktree_path).exists());

    // CLI reports a busy session.
    let runtime =
        Arc::new(ScriptedWorktreeRuntimePort::new().with_busy(vec!["sess_busy".to_owned()]));
    let guard_services = ManagedWorktreeServices::with_options(
        ManagedWorktreeOptions::new(paths.clone()).with_runtime(runtime),
    );
    let rejected = guard_services
        .inventory
        .remove_worktree(RemoveWorktreeParams {
            path: worktree_path.clone(),
            force: true,
            confirmed_task_ids: vec![session_id.clone()],
        })
        .await
        .unwrap();
    match rejected {
        RemoveManagedWorktreeResult::Err { error } => {
            assert_eq!(error.code, ManagedWorktreeErrorCode::WorktreeInUse);
            assert_eq!(error.detail.as_deref(), Some("running"));
        }
        other => panic!("expected running rejection, got {other:?}"),
    }
    assert!(Path::new(&worktree_path).exists());

    // Unloading sessions fails.
    let runtime = Arc::new(ScriptedWorktreeRuntimePort::new().with_release_error("cli down"));
    let guard_services = ManagedWorktreeServices::with_options(
        ManagedWorktreeOptions::new(paths.clone()).with_runtime(runtime),
    );
    let rejected = guard_services
        .inventory
        .remove_worktree(RemoveWorktreeParams {
            path: worktree_path.clone(),
            force: true,
            confirmed_task_ids: vec![session_id.clone()],
        })
        .await
        .unwrap();
    match rejected {
        RemoveManagedWorktreeResult::Err { error } => {
            assert_eq!(error.code, ManagedWorktreeErrorCode::SessionCloseFailed);
            assert_eq!(error.detail.as_deref(), Some("cli down"));
        }
        other => panic!("expected session-close-failed, got {other:?}"),
    }
    assert!(Path::new(&worktree_path).exists());

    // CLI released an unconfirmed session while discarding changes -> tasks guard.
    let runtime =
        Arc::new(ScriptedWorktreeRuntimePort::new().with_released(vec!["sess_ghost".to_owned()]));
    let guard_services = ManagedWorktreeServices::with_options(
        ManagedWorktreeOptions::new(paths.clone()).with_runtime(runtime),
    );
    let rejected = guard_services
        .inventory
        .remove_worktree(RemoveWorktreeParams {
            path: worktree_path.clone(),
            force: true,
            confirmed_task_ids: vec![session_id.clone()],
        })
        .await
        .unwrap();
    match rejected {
        RemoveManagedWorktreeResult::Err { error } => {
            assert_eq!(error.code, ManagedWorktreeErrorCode::WorktreeInUse);
            assert_eq!(error.detail.as_deref(), Some("tasks"));
        }
        other => panic!("expected tasks rejection, got {other:?}"),
    }
    assert!(Path::new(&worktree_path).exists());

    // All confirmed: success.
    let runtime =
        Arc::new(ScriptedWorktreeRuntimePort::new().with_released(vec![session_id.clone()]));
    let guard_services = ManagedWorktreeServices::with_options(
        ManagedWorktreeOptions::new(paths.clone()).with_runtime(runtime),
    );
    let ok = guard_services
        .inventory
        .remove_worktree(RemoveWorktreeParams {
            path: worktree_path.clone(),
            force: true,
            confirmed_task_ids: vec![session_id],
        })
        .await
        .unwrap();
    assert!(matches!(ok, RemoveManagedWorktreeResult::Ok));
    wait_until(30_000, || !Path::new(&worktree_path).exists()).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn gated_removal_reports_removing_and_rejects_concurrent_remove() {
    let temp = TempDir::new("remove-gated");
    let paths = data_paths(temp.path());
    let repo = temp.path().join("repo");
    init_repo(&repo);
    let repo_str = path_string(&repo);
    let project_id = create_project(&paths, &[&repo], "Repo");

    let hold = Hold::new();
    let backend = Arc::new(ControlledGitBackend::new(&paths).with_remove_hold(hold.clone()));
    let agent = Arc::new(ScriptedWorktreeAgentPort::supported());
    let activity = ActivityHistory::new();
    let after_change = Counter::new();
    let settle_log = EventLog::new();
    let inventory_log = EventLog::new();
    let services = ManagedWorktreeServices::with_options(
        ManagedWorktreeOptions::new(paths.clone())
            .with_git(backend)
            .with_agent(agent.clone())
            .with_report_activity(activity.reporter())
            .with_after_change({
                let counter = after_change.clone();
                move || counter.increment()
            }),
    );
    let _settle_sub = services
        .worktrees
        .subscribe_settlement(settle_log.listener());
    let _inventory_sub = services
        .inventory
        .subscribe_changes(inventory_log.listener());

    let (_creation_id, session_id, _) =
        start_task(&services, &settle_log, &repo_str, &project_id, "cmd-gate-1").await;
    let worktree_path = agent.sent_commands()[0].envelope["payload"]["worktreeCreation"]["path"]
        .as_str()
        .unwrap()
        .to_owned();
    wait_until(5_000, || inventory_log.len() >= 3).await;

    let started = services
        .inventory
        .remove_worktree(RemoveWorktreeParams {
            path: worktree_path.clone(),
            force: false,
            confirmed_task_ids: Vec::new(),
        })
        .await
        .unwrap();
    assert!(matches!(started, RemoveManagedWorktreeResult::Ok));
    hold.wait_entered().await;

    // Background removal is in progress: removal record says removing.
    let entries = services.inventory.list_worktrees().await.unwrap();
    let entry = entries
        .iter()
        .find(|entry| is_same_path(Path::new(&entry.path), Path::new(&worktree_path)))
        .expect("worktree still present while removal is gated");
    assert_eq!(entry.removal, Some(ManagedWorktreeRemoval::Removing));
    let serialized = serde_json::to_value(entry).unwrap();
    assert_eq!(serialized["removal"]["status"], "removing");
    assert_eq!(serialized["creating"], false);
    assert_eq!(entry.tasks.len(), 1);

    // A concurrent removal is rejected by the lease.
    let second = services
        .inventory
        .remove_worktree(RemoveWorktreeParams {
            path: worktree_path.clone(),
            force: true,
            confirmed_task_ids: vec![session_id],
        })
        .await
        .unwrap();
    match second {
        RemoveManagedWorktreeResult::Err { error } => {
            assert_eq!(error.code, ManagedWorktreeErrorCode::WorktreeInUse);
            assert_eq!(error.detail.as_deref(), Some("removing"));
        }
        other => panic!("expected removing rejection, got {other:?}"),
    }

    // Activity reports the worktree as removing while it is in progress.
    assert!(activity.values().iter().any(|activities| {
        activities.as_array().is_some_and(|items| {
            items.iter().any(|item| {
                item["kind"] == "worktree-removing" && item["path"] == worktree_path.as_str()
            })
        })
    }));

    hold.release();
    wait_until(30_000, || !Path::new(&worktree_path).exists()).await;
    wait_for_true(10_000, || async {
        let entries = services.inventory.list_worktrees().await.unwrap();
        !entries
            .iter()
            .any(|entry| is_same_path(Path::new(&entry.path), Path::new(&worktree_path)))
    })
    .await;
    wait_until(5_000, || activity.values().last() == Some(&json!([]))).await;
    assert!(after_change.value() >= 2);
    assert!(
        inventory_log.len() >= 5,
        "inventory events: {}",
        inventory_log.len()
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn orphan_leftover_source_missing_and_prunable_missing_states() {
    // Part A: directory-only orphans (no source repo / interrupted removal).
    let temp = TempDir::new("orphans");
    let paths = data_paths(temp.path());
    let managed_root = resolve_managed_worktree_root(paths.data_base_dir());
    let leftover = managed_root.join("0a0b").join("repo-leftover");
    let source_missing = managed_root.join("0c0d").join("repo-source-missing");
    let invalid_bucket = managed_root.join("zzzz").join("repo-invalid");
    std::fs::create_dir_all(&leftover).unwrap();
    std::fs::write(leftover.join("data.bin"), "12345").unwrap();
    std::fs::create_dir_all(&source_missing).unwrap();
    std::fs::write(
        source_missing.join(".git"),
        "gitdir: C:/witcode-does-not-exist/admin/worktrees/repo\n",
    )
    .unwrap();
    std::fs::write(source_missing.join("child.bin"), "abcdef").unwrap();
    std::fs::create_dir_all(&invalid_bucket).unwrap();
    std::fs::write(invalid_bucket.join("keep.txt"), "keep\n").unwrap();

    let services = ManagedWorktreeServices::new(paths.clone());
    let inventory_log = EventLog::new();
    let _inventory_sub = services
        .inventory
        .subscribe_changes(inventory_log.listener());

    let entries = services.inventory.list_worktrees().await.unwrap();
    assert_eq!(entries.len(), 2);
    let leftover_entry = entries
        .iter()
        .find(|entry| entry.name == "repo-leftover")
        .expect("leftover entry");
    assert_eq!(leftover_entry.state, ManagedWorktreeState::RemovalLeftover);
    assert_eq!(leftover_entry.bucket, "0a0b");
    assert_eq!(leftover_entry.source_root, None);
    assert_eq!(leftover_entry.head, None);
    assert_eq!(leftover_entry.branch_name, None);
    assert_eq!(leftover_entry.commit_subject, None);
    assert_eq!(leftover_entry.dirty, None);
    assert_eq!(leftover_entry.created_at, None);
    assert_eq!(leftover_entry.project, None);
    assert!(!leftover_entry.creating);
    assert_eq!(leftover_entry.removal, None);
    assert!(leftover_entry.tasks.is_empty());
    assert!(leftover_entry.supports_confirmed_task_removal);

    let missing_entry = entries
        .iter()
        .find(|entry| entry.name == "repo-source-missing")
        .expect("source-missing entry");
    assert_eq!(missing_entry.state, ManagedWorktreeState::SourceMissing);
    assert_eq!(missing_entry.bucket, "0c0d");
    assert_eq!(missing_entry.source_root, None);
    assert_eq!(missing_entry.head, None);
    assert_eq!(missing_entry.dirty, None);
    assert!(missing_entry.created_at.is_some());
    assert_eq!(missing_entry.project, None);
    assert!(missing_entry.tasks.is_empty());

    let usage = services
        .inventory
        .measure_worktree(witcode_worktrees::MeasureWorktreeParams {
            path: path_string(&leftover),
        })
        .await
        .unwrap()
        .expect("leftover measurable");
    assert_eq!(usage.bytes, 5);
    assert!(usage.last_modified_at.is_some());
    let usage = services
        .inventory
        .measure_worktree(witcode_worktrees::MeasureWorktreeParams {
            path: path_string(&source_missing),
        })
        .await
        .unwrap()
        .expect("source-missing measurable");
    assert!(usage.bytes >= 6);
    assert!(usage.last_modified_at.is_some());

    assert!(!services
        .worktrees
        .is_worktree_available(witcode_worktrees::IsWorktreeAvailableParams {
            worktree_root: path_string(&leftover),
            workspace_identity: None,
        })
        .await
        .unwrap());

    let removed = services
        .inventory
        .remove_worktree(RemoveWorktreeParams {
            path: path_string(&leftover),
            force: false,
            confirmed_task_ids: Vec::new(),
        })
        .await
        .unwrap();
    assert!(matches!(removed, RemoveManagedWorktreeResult::Ok));
    wait_until(10_000, || !leftover.exists()).await;
    wait_until(10_000, || !managed_root.join("0a0b").exists()).await;

    let removed = services
        .inventory
        .remove_worktree(RemoveWorktreeParams {
            path: path_string(&source_missing),
            force: false,
            confirmed_task_ids: Vec::new(),
        })
        .await
        .unwrap();
    assert!(matches!(removed, RemoveManagedWorktreeResult::Ok));
    wait_until(10_000, || !source_missing.exists()).await;
    wait_for_true(10_000, || async {
        services
            .inventory
            .list_worktrees()
            .await
            .unwrap()
            .is_empty()
    })
    .await;
    assert!(invalid_bucket.join("keep.txt").is_file());
    assert!(inventory_log.len() >= 3);

    // Part B: prunable registration whose directory was deleted manually.
    let temp2 = TempDir::new("missing");
    let paths2 = data_paths(temp2.path());
    let repo = temp2.path().join("repo");
    init_repo(&repo);
    let repo_str = path_string(&repo);
    let project_id = create_project(&paths2, &[&repo], "Repo");
    let agent = Arc::new(ScriptedWorktreeAgentPort::supported());
    let settle_log = EventLog::new();
    let creations_log = EventLog::new();
    let services2 = ManagedWorktreeServices::with_options(
        ManagedWorktreeOptions::new(paths2.clone()).with_agent(agent.clone()),
    );
    let _creations_sub = services2
        .worktrees
        .subscribe_creations(creations_log.listener());
    let _settle_sub = services2
        .worktrees
        .subscribe_settlement(settle_log.listener());
    let inventory_log2 = EventLog::new();
    let _inventory_sub2 = services2
        .inventory
        .subscribe_changes(inventory_log2.listener());

    let (_creation_id, session_id, _) = start_task(
        &services2,
        &settle_log,
        &repo_str,
        &project_id,
        "cmd-missing-1",
    )
    .await;
    let worktree_path = agent.sent_commands()[0].envelope["payload"]["worktreeCreation"]["path"]
        .as_str()
        .unwrap()
        .to_owned();
    force_remove_dir(Path::new(&worktree_path));
    assert!(!Path::new(&worktree_path).exists());

    let entries = services2.inventory.list_worktrees().await.unwrap();
    let entry = entries
        .iter()
        .find(|entry| is_same_path(Path::new(&entry.path), Path::new(&worktree_path)))
        .expect("prunable missing worktree listed");
    assert_eq!(entry.state, ManagedWorktreeState::Missing);
    assert!(entry
        .source_root
        .as_deref()
        .is_some_and(|root| is_same_path(Path::new(root), &repo)));
    assert_eq!(entry.head, None);
    assert_eq!(entry.branch_name, None);
    assert_eq!(entry.commit_subject, None);
    assert_eq!(entry.dirty, None);
    assert_eq!(entry.created_at, None);
    assert_eq!(entry.tasks.len(), 1);
    assert_eq!(entry.tasks[0].task_id, session_id);

    assert!(services2
        .inventory
        .measure_worktree(witcode_worktrees::MeasureWorktreeParams {
            path: worktree_path.clone(),
        })
        .await
        .unwrap()
        .is_none());
    let rejected = services2
        .inventory
        .remove_worktree(RemoveWorktreeParams {
            path: worktree_path.clone(),
            force: false,
            confirmed_task_ids: Vec::new(),
        })
        .await
        .unwrap();
    match rejected {
        RemoveManagedWorktreeResult::Err { error } => {
            assert_eq!(error.code, ManagedWorktreeErrorCode::NotManaged);
        }
        other => panic!("expected not-managed, got {other:?}"),
    }

    let events_before = inventory_log2.len();
    services2
        .inventory
        .prune_worktrees(PruneWorktreesParams {
            source_root: repo_str,
        })
        .await
        .unwrap();
    assert!(inventory_log2.len() > events_before);
    let entries = services2.inventory.list_worktrees().await.unwrap();
    assert!(!entries
        .iter()
        .any(|entry| is_same_path(Path::new(&entry.path), Path::new(&worktree_path))));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn rejects_paths_outside_managed_layout() {
    let temp = TempDir::new("escape");
    let paths = data_paths(temp.path());
    let services = ManagedWorktreeServices::new(paths.clone());

    let outside = temp.path().join("outside");
    std::fs::create_dir_all(&outside).unwrap();
    std::fs::write(outside.join("secret.txt"), "secret\n").unwrap();

    let managed_root = resolve_managed_worktree_root(paths.data_base_dir());
    let invalid_bucket = managed_root.join("notabucket").join("repo");
    let uppercase_bucket = managed_root.join("0A1F").join("repo");
    std::fs::create_dir_all(&invalid_bucket).unwrap();
    std::fs::write(invalid_bucket.join("keep.txt"), "keep\n").unwrap();
    std::fs::create_dir_all(&uppercase_bucket).unwrap();
    std::fs::write(uppercase_bucket.join("kept.txt"), "kept\n").unwrap();

    // Sibling directory sharing the "worktrees" prefix must not pass containment.
    let sibling = managed_root.with_file_name("worktrees-evil");
    let sibling_candidate = sibling.join("0a1f").join("repo");
    std::fs::create_dir_all(&sibling_candidate).unwrap();
    std::fs::write(sibling_candidate.join("kept.txt"), "kept\n").unwrap();

    let candidates: Vec<PathBuf> = vec![
        outside.clone(),
        managed_root
            .join("..")
            .join("..")
            .join("..")
            .join("outside"),
        managed_root.clone(),
        managed_root.join("notabucket").join("repo"),
        managed_root.join("0A1F").join("repo"),
        sibling_candidate.clone(),
    ];

    for candidate in &candidates {
        let path = path_string(candidate);
        assert!(
            services
                .inventory
                .measure_worktree(witcode_worktrees::MeasureWorktreeParams { path: path.clone() })
                .await
                .unwrap()
                .is_none(),
            "measure should reject {path}"
        );
        let removed = services
            .inventory
            .remove_worktree(RemoveWorktreeParams {
                path: path.clone(),
                force: true,
                confirmed_task_ids: Vec::new(),
            })
            .await
            .unwrap();
        match removed {
            RemoveManagedWorktreeResult::Err { error } => {
                assert_eq!(
                    error.code,
                    ManagedWorktreeErrorCode::NotManaged,
                    "path {path}"
                );
                assert!(error.detail.is_none());
            }
            other => panic!("remove should reject {path}, got {other:?}"),
        }
        assert!(
            !services
                .worktrees
                .is_worktree_available(witcode_worktrees::IsWorktreeAvailableParams {
                    worktree_root: path.clone(),
                    workspace_identity: None,
                })
                .await
                .unwrap(),
            "availability should reject {path}"
        );
    }

    assert!(outside.join("secret.txt").is_file());
    assert_eq!(
        std::fs::read_to_string(outside.join("secret.txt")).unwrap(),
        "secret\n"
    );
    assert!(invalid_bucket.join("keep.txt").is_file());
    assert!(uppercase_bucket.join("kept.txt").is_file());
    assert!(sibling_candidate.join("kept.txt").is_file());
}
