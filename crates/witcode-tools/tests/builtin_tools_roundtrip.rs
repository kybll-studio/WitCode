//! End-to-end roundtrip tests for the Phase 1 built-in tools running through the
//! real `ToolExecutor`: read/write/edit, glob/grep, bash read-only policy and
//! execution lifecycle, todos and plan-mode transitions.

use async_trait::async_trait;
use serde_json::{json, Value};
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use witcode_tools::permission::broker::PermissionBroker;
use witcode_tools::*;

struct RecordingBroker {
    requests: Mutex<Vec<PermissionBrokerRequest>>,
    allow: bool,
}

impl RecordingBroker {
    fn allow() -> Arc<Self> {
        Arc::new(Self {
            requests: Mutex::new(Vec::new()),
            allow: true,
        })
    }

    fn deny() -> Arc<Self> {
        Arc::new(Self {
            requests: Mutex::new(Vec::new()),
            allow: false,
        })
    }

    fn request_count(&self) -> usize {
        self.requests
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .len()
    }
}

#[async_trait]
impl PermissionBroker for RecordingBroker {
    async fn request_permission(
        &self,
        request: PermissionBrokerRequest,
        _options: PermissionBrokerRequestOptions,
    ) -> Result<PermissionBrokerResult, CoreError> {
        self.requests
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(request.clone());
        if self.allow {
            let mut response = PermissionBrokerResult::allow();
            response.args_hash = Some(request.args_hash.clone());
            Ok(response)
        } else {
            Ok(PermissionBrokerResult::deny("denied by test broker"))
        }
    }
}

fn build_executor(context: ToolContext, broker: Arc<dyn PermissionBroker>) -> ToolExecutor {
    let mut registry = ToolRegistry::new();
    register_builtin_tools(&mut registry);
    let mut options = ToolExecutorOptions::new(context)
        .with_permission_broker(broker)
        .with_permission_service(Arc::new(Mutex::new(
            PermissionService::with_default_config(),
        )));
    options.permission_timeout_ms = Some(5_000);
    ToolExecutor::new(registry, options)
}

fn build_context(dir: &Path, mode: CollaborationMode) -> ToolContext {
    ToolContext::new(dir, dir, "session-roundtrip").with_mode(mode)
}

async fn run(executor: &ToolExecutor, id: &str, name: &str, input: Value) -> ToolExecutionResult {
    executor.execute(ToolCall::new(id, name, input)).await
}

#[tokio::test]
async fn read_write_edit_glob_and_grep_roundtrip() {
    let dir = tempfile::tempdir().unwrap();
    let broker = RecordingBroker::allow();
    let broker_dyn: Arc<dyn PermissionBroker> = broker.clone();
    let executor = build_executor(
        build_context(dir.path(), CollaborationMode::Build),
        broker_dyn,
    );

    // Write (create) a new file in Build mode: goes through the broker.
    let main_path = dir.path().join("src").join("main.rs");
    std::fs::create_dir_all(main_path.parent().unwrap()).unwrap();
    let write = run(
        &executor,
        "write-1",
        "Write",
        json!({
            "file_path": main_path.to_string_lossy(),
            "content": "fn main() {\n    let value = 1;\n}\n"
        }),
    )
    .await;
    assert!(write.success, "write failed: {write:?}");
    let output = write.output.unwrap();
    assert_eq!(output["type"], "create");
    assert_eq!(
        std::fs::read_to_string(&main_path).unwrap(),
        "fn main() {\n    let value = 1;\n}\n"
    );
    assert_eq!(broker.request_count(), 1);
    assert!(!write.model_content.unwrap_or_default().is_empty());

    // Read it back: read-only tool, no broker prompt in Build mode.
    let read = run(
        &executor,
        "read-1",
        "Read",
        json!({"file_path": main_path.to_string_lossy()}),
    )
    .await;
    assert!(read.success, "read failed: {read:?}");
    let read_output = read.output.unwrap();
    assert_eq!(read_output["type"], "text");
    assert!(read_output["content"]
        .as_str()
        .unwrap()
        .contains("let value = 1;"));
    assert_eq!(broker.request_count(), 1);

    // Edit (exact single replacement) after the file has been read in this session.
    let edit = run(
        &executor,
        "edit-1",
        "Edit",
        json!({
            "file_path": main_path.to_string_lossy(),
            "old_string": "let value = 1;",
            "new_string": "let value = 2;"
        }),
    )
    .await;
    assert!(edit.success, "edit failed: {edit:?}");
    let edit_output = edit.output.unwrap();
    assert_eq!(
        edit_output["filePath"],
        main_path.to_string_lossy().as_ref()
    );
    assert_eq!(edit_output["matchStrategy"], "exact");
    assert_eq!(edit_output["replaceAll"], false);
    assert!(!edit_output["structuredPatch"]
        .as_array()
        .unwrap()
        .is_empty());
    assert_eq!(
        std::fs::read_to_string(&main_path).unwrap(),
        "fn main() {\n    let value = 2;\n}\n"
    );
    assert_eq!(broker.request_count(), 2, "Edit asks in Build mode");

    // Edit failure is normalized into the tool_use_error envelope with error code.
    let failing_edit = run(
        &executor,
        "edit-2",
        "Edit",
        json!({
            "file_path": main_path.to_string_lossy(),
            "old_string": "missing text",
            "new_string": "other"
        }),
    )
    .await;
    assert!(!failing_edit.success);
    assert_eq!(failing_edit.error_type(), Some("tool_execution_failed"));
    assert!(failing_edit.error_code().is_some());
    assert!(failing_edit
        .model_content
        .unwrap_or_default()
        .starts_with("<tool_use_error>"));

    // Write (update) after the edit; read state was refreshed so overwrite succeeds.
    let update = run(
        &executor,
        "write-2",
        "Write",
        json!({
            "file_path": main_path.to_string_lossy(),
            "content": "fn main() {\n    let value = 3;\n}\n"
        }),
    )
    .await;
    assert!(update.success, "update failed: {update:?}");
    let update_output = update.output.unwrap();
    assert_eq!(update_output["type"], "update");
    assert!(update_output["originalFile"]
        .as_str()
        .unwrap()
        .contains("let value = 2;"));
    assert!(!update_output["structuredPatch"]
        .as_array()
        .unwrap()
        .is_empty());
    assert_eq!(
        std::fs::read_to_string(&main_path).unwrap(),
        "fn main() {\n    let value = 3;\n}\n"
    );

    // Additional files for glob/grep.
    std::fs::write(
        dir.path().join("src").join("lib.rs"),
        "pub fn helper() {}\n",
    )
    .unwrap();
    std::fs::write(
        dir.path().join("README.md"),
        "the value is documented here\n",
    )
    .unwrap();

    // Glob is read-only and does not hit the broker.
    let broker_before = broker.request_count();
    let glob = run(&executor, "glob-1", "Glob", json!({"pattern": "**/*.rs"})).await;
    assert!(glob.success, "glob failed: {glob:?}");
    let glob_output = glob.output.unwrap();
    assert_eq!(glob_output["truncated"], false);
    let filenames: Vec<String> = glob_output["filenames"]
        .as_array()
        .unwrap()
        .iter()
        .map(|value| value.as_str().unwrap().to_string())
        .collect();
    assert!(
        filenames.iter().any(|name| name.ends_with("src/main.rs")),
        "unexpected glob filenames: {filenames:?}"
    );
    assert!(
        filenames.iter().any(|name| name.ends_with("src/lib.rs")),
        "unexpected glob filenames: {filenames:?}"
    );
    assert_eq!(broker.request_count(), broker_before);

    // Grep content mode finds lines in the Rust file only when filtered by glob.
    let grep = run(
        &executor,
        "grep-1",
        "Grep",
        json!({
            "pattern": "value",
            "output_mode": "content",
            "glob": "*.rs",
            "path": "src"
        }),
    )
    .await;
    assert!(grep.success, "grep failed: {grep:?}");
    let grep_output = grep.output.unwrap();
    assert_eq!(grep_output["mode"], "content");
    let content = grep_output["content"].as_str().unwrap();
    assert!(content.contains("let value = 3;"), "content: {content}");
    assert!(!content.contains("README"), "content: {content}");
    assert!(grep_output["numLines"].as_u64().unwrap() >= 1);
    assert_eq!(broker.request_count(), broker_before);

    // Grep count mode across the workspace.
    let count = run(
        &executor,
        "grep-2",
        "Grep",
        json!({"pattern": "value", "output_mode": "count"}),
    )
    .await;
    assert!(count.success, "grep count failed: {count:?}");
    let count_output = count.output.unwrap();
    let count_content = count_output["content"].as_str().unwrap();
    assert!(
        count_content.contains("README.md:1"),
        "content: {count_content}"
    );
    assert!(count_output["numMatches"].as_u64().unwrap() >= 2);
}

#[tokio::test]
async fn bash_readonly_command_is_allowed_in_build_without_broker() {
    let dir = tempfile::tempdir().unwrap();
    let broker = RecordingBroker::deny();
    let broker_dyn: Arc<dyn PermissionBroker> = broker.clone();
    let executor = build_executor(
        build_context(dir.path(), CollaborationMode::Build),
        broker_dyn,
    );
    let result = run(
        &executor,
        "bash-echo",
        "Bash",
        json!({"command": "echo hello"}),
    )
    .await;
    assert!(result.success, "readonly echo failed: {result:?}");
    let output = result.output.unwrap();
    assert_eq!(output["status"], "completed");
    assert_eq!(output["exitCode"], 0);
    assert_eq!(output["timedOut"], false);
    assert!(
        output["stdout"].as_str().unwrap().contains("hello"),
        "stdout: {output:?}"
    );
    assert!(result.model_content.unwrap_or_default().contains("hello"));
    assert_eq!(broker.request_count(), 0, "readonly Bash must not prompt");
}

#[tokio::test]
async fn bash_write_redirect_is_denied_in_plan_and_when_broker_denies_in_build() {
    let dir = tempfile::tempdir().unwrap();
    let out_file = dir.path().join("out.txt");
    let command = "echo hi > out.txt";

    // Plan mode: static plan policy denies before the broker is consulted.
    let broker = RecordingBroker::allow();
    let broker_dyn: Arc<dyn PermissionBroker> = broker.clone();
    let executor = build_executor(
        build_context(dir.path(), CollaborationMode::Plan),
        broker_dyn,
    );
    let result = run(&executor, "bash-plan", "Bash", json!({"command": command})).await;
    assert!(!result.success, "plan mode must deny redirect: {result:?}");
    assert_eq!(result.error_type(), Some("permission_denied"));
    assert_eq!(broker.request_count(), 0);
    assert!(!out_file.exists());

    // Build mode with a denying broker: asks, then fails closed.
    let broker = RecordingBroker::deny();
    let broker_dyn: Arc<dyn PermissionBroker> = broker.clone();
    let executor = build_executor(
        build_context(dir.path(), CollaborationMode::Build),
        broker_dyn,
    );
    let result = run(
        &executor,
        "bash-build-deny",
        "Bash",
        json!({"command": command}),
    )
    .await;
    assert!(!result.success, "build deny must block: {result:?}");
    assert_eq!(result.error_type(), Some("permission_denied"));
    assert_eq!(broker.request_count(), 1);
    assert_eq!(
        broker.requests.lock().unwrap()[0].rule_id,
        "mode.build.highRisk"
    );
    assert!(!out_file.exists());
}

#[tokio::test]
async fn bash_nonzero_exit_and_background_rejection() {
    let dir = tempfile::tempdir().unwrap();
    let broker = RecordingBroker::allow();
    let broker_dyn: Arc<dyn PermissionBroker> = broker.clone();
    let executor = build_executor(
        build_context(dir.path(), CollaborationMode::Yolo),
        broker_dyn,
    );
    let result = run(&executor, "bash-exit", "Bash", json!({"command": "exit 3"})).await;
    assert!(
        result.success,
        "non-zero exit is a completed tool call: {result:?}"
    );
    assert_eq!(
        result.model_content.as_deref(),
        Some("<exit_code>3</exit_code>"),
        "non-zero exit must surface the exit code in visible output"
    );
    let output = result.output.unwrap();
    assert_eq!(output["status"], "failed");
    assert_eq!(output["exitCode"], 3);
    assert_eq!(output["timedOut"], false);

    let background = run(
        &executor,
        "bash-bg",
        "Bash",
        json!({"command": "echo hi", "run_in_background": true}),
    )
    .await;
    assert!(!background.success);
    let model = background.model_content.unwrap_or_default();
    assert!(model.starts_with("<tool_use_error>"), "model: {model}");
    assert!(
        model.contains("ExecutionPort does not support the Bash background lifecycle"),
        "model: {model}"
    );
}

#[tokio::test]
async fn bash_timeout_reports_timed_out_status_and_honors_call_timeout() {
    let dir = tempfile::tempdir().unwrap();
    let broker = RecordingBroker::allow();
    let broker_dyn: Arc<dyn PermissionBroker> = broker.clone();
    let executor = build_executor(
        build_context(dir.path(), CollaborationMode::Yolo),
        broker_dyn,
    );
    let started = Instant::now();
    let result = run(
        &executor,
        "bash-timeout",
        "Bash",
        json!({"command": "sleep 5", "timeout": 300}),
    )
    .await;
    let elapsed = started.elapsed();
    assert!(
        result.success,
        "timeout produces a structured Bash output: {result:?}"
    );
    assert!(
        result
            .model_content
            .as_deref()
            .unwrap_or_default()
            .contains("timed out"),
        "timeout reason must stay visible: {result:?}"
    );
    let output = result.output.unwrap();
    assert_eq!(output["status"], "timed_out");
    assert_eq!(output["timedOut"], true);
    assert_eq!(output["exitCode"], Value::Null);
    assert!(
        output["stderr"]
            .as_str()
            .unwrap_or("")
            .contains("timed out"),
        "stderr: {output:?}"
    );
    assert!(
        elapsed < Duration::from_secs(4),
        "timeout must terminate the process promptly, took {elapsed:?}"
    );
}

#[tokio::test]
async fn bash_cancellation_stops_long_command() {
    let dir = tempfile::tempdir().unwrap();
    let broker = RecordingBroker::allow();
    let broker_dyn: Arc<dyn PermissionBroker> = broker.clone();
    let cancel = CancelToken::new();
    let context = build_context(dir.path(), CollaborationMode::Yolo).with_cancel(cancel.clone());
    let executor = Arc::new(build_executor(context, broker_dyn));
    let run_task = {
        let executor = executor.clone();
        tokio::spawn(async move {
            run(
                &executor,
                "bash-cancel",
                "Bash",
                json!({"command": "sleep 5", "timeout": 20000}),
            )
            .await
        })
    };
    tokio::time::sleep(Duration::from_millis(100)).await;
    cancel.cancel();
    let started = Instant::now();
    let result = tokio::time::timeout(Duration::from_secs(4), run_task)
        .await
        .expect("cancellation should stop Bash promptly")
        .unwrap();
    assert!(started.elapsed() < Duration::from_secs(3));
    if result.success {
        let output = result.output.unwrap();
        assert_eq!(output["status"], "cancelled");
        assert_eq!(output["cancelled"], true);
    } else {
        assert_eq!(result.error_type(), Some("tool_cancelled"));
    }
}

#[tokio::test]
async fn todo_write_and_read_roundtrip_through_executor() {
    let dir = tempfile::tempdir().unwrap();
    let state = Arc::new(InMemorySessionState::default());
    let broker = RecordingBroker::deny();
    let broker_dyn: Arc<dyn PermissionBroker> = broker.clone();
    let context =
        build_context(dir.path(), CollaborationMode::Build).with_session_store(state.clone());
    let executor = build_executor(context, broker_dyn);

    let empty = run(&executor, "todo-read-1", "TodoRead", json!({})).await;
    assert!(empty.success, "todo read failed: {empty:?}");
    assert_eq!(empty.output.unwrap()["todos"], json!([]));

    let written = run(
        &executor,
        "todo-write-1",
        "TodoWrite",
        json!({"todos": [
            {"content": "first", "status": "in_progress", "priority": "high"},
            {"content": "second", "status": "pending", "priority": "low"}
        ]}),
    )
    .await;
    assert!(written.success, "todo write failed: {written:?}");
    let write_output = written.output.unwrap();
    assert_eq!(write_output["oldTodos"], json!([]));
    assert_eq!(write_output["summary"]["total"], 2);
    assert_eq!(write_output["summary"]["inProgress"], 1);
    assert_eq!(write_output["summary"]["pending"], 1);

    let read = run(&executor, "todo-read-2", "TodoRead", json!({})).await;
    assert!(read.success, "todo read failed: {read:?}");
    let todos = read.output.unwrap()["todos"].clone();
    assert_eq!(todos.as_array().unwrap().len(), 2);
    assert_eq!(todos[0]["content"], "first");
    assert_eq!(todos[0]["status"], "in_progress");
    assert_eq!(todos[0]["priority"], "high");
    assert_eq!(state.read_todos("session-roundtrip").unwrap().len(), 2);
    assert_eq!(broker.request_count(), 0, "todo tools are session-local");

    // Invalid todo item is rejected before touching state.
    let invalid = run(
        &executor,
        "todo-write-2",
        "TodoWrite",
        json!({"todos": [{"content": "x", "status": "bogus", "priority": "high"}]}),
    )
    .await;
    assert!(!invalid.success);
    assert_eq!(state.read_todos("session-roundtrip").unwrap().len(), 2);
}

#[tokio::test]
async fn enter_and_exit_plan_mode_roundtrip_through_executor() {
    let dir = tempfile::tempdir().unwrap();
    let state = Arc::new(InMemorySessionState::new(CollaborationMode::Build));
    let broker = RecordingBroker::deny();
    let broker_dyn: Arc<dyn PermissionBroker> = broker.clone();
    let context =
        build_context(dir.path(), CollaborationMode::Build).with_session_mode_port(state.clone());
    let executor = build_executor(context, broker_dyn);

    // Exiting plan mode while not in plan mode is denied by policy before the broker.
    let early_exit = run(
        &executor,
        "exit-early",
        "ExitPlanMode",
        json!({"plan": "not yet"}),
    )
    .await;
    assert!(
        !early_exit.success,
        "exit outside plan mode: {early_exit:?}"
    );
    assert_eq!(early_exit.error_type(), Some("permission_denied"));
    assert_eq!(broker.request_count(), 0);
    assert_eq!(state.get_mode(), CollaborationMode::Build);

    // EnterPlanMode is allowed without prompting.
    let entered = run(&executor, "enter-1", "EnterPlanMode", json!({})).await;
    assert!(entered.success, "enter plan failed: {entered:?}");
    let entered_output = entered.output.unwrap();
    assert_eq!(entered_output["mode"], "plan");
    assert_eq!(entered_output["previousMode"], "build");
    assert_eq!(state.get_mode(), CollaborationMode::Plan);

    // While in plan mode, writes are denied by plan policy (broker not consulted).
    let denied_write = run(
        &executor,
        "write-in-plan",
        "Write",
        json!({"file_path": dir.path().join("blocked.txt").to_string_lossy(), "content": "x"}),
    )
    .await;
    assert!(!denied_write.success);
    assert_eq!(denied_write.error_type(), Some("permission_denied"));
    assert!(!dir.path().join("blocked.txt").exists());
    assert_eq!(broker.request_count(), 0);

    // ExitPlanMode requires approval and the broker denies by default -> no transition.
    let denied_exit = run(
        &executor,
        "exit-denied",
        "ExitPlanMode",
        json!({"plan": "implement feature"}),
    )
    .await;
    assert!(!denied_exit.success);
    assert_eq!(denied_exit.error_type(), Some("permission_denied"));
    assert_eq!(broker.request_count(), 1);
    assert_eq!(state.get_mode(), CollaborationMode::Plan);

    // With an approving broker the transition happens and mode returns to Build.
    let broker = RecordingBroker::allow();
    let broker_dyn: Arc<dyn PermissionBroker> = broker.clone();
    let executor = build_executor(
        build_context(dir.path(), CollaborationMode::Build).with_session_mode_port(state.clone()),
        broker_dyn,
    );
    let exited = run(
        &executor,
        "exit-approved",
        "ExitPlanMode",
        json!({
            "plan": "implement feature",
            "allowedPrompts": [{"tool": "Bash", "prompt": "run tests"}]
        }),
    )
    .await;
    assert!(exited.success, "exit plan failed: {exited:?}");
    let exited_output = exited.output.unwrap();
    assert_eq!(exited_output["mode"], "build");
    assert_eq!(exited_output["previousMode"], "plan");
    assert_eq!(exited_output["plan"], "implement feature");
    assert_eq!(exited_output["allowedPrompts"][0]["tool"], "Bash");
    assert_eq!(state.get_mode(), CollaborationMode::Build);
    assert_eq!(broker.request_count(), 1);
    assert_eq!(broker.requests.lock().unwrap()[0].tool_name, "ExitPlanMode");
}
