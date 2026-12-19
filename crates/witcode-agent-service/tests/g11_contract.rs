mod common;

use std::path::Path;
use std::time::Duration;

use common::{call_json, call_raw, ServiceHarness, TestDir, TEST_MODEL, TEST_PROVIDER};
use serde_json::{json, Value as Json};
use witcode_assets::hooks::LoadHooksParams;
use witcode_rpc::Channel;
use witcode_tools::BackgroundCommandSpec;
use witcode_v4::projection::SessionEvent as V4SessionEvent;

async fn create_session(channel: &Channel, workspace: &str, session_id: &str) {
    let created = call_json(
        channel,
        "createSession",
        json!({
            "workspacePath": workspace,
            "sessionId": session_id,
            "mode": "build",
            "model": {"providerId": TEST_PROVIDER, "modelId": TEST_MODEL}
        }),
    )
    .await;
    assert_eq!(
        created.pointer("/session/sessionId").and_then(Json::as_str),
        Some(session_id)
    );
}

fn workspace_for(dir: &TestDir) -> (std::path::PathBuf, String) {
    let workspace = dir.path().join("workspace");
    std::fs::create_dir_all(&workspace).expect("create workspace");
    let ws = workspace.to_string_lossy().to_string();
    (workspace, ws)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn background_bash_output_reads_real_task_snapshot_and_output_file() {
    let dir = TestDir::new("g11-bg");
    let (workspace, ws) = workspace_for(&dir);
    let harness = ServiceHarness::new(&dir, None).await;
    let channel = harness.agent();
    let session_id = "ses-g11-bg";
    // F2/F7: background output reads now require a real session owned by the
    // requested workspace.
    create_session(&channel, &ws, session_id).await;
    let manager = harness.host.agent.background_tasks();

    let (program, args) = if cfg!(windows) {
        (
            "cmd".to_string(),
            vec!["/C".to_string(), "echo hello-g11-bg".to_string()],
        )
    } else {
        (
            "sh".to_string(),
            vec!["-c".to_string(), "echo hello-g11-bg".to_string()],
        )
    };
    let spawned = manager
        .spawn_command(BackgroundCommandSpec {
            program,
            args,
            working_directory: workspace.clone(),
            env: Vec::new(),
            command: "echo hello-g11-bg".to_string(),
            description: Some("g11 background output".to_string()),
            task_type: "bash".to_string(),
            session_id: Some(session_id.to_string()),
        })
        .expect("spawn background command");
    let work_id = spawned.task_id.clone();
    for _ in 0..200 {
        if manager
            .snapshot(&work_id)
            .map(|snapshot| snapshot.finished)
            .unwrap_or(false)
        {
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }

    let output = call_json(
        &channel,
        "backgroundBashOutputV4",
        json!({
            "workspacePath": workspace.to_string_lossy(),
            "sessionId": session_id,
            "workId": work_id,
        }),
    )
    .await;
    assert_eq!(output["kind"], json!("output"), "output: {output}");
    assert_eq!(output["workId"], json!(work_id));
    assert_eq!(output["status"], json!("completed"));
    assert_eq!(output["truncated"], json!(false));
    assert!(output["output"]
        .as_str()
        .unwrap_or("")
        .contains("hello-g11-bg"));
    let snapshot = manager.snapshot(&work_id).expect("background snapshot");
    let local_output_path = Path::new(&snapshot.output_path).to_path_buf();
    assert!(local_output_path.is_file());
    let output_name = output["outputPath"].as_str().expect("outputPath");
    assert_eq!(
        output_name,
        local_output_path
            .file_name()
            .and_then(|name| name.to_str())
            .expect("output file name")
    );
    assert!(
        !Path::new(output_name).is_absolute()
            && !output_name.contains('/')
            && !output_name.contains('\\'),
        "outputPath must not expose host-local directories: {output_name}"
    );

    // Session scoping: another session must not observe this task.
    let other_session = call_json(
        &channel,
        "backgroundBashOutputV4",
        json!({
            "workspacePath": workspace.to_string_lossy(),
            "sessionId": "ses-other",
            "workId": work_id,
        }),
    )
    .await;
    assert_eq!(other_session["kind"], json!("unavailable"));
    assert_eq!(other_session["code"], json!("session_mismatch"));

    // Unknown task is unavailable, not a hard error.
    let unknown = call_json(
        &channel,
        "backgroundBashOutputV4",
        json!({
            "workspacePath": workspace.to_string_lossy(),
            "sessionId": session_id,
            "workId": "bash_unknown",
        }),
    )
    .await;
    assert_eq!(unknown["kind"], json!("unavailable"));
    assert_eq!(unknown["code"], json!("task_not_found"));

    // Truncation uses the real output file read path (8192 byte UTF-8 boundary).
    std::fs::write(&local_output_path, vec![b'a'; 9000]).expect("rewrite output file");
    let truncated = call_json(
        &channel,
        "backgroundBashOutputV4",
        json!({
            "workspacePath": workspace.to_string_lossy(),
            "sessionId": session_id,
            "workId": work_id,
        }),
    )
    .await;
    assert_eq!(truncated["kind"], json!("output"));
    assert_eq!(truncated["truncated"], json!(true));
    assert_eq!(
        truncated["output"].as_str().map(|value| value.len()),
        Some(8192)
    );

    // Even an externally enlarged file is read with a hard 8193-byte bound.
    std::fs::write(&local_output_path, vec![b'b'; 2 * 1024 * 1024]).expect("enlarge output file");
    let bounded = call_json(
        &channel,
        "backgroundBashOutputV4",
        json!({
            "workspacePath": workspace.to_string_lossy(),
            "sessionId": session_id,
            "workId": work_id,
        }),
    )
    .await;
    assert_eq!(bounded["kind"], json!("output"));
    assert_eq!(bounded["truncated"], json!(true));
    assert_eq!(
        bounded["output"].as_str().map(|value| value.len()),
        Some(8192)
    );

    // Required params stay validated.
    let missing = call_raw(
        &channel,
        "backgroundBashOutputV4",
        json!({"workspacePath": workspace.to_string_lossy(), "sessionId": session_id}),
    )
    .await
    .expect_err("workId is required");
    assert!(missing.contains("workId"), "unexpected error: {missing}");

    // A task spawned without an owning session is unreadable for any sessionId.
    let (orphan_program, orphan_args) = if cfg!(windows) {
        (
            "cmd".to_string(),
            vec!["/C".to_string(), "echo orphan-g11-bg".to_string()],
        )
    } else {
        (
            "sh".to_string(),
            vec!["-c".to_string(), "echo orphan-g11-bg".to_string()],
        )
    };
    let orphan = manager
        .spawn_command(BackgroundCommandSpec {
            program: orphan_program,
            args: orphan_args,
            working_directory: workspace.clone(),
            env: Vec::new(),
            command: "echo orphan-g11-bg".to_string(),
            description: Some("g11 orphan background output".to_string()),
            task_type: "bash".to_string(),
            session_id: None,
        })
        .expect("spawn orphan background command");
    let orphan_id = orphan.task_id.clone();
    for _ in 0..200 {
        if manager
            .snapshot(&orphan_id)
            .map(|snapshot| snapshot.finished)
            .unwrap_or(false)
        {
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    let orphan_output = call_json(
        &channel,
        "backgroundBashOutputV4",
        json!({
            "workspacePath": workspace.to_string_lossy(),
            "sessionId": session_id,
            "workId": orphan_id,
        }),
    )
    .await;
    assert_eq!(orphan_output["kind"], json!("unavailable"));
    assert_eq!(orphan_output["code"], json!("session_mismatch"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn goal_session_projects_persists_pauses_resumes_and_clears_goal() {
    let dir = TestDir::new("g11-goal");
    let (_workspace, ws) = workspace_for(&dir);
    let harness = ServiceHarness::new(&dir, None).await;
    let channel = harness.agent();
    let session_id = "ses-g11-goal";
    create_session(&channel, &ws, session_id).await;

    let set = call_json(
        &channel,
        "goalSession",
        json!({
            "workspacePath": ws,
            "sessionId": session_id,
            "action": "set",
            "objective": "Finish G11 contract items",
        }),
    )
    .await;
    assert!(set["response"]
        .as_str()
        .unwrap_or("")
        .contains("Goal set: Finish G11 contract items"));
    assert_eq!(set["startedTurn"], json!(false));
    assert!(set["snapshot"].is_object());

    let snapshot = harness
        .host
        .v4_runtime
        .snapshot(session_id)
        .await
        .expect("v4 snapshot after goal set");
    let goal = snapshot
        .goal
        .as_ref()
        .expect("goal projected into snapshot");
    assert_eq!(goal.objective, "Finish G11 contract items");
    assert!(!goal.target_id.is_empty());
    assert_eq!(goal.status, witcode_v4::snapshot::GoalStatus::Active);

    let show = call_json(
        &channel,
        "goalSession",
        json!({"workspacePath": ws, "sessionId": session_id, "action": "show"}),
    )
    .await;
    assert!(show["response"]
        .as_str()
        .unwrap_or("")
        .contains("Current goal (active): Finish G11 contract items"));

    let paused = call_json(
        &channel,
        "goalSession",
        json!({"workspacePath": ws, "sessionId": session_id, "action": "pause"}),
    )
    .await;
    assert!(paused["response"].as_str().unwrap_or("").contains("paused"));
    let snapshot = harness
        .host
        .v4_runtime
        .snapshot(session_id)
        .await
        .expect("v4 snapshot after pause");
    assert_eq!(
        snapshot.goal.as_ref().expect("goal").status,
        witcode_v4::snapshot::GoalStatus::Paused
    );

    let mismatch = call_raw(
        &channel,
        "goalSession",
        json!({
            "workspacePath": ws,
            "sessionId": session_id,
            "action": "resume",
            "expectedRevision": 999_999
        }),
    )
    .await
    .expect_err("expectedRevision mismatch must fail");
    assert!(
        mismatch.contains("expectedRevision mismatch"),
        "unexpected error: {mismatch}"
    );

    let resumed = call_json(
        &channel,
        "goalSession",
        json!({"workspacePath": ws, "sessionId": session_id, "action": "resume"}),
    )
    .await;
    assert!(resumed["response"]
        .as_str()
        .unwrap_or("")
        .contains("active"));
    let snapshot = harness
        .host
        .v4_runtime
        .snapshot(session_id)
        .await
        .expect("v4 snapshot after resume");
    assert_eq!(
        snapshot.goal.as_ref().expect("goal").status,
        witcode_v4::snapshot::GoalStatus::Active
    );

    // Persisted row exists in the session DB.
    let conn = rusqlite::Connection::open(harness.service.paths().session_db_path())
        .expect("open session db");
    let count: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM witcode_agent_goals WHERE session_id = ?1",
            rusqlite::params![session_id],
            |row| row.get(0),
        )
        .expect("query persisted goal");
    assert_eq!(count, 1);

    let cleared = call_json(
        &channel,
        "goalSession",
        json!({"workspacePath": ws, "sessionId": session_id, "action": "clear"}),
    )
    .await;
    assert_eq!(cleared["response"], json!("Goal cleared."));
    let snapshot = harness
        .host
        .v4_runtime
        .snapshot(session_id)
        .await
        .expect("v4 snapshot after clear");
    assert!(snapshot.goal.is_none());
    let count: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM witcode_agent_goals WHERE session_id = ?1",
            rusqlite::params![session_id],
            |row| row.get(0),
        )
        .expect("query cleared goal");
    assert_eq!(count, 0);

    let pause_missing = call_raw(
        &channel,
        "goalSession",
        json!({"workspacePath": ws, "sessionId": session_id, "action": "pause"}),
    )
    .await
    .expect_err("pause without goal must fail");
    assert!(pause_missing.contains("No goal"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn list_session_subagents_maps_projection_and_paginates_ended_latest_first() {
    let dir = TestDir::new("g11-subagents");
    let (_workspace, ws) = workspace_for(&dir);
    let harness = ServiceHarness::new(&dir, None).await;
    let channel = harness.agent();
    let session_id = "ses-g11-subagents";
    create_session(&channel, &ws, session_id).await;
    // Materialize the V4 session snapshot via goalSession's ensure_v4_session.
    call_json(
        &channel,
        "goalSession",
        json!({"workspacePath": ws, "sessionId": session_id, "action": "show"}),
    )
    .await;

    let runtime = harness.host.v4_runtime.clone();
    let mut seq = runtime.snapshot(session_id).await.expect("v4 snapshot").seq;
    let events = vec![
        (
            "subagent_spawned",
            json!({
                "agentId": "agent-1",
                "childSessionId": "child-1",
                "parentToolCallId": "tc-1",
                "description": "Explore the repo",
                "agentType": "explore"
            }),
        ),
        (
            "subagent_spawned",
            json!({
                "agentId": "agent-2",
                "childSessionId": "child-2",
                "parentToolCallId": "tc-2",
                "description": "Run tests",
                "agentType": "general"
            }),
        ),
        (
            "subagent_spawned",
            json!({
                "agentId": "agent-3",
                "childSessionId": "child-3",
                "parentToolCallId": "tc-3",
                "description": "Still working",
                "agentType": "general"
            }),
        ),
        (
            "subagent_stopped",
            json!({"agentId": "agent-1", "childSessionId": "child-1", "status": "completed", "summary": "found it"}),
        ),
        (
            "subagent_stopped",
            json!({"agentId": "agent-2", "childSessionId": "child-2", "status": "failed", "summary": "tests failed"}),
        ),
    ];
    for (event_type, payload) in events {
        seq += 1;
        runtime
            .ingest_event(V4SessionEvent {
                id: format!("evt-g11-{seq}"),
                session_id: session_id.to_string(),
                turn_id: None,
                event_type: event_type.to_string(),
                timestamp: 1_700_000_000_000 + seq,
                trace_id: "test".to_string(),
                sequence_number: seq,
                payload,
            })
            .await
            .expect("ingest subagent event");
    }

    let first_page = call_json(
        &channel,
        "listSessionSubagents",
        json!({"workspacePath": ws, "sessionId": session_id, "endedLimit": 1}),
    )
    .await;
    assert_eq!(
        first_page["childSessionIds"].as_array().map(Vec::len),
        Some(3)
    );
    let running = first_page["running"].as_array().expect("running array");
    assert_eq!(running.len(), 1);
    assert_eq!(running[0]["childSessionId"], json!("child-3"));
    assert_eq!(running[0]["status"], json!("running"));
    assert_eq!(running[0]["title"], json!("Still working"));
    assert_eq!(first_page["ended"]["total"], json!(2));
    let items = first_page["ended"]["items"]
        .as_array()
        .expect("ended items");
    assert_eq!(items.len(), 1);
    assert_eq!(items[0]["childSessionId"], json!("child-2"));
    assert_eq!(items[0]["status"], json!("failed"));
    let next_cursor = first_page["ended"]["nextCursor"]
        .as_str()
        .expect("nextCursor")
        .to_string();

    let second_page = call_json(
        &channel,
        "listSessionSubagents",
        json!({
            "workspacePath": ws,
            "sessionId": session_id,
            "endedLimit": 1,
            "endedCursor": next_cursor
        }),
    )
    .await;
    let items = second_page["ended"]["items"]
        .as_array()
        .expect("ended items");
    assert_eq!(items.len(), 1);
    assert_eq!(items[0]["childSessionId"], json!("child-1"));
    assert_eq!(items[0]["status"], json!("success"));
    assert_eq!(items[0]["summary"], json!("found it"));
    assert!(second_page["ended"].get("nextCursor").is_none());

    let bad_limit = call_raw(
        &channel,
        "listSessionSubagents",
        json!({"workspacePath": ws, "sessionId": session_id, "endedLimit": 0}),
    )
    .await
    .expect_err("endedLimit 0 must fail");
    assert!(bad_limit.contains("endedLimit"), "unexpected: {bad_limit}");
    let bad_cursor = call_raw(
        &channel,
        "listSessionSubagents",
        json!({"workspacePath": ws, "sessionId": session_id, "endedCursor": ""}),
    )
    .await
    .expect_err("empty endedCursor must fail");
    assert!(
        bad_cursor.contains("endedCursor"),
        "unexpected: {bad_cursor}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn grant_workspace_hook_trust_delegates_to_hooks_service_and_validates_digests() {
    let dir = TestDir::new("g11-hook-trust");
    let (workspace, ws) = workspace_for(&dir);
    std::fs::write(
        workspace.join("witcode.json"),
        serde_json::to_vec(&json!({
            "hooks": {
                "enabled": true,
                "events": {
                    "Stop": [
                        { "hooks": [{ "type": "command", "command": "echo done" }] }
                    ]
                }
            }
        }))
        .expect("encode hook config"),
    )
    .expect("write hook config");

    let harness = ServiceHarness::new(&dir, None).await;
    let channel = harness.agent();
    let loaded = harness
        .host
        .hooks_service
        .load_hooks(LoadHooksParams {
            workspace_identity: Some("ws-g11".to_string()),
            workspace_path: ws.clone(),
            scope: None,
        })
        .expect("load hooks");
    let snapshot = loaded
        .workspace_hook_snapshot
        .expect("workspace hook snapshot");
    let bundle_digest = snapshot.bundle_digest.clone();
    let hook_digest = snapshot
        .hooks
        .first()
        .expect("hook entry")
        .hook_declaration_digest
        .clone();

    let granted = call_json(
        &channel,
        "grantWorkspaceHookTrust",
        json!({
            "workspacePath": ws,
            "workspaceIdentity": "ws-g11",
            "bundleDigest": bundle_digest,
            "hookDeclarationDigest": hook_digest,
        }),
    )
    .await;
    assert_eq!(granted["accepted"], json!(true), "granted: {granted}");
    assert!(granted.get("reasonCode").is_none());

    // Changed bundle digest fails closed with the service's reason code.
    let changed = call_json(
        &channel,
        "grantWorkspaceHookTrust",
        json!({
            "workspacePath": ws,
            "workspaceIdentity": "ws-g11",
            "bundleDigest": "0".repeat(64),
            "hookDeclarationDigest": hook_digest,
        }),
    )
    .await;
    assert_eq!(changed["accepted"], json!(false));
    assert_eq!(
        changed["reasonCode"],
        json!("workspace_hooks_bundle_changed")
    );

    let invalid = call_raw(
        &channel,
        "grantWorkspaceHookTrust",
        json!({
            "workspacePath": ws,
            "bundleDigest": "not-a-digest",
            "hookDeclarationDigest": hook_digest,
        }),
    )
    .await
    .expect_err("invalid digest must fail validation");
    assert!(invalid.contains("64-character"), "unexpected: {invalid}");
}

fn write_surface_plugin(root: &Path, name: &str) {
    let manifest_dir = root.join(".witcode-plugin");
    std::fs::create_dir_all(&manifest_dir).expect("create plugin manifest dir");
    let manifest = json!({
        "name": name,
        "version": "0.1.0",
        "mcpServers": {
            "board": { "command": "node", "args": ["server.js"] }
        },
        "ui": {
            "surfaces": [
                {
                    "id": "board-panel",
                    "title": { "default": "Board", "zh-CN": "看板" },
                    "icon": "board.svg",
                    "server": "board",
                    "resourceUri": "ui://board/index.html"
                },
                {
                    "id": "ghost-panel",
                    "title": "Ghost",
                    "server": "undeclared",
                    "resourceUri": "ui://ghost/index.html"
                }
            ]
        }
    });
    std::fs::write(
        manifest_dir.join("plugin.json"),
        serde_json::to_vec(&manifest).expect("encode plugin manifest"),
    )
    .expect("write plugin manifest");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn list_plugin_ui_surfaces_namespaces_server_and_filters_undeclared_or_disabled() {
    let dir = TestDir::new("g11-surfaces");
    let (_workspace, ws) = workspace_for(&dir);
    let plugin_root = dir.path().join("plugins").join("surface-ext");
    write_surface_plugin(&plugin_root, "surface-ext");
    let paths = witcode_host::WitcodePaths::with_base_dir(dir.path().join("data"));
    let config_path = paths.cli_config_file();
    std::fs::create_dir_all(config_path.parent().expect("config parent"))
        .expect("create config dir");
    std::fs::write(
        &config_path,
        serde_json::to_vec(&json!({
            "plugins": {
                "dirs": [plugin_root.to_string_lossy()],
                "enabledPlugins": { "surface-ext@inline": true }
            }
        }))
        .expect("encode config"),
    )
    .expect("write config");

    let harness = ServiceHarness::new(&dir, None).await;
    let channel = harness.agent();
    let result = call_json(
        &channel,
        "listPluginUiSurfaces",
        json!({"workspacePath": ws}),
    )
    .await;
    let surfaces = result["surfaces"].as_array().expect("surfaces array");
    assert_eq!(surfaces.len(), 1, "surfaces: {result}");
    let surface = &surfaces[0];
    assert_eq!(surface["pluginId"], json!("surface-ext@inline"));
    assert_eq!(surface["pluginName"], json!("surface-ext"));
    assert_eq!(surface["id"], json!("board-panel"));
    assert_eq!(surface["server"], json!("plugin:surface-ext@inline:board"));
    assert_eq!(surface["resourceUri"], json!("ui://board/index.html"));
    assert_eq!(surface["availability"], json!("session"));
    assert_eq!(surface["title"]["default"], json!("Board"));
    assert_eq!(surface["icon"], json!("board.svg"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn workflow_runs_and_events_read_real_dwf_journal_rows() {
    let dir = TestDir::new("g11-workflow");
    let (_workspace, ws) = workspace_for(&dir);
    let harness = ServiceHarness::new(&dir, None).await;
    let channel = harness.agent();
    let session_id = "ses-g11-workflow";
    create_session(&channel, &ws, session_id).await;

    let db_path = harness.service.paths().session_db_path();
    {
        let conn = rusqlite::Connection::open(&db_path).expect("open session db");
        conn.execute_batch("DELETE FROM dwf_run WHERE parent_session_id = 'ses-g11-workflow';")
            .ok();
        conn.execute(
            "INSERT INTO dwf_run (id, parent_session_id, cwd, name, script_text, script_hash, args_json, tool_call_id, resumed_from, caps_max_concurrency, spent_tokens, status, result_json, failure_json, time_created, time_updated) \
             VALUES (?1, ?2, ?3, ?4, ?5, 'hash', '{}', ?6, NULL, 2, 0, ?7, NULL, NULL, 1000, ?8)",
            rusqlite::params![
                "run-1",
                session_id,
                ws,
                "Build report",
                "report hello",
                "tc-1",
                "completed",
                1000i64
            ],
        )
        .expect("insert dwf_run run-1");
        conn.execute(
            "INSERT INTO dwf_run (id, parent_session_id, cwd, name, script_text, script_hash, args_json, tool_call_id, resumed_from, caps_max_concurrency, spent_tokens, status, result_json, failure_json, time_created, time_updated) \
             VALUES (?1, ?2, ?3, NULL, ?4, 'hash', '{}', NULL, ?5, 2, 0, 'failed', NULL, ?6, 1500, ?7)",
            rusqlite::params![
                "run-2",
                session_id,
                ws,
                "world run\nsecond line",
                "run-1",
                r#"{"code":"ProviderStop","message":"provider failed"}"#,
                2000i64
            ],
        )
        .expect("insert dwf_run run-2");
        conn.execute(
            "INSERT INTO dwf_run (id, parent_session_id, cwd, name, script_text, script_hash, args_json, tool_call_id, resumed_from, caps_max_concurrency, spent_tokens, status, result_json, failure_json, time_created, time_updated) \
             VALUES (?1, ?2, ?3, ?4, NULL, 'hash', '{}', NULL, NULL, 2, 0, 'cancelled', NULL, ?5, 1800, ?6)",
            rusqlite::params![
                "run-3",
                session_id,
                ws,
                "Cancelled run",
                r#"{"stopReason":"user"}"#,
                3000i64
            ],
        )
        .expect("insert dwf_run run-3");
        for (seq, event_type, payload) in [
            (1i64, "run_started", r#"{"runId":"run-1"}"#),
            (2i64, "report", r#"{"text":"done"}"#),
        ] {
            conn.execute(
                "INSERT INTO dwf_event (run_id, sequence, type, payload_json, time_created) VALUES (?1, ?2, ?3, ?4, ?5)",
                rusqlite::params!["run-1", seq, event_type, payload, 1000 + seq],
            )
            .expect("insert dwf_event");
        }
    }

    let runs = call_json(
        &channel,
        "conversationWorkflowRunsV4",
        json!({"workspacePath": ws, "sessionId": session_id, "limit": 2}),
    )
    .await;
    let run_list = runs["runs"].as_array().expect("runs array");
    assert_eq!(run_list.len(), 2, "runs: {runs}");
    assert_eq!(run_list[0]["runId"], json!("run-3"));
    assert_eq!(run_list[0]["status"], json!("stopped"));
    assert_eq!(run_list[0]["stopReason"], json!("user"));
    assert_eq!(run_list[0]["label"], json!("Cancelled run"));
    assert_eq!(run_list[0]["resumable"], json!(false));
    assert_eq!(run_list[1]["runId"], json!("run-2"));
    assert_eq!(run_list[1]["status"], json!("errored"));
    assert_eq!(run_list[1]["failureCode"], json!("ProviderStop"));
    assert_eq!(run_list[1]["failureMessage"], json!("provider failed"));
    assert_eq!(run_list[1]["resumedFrom"], json!("run-1"));
    assert_eq!(run_list[1]["label"], json!("world run"));

    let bad_limit = call_raw(
        &channel,
        "conversationWorkflowRunsV4",
        json!({"workspacePath": ws, "sessionId": session_id, "limit": 65}),
    )
    .await
    .expect_err("limit over 64 must fail");
    assert!(bad_limit.contains("limit"), "unexpected: {bad_limit}");

    let events = call_json(
        &channel,
        "conversationWorkflowRunEventsV4",
        json!({"workspacePath": ws, "sessionId": session_id, "runId": "run-1"}),
    )
    .await;
    let list = events["events"].as_array().expect("events array");
    assert_eq!(list.len(), 2);
    assert_eq!(list[0]["sequence"], json!(1));
    assert_eq!(list[0]["type"], json!("run_started"));
    assert_eq!(list[0]["payload"]["runId"], json!("run-1"));
    assert_eq!(list[1]["sequence"], json!(2));
    assert_eq!(events["hasMore"], json!(false));

    let first_page = call_json(
        &channel,
        "conversationWorkflowRunEventsV4",
        json!({"workspacePath": ws, "sessionId": session_id, "runId": "run-1", "limit": 1}),
    )
    .await;
    assert_eq!(first_page["events"].as_array().map(Vec::len), Some(1));
    assert_eq!(first_page["hasMore"], json!(true));

    let after = call_json(
        &channel,
        "conversationWorkflowRunEventsV4",
        json!({
            "workspacePath": ws,
            "sessionId": session_id,
            "runId": "run-1",
            "afterSequence": 1
        }),
    )
    .await;
    let list = after["events"].as_array().expect("events array");
    assert_eq!(list.len(), 1);
    assert_eq!(list[0]["sequence"], json!(2));
    assert_eq!(after["hasMore"], json!(false));

    let wrong_session = call_raw(
        &channel,
        "conversationWorkflowRunEventsV4",
        json!({"workspacePath": ws, "sessionId": "ses-other", "runId": "run-1"}),
    )
    .await
    .expect_err("run belongs to another session");
    assert!(
        wrong_session.contains("Workflow run not found"),
        "unexpected: {wrong_session}"
    );

    let unknown_run = call_json(
        &channel,
        "conversationWorkflowRunEventsV4",
        json!({"workspacePath": ws, "sessionId": session_id, "runId": "run-missing"}),
    )
    .await;
    assert_eq!(unknown_run["events"], json!([]));
    assert_eq!(unknown_run["hasMore"], json!(false));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn workflow_reads_reject_orphan_cross_workspace_and_bound_oversized_payloads() {
    let dir = TestDir::new("g11-workflow-hardening");
    let (_workspace, ws) = workspace_for(&dir);
    let other_workspace = dir.path().join("other-workspace");
    std::fs::create_dir_all(&other_workspace).expect("create other workspace");
    let other_ws = other_workspace.to_string_lossy().to_string();
    let harness = ServiceHarness::new(&dir, None).await;
    let channel = harness.agent();
    let session_id = "ses-g11-workflow-hardening";
    create_session(&channel, &ws, session_id).await;

    let huge_payload = {
        let mut payload = String::with_capacity(8 * 1024 * 1024 + 32);
        payload.push_str(r#"{"blob":""#);
        payload.push_str(&"x".repeat(8 * 1024 * 1024));
        payload.push_str(r#""}"#);
        payload
    };
    let db_path = harness.service.paths().session_db_path();
    {
        let conn = rusqlite::Connection::open(&db_path).expect("open session db");
        let insert_run = |id: &str, parent: Option<&str>| {
            conn.execute(
                "INSERT INTO dwf_run (id, parent_session_id, cwd, name, script_text, script_hash, args_json, tool_call_id, resumed_from, caps_max_concurrency, spent_tokens, status, result_json, failure_json, time_created, time_updated) \
                 VALUES (?1, ?2, ?3, ?4, 'script', 'hash', '{}', NULL, NULL, 2, 0, 'completed', NULL, NULL, 1000, 1000)",
                rusqlite::params![id, parent, ws, format!("Run {id}")],
            )
            .expect("insert dwf_run");
        };
        insert_run("run-cross", Some(session_id));
        insert_run("run-null-parent", None);
        insert_run("run-empty-parent", Some(""));
        insert_run("run-big", Some(session_id));
        insert_run("run-big-only", Some(session_id));

        let insert_event = |run_id: &str, sequence: i64, event_type: &str, payload: &str| {
            conn.execute(
                "INSERT INTO dwf_event (run_id, sequence, type, payload_json, time_created) VALUES (?1, ?2, ?3, ?4, ?5)",
                rusqlite::params![run_id, sequence, event_type, payload, 1000 + sequence],
            )
            .expect("insert dwf_event");
        };
        insert_event("run-cross", 1, "run_started", r#"{"runId":"run-cross"}"#);
        insert_event("run-big", 1, "huge", &huge_payload);
        insert_event("run-big", 2, "after", r#"{"ok":true}"#);
        insert_event("run-big-only", 1, "huge", &huge_payload);
    }

    // Cross-workspace reads are rejected for both runs and run events.
    let cross_runs = call_raw(
        &channel,
        "conversationWorkflowRunsV4",
        json!({"workspacePath": other_ws, "sessionId": session_id}),
    )
    .await
    .expect_err("cross-workspace workflow runs must fail");
    assert!(
        cross_runs.contains("Session not found"),
        "unexpected: {cross_runs}"
    );
    let cross_events = call_raw(
        &channel,
        "conversationWorkflowRunEventsV4",
        json!({
            "workspacePath": other_ws,
            "sessionId": session_id,
            "runId": "run-cross"
        }),
    )
    .await
    .expect_err("cross-workspace workflow events must fail");
    assert!(
        cross_events.contains("Workflow run not found"),
        "unexpected: {cross_events}"
    );

    // Runs without a usable parent_session_id are rejected instead of allowing
    // any sessionId to read them.
    for orphan_run in ["run-null-parent", "run-empty-parent"] {
        let error = call_raw(
            &channel,
            "conversationWorkflowRunEventsV4",
            json!({
                "workspacePath": ws,
                "sessionId": session_id,
                "runId": orphan_run
            }),
        )
        .await
        .expect_err("orphan workflow run must fail");
        assert!(
            error.contains("Workflow run not found"),
            "{orphan_run}: unexpected: {error}"
        );
    }

    // Legitimate same-workspace read still works.
    let legit = call_json(
        &channel,
        "conversationWorkflowRunEventsV4",
        json!({
            "workspacePath": ws,
            "sessionId": session_id,
            "runId": "run-cross"
        }),
    )
    .await;
    assert_eq!(legit["events"].as_array().map(Vec::len), Some(1));
    assert_eq!(legit["events"][0]["type"], json!("run_started"));
    assert_eq!(legit["hasMore"], json!(false));

    // An 8 MiB event is replaced by a bounded placeholder; the response stays
    // well under the 4 MiB page budget and pagination flags remain accurate.
    let big = call_json(
        &channel,
        "conversationWorkflowRunEventsV4",
        json!({
            "workspacePath": ws,
            "sessionId": session_id,
            "runId": "run-big"
        }),
    )
    .await;
    assert!(
        serde_json::to_vec(&big).expect("serialize response").len() <= 4 * 1024 * 1024,
        "response must stay within the 4 MiB budget"
    );
    let events = big["events"].as_array().expect("events array");
    assert_eq!(events.len(), 2, "big: {big}");
    assert_eq!(events[0]["sequence"], json!(1));
    assert_eq!(events[0]["type"], json!("huge"));
    assert_eq!(events[0]["truncated"], json!(true));
    assert_eq!(events[0]["payload"]["truncated"], json!(true));
    assert_eq!(
        events[0]["payload"]["originalBytes"],
        json!(huge_payload.len() as u64)
    );
    assert_eq!(events[1]["sequence"], json!(2));
    assert_eq!(events[1]["type"], json!("after"));
    assert_eq!(events[1]["payload"], json!({"ok": true}));
    assert_eq!(big["hasMore"], json!(false));

    let paged = call_json(
        &channel,
        "conversationWorkflowRunEventsV4",
        json!({
            "workspacePath": ws,
            "sessionId": session_id,
            "runId": "run-big",
            "limit": 1
        }),
    )
    .await;
    assert!(
        serde_json::to_vec(&paged)
            .expect("serialize paged response")
            .len()
            <= 4 * 1024 * 1024
    );
    assert_eq!(paged["events"].as_array().map(Vec::len), Some(1));
    assert_eq!(paged["events"][0]["truncated"], json!(true));
    assert_eq!(paged["hasMore"], json!(true));

    let only_big = call_json(
        &channel,
        "conversationWorkflowRunEventsV4",
        json!({
            "workspacePath": ws,
            "sessionId": session_id,
            "runId": "run-big-only"
        }),
    )
    .await;
    assert!(
        serde_json::to_vec(&only_big)
            .expect("serialize only-big response")
            .len()
            <= 4 * 1024 * 1024
    );
    let events = only_big["events"].as_array().expect("events array");
    assert_eq!(events.len(), 1);
    assert_eq!(events[0]["truncated"], json!(true));
    assert_eq!(only_big["hasMore"], json!(false));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn goal_session_persists_atomically_with_cas_and_stable_updated_at() {
    let dir = TestDir::new("g11-goal-hardening");
    let (_workspace, ws) = workspace_for(&dir);
    let harness = ServiceHarness::new(&dir, None).await;
    let channel = harness.agent();
    let session_id = "ses-g11-goal-hardening";
    create_session(&channel, &ws, session_id).await;

    call_json(
        &channel,
        "goalSession",
        json!({
            "workspacePath": ws,
            "sessionId": session_id,
            "action": "set",
            "objective": "Keep persistence atomic",
        }),
    )
    .await;
    let db_path = harness.service.paths().session_db_path();
    let goal_row = |conn: &rusqlite::Connection| -> (String, i64) {
        conn.query_row(
            "SELECT status, updated_at FROM witcode_agent_goals WHERE session_id = ?1",
            rusqlite::params![session_id],
            |row| Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?)),
        )
        .expect("goal persisted row")
    };
    let (initial_status, initial_updated_at) = {
        let conn = rusqlite::Connection::open(&db_path).expect("open session db");
        goal_row(&conn)
    };
    assert_eq!(initial_status, "active");
    assert!(initial_updated_at > 0);

    // Consecutive show calls never write or reset updatedAt.
    for _ in 0..3 {
        call_json(
            &channel,
            "goalSession",
            json!({"workspacePath": ws, "sessionId": session_id, "action": "show"}),
        )
        .await;
    }
    {
        let conn = rusqlite::Connection::open(&db_path).expect("open session db");
        assert_eq!(goal_row(&conn), ("active".to_string(), initial_updated_at));
    }

    // Simulate a persistence failure: pause must return an error and leave both
    // the snapshot and persisted row untouched.
    {
        let conn = rusqlite::Connection::open(&db_path).expect("open session db");
        conn.execute_batch(
            "CREATE TRIGGER fail_goal_update BEFORE UPDATE ON witcode_agent_goals \
             BEGIN SELECT RAISE(ABORT, 'simulated goal update failure'); END;",
        )
        .expect("create failing trigger");
    }
    let failed_pause = call_raw(
        &channel,
        "goalSession",
        json!({"workspacePath": ws, "sessionId": session_id, "action": "pause"}),
    )
    .await
    .expect_err("persistence failure must be reported");
    assert!(
        failed_pause.contains("persisting goal failed")
            || failed_pause.contains("simulated goal update failure"),
        "unexpected: {failed_pause}"
    );
    let snapshot = harness
        .host
        .v4_runtime
        .snapshot(session_id)
        .await
        .expect("v4 snapshot");
    assert_eq!(
        snapshot.goal.as_ref().expect("goal").status,
        witcode_v4::snapshot::GoalStatus::Active,
        "failed pause must not half-apply to the projection"
    );
    {
        let conn = rusqlite::Connection::open(&db_path).expect("open session db");
        assert_eq!(goal_row(&conn), ("active".to_string(), initial_updated_at));
        conn.execute_batch("DROP TRIGGER fail_goal_update;")
            .expect("drop failing trigger");
    }

    // Successful pause preserves the persisted updatedAt.
    call_json(
        &channel,
        "goalSession",
        json!({"workspacePath": ws, "sessionId": session_id, "action": "pause"}),
    )
    .await;
    {
        let conn = rusqlite::Connection::open(&db_path).expect("open session db");
        assert_eq!(goal_row(&conn), ("paused".to_string(), initial_updated_at));
    }
    call_json(
        &channel,
        "goalSession",
        json!({"workspacePath": ws, "sessionId": session_id, "action": "resume"}),
    )
    .await;
    {
        let conn = rusqlite::Connection::open(&db_path).expect("open session db");
        assert_eq!(goal_row(&conn), ("active".to_string(), initial_updated_at));
    }

    // Two concurrent mutations using the same expectedRevision: exactly one
    // succeeds and the other observes a revision mismatch.
    let revision = harness
        .host
        .v4_runtime
        .snapshot(session_id)
        .await
        .expect("snapshot")
        .revision;
    let channel_a = harness.agent();
    let channel_b = harness.agent();
    let (first, second) = tokio::join!(
        call_raw(
            &channel_a,
            "goalSession",
            json!({
                "workspacePath": ws,
                "sessionId": session_id,
                "action": "pause",
                "expectedRevision": revision
            })
        ),
        call_raw(
            &channel_b,
            "goalSession",
            json!({
                "workspacePath": ws,
                "sessionId": session_id,
                "action": "pause",
                "expectedRevision": revision
            })
        )
    );
    let successes = [first.is_ok(), second.is_ok()]
        .into_iter()
        .filter(|ok| *ok)
        .count();
    assert_eq!(successes, 1, "only one concurrent CAS mutation may win");
    let mismatch = first.err().or_else(|| second.err()).expect("loser error");
    assert!(
        mismatch.contains("expectedRevision mismatch"),
        "unexpected: {mismatch}"
    );
    let snapshot = harness
        .host
        .v4_runtime
        .snapshot(session_id)
        .await
        .expect("snapshot");
    assert_eq!(
        snapshot.goal.as_ref().expect("goal").status,
        witcode_v4::snapshot::GoalStatus::Paused
    );
    {
        let conn = rusqlite::Connection::open(&db_path).expect("open session db");
        assert_eq!(goal_row(&conn), ("paused".to_string(), initial_updated_at));
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn session_read_methods_reject_cross_workspace_sessions() {
    let dir = TestDir::new("g11-cross-workspace-reads");
    let (_workspace, ws) = workspace_for(&dir);
    let other_workspace = dir.path().join("other-workspace");
    std::fs::create_dir_all(&other_workspace).expect("create other workspace");
    let other_ws = other_workspace.to_string_lossy().to_string();
    let harness = ServiceHarness::new(&dir, None).await;
    let channel = harness.agent();
    let session_id = "ses-g11-owned";
    create_session(&channel, &ws, session_id).await;

    for method in [
        "getContextComposition",
        "getTaskTokenUsage",
        "readSessionDebug",
        "listSessionSubagents",
        "conversationWorkflowRunsV4",
    ] {
        let error = call_raw(
            &channel,
            method,
            json!({"workspacePath": other_ws, "sessionId": session_id}),
        )
        .await
        .expect_err("cross-workspace session reads must fail");
        assert!(
            error.contains("Session not found"),
            "{method}: unexpected: {error}"
        );
    }
}
