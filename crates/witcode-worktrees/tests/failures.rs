mod common;

use std::path::Path;
use std::sync::Arc;

use common::*;
use serde_json::{json, Value as Json};
use witcode_v4::command::{CommandAck, CommandAckStatus, CommandQueryResultValue, CommandResult};
use witcode_worktrees::{
    is_same_path, CreationIdParams, ForkToWorktreeParams, ManagedWorktreeErrorCode,
    ManagedWorktreeOptions, ManagedWorktreeServices, ManagedWorktreesService,
    NativeGitWorktreeBackend, RetryCreationParams, ScriptedWorktreeAgentPort,
    ScriptedWorktreeRuntimePort, StartManagedWorktreeCreationResult, StartNewTaskParams,
};

fn rejected_ack(command_id: &str, reason: &str) -> CommandAck {
    CommandAck::rejected(command_id, reason, 0)
}

fn failed_query_ack(command_id: &str, reason: &str) -> CommandAck {
    let mut ack = CommandAck::rejected(command_id, reason, 0);
    ack.status = CommandAckStatus::Failed;
    ack
}

fn accepted_query_ack(session_id: &str) -> CommandQueryResultValue {
    let mut ack = CommandAck::accepted("query-cmd", 0);
    ack.result = Some(CommandResult::CreateSession {
        session_id: session_id.to_owned(),
        input: None,
    });
    CommandQueryResultValue::Ack(ack)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn retry_reuses_created_worktree_after_session_failure() {
    let temp = TempDir::new("retry");
    let paths = data_paths(temp.path());
    let repo = temp.path().join("repo");
    let head = init_repo(&repo);
    let repo_str = path_string(&repo);
    let project_id = create_project(&paths, &[&repo], "Repo");

    let agent = Arc::new(
        ScriptedWorktreeAgentPort::supported()
            .with_send_results(vec![Ok(rejected_ack("cmd-retry-1", "turn.rejected"))]),
    );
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
            envelope: envelope_new_task("cmd-retry-1", "retry prompt"),
        })
        .await
        .unwrap();
    let creation_id = match started {
        StartManagedWorktreeCreationResult::Ok { creation_id } => creation_id,
        other => panic!("expected ok, got {other:?}"),
    };
    let failed = wait_for_failed_creation(&creations_log, &creation_id).await;
    assert_eq!(failed["error"]["code"], "session-failed");
    assert_eq!(failed["error"]["detail"], "turn.rejected");
    let worktree_path = failed["worktreePath"].as_str().unwrap().to_owned();
    assert!(Path::new(&worktree_path).exists());

    let first_sent = agent.sent_commands();
    assert_eq!(first_sent.len(), 1);
    let first_session = first_sent[0].envelope["payload"]["sessionId"]
        .as_str()
        .unwrap()
        .to_owned();
    assert_eq!(first_sent[0].envelope["commandId"], "cmd-retry-1");

    // The pre-reserved task row exists while the record is failed.
    let entries = services.inventory.list_worktrees().await.unwrap();
    let entry = entries
        .iter()
        .find(|entry| is_same_path(Path::new(&entry.path), Path::new(&worktree_path)))
        .expect("worktree listed");
    assert_eq!(entry.tasks.len(), 1);
    assert_eq!(entry.tasks[0].task_id, first_session);

    services
        .worktrees
        .retry_creation(RetryCreationParams {
            creation_id: creation_id.clone(),
            initialize_branch: None,
        })
        .await
        .unwrap();
    let settlement = wait_for_settlement(&settle_log).await;
    assert_eq!(settlement["outcome"], "session-started");
    assert_eq!(settlement["creationId"], creation_id);
    let new_session = settlement["sessionId"].as_str().unwrap().to_owned();
    assert!(new_session.starts_with("sess_"));
    assert_ne!(new_session, first_session);

    let sent = agent.sent_commands();
    assert_eq!(sent.len(), 2);
    let retry_command = &sent[1];
    let retry_command_id = retry_command.envelope["commandId"].as_str().unwrap();
    assert_ne!(retry_command_id, "cmd-retry-1");
    let payload = &retry_command.envelope["payload"];
    assert_eq!(payload["sessionId"], new_session.as_str());
    assert_eq!(payload["worktreeCreation"]["path"], worktree_path.as_str());
    assert_eq!(payload["worktreeCreation"]["sha"], head.as_str());
    assert!(is_same_path(
        Path::new(payload["cwd"].as_str().unwrap()),
        Path::new(&worktree_path)
    ));
    assert_eq!(retry_command.workspace_path, repo_str);
    assert_eq!(
        retry_command.project_id.as_deref(),
        Some(project_id.as_str())
    );

    // The same worktree directory was reused: source repo has only main + one linked worktree.
    let listing = run_git(&repo, &["worktree", "list", "--porcelain"]);
    let worktree_entries = listing
        .lines()
        .filter(|line| line.starts_with("worktree "))
        .count();
    assert_eq!(worktree_entries, 2);

    wait_until(10_000, || creations_log.last() == Some(json!([]))).await;
    let entries = services.inventory.list_worktrees().await.unwrap();
    let entry = entries
        .iter()
        .find(|entry| is_same_path(Path::new(&entry.path), Path::new(&worktree_path)))
        .expect("worktree listed after retry");
    assert_eq!(entry.tasks.len(), 1);
    assert_eq!(entry.tasks[0].task_id, new_session);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn continue_without_worktree_discards_and_sends_from_project_root() {
    let temp = TempDir::new("continue");
    let paths = data_paths(temp.path());
    let repo = temp.path().join("repo");
    init_repo(&repo);
    let repo_str = path_string(&repo);
    let project_id = create_project(&paths, &[&repo], "Repo");

    let agent = Arc::new(
        ScriptedWorktreeAgentPort::supported()
            .with_send_results(vec![Ok(rejected_ack("cmd-continue-1", "turn.rejected"))]),
    );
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
            envelope: envelope_new_task("cmd-continue-1", "draft prompt"),
        })
        .await
        .unwrap();
    let creation_id = match started {
        StartManagedWorktreeCreationResult::Ok { creation_id } => creation_id,
        other => panic!("expected ok, got {other:?}"),
    };
    let failed = wait_for_failed_creation(&creations_log, &creation_id).await;
    let worktree_path = failed["worktreePath"].as_str().unwrap().to_owned();
    assert!(Path::new(&worktree_path).exists());
    let first_session = agent.sent_commands()[0].envelope["payload"]["sessionId"]
        .as_str()
        .unwrap()
        .to_owned();

    services
        .worktrees
        .continue_without_worktree(CreationIdParams {
            creation_id: creation_id.clone(),
        })
        .await
        .unwrap();
    let settlement = wait_for_settlement(&settle_log).await;
    assert_eq!(settlement["outcome"], "session-started");
    assert_eq!(settlement["creationId"], creation_id);
    assert_eq!(settlement["workspacePath"], repo_str);
    let local_session = settlement["sessionId"].as_str().unwrap().to_owned();
    assert!(local_session.starts_with("sess_"));
    assert_ne!(local_session, first_session);

    let sent = agent.sent_commands();
    assert_eq!(sent.len(), 2);
    let local_command = &sent[1];
    assert_eq!(local_command.workspace_path, repo_str);
    assert_eq!(
        local_command.project_id.as_deref(),
        Some(project_id.as_str())
    );
    let local_command_id = local_command.envelope["commandId"].as_str().unwrap();
    assert_ne!(local_command_id, "cmd-continue-1");
    assert_eq!(local_command.envelope["type"], "createSession");
    let payload = &local_command.envelope["payload"];
    assert_eq!(payload["sessionId"], local_session.as_str());
    assert_eq!(payload["firstInput"]["text"], "draft prompt");
    assert!(payload.get("cwd").is_none());
    assert!(payload.get("worktreeCreation").is_none());

    assert!(!Path::new(&worktree_path).exists());
    assert!(services
        .worktrees
        .list_creations()
        .await
        .unwrap()
        .is_empty());
    let entries = services.inventory.list_worktrees().await.unwrap();
    assert!(!entries
        .iter()
        .any(|entry| is_same_path(Path::new(&entry.path), Path::new(&worktree_path))));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn continue_without_worktree_propagates_rejected_action_errors() {
    let temp = TempDir::new("continue-busy");
    let paths = data_paths(temp.path());
    let repo = temp.path().join("repo");
    init_repo(&repo);
    let repo_str = path_string(&repo);
    let project_id = create_project(&paths, &[&repo], "Repo");

    let agent = Arc::new(
        ScriptedWorktreeAgentPort::supported()
            .with_send_results(vec![Ok(rejected_ack("cmd-busy-1", "turn.rejected"))]),
    );
    let runtime =
        Arc::new(ScriptedWorktreeRuntimePort::new().with_busy(vec!["sess_busy".to_owned()]));
    let creations_log = EventLog::new();
    let services = ManagedWorktreeServices::with_options(
        ManagedWorktreeOptions::new(paths.clone())
            .with_agent(agent.clone())
            .with_runtime(runtime),
    );
    let _creations_sub = services
        .worktrees
        .subscribe_creations(creations_log.listener());

    let started = services
        .worktrees
        .start_new_task(StartNewTaskParams {
            workspace_path: repo_str.clone(),
            workspace_identity: None,
            start_ref: None,
            project_id,
            envelope: envelope_new_task("cmd-busy-1", "prompt"),
        })
        .await
        .unwrap();
    let creation_id = match started {
        StartManagedWorktreeCreationResult::Ok { creation_id } => creation_id,
        other => panic!("expected ok, got {other:?}"),
    };
    let failed = wait_for_failed_creation(&creations_log, &creation_id).await;
    let worktree_path = failed["worktreePath"].as_str().unwrap().to_owned();

    let err = services
        .worktrees
        .continue_without_worktree(CreationIdParams {
            creation_id: creation_id.clone(),
        })
        .await
        .unwrap_err();
    assert_eq!(err.message(), "worktree.worktree-in-use");

    // The failed record keeps its original failure state and the worktree remains.
    let creations = services.worktrees.list_creations().await.unwrap();
    assert_eq!(creations.len(), 1);
    assert_eq!(creations[0].id, creation_id);
    assert_eq!(
        creations[0].error.as_ref().map(|error| error.code),
        Some(ManagedWorktreeErrorCode::SessionFailed)
    );
    assert_eq!(
        creations[0]
            .error
            .as_ref()
            .and_then(|error| error.detail.as_deref()),
        Some("turn.rejected")
    );
    assert!(Path::new(&worktree_path).exists());
    assert_eq!(agent.sent_commands().len(), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn dismiss_and_query_unavailable_keep_failed_record() {
    let temp = TempDir::new("dismiss-unavailable");
    let paths = data_paths(temp.path());
    let repo = temp.path().join("repo");
    init_repo(&repo);
    let repo_str = path_string(&repo);
    let project_id = create_project(&paths, &[&repo], "Repo");

    let agent = Arc::new(
        ScriptedWorktreeAgentPort::supported()
            .with_send_results(vec![Ok(rejected_ack("cmd-uq-1", "turn.rejected"))])
            .with_query_results(vec![Ok(CommandQueryResultValue::Ack(failed_query_ack(
                "cmd-uq-1",
                witcode_worktrees::COMMAND_QUERY_UNAVAILABLE_REASON,
            )))]),
    );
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
            project_id,
            envelope: envelope_new_task("cmd-uq-1", "prompt text"),
        })
        .await
        .unwrap();
    let creation_id = match started {
        StartManagedWorktreeCreationResult::Ok { creation_id } => creation_id,
        other => panic!("expected ok, got {other:?}"),
    };
    let failed = wait_for_failed_creation(&creations_log, &creation_id).await;
    let worktree_path = failed["worktreePath"].as_str().unwrap().to_owned();

    let err = services
        .worktrees
        .dismiss_creation(CreationIdParams {
            creation_id: creation_id.clone(),
        })
        .await
        .unwrap_err();
    assert_eq!(err.message(), "worktree.command-unconfirmed");
    assert!(settle_log.values().is_empty());
    let creations = services.worktrees.list_creations().await.unwrap();
    assert_eq!(creations.len(), 1);
    assert_eq!(creations[0].id, creation_id);
    assert!(Path::new(&worktree_path).exists());

    // The next query returns "unknown" (scripted queue exhausted) so dismiss succeeds.
    services
        .worktrees
        .dismiss_creation(CreationIdParams {
            creation_id: creation_id.clone(),
        })
        .await
        .unwrap();
    let settlement = wait_for_settlement(&settle_log).await;
    assert_eq!(settlement["outcome"], "dismissed");
    assert_eq!(settlement["creationId"], creation_id);
    assert_eq!(settlement["workspacePath"], repo_str);
    assert_eq!(settlement["promptText"], "prompt text");
    assert!(settlement.get("workspaceIdentity").is_none());
    assert!(!Path::new(&worktree_path).exists());
    assert!(services
        .worktrees
        .list_creations()
        .await
        .unwrap()
        .is_empty());
    assert_eq!(agent.sent_commands().len(), 1);
    let entries = services.inventory.list_worktrees().await.unwrap();
    assert!(!entries
        .iter()
        .any(|entry| is_same_path(Path::new(&entry.path), Path::new(&worktree_path))));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn query_failure_and_accept_query_paths() {
    // 1) Query request throws -> worktree.command-unconfirmed, record untouched.
    let temp = TempDir::new("query-error");
    let paths = data_paths(temp.path());
    let repo = temp.path().join("repo");
    init_repo(&repo);
    let repo_str = path_string(&repo);
    let project_id = create_project(&paths, &[&repo], "Repo");
    let agent = Arc::new(
        ScriptedWorktreeAgentPort::supported()
            .with_send_results(vec![Ok(rejected_ack("cmd-qe-1", "turn.rejected"))])
            .with_query_results(vec![Err("query transport down".to_owned())]),
    );
    let creations_log = EventLog::new();
    let settle_log = EventLog::new();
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
            project_id,
            envelope: envelope_new_task("cmd-qe-1", "prompt"),
        })
        .await
        .unwrap();
    let creation_id = match started {
        StartManagedWorktreeCreationResult::Ok { creation_id } => creation_id,
        other => panic!("expected ok, got {other:?}"),
    };
    let failed = wait_for_failed_creation(&creations_log, &creation_id).await;
    let worktree_path = failed["worktreePath"].as_str().unwrap().to_owned();
    let err = services
        .worktrees
        .dismiss_creation(CreationIdParams {
            creation_id: creation_id.clone(),
        })
        .await
        .unwrap_err();
    assert_eq!(err.message(), "worktree.command-unconfirmed");
    assert_eq!(services.worktrees.list_creations().await.unwrap().len(), 1);
    assert!(Path::new(&worktree_path).exists());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn accepted_query_result_settles_as_started() {
    let temp = TempDir::new("query-accepted");
    let paths = data_paths(temp.path());
    let repo = temp.path().join("repo");
    init_repo(&repo);
    let repo_str = path_string(&repo);
    let project_id = create_project(&paths, &[&repo], "Repo");

    let agent = Arc::new(
        ScriptedWorktreeAgentPort::supported()
            .with_send_error("connection lost")
            .with_query_results(vec![Ok(accepted_query_ack("cli-session-9"))]),
    );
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
            project_id,
            envelope: envelope_new_task("cmd-qa-1", "prompt"),
        })
        .await
        .unwrap();
    let creation_id = match started {
        StartManagedWorktreeCreationResult::Ok { creation_id } => creation_id,
        other => panic!("expected ok, got {other:?}"),
    };
    let failed = wait_for_failed_creation(&creations_log, &creation_id).await;
    assert_eq!(failed["error"]["code"], "session-failed");
    assert_eq!(failed["error"]["detail"], "connection lost");
    let worktree_path = failed["worktreePath"].as_str().unwrap().to_owned();

    services
        .worktrees
        .dismiss_creation(CreationIdParams {
            creation_id: creation_id.clone(),
        })
        .await
        .unwrap();
    let settlement = wait_for_settlement(&settle_log).await;
    assert_eq!(settlement["outcome"], "session-started");
    assert_eq!(settlement["creationId"], creation_id);
    assert_eq!(settlement["sessionId"], "cli-session-9");
    assert!(services
        .worktrees
        .list_creations()
        .await
        .unwrap()
        .is_empty());
    // The session exists in the CLI, so the worktree must be preserved.
    assert!(Path::new(&worktree_path).exists());
    assert_eq!(agent.sent_commands().len(), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn release_kept_protects_real_session_from_dismiss() {
    let temp = TempDir::new("release-kept");
    let paths = data_paths(temp.path());
    let repo = temp.path().join("repo");
    init_repo(&repo);
    let repo_str = path_string(&repo);
    let project_id = create_project(&paths, &[&repo], "Repo");

    let agent = Arc::new(
        ScriptedWorktreeAgentPort::supported()
            .with_send_results(vec![Ok(rejected_ack("cmd-kept-1", "turn.rejected"))]),
    );
    let creations_log = EventLog::new();
    let settle_log = EventLog::new();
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
            project_id,
            envelope: envelope_new_task("cmd-kept-1", "prompt"),
        })
        .await
        .unwrap();
    let creation_id = match started {
        StartManagedWorktreeCreationResult::Ok { creation_id } => creation_id,
        other => panic!("expected ok, got {other:?}"),
    };
    let failed = wait_for_failed_creation(&creations_log, &creation_id).await;
    let worktree_path = failed["worktreePath"].as_str().unwrap().to_owned();
    let session_id = agent.sent_commands()[0].envelope["payload"]["sessionId"]
        .as_str()
        .unwrap()
        .to_owned();

    // Simulate the CLI having created the session (row now carries CLI facts).
    let db = witcode_project::db::SharedDb::open(&paths).expect("open tasks-index");
    db.with(|conn| {
        conn.execute(
            "UPDATE tasks SET cli_created_at=1700000000000 WHERE task_id=?",
            [session_id.as_str()],
        )
        .map_err(|error| witcode_rpc::Error::new(error.to_string()))?;
        Ok(())
    })
    .unwrap();

    services
        .worktrees
        .dismiss_creation(CreationIdParams {
            creation_id: creation_id.clone(),
        })
        .await
        .unwrap();
    let settlement = wait_for_settlement(&settle_log).await;
    assert_eq!(settlement["outcome"], "session-started");
    assert_eq!(settlement["creationId"], creation_id);
    assert_eq!(settlement["sessionId"], session_id);
    assert!(Path::new(&worktree_path).exists());
    assert!(services
        .worktrees
        .list_creations()
        .await
        .unwrap()
        .is_empty());
    assert_eq!(agent.sent_commands().len(), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn dismiss_fork_settles_dismissed_with_null_prompt() {
    let temp = TempDir::new("dismiss-fork");
    let paths = data_paths(temp.path());
    let repo = temp.path().join("repo");
    init_repo(&repo);
    let repo_str = path_string(&repo);
    let project_id = "proj-fork-dismiss";
    let repository = Arc::new(witcode_worktrees::InMemoryWorktreeProjectRepository::new());
    repository.insert_project(memory_project(&repo, project_id, "Fork Project"));
    let parent = witcode_worktrees::worktree_task_ref(repo_str.clone(), None, "parent-session");
    repository.insert_task(
        &parent,
        Some(project_id),
        &repo_str,
        None,
        Some("Parent"),
        false,
        1,
        Some(1),
    );
    let agent = Arc::new(
        ScriptedWorktreeAgentPort::supported()
            .with_send_results(vec![Ok(rejected_ack("cmd-fork-fail", "fork rejected"))]),
    );
    let settle_log = EventLog::new();
    let creations_log = EventLog::new();
    let services = ManagedWorktreeServices::with_options(
        ManagedWorktreeOptions::new(paths.clone())
            .with_repository(repository)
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
        .fork_to_worktree(ForkToWorktreeParams {
            workspace_path: repo_str.clone(),
            workspace_identity: None,
            envelope: envelope_fork("cmd-fork-fail", "parent-session"),
        })
        .await
        .unwrap();
    let creation_id = match started {
        StartManagedWorktreeCreationResult::Ok { creation_id } => creation_id,
        other => panic!("expected ok, got {other:?}"),
    };
    let failed = wait_for_failed_creation(&creations_log, &creation_id).await;
    assert_eq!(failed["kind"], "fork");
    assert_eq!(failed["promptText"], Json::Null);
    let worktree_path = failed["worktreePath"].as_str().unwrap().to_owned();
    assert!(Path::new(&worktree_path).exists());

    services
        .worktrees
        .dismiss_creation(CreationIdParams {
            creation_id: creation_id.clone(),
        })
        .await
        .unwrap();
    let settlement = wait_for_settlement(&settle_log).await;
    assert_eq!(settlement["outcome"], "dismissed");
    assert_eq!(settlement["creationId"], creation_id);
    assert_eq!(settlement["workspacePath"], repo_str);
    assert_eq!(settlement["promptText"], Json::Null);
    assert!(!Path::new(&worktree_path).exists());
    assert!(services
        .worktrees
        .list_creations()
        .await
        .unwrap()
        .is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn retry_dismiss_and_continue_guards_and_in_progress_state() {
    let temp = TempDir::new("guards");
    let paths = data_paths(temp.path());
    let repo = temp.path().join("repo");
    init_repo(&repo);
    let repo_str = path_string(&repo);
    let project_id = create_project(&paths, &[&repo], "Repo");

    let hold = Hold::new();
    let backend = Arc::new(ControlledGitBackend::new(&paths).with_create_hold(hold.clone()));
    let agent = Arc::new(ScriptedWorktreeAgentPort::supported());
    let creations_log = EventLog::new();
    let settle_log = EventLog::new();
    let services = ManagedWorktreeServices::with_options(
        ManagedWorktreeOptions::new(paths.clone())
            .with_git(backend)
            .with_agent(agent),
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
            project_id,
            envelope: envelope_new_task("cmd-hold-1", "held prompt"),
        })
        .await
        .unwrap();
    let creation_id = match started {
        StartManagedWorktreeCreationResult::Ok { creation_id } => creation_id,
        other => panic!("expected ok, got {other:?}"),
    };
    hold.wait_entered().await;

    // While creating, all retry style operations report creation-not-failed.
    for result in [
        services
            .worktrees
            .retry_creation(RetryCreationParams {
                creation_id: creation_id.clone(),
                initialize_branch: None,
            })
            .await,
        services
            .worktrees
            .dismiss_creation(CreationIdParams {
                creation_id: creation_id.clone(),
            })
            .await,
        services
            .worktrees
            .continue_without_worktree(CreationIdParams {
                creation_id: creation_id.clone(),
            })
            .await,
    ] {
        assert_eq!(
            result.unwrap_err().message(),
            "worktree.creation-not-failed"
        );
    }
    let creations = services.worktrees.list_creations().await.unwrap();
    assert_eq!(creations.len(), 1);
    assert_eq!(creations[0].id, creation_id);
    assert_eq!(
        creations[0].phase,
        witcode_worktrees::ManagedWorktreeCreationPhase::Creating
    );

    // Unknown creation ids report creation-not-found on every operation.
    for result in [
        services
            .worktrees
            .retry_creation(RetryCreationParams {
                creation_id: "missing-creation".to_owned(),
                initialize_branch: None,
            })
            .await,
        services
            .worktrees
            .dismiss_creation(CreationIdParams {
                creation_id: "missing-creation".to_owned(),
            })
            .await,
        services
            .worktrees
            .continue_without_worktree(CreationIdParams {
                creation_id: "missing-creation".to_owned(),
            })
            .await,
    ] {
        assert_eq!(result.unwrap_err().message(), "worktree.creation-not-found");
    }

    hold.release();
    let settlement = wait_for_settlement(&settle_log).await;
    assert_eq!(settlement["outcome"], "session-started");
    assert_eq!(settlement["creationId"], creation_id);
    assert!(services
        .worktrees
        .list_creations()
        .await
        .unwrap()
        .is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn git_unavailable_maps_to_git_unavailable_error() {
    let temp = TempDir::new("git-missing");
    let paths = data_paths(temp.path());
    let repo = temp.path().join("repo");
    init_repo(&repo);
    let repo_str = path_string(&repo);
    let project_id = create_project(&paths, &[&repo], "Repo");

    let backend = NativeGitWorktreeBackend::with_command_provider(
        witcode_git::command::GitCommandProvider::new(vec![
            "witcode-missing-git-binary-xyz".to_owned()
        ]),
        paths.data_base_dir().to_path_buf(),
    );
    let agent = Arc::new(ScriptedWorktreeAgentPort::supported());
    let creations_log = EventLog::new();
    let services = ManagedWorktreeServices::with_options(
        ManagedWorktreeOptions::new(paths.clone())
            .with_git(Arc::new(backend))
            .with_agent(agent.clone()),
    );
    let _creations_sub = services
        .worktrees
        .subscribe_creations(creations_log.listener());

    let started = services
        .worktrees
        .start_new_task(StartNewTaskParams {
            workspace_path: repo_str,
            workspace_identity: None,
            start_ref: None,
            project_id,
            envelope: envelope_new_task("cmd-git-1", "prompt"),
        })
        .await
        .unwrap();
    let creation_id = match started {
        StartManagedWorktreeCreationResult::Ok { creation_id } => creation_id,
        other => panic!("expected ok, got {other:?}"),
    };
    let failed = wait_for_failed_creation(&creations_log, &creation_id).await;
    assert_eq!(failed["error"]["code"], "git-unavailable");
    assert!(failed["error"].get("detail").is_none());
    assert!(failed["worktreePath"].is_null());
    assert!(agent.sent_commands().is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn unsupported_agent_is_fail_closed_and_params_are_validated() {
    let temp = TempDir::new("validation");
    let paths = data_paths(temp.path());
    let repo = temp.path().join("repo");
    let head = init_repo(&repo);
    let repo_str = path_string(&repo);
    let project_id = create_project(&paths, &[&repo], "Repo");

    // Default ports: unsupported agent, no worktree creation.
    let default_services = ManagedWorktreeServices::new(paths.clone());
    let result = default_services
        .worktrees
        .start_new_task(StartNewTaskParams {
            workspace_path: repo_str.clone(),
            workspace_identity: None,
            start_ref: None,
            project_id: project_id.clone(),
            envelope: envelope_new_task("cmd-default-1", "prompt"),
        })
        .await
        .unwrap();
    let serialized = serde_json::to_value(&result).unwrap();
    assert_eq!(serialized["ok"], false);
    assert_eq!(serialized["error"]["code"], "unsupported-agent");
    assert!(default_services
        .worktrees
        .list_creations()
        .await
        .unwrap()
        .is_empty());
    assert!(!default_services
        .worktrees
        .supports_worktree_cwd(witcode_worktrees::SupportsWorktreeCwdParams {
            workspace_path: repo_str.clone(),
            workspace_identity: None,
        })
        .await
        .unwrap());
    let refs = default_services
        .worktrees
        .list_start_refs(witcode_worktrees::ListStartRefsParams {
            project_id: project_id.clone(),
            workspace_identity: None,
        })
        .await
        .unwrap()
        .expect("start refs");
    assert_eq!(refs.head.unwrap().sha, head);

    // Fully supported agent for validation failures.
    let agent = Arc::new(ScriptedWorktreeAgentPort::supported());
    let services: ManagedWorktreesService = ManagedWorktreesService::with_options(
        ManagedWorktreeOptions::new(paths.clone()).with_agent(agent),
    );

    let invalid_type = json!({
        "commandId": "v1", "clientId": "c", "sessionId": null, "issuedAt": 1,
        "type": "sendText", "payload": {}
    });
    let err = services
        .start_new_task(StartNewTaskParams {
            workspace_path: repo_str.clone(),
            workspace_identity: None,
            start_ref: None,
            project_id: project_id.clone(),
            envelope: invalid_type,
        })
        .await
        .unwrap_err();
    assert_eq!(err.message(), "worktree.invalid-command");

    let missing_input = json!({
        "commandId": "v2", "clientId": "c", "sessionId": null, "issuedAt": 1,
        "type": "createSession", "payload": { "workspaceId": "w" }
    });
    let err = services
        .start_new_task(StartNewTaskParams {
            workspace_path: repo_str.clone(),
            workspace_identity: None,
            start_ref: None,
            project_id: project_id.clone(),
            envelope: missing_input,
        })
        .await
        .unwrap_err();
    assert_eq!(err.message(), "worktree.invalid-command");

    let null_input = json!({
        "commandId": "v3", "clientId": "c", "sessionId": null, "issuedAt": 1,
        "type": "createSession", "payload": { "firstInput": null }
    });
    let err = services
        .start_new_task(StartNewTaskParams {
            workspace_path: repo_str.clone(),
            workspace_identity: None,
            start_ref: None,
            project_id: project_id.clone(),
            envelope: null_input,
        })
        .await
        .unwrap_err();
    assert_eq!(err.message(), "worktree.invalid-command");

    let no_command_id = json!({
        "clientId": "c", "sessionId": null, "issuedAt": 1,
        "type": "createSession", "payload": { "firstInput": { "text": "" } }
    });
    let err = services
        .start_new_task(StartNewTaskParams {
            workspace_path: repo_str.clone(),
            workspace_identity: None,
            start_ref: None,
            project_id: project_id.clone(),
            envelope: no_command_id,
        })
        .await
        .unwrap_err();
    assert_eq!(err.message(), "worktree.invalid-command");

    let err = services
        .start_new_task(StartNewTaskParams {
            workspace_path: repo_str.clone(),
            workspace_identity: None,
            start_ref: None,
            project_id: "missing-project".to_owned(),
            envelope: envelope_new_task("v4", ""),
        })
        .await
        .unwrap_err();
    assert_eq!(err.message(), "project.not-found");

    let err = services
        .start_new_task(StartNewTaskParams {
            workspace_path: path_string(&temp.path().join("elsewhere")),
            workspace_identity: None,
            start_ref: None,
            project_id: project_id.clone(),
            envelope: envelope_new_task("v5", ""),
        })
        .await
        .unwrap_err();
    assert_eq!(err.message(), "worktree.not-primary-root");

    // forkToWorktree validation.
    let err = services
        .fork_to_worktree(ForkToWorktreeParams {
            workspace_path: repo_str.clone(),
            workspace_identity: None,
            envelope: envelope_new_task("v6", "not a fork"),
        })
        .await
        .unwrap_err();
    assert_eq!(err.message(), "worktree.invalid-command");

    let mut missing_session = envelope_fork("v7", "parent");
    missing_session["sessionId"] = Json::Null;
    let err = services
        .fork_to_worktree(ForkToWorktreeParams {
            workspace_path: repo_str.clone(),
            workspace_identity: None,
            envelope: missing_session,
        })
        .await
        .unwrap_err();
    assert_eq!(err.message(), "worktree.invalid-command");

    let err = services
        .fork_to_worktree(ForkToWorktreeParams {
            workspace_path: repo_str.clone(),
            workspace_identity: None,
            envelope: envelope_fork("v8", "no-such-parent"),
        })
        .await
        .unwrap_err();
    assert_eq!(err.message(), "worktree.requires-project");

    assert!(services.list_creations().await.unwrap().is_empty());
    assert!(services
        .supports_worktree_cwd(witcode_worktrees::SupportsWorktreeCwdParams {
            workspace_path: repo_str,
            workspace_identity: None,
        })
        .await
        .unwrap());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn workspace_identity_is_trimmed_and_propagated() {
    let temp = TempDir::new("identity");
    let paths = data_paths(temp.path());
    let repo = temp.path().join("repo");
    init_repo(&repo);
    let repo_str = path_string(&repo);
    let project_id = create_project(&paths, &[&repo], "Repo");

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
            workspace_identity: Some("  remote-ws  ".to_owned()),
            start_ref: None,
            project_id,
            envelope: envelope_new_task("cmd-id-1", "prompt"),
        })
        .await
        .unwrap();
    let creation_id = match started {
        StartManagedWorktreeCreationResult::Ok { creation_id } => creation_id,
        other => panic!("expected ok, got {other:?}"),
    };
    let settlement = wait_for_settlement(&settle_log).await;
    assert_eq!(settlement["creationId"], creation_id);
    assert_eq!(settlement["outcome"], "session-started");
    assert_eq!(settlement["workspaceIdentity"], "remote-ws");
    assert_eq!(
        agent.sent_commands()[0].workspace_identity.as_deref(),
        Some("remote-ws")
    );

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
        .unwrap();
    assert_eq!(record["workspaceIdentity"], "remote-ws");

    let entries = services.inventory.list_worktrees().await.unwrap();
    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0].tasks.len(), 1);
    assert_eq!(entries[0].tasks[0].workspace_path, repo_str);
}
