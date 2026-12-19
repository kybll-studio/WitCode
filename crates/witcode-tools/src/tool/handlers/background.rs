//! TaskOutput / TaskStop (legacy aliases KillShell, KillBash) handlers backed by
//! the real tokio background task registry.

use std::sync::Arc;

use async_trait::async_trait;
use serde_json::{json, Value};

use crate::error::ToolError;
use crate::tool::background::{BackgroundTaskManager, BackgroundTaskSnapshot, StopTaskError};
use crate::tool::context::ToolContext;
use crate::tool::spec::{ToolHandler, ToolSpec, ToolTimeoutPolicy};
use crate::types::{RiskLevel, SideEffectScope, ToolMetadata, ToolPermissionPatternSource};

use super::support::{
    check_allowed_fields, configuration_error, handler_failure, with_timeout, PermBuilder,
};

pub const TASK_OUTPUT_TOOL_NAME: &str = "TaskOutput";
pub const TASK_OUTPUT_ALIASES: [&str; 4] = [
    "AgentOutputTool",
    "BashOutputTool",
    "AgentOutput",
    "BashOutput",
];
pub const TASK_STOP_TOOL_NAME: &str = "TaskStop";
pub const TASK_STOP_ALIASES: [&str; 2] = ["KillShell", "KillBash"];

const TASK_OUTPUT_DEFAULT_TIMEOUT_MS: u64 = 30_000;
const TASK_OUTPUT_MAX_TIMEOUT_MS: u64 = 600_000;

fn parse_semantic_bool(value: &Value) -> Option<bool> {
    match value {
        Value::Bool(value) => Some(*value),
        Value::String(text) => match text.trim().to_ascii_lowercase().as_str() {
            "true" => Some(true),
            "false" => Some(false),
            _ => None,
        },
        _ => None,
    }
}

fn parse_task_output_input(input: &Value) -> Result<(String, bool, u64), String> {
    check_allowed_fields(input, &["task_id", "block", "timeout"])?;
    let object = input.as_object().expect("checked object");
    let task_id = match object.get("task_id") {
        Some(Value::String(value)) => value.clone(),
        Some(_) => return Err("`task_id` must be a string".to_string()),
        None => return Err("`task_id` is required".to_string()),
    };
    let block = match object.get("block") {
        None | Some(Value::Null) => true,
        Some(value) => {
            parse_semantic_bool(value).ok_or_else(|| "`block` must be a boolean".to_string())?
        }
    };
    let timeout = match object.get("timeout") {
        None | Some(Value::Null) => TASK_OUTPUT_DEFAULT_TIMEOUT_MS,
        Some(Value::Number(number)) => number
            .as_f64()
            .filter(|value| value.is_finite() && *value >= 0.0)
            .map(|value| value.min(TASK_OUTPUT_MAX_TIMEOUT_MS as f64) as u64)
            .ok_or_else(|| "`timeout` must be a non-negative number".to_string())?,
        Some(Value::String(text)) => text
            .trim()
            .parse::<f64>()
            .ok()
            .filter(|value| value.is_finite() && *value >= 0.0)
            .map(|value| value.min(TASK_OUTPUT_MAX_TIMEOUT_MS as f64) as u64)
            .ok_or_else(|| "`timeout` must be a non-negative number".to_string())?,
        Some(_) => return Err("`timeout` must be a number".to_string()),
    };
    Ok((task_id, block, timeout))
}

fn validate_task_output_input(input: &Value) -> Result<(), ToolError> {
    let (task_id, _, _) =
        parse_task_output_input(input).map_err(|message| handler_failure(1, message))?;
    if task_id.trim().is_empty() {
        return Err(handler_failure(1, "Task ID is required"));
    }
    Ok(())
}

fn project_task(snapshot: &BackgroundTaskSnapshot) -> Value {
    let mut object = serde_json::Map::new();
    object.insert("task_id".into(), json!(snapshot.task_id));
    object.insert("task_type".into(), json!(snapshot.task_type));
    object.insert("status".into(), json!(snapshot.status));
    object.insert("description".into(), json!(snapshot.description));
    object.insert("output".into(), json!(snapshot.output));
    object.insert(
        "exitCode".into(),
        match snapshot.exit_code {
            Some(code) => json!(code),
            None => Value::Null,
        },
    );
    if let Some(error) = &snapshot.error {
        object.insert("error".into(), json!(error));
    }
    Value::Object(object)
}

fn task_output_result(retrieval_status: &str, task: Option<Value>) -> Value {
    json!({
        "retrieval_status": retrieval_status,
        "task": task.unwrap_or(Value::Null),
    })
}

fn background_manager(
    context: &ToolContext,
    tool_name: &str,
) -> Result<Arc<BackgroundTaskManager>, ToolError> {
    context.ports.background_tasks.clone().ok_or_else(|| {
        configuration_error(format!(
            "Background task registry is not configured for {tool_name}"
        ))
    })
}

pub struct TaskOutputHandler;

#[async_trait]
impl ToolHandler for TaskOutputHandler {
    async fn handle(&self, input: Value, context: &ToolContext) -> Result<Value, ToolError> {
        let (task_id, block, timeout_ms) =
            parse_task_output_input(&input).map_err(|message| handler_failure(1, message))?;
        if task_id.trim().is_empty() {
            return Err(handler_failure(1, "Task ID is required"));
        }
        let manager = background_manager(context, TASK_OUTPUT_TOOL_NAME)?;
        let Some(initial) = manager.snapshot(&task_id) else {
            return Err(handler_failure(
                2,
                format!("No task found with ID: {task_id}"),
            ));
        };
        if !block {
            if initial.finished {
                return Ok(task_output_result("success", Some(project_task(&initial))));
            }
            return Ok(task_output_result(
                "not_ready",
                Some(project_task(&initial)),
            ));
        }
        let Some(snapshot) = manager
            .wait_for_task(&task_id, timeout_ms, &context.cancel)
            .await
        else {
            return Ok(task_output_result("timeout", None));
        };
        if snapshot.finished {
            Ok(task_output_result("success", Some(project_task(&snapshot))))
        } else {
            Ok(task_output_result("timeout", Some(project_task(&snapshot))))
        }
    }
}

pub fn format_task_output_model_content(output: &Value) -> String {
    let retrieval_status = output
        .get("retrieval_status")
        .and_then(Value::as_str)
        .unwrap_or("unknown");
    let mut blocks = vec![format!(
        "<retrieval_status>{retrieval_status}</retrieval_status>"
    )];
    if let Some(task) = output.get("task").filter(|task| task.is_object()) {
        let task_id = task.get("task_id").and_then(Value::as_str).unwrap_or("");
        let task_type = task.get("task_type").and_then(Value::as_str).unwrap_or("");
        let status = task.get("status").and_then(Value::as_str).unwrap_or("");
        blocks.push(format!("<task_id>{task_id}</task_id>"));
        blocks.push(format!("<task_type>{task_type}</task_type>"));
        blocks.push(format!("<status>{status}</status>"));
        if let Some(exit_code) = task.get("exitCode").and_then(Value::as_i64) {
            blocks.push(format!("<exit_code>{exit_code}</exit_code>"));
        }
        let task_output = task.get("output").and_then(Value::as_str).unwrap_or("");
        if !task_output.trim().is_empty() {
            blocks.push(format!("<output>\n{}\n</output>", task_output.trim_end()));
        }
        if let Some(error) = task
            .get("error")
            .and_then(Value::as_str)
            .filter(|value| !value.is_empty())
        {
            blocks.push(format!("<error>{error}</error>"));
        }
    }
    blocks.join("\n\n")
}

fn validate_task_output(input: &Value) -> Result<(), crate::error::ToolHandlerFailure> {
    validate_task_output_input(input).map_err(|error| match error {
        ToolError::HandlerFailure(failure) => failure,
        ToolError::Core(core) => crate::error::ToolHandlerFailure::new(1, core.message),
    })
}

pub fn create_task_output_tool_spec() -> ToolSpec {
    let metadata = ToolMetadata::new(
        TASK_OUTPUT_TOOL_NAME,
        true,
        false,
        true,
        SideEffectScope::None,
        RiskLevel::Low,
        false,
    )
    .description("DEPRECATED: Background tasks return their output file path in the tool result, and you receive a <task-notification> with the same path when the task completes.\n- For bash tasks: prefer using the Read tool on that output file path — it contains stdout/stderr.\n- For local_agent tasks: use the Agent tool result directly. Do NOT Read the .output file — it is a symlink to the full subagent conversation transcript (JSONL) and will overflow your context window.\n- For remote_agent tasks: prefer using the Read tool on the output file path — it contains the streamed remote session output (same as bash).\n\n- Retrieves output from a running or completed task (background shell, agent, or remote session)\n- Takes a task_id parameter identifying the task\n- Returns the task output along with status information\n- Use block=true (default) to wait for task completion\n- Use block=false for non-blocking check of current status\n- Task IDs can be found using the /tasks command\n- Works with all task types: background shells, async agents, and remote sessions")
    .should_defer(true)
    .search_hint("read output/logs from a background task")
    .max_output_bytes(400_000);
    let permission = PermBuilder::new(
        "taskOutput",
        "TaskOutput reads a background task from the current runtime",
    )
    .risk(RiskLevel::Low)
    .scope(SideEffectScope::None)
    .needs_approval(false)
    .patterns(&[
        ToolPermissionPatternSource::ToolName,
        ToolPermissionPatternSource::Input,
    ])
    .allow_patterns(&[ToolPermissionPatternSource::ToolName])
    .build();
    let schema = json!({
        "type": "object",
        "properties": {
            "task_id": {"type": "string", "description": "The task ID to get output from"},
            "block": {
                "anyOf": [{"type": "boolean"}, {"type": "string"}],
                "description": "Whether to wait for completion"
            },
            "timeout": {
                "type": "number",
                "minimum": 0,
                "maximum": TASK_OUTPUT_MAX_TIMEOUT_MS,
                "description": "Max wait time in ms"
            }
        },
        "required": ["task_id"],
        "additionalProperties": false
    });
    let mut spec = ToolSpec::new(
        metadata,
        "read output/logs from a background task",
        permission,
        Arc::new(TaskOutputHandler),
        schema,
    );
    spec.aliases = TASK_OUTPUT_ALIASES
        .iter()
        .map(|alias| alias.to_string())
        .collect();
    spec.timeout = ToolTimeoutPolicy::None;
    spec.validate_input = Some(Arc::new(|input, _ctx| validate_task_output(input)));
    spec.format_model_content = Some(Arc::new(format_task_output_model_content));
    spec
}

fn parse_task_stop_input(input: &Value) -> Result<String, String> {
    check_allowed_fields(input, &["task_id", "shell_id"])?;
    let object = input.as_object().expect("checked object");
    for key in ["task_id", "shell_id"] {
        if let Some(value) = object.get(key) {
            if !value.is_string() && !value.is_null() {
                return Err(format!("`{key}` must be a string"));
            }
        }
    }
    let task_id = object
        .get("task_id")
        .and_then(Value::as_str)
        .or_else(|| object.get("shell_id").and_then(Value::as_str))
        .unwrap_or("");
    if task_id.trim().is_empty() {
        return Err("Missing required parameter: task_id".to_string());
    }
    Ok(task_id.to_string())
}

pub struct TaskStopHandler;

#[async_trait]
impl ToolHandler for TaskStopHandler {
    async fn handle(&self, input: Value, context: &ToolContext) -> Result<Value, ToolError> {
        let task_id =
            parse_task_stop_input(&input).map_err(|message| handler_failure(1, message))?;
        let manager = background_manager(context, TASK_STOP_TOOL_NAME)?;
        match manager.stop_task(&task_id) {
            Ok(snapshot) => {
                let task_type = if snapshot.task_type.is_empty() {
                    "background_task".to_string()
                } else {
                    snapshot.task_type.clone()
                };
                let command = snapshot
                    .command
                    .clone()
                    .unwrap_or_else(|| task_type.clone());
                let mut output = json!({
                    "message": format!("Successfully stopped task: {task_id} ({command})"),
                    "task_id": task_id,
                    "task_type": task_type,
                });
                if let Some(command) = snapshot.command {
                    output["command"] = json!(command);
                }
                Ok(output)
            }
            Err(StopTaskError::NotFound) => Err(handler_failure(
                1,
                format!(
                    "No task found with ID: {task_id}. This lookup failure does not mean the task has completed or stopped; use the full task_id returned when the task started to stop it."
                ),
            )),
            Err(StopTaskError::NotRunning(status)) => Err(handler_failure(
                3,
                format!("Task {task_id} is not running (status: {status})"),
            )),
        }
    }
}

fn validate_task_stop_input(input: &Value) -> Result<(), ToolError> {
    parse_task_stop_input(input)
        .map(|_| ())
        .map_err(|message| handler_failure(1, message))
}

fn validate_task_stop(input: &Value) -> Result<(), crate::error::ToolHandlerFailure> {
    validate_task_stop_input(input).map_err(|error| match error {
        ToolError::HandlerFailure(failure) => failure,
        ToolError::Core(core) => crate::error::ToolHandlerFailure::new(1, core.message),
    })
}

pub fn create_task_stop_tool_spec() -> ToolSpec {
    let metadata = ToolMetadata::new(
        TASK_STOP_TOOL_NAME,
        false,
        false,
        true,
        SideEffectScope::Session,
        RiskLevel::Low,
        false,
    )
    .description("\n- Stops a running background task by its ID\n- Takes a task_id parameter identifying the task to stop\n- Returns a success or failure status\n- Use this tool when you need to terminate a long-running task\n")
    .should_defer(true)
    .search_hint("kill a running background task")
    .timeout_ms(10_000)
    .max_output_bytes(100_000);
    let permission = PermBuilder::new(
        "backgroundTask.stop",
        "TaskStop stops a running background task in the current runtime",
    )
    .risk(RiskLevel::Low)
    .scope(SideEffectScope::Session)
    .needs_approval(false)
    .patterns(&[
        ToolPermissionPatternSource::ToolName,
        ToolPermissionPatternSource::Input,
    ])
    .allow_patterns(&[ToolPermissionPatternSource::ToolName])
    .build();
    let schema = json!({
        "type": "object",
        "properties": {
            "task_id": {"type": "string", "description": "The ID of the background task to stop"},
            "shell_id": {"type": "string", "description": "Deprecated: use task_id instead"}
        },
        "additionalProperties": false
    });
    let mut spec = with_timeout(
        ToolSpec::new(
            metadata,
            "Stop a running background task by ID",
            permission,
            Arc::new(TaskStopHandler),
            schema,
        ),
        10_000,
        Some(10_000),
    );
    spec.aliases = TASK_STOP_ALIASES
        .iter()
        .map(|alias| alias.to_string())
        .collect();
    spec.validate_input = Some(Arc::new(|input, _ctx| validate_task_stop(input)));
    spec.format_model_content = Some(Arc::new(|output| {
        serde_json::to_string(output).unwrap_or_else(|_| "{}".to_string())
    }));
    spec
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tool::background::BackgroundCommandSpec;
    use crate::tool::ports::ToolPorts;

    fn test_command(program: &str, args: &[&str]) -> BackgroundCommandSpec {
        let dir = std::env::temp_dir();
        BackgroundCommandSpec {
            program: program.to_string(),
            args: args.iter().map(|arg| arg.to_string()).collect(),
            working_directory: dir,
            env: Vec::new(),
            command: format!("{program} {}", args.join(" ")),
            description: Some("test task".to_string()),
            task_type: "bash".to_string(),
            session_id: Some("session-bg".to_string()),
        }
    }

    fn manager_context(dir: &std::path::Path) -> (Arc<BackgroundTaskManager>, ToolContext) {
        let manager = Arc::new(BackgroundTaskManager::new());
        let ctx = ToolContext::new(dir, dir, "session-bg").with_ports(ToolPorts {
            background_tasks: Some(manager.clone()),
            ..Default::default()
        });
        (manager, ctx)
    }

    #[tokio::test]
    async fn task_output_reads_completed_background_command() {
        let dir = tempfile::tempdir().unwrap();
        let (_manager, ctx) = manager_context(dir.path());
        let manager = ctx.ports.background_tasks.clone().unwrap();
        #[cfg(windows)]
        let spec = test_command("cmd", &["/C", "echo", "hello-background"]);
        #[cfg(not(windows))]
        let spec = test_command("sh", &["-c", "echo hello-background"]);
        let spawned = manager.spawn_command(spec).unwrap();
        let output = TaskOutputHandler
            .handle(
                json!({"task_id": spawned.task_id, "block": true, "timeout": 5000}),
                &ctx,
            )
            .await
            .unwrap();
        assert_eq!(output["retrieval_status"], "success");
        assert_eq!(output["task"]["status"], "completed");
        assert!(output["task"]["output"]
            .as_str()
            .unwrap()
            .contains("hello-background"));
        let formatted = format_task_output_model_content(&output);
        assert!(formatted.contains("<retrieval_status>success</retrieval_status>"));
        assert!(formatted.contains("<output>"));
        assert_real_task_output(&output);
    }

    fn assert_real_task_output(output: &Value) {
        assert!(output["task"]["task_id"]
            .as_str()
            .unwrap()
            .starts_with("bash_"));
    }

    #[tokio::test]
    async fn task_output_unknown_task_and_not_ready() {
        let dir = tempfile::tempdir().unwrap();
        let (_manager, ctx) = manager_context(dir.path());
        let error = TaskOutputHandler
            .handle(json!({"task_id": "missing"}), &ctx)
            .await
            .unwrap_err();
        match error {
            ToolError::HandlerFailure(failure) => {
                assert_eq!(failure.error_code, 2);
                assert!(failure.message.contains("No task found with ID: missing"));
            }
            other => panic!("unexpected {other:?}"),
        }
        let ctx_without_manager = ToolContext::new(dir.path(), dir.path(), "session-bg");
        let error = TaskOutputHandler
            .handle(json!({"task_id": "x"}), &ctx_without_manager)
            .await
            .unwrap_err();
        assert!(matches!(error, ToolError::Core(_)));
    }

    #[tokio::test]
    async fn task_stop_kills_running_background_command() {
        let dir = tempfile::tempdir().unwrap();
        let (manager, ctx) = manager_context(dir.path());
        #[cfg(windows)]
        let spec = test_command("ping", &["-n", "20", "127.0.0.1"]);
        #[cfg(not(windows))]
        let spec = test_command("sleep", &["20"]);
        let spawned = manager.spawn_command(spec).unwrap();
        let output = TaskStopHandler
            .handle(json!({"task_id": spawned.task_id}), &ctx)
            .await
            .unwrap();
        assert!(output["message"]
            .as_str()
            .unwrap()
            .contains("Successfully stopped task"));
        assert_eq!(output["task_id"], spawned.task_id);
        let snapshot = manager
            .wait_for_task(&spawned.task_id, 3000, &ctx.cancel)
            .await
            .unwrap();
        assert!(snapshot.finished);
        assert_eq!(snapshot.status, "stopped");

        let error = TaskStopHandler
            .handle(json!({"task_id": spawned.task_id}), &ctx)
            .await
            .unwrap_err();
        match error {
            ToolError::HandlerFailure(failure) => assert_eq!(failure.error_code, 3),
            other => panic!("unexpected {other:?}"),
        }
        let error = TaskStopHandler
            .handle(json!({"task_id": "missing"}), &ctx)
            .await
            .unwrap_err();
        match error {
            ToolError::HandlerFailure(failure) => assert_eq!(failure.error_code, 1),
            other => panic!("unexpected {other:?}"),
        }
    }

    #[tokio::test]
    async fn background_output_log_is_appended_and_bounded() {
        let dir = tempfile::tempdir().unwrap();
        let (_manager, ctx) = manager_context(dir.path());
        let manager = ctx.ports.background_tasks.clone().unwrap();
        #[cfg(windows)]
        let spec = test_command("cmd", &["/C", "for /L %i in (1,1,2000) do @echo line-%i"]);
        #[cfg(not(windows))]
        let spec = test_command(
            "sh",
            &[
                "-c",
                "i=1; while [ $i -le 2000 ]; do echo line-$i; i=$((i+1)); done",
            ],
        );
        let spawned = manager.spawn_command(spec).unwrap();
        let snapshot = manager
            .wait_for_task(&spawned.task_id, 15_000, &ctx.cancel)
            .await
            .expect("task snapshot");
        assert!(snapshot.finished, "task should finish: {snapshot:?}");
        let log_path = std::path::PathBuf::from(&snapshot.output_path);
        let bytes = std::fs::read(&log_path).expect("read background output log");
        assert!(
            bytes.len() <= crate::tool::background::MAX_BACKGROUND_OUTPUT_BYTES,
            "log grew past the per-stream cap: {}",
            bytes.len()
        );
        let text = String::from_utf8_lossy(&bytes);
        assert!(text.contains("line-1"), "log start missing: {text:.120}");
        assert!(text.contains("line-2000"), "log tail missing: {text:.120}");
        assert!(snapshot.output.contains("line-1"));
        assert_eq!(
            bytes,
            snapshot.output.as_bytes(),
            "single-stream log should match snapshot output bytes"
        );
        let _ = std::fs::remove_file(&log_path);
    }

    #[tokio::test]
    async fn background_output_log_bounds_dual_stream_high_volume() {
        let dir = tempfile::tempdir().unwrap();
        let manager = Arc::new(BackgroundTaskManager::with_output_dir(
            dir.path().join("logs"),
        ));
        let cancel = crate::tool::cancel::CancelToken::new();
        #[cfg(windows)]
        let spec = test_command(
            "powershell",
            &[
                "-NoProfile",
                "-NonInteractive",
                "-Command",
                "$o=[Console]::OpenStandardOutput();$e=[Console]::OpenStandardError();$b=[Text.Encoding]::ASCII.GetBytes(('O'*4096));for($i=0;$i -lt 400;$i++){$o.Write($b,0,$b.Length);$e.Write($b,0,$b.Length)};$o.Flush();$e.Flush()",
            ],
        );
        #[cfg(not(windows))]
        let spec = test_command(
            "sh",
            &[
                "-c",
                "yes \"out-0123456789-abcdefghijklmnopqrstuvwxyz\" | head -c 1600000 & yes \"err-0123456789-abcdefghijklmnopqrstuvwxyz\" | head -c 1600000 >&2; wait",
            ],
        );
        let spawned = manager.spawn_command(spec).unwrap();
        let snapshot = manager
            .wait_for_task(&spawned.task_id, 60_000, &cancel)
            .await
            .expect("task snapshot");
        assert!(snapshot.finished, "task should finish: {snapshot:?}");
        let bytes = std::fs::read(&snapshot.output_path).expect("read background output log");
        assert!(
            bytes.len() <= crate::tool::background::MAX_BACKGROUND_OUTPUT_BYTES,
            "combined dual-stream log exceeded the shared budget: {}",
            bytes.len()
        );
        assert!(
            bytes.len() >= crate::tool::background::MAX_BACKGROUND_OUTPUT_BYTES - 8,
            "dual-stream log should use the shared budget, got {}",
            bytes.len()
        );
        std::str::from_utf8(&bytes).expect("dual-stream log must stay valid UTF-8");
        let _ = std::fs::remove_file(&snapshot.output_path);
    }

    #[test]
    fn task_output_and_stop_specs_match_metadata() {
        let output_spec = create_task_output_tool_spec();
        assert_eq!(output_spec.metadata.name, "TaskOutput");
        assert!(output_spec.metadata.read_only);
        assert_eq!(
            output_spec.aliases,
            TASK_OUTPUT_ALIASES
                .iter()
                .map(|alias| alias.to_string())
                .collect::<Vec<_>>()
        );
        let stop_spec = create_task_stop_tool_spec();
        assert_eq!(stop_spec.metadata.name, "TaskStop");
        assert!(!stop_spec.metadata.read_only);
        assert_eq!(
            stop_spec.aliases,
            TASK_STOP_ALIASES
                .iter()
                .map(|alias| alias.to_string())
                .collect::<Vec<_>>()
        );
    }
}
