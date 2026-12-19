//! Workflow-actor and control tools: `submit_result`, `escalate`,
//! `DeferredToolCall` and `js` (Node REPL bridge).

use std::sync::Arc;

use async_trait::async_trait;
use serde_json::{json, Value};

use crate::error::{CoreError, ToolError};
use crate::tool::context::ToolContext;
use crate::tool::ports::{NodeReplRequest, SubmitOutcome};
use crate::tool::spec::{ToolCancellationPolicy, ToolHandler, ToolSpec, ToolTimeoutPolicy};
use crate::types::{RiskLevel, SideEffectScope, ToolMetadata, ToolPermissionPatternSource};

use super::support::{check_allowed_fields, configuration_error, handler_failure, PermBuilder};

pub const SUBMIT_RESULT_TOOL_NAME: &str = "submit_result";
pub const ESCALATE_TOOL_NAME: &str = "escalate";
pub const DEFERRED_TOOL_CALL_NAME: &str = "DeferredToolCall";
pub const JS_TOOL_NAME: &str = "js";

const SUBMIT_RESULT_REJECTED_ERROR_CODE: i32 = 1;

const ESCALATE_DESCRIPTION: &str = "Escalates a question that is BLOCKING you to the main agent that created this workflow, and waits here for the answer.\n\nThis is a LAST RESORT, for when you are genuinely stuck on something outside your reach:\n- a gate that is broken or impossible to pass (a check capped at 95 when the threshold is 96);\n- instructions that contradict each other, so no output can satisfy both;\n- a fact you cannot obtain (a tradeoff, an external convention, what 'good' means here) that only whoever started this run knows.\n\nDo NOT use it for curiosity, progress reports, asking permission, confirming a conclusion you could verify yourself, or thinking out loud. None of those are blocked — keep working.\n\nAsk ONE focused question that can be answered in a sentence, and put your evidence in `context`: what you already tried, and exactly where you are stuck. The quality of the answer depends on it.\n\nThe cost: this call BLOCKS until the main agent answers, which may take a long time. You get at most 3 escalations per ask; the 4th tells you the budget is spent and to proceed on your own best judgement. Do not spend them on questions not worth waiting for.";

const DEFERRED_TOOL_CALL_DESCRIPTION: &str = "Immediately call one deferred tool and return its result. Use LocalToolSearch to load its complete definition, then pass its exact name and input object. Only deferred tools can be called here; call resident tools directly using their normal tool calls.";

const JS_DESCRIPTION: &str = "Run JavaScript in a persistent Node REPL session. Pass the JavaScript as the `code` argument (this tool has NO `command` parameter — that is Bash; sending `command` fails input schema validation). Always provide the required `title` argument as a short user-facing description in the user's language. Top-level await is supported; top-level `const`/`let`/`var`/`function`/`class` declarations persist across calls, as does anything assigned to globalThis.*. Use await importModule('...') to load modules.";

/// Upstream `resultBudget.maxInlineBytes`: bound the persisted/emitted tool
/// output while keeping the tool's model-facing cap at the REPL limits.
const JS_MAX_OUTPUT_BYTES: usize = 1_000_000;
/// Cap MIME text echoed into the model-facing placeholder.
const JS_IMAGE_MIME_MAX_CHARS: usize = 64;

// -----------------------------------------------
// submit_result
// -----------------------------------------------

fn format_submit_violations(violations: &[crate::tool::ports::SubmitViolation]) -> String {
    let header = "The submitted result does not match the required schema:";
    if violations.is_empty() {
        return format!("{header}\n(no details provided)");
    }
    let lines: Vec<String> = violations
        .iter()
        .map(|violation| {
            format!(
                "{}: expected {}, got {}",
                violation.path, violation.expected, violation.got
            )
        })
        .collect();
    let mut all = vec![header.to_string()];
    all.extend(lines);
    all.join("\n")
}

pub struct SubmitResultHandler;

#[async_trait]
impl ToolHandler for SubmitResultHandler {
    async fn handle(&self, input: Value, context: &ToolContext) -> Result<Value, ToolError> {
        check_allowed_fields(&input, &["result"]).map_err(|message| handler_failure(1, message))?;
        let Some(object) = input.as_object() else {
            return Err(handler_failure(1, "Tool input must be an object"));
        };
        let Some(result) = object.get("result") else {
            return Err(handler_failure(1, "`result` is required"));
        };
        let Some(port) = context.ports.workflow_submit.clone() else {
            return Err(configuration_error(
                "Workflow submit port is not configured for submit_result",
            ));
        };
        match port
            .submit(result, context)
            .await
            .map_err(ToolError::Core)?
        {
            SubmitOutcome::Accepted => Ok(json!({ "status": "accepted" })),
            SubmitOutcome::Rejected(violations) => Err(handler_failure(
                SUBMIT_RESULT_REJECTED_ERROR_CODE,
                format_submit_violations(&violations),
            )),
        }
    }
}

pub fn format_submit_result_model_content(output: &Value) -> String {
    match output.get("status").and_then(Value::as_str) {
        Some("accepted") => "The result was accepted.".to_string(),
        _ => "submit_result returned an invalid result.".to_string(),
    }
}

pub fn create_submit_result_tool_spec() -> ToolSpec {
    let schema = json!({
        "type": "object",
        "properties": {
            "result": {}
        },
        "required": ["result"],
        "additionalProperties": false
    });
    let metadata = ToolMetadata::new(
        SUBMIT_RESULT_TOOL_NAME,
        false,
        false,
        false,
        SideEffectScope::Session,
        RiskLevel::Low,
        false,
    )
    .description(
        "Submit the structured result for the current ask. The required JSON shape is described in the ask instructions.",
    )
    .max_output_bytes(16_000)
    .stop_turn_on_success(true);
    let permission = PermBuilder::new(
        "workflow.submitResult",
        "submit_result delivers the subagent's terminal result to the workflow engine",
    )
    .risk(RiskLevel::Low)
    .scope(SideEffectScope::Session)
    .needs_approval(false)
    .patterns(&[ToolPermissionPatternSource::ToolName])
    .allow_patterns(&[ToolPermissionPatternSource::ToolName])
    .build();
    let mut spec = ToolSpec::new(
        metadata,
        "Submit the structured terminal result for a workflow subagent's ask",
        permission,
        Arc::new(SubmitResultHandler),
        schema,
    );
    spec.timeout = ToolTimeoutPolicy::None;
    spec.format_model_content = Some(Arc::new(format_submit_result_model_content));
    spec
}

// -----------------------------------------------
// escalate
// -----------------------------------------------

pub struct EscalateHandler;

#[async_trait]
impl ToolHandler for EscalateHandler {
    async fn handle(&self, input: Value, context: &ToolContext) -> Result<Value, ToolError> {
        check_allowed_fields(&input, &["question", "context"])
            .map_err(|message| handler_failure(1, message))?;
        let Some(object) = input.as_object() else {
            return Err(handler_failure(1, "Tool input must be an object"));
        };
        let question = match object.get("question") {
            Some(Value::String(text)) if !text.is_empty() => text.clone(),
            Some(Value::String(_)) => {
                return Err(handler_failure(
                    1,
                    "`question` must contain at least 1 character(s)",
                ))
            }
            Some(_) => return Err(handler_failure(1, "`question` must be a string")),
            None => return Err(handler_failure(1, "`question` is required")),
        };
        let context_text = match object.get("context") {
            None => None,
            Some(Value::String(text)) => Some(text.clone()),
            Some(_) => return Err(handler_failure(1, "`context` must be a string")),
        };
        let Some(port) = context.ports.workflow_escalate.clone() else {
            return Err(configuration_error(
                "Workflow escalate port is not configured for escalate",
            ));
        };
        match port
            .escalate(&question, context_text.as_deref(), context)
            .await
            .map_err(ToolError::Core)?
        {
            crate::tool::ports::EscalateOutcome::Answered { answer, qid } => Ok(json!({
                "status": "answered",
                "message": answer,
                "qid": qid
            })),
            crate::tool::ports::EscalateOutcome::Refused { message, reason } => Ok(json!({
                "status": "refused",
                "message": message,
                "reason": reason
            })),
        }
    }
}

pub fn format_escalate_model_content(output: &Value) -> String {
    let status = output.get("status").and_then(Value::as_str);
    let message = output.get("message").and_then(Value::as_str);
    match (status, message) {
        (Some("answered"), Some(message)) => message.to_string(),
        (Some("refused"), Some(message)) => message.to_string(),
        _ => "escalate returned an invalid result.".to_string(),
    }
}

pub fn create_escalate_tool_spec() -> ToolSpec {
    let schema = json!({
        "type": "object",
        "properties": {
            "question": {"type": "string", "minLength": 1},
            "context": {"type": "string"}
        },
        "required": ["question"],
        "additionalProperties": false
    });
    let metadata = ToolMetadata::new(
        ESCALATE_TOOL_NAME,
        false,
        false,
        true,
        SideEffectScope::Session,
        RiskLevel::Low,
        false,
    )
    .description(ESCALATE_DESCRIPTION)
    .max_output_bytes(16_000)
    .should_defer(true);
    let permission = PermBuilder::new(
        "workflow.escalate",
        "escalate asks the main agent a blocking question from inside a workflow run",
    )
    .risk(RiskLevel::Low)
    .scope(SideEffectScope::Session)
    .needs_approval(false)
    .patterns(&[ToolPermissionPatternSource::ToolName])
    .allow_patterns(&[ToolPermissionPatternSource::ToolName])
    .build();
    let mut spec = ToolSpec::new(
        metadata,
        "Escalate a blocking question from a workflow subagent to the main agent and wait",
        permission,
        Arc::new(EscalateHandler),
        schema,
    );
    spec.timeout = ToolTimeoutPolicy::None;
    spec.format_model_content = Some(Arc::new(format_escalate_model_content));
    spec
}

// -----------------------------------------------
// DeferredToolCall
// -----------------------------------------------

pub struct DeferredToolCallHandler;

#[async_trait]
impl ToolHandler for DeferredToolCallHandler {
    async fn handle(&self, input: Value, context: &ToolContext) -> Result<Value, ToolError> {
        let _ = context;
        check_allowed_fields(&input, &["name", "input"])
            .map_err(|message| handler_failure(1, message))?;
        let Some(object) = input.as_object() else {
            return Err(handler_failure(1, "Tool input must be an object"));
        };
        match object.get("name") {
            Some(Value::String(name)) if !name.is_empty() => {}
            Some(Value::String(_)) => {
                return Err(handler_failure(
                    1,
                    "`name` must contain at least 1 character(s)",
                ))
            }
            Some(_) => return Err(handler_failure(1, "`name` must be a string")),
            None => return Err(handler_failure(1, "`name` is required")),
        }
        if !object.get("input").is_some_and(Value::is_object) {
            return Err(handler_failure(1, "`input` must be an object"));
        }
        Err(ToolError::Core(CoreError::tool_execution(
            "DeferredToolCall must be resolved before tool execution.",
        )))
    }
}

pub fn create_deferred_tool_call_tool_spec() -> ToolSpec {
    let schema = json!({
        "type": "object",
        "properties": {
            "name": {"type": "string", "minLength": 1},
            "input": {"type": "object"}
        },
        "required": ["name", "input"],
        "additionalProperties": false
    });
    let metadata = ToolMetadata::new(
        DEFERRED_TOOL_CALL_NAME,
        false,
        false,
        false,
        SideEffectScope::System,
        RiskLevel::High,
        true,
    )
    .description(DEFERRED_TOOL_CALL_DESCRIPTION);
    let permission = PermBuilder::new("tool.deferred_call", "Call a deferred tool")
        .risk(RiskLevel::High)
        .scope(SideEffectScope::System)
        .needs_approval(true)
        .patterns(&[ToolPermissionPatternSource::ToolName])
        .allow_patterns(&[ToolPermissionPatternSource::ToolName])
        .build();
    let mut spec = ToolSpec::new(
        metadata,
        "Call a deferred tool using its loaded definition",
        permission,
        Arc::new(DeferredToolCallHandler),
        schema,
    );
    spec.timeout = ToolTimeoutPolicy::None;
    spec
}

// -----------------------------------------------
// js
// -----------------------------------------------

#[derive(Debug, Clone)]
struct JsInput {
    code: String,
    timeout_ms: Option<u64>,
    title: Option<String>,
}

fn parse_js_input(input: &Value) -> Result<JsInput, String> {
    check_allowed_fields(input, &["code", "timeout_ms", "title"])?;
    let object = input.as_object().expect("checked object");
    let code = match object.get("code") {
        Some(Value::String(text)) => text.clone(),
        Some(_) => return Err("`code` must be a string".to_string()),
        None => return Err("`code` is required".to_string()),
    };
    let timeout_ms = match object.get("timeout_ms") {
        None => None,
        Some(Value::Number(number)) => {
            let value = number
                .as_u64()
                .or_else(|| number.as_i64().filter(|v| *v > 0).map(|v| v as u64));
            match value {
                Some(value) if (1..=120_000).contains(&value) => Some(value),
                _ => {
                    return Err("`timeout_ms` must be a positive integer at most 120000".to_string())
                }
            }
        }
        Some(_) => return Err("`timeout_ms` must be an integer".to_string()),
    };
    let title = match object.get("title") {
        None => None,
        Some(Value::String(text)) => {
            let count = text.chars().count();
            if !(1..=120).contains(&count) {
                return Err("`title` must contain between 1 and 120 characters".to_string());
            }
            Some(text.clone())
        }
        Some(_) => return Err("`title` must be a string".to_string()),
    };
    Ok(JsInput {
        code,
        timeout_ms,
        title,
    })
}

pub struct JsHandler;

#[async_trait]
impl ToolHandler for JsHandler {
    async fn handle(&self, input: Value, context: &ToolContext) -> Result<Value, ToolError> {
        let parsed = parse_js_input(&input).map_err(|message| handler_failure(1, message))?;
        let Some(port) = context.ports.node_repl.clone() else {
            return Err(configuration_error(
                "Node REPL runtime is not available in this process (no JS engine configured).",
            ));
        };
        let timeout_ms = parsed.timeout_ms.unwrap_or(30_000).min(120_000);
        let request = NodeReplRequest {
            code: parsed.code,
            timeout_ms,
            title: parsed.title,
            working_directory: context.working_directory.clone(),
        };
        port.execute(request, context)
            .await
            .map_err(ToolError::Core)
    }
}

/// Summarize one `images` item for text-only model output. The base64 payload
/// is intentionally never echoed; upstream routes images as image blocks, while
/// WitCode's `format_model_content` contract is plain text.
fn format_js_image_placeholder(image: &Value) -> String {
    let mime_type = image
        .get("mimeType")
        .or_else(|| image.get("mime_type"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(|value| {
            value
                .chars()
                .take(JS_IMAGE_MIME_MAX_CHARS)
                .collect::<String>()
        });
    match mime_type {
        Some(mime_type) => format!("[image omitted: {mime_type}]"),
        None => "[image omitted]".to_string(),
    }
}

pub fn format_js_model_content(output: &Value) -> String {
    let Some(object) = output.as_object() else {
        return "js returned an invalid result.".to_string();
    };
    let mut parts: Vec<String> = Vec::new();
    if let Some(error) = object.get("error").and_then(Value::as_object) {
        let name = error.get("name").and_then(Value::as_str).unwrap_or("Error");
        let message = error.get("message").and_then(Value::as_str).unwrap_or("");
        let header = format!("{name}: {message}");
        parts.push(header.clone());
        if let Some(stack) = error.get("stack").and_then(Value::as_str) {
            let prefix = format!("{header}\n");
            let frames = if let Some(rest) = stack.strip_prefix(&prefix) {
                rest.trim_end().to_string()
            } else {
                stack
                    .split('\n')
                    .skip(1)
                    .collect::<Vec<_>>()
                    .join("\n")
                    .trim_end()
                    .to_string()
            };
            if !frames.trim().is_empty() {
                parts.push(frames);
            }
        }
    }
    if let Some(logs) = object.get("logs").and_then(Value::as_str) {
        if !logs.is_empty() {
            parts.push(logs.to_string());
        }
    }
    if let Some(result) = object.get("result").and_then(Value::as_str) {
        parts.push(format!("=> {result}"));
    }
    if let Some(paths) = object
        .get("browserScreenshotPaths")
        .and_then(Value::as_array)
    {
        let lines: Vec<String> = paths
            .iter()
            .filter_map(Value::as_str)
            .map(|path| format!("Browser screenshot saved to: {path}"))
            .collect();
        if !lines.is_empty() {
            parts.push(lines.join("\n"));
        }
    }
    if let Some(images) = object.get("images").and_then(Value::as_array) {
        let lines: Vec<String> = images.iter().map(format_js_image_placeholder).collect();
        if !lines.is_empty() {
            parts.push(lines.join("\n"));
        }
    }
    if parts.is_empty() {
        "(no output)".to_string()
    } else {
        parts.join("\n")
    }
}

pub fn create_js_tool_spec() -> ToolSpec {
    let schema = json!({
        "type": "object",
        "properties": {
            "code": {"type": "string"},
            "timeout_ms": {"type": "integer", "minimum": 1, "maximum": 120000},
            "title": {"type": "string", "minLength": 1, "maxLength": 120}
        },
        "required": ["code", "title"],
        "additionalProperties": false
    });
    let metadata = ToolMetadata::new(
        JS_TOOL_NAME,
        false,
        false,
        false,
        SideEffectScope::System,
        RiskLevel::High,
        true,
    )
    .description(JS_DESCRIPTION)
    .timeout_ms(30_000)
    .max_output_bytes(JS_MAX_OUTPUT_BYTES)
    .should_defer(true);
    let permission = PermBuilder::new(
        "node_repl",
        "Node REPL can run arbitrary JavaScript with full Node privileges (require/process), like Bash",
    )
    .risk(RiskLevel::High)
    .scope(SideEffectScope::System)
    .needs_approval(true)
    .patterns(&[ToolPermissionPatternSource::Input])
    .allow_patterns(&[])
    .build();
    let mut spec = ToolSpec::new(
        metadata,
        "Execute JavaScript in a persistent Node REPL (Code-Act); state persists on globalThis across calls",
        permission,
        Arc::new(JsHandler),
        schema,
    );
    spec.timeout = ToolTimeoutPolicy::Timed {
        default_ms: 30_000,
        max_ms: Some(120_000),
        allow_call_override: true,
        cleanup_grace_ms: Some(2_000),
    };
    spec.cancellation = ToolCancellationPolicy {
        supported: true,
        cleanup: "bestEffort".to_string(),
        user_visible_message: "JavaScript execution was cancelled".to_string(),
    };
    spec.format_model_content = Some(Arc::new(format_js_model_content));
    spec
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::error::CoreError;
    use crate::error::CoreErrorType;
    use crate::tool::ports::{
        EscalateOutcome, NodeReplPort, SubmitViolation, ToolPorts, WorkflowEscalatePort,
        WorkflowSubmitPort,
    };
    use std::sync::Mutex;
    use tempfile::TempDir;

    struct FakeSubmit {
        outcome: Mutex<SubmitOutcome>,
        received: Mutex<Vec<Value>>,
    }

    #[async_trait]
    impl WorkflowSubmitPort for FakeSubmit {
        async fn submit(
            &self,
            result: &Value,
            _context: &ToolContext,
        ) -> Result<SubmitOutcome, CoreError> {
            self.received.lock().unwrap().push(result.clone());
            Ok(self.outcome.lock().unwrap().clone())
        }
    }

    struct FakeEscalate {
        outcome: Mutex<EscalateOutcome>,
        received: Mutex<Vec<(String, Option<String>)>>,
    }

    #[async_trait]
    impl WorkflowEscalatePort for FakeEscalate {
        async fn escalate(
            &self,
            question: &str,
            context: Option<&str>,
            _tool_context: &ToolContext,
        ) -> Result<EscalateOutcome, CoreError> {
            self.received
                .lock()
                .unwrap()
                .push((question.to_string(), context.map(|text| text.to_string())));
            Ok(self.outcome.lock().unwrap().clone())
        }
    }

    struct FakeNodeRepl {
        received: Mutex<Vec<NodeReplRequest>>,
    }

    #[async_trait]
    impl NodeReplPort for FakeNodeRepl {
        async fn execute(
            &self,
            request: NodeReplRequest,
            _context: &ToolContext,
        ) -> Result<Value, CoreError> {
            self.received.lock().unwrap().push(request);
            Ok(json!({
                "result": "42",
                "logs": "hello",
                "responseMeta": {"ok": true}
            }))
        }
    }

    fn context(tmp: &TempDir, ports: ToolPorts) -> ToolContext {
        ToolContext::new(tmp.path(), tmp.path(), "session-actor").with_ports(ports)
    }

    #[tokio::test]
    async fn submit_result_accepts_and_reports_rejections() {
        let tmp = TempDir::new().unwrap();
        let submit = Arc::new(FakeSubmit {
            outcome: Mutex::new(SubmitOutcome::Accepted),
            received: Mutex::new(Vec::new()),
        });
        let ctx = context(
            &tmp,
            ToolPorts {
                workflow_submit: Some(submit.clone()),
                ..ToolPorts::default()
            },
        );
        let output = SubmitResultHandler
            .handle(json!({"result": {"answer": 42}}), &ctx)
            .await
            .expect("accepted");
        assert_eq!(output, json!({"status": "accepted"}));
        assert_eq!(
            format_submit_result_model_content(&output),
            "The result was accepted."
        );
        assert_eq!(submit.received.lock().unwrap()[0], json!({"answer": 42}));

        *submit.outcome.lock().unwrap() = SubmitOutcome::Rejected(vec![SubmitViolation {
            path: "answer".to_string(),
            expected: "number".to_string(),
            got: "string".to_string(),
        }]);
        let rejected = SubmitResultHandler
            .handle(json!({"result": {"answer": "x"}}), &ctx)
            .await
            .unwrap_err();
        let ToolError::HandlerFailure(failure) = rejected else {
            panic!("expected handler failure");
        };
        assert_eq!(failure.error_code, 1);
        assert_eq!(
            failure.message,
            "The submitted result does not match the required schema:\nanswer: expected number, got string"
        );

        *submit.outcome.lock().unwrap() = SubmitOutcome::Rejected(vec![]);
        let rejected_empty = SubmitResultHandler
            .handle(json!({"result": null}), &ctx)
            .await
            .unwrap_err();
        let ToolError::HandlerFailure(failure) = rejected_empty else {
            panic!("expected handler failure");
        };
        assert_eq!(
            failure.message,
            "The submitted result does not match the required schema:\n(no details provided)"
        );

        let missing_port = SubmitResultHandler
            .handle(json!({"result": 1}), &context(&tmp, ToolPorts::default()))
            .await
            .unwrap_err();
        match missing_port {
            ToolError::Core(core) => {
                assert_eq!(core.error_type, CoreErrorType::ConfigurationError);
                assert_eq!(
                    core.message,
                    "Workflow submit port is not configured for submit_result"
                );
            }
            other => panic!("unexpected error: {other:?}"),
        }
    }

    #[tokio::test]
    async fn escalate_returns_answered_and_refused_outcomes() {
        let tmp = TempDir::new().unwrap();
        let escalate = Arc::new(FakeEscalate {
            outcome: Mutex::new(EscalateOutcome::Answered {
                answer: "Use option A.".to_string(),
                qid: "dwfq-3".to_string(),
            }),
            received: Mutex::new(Vec::new()),
        });
        let ctx = context(
            &tmp,
            ToolPorts {
                workflow_escalate: Some(escalate.clone()),
                ..ToolPorts::default()
            },
        );
        let answered = EscalateHandler
            .handle(
                json!({"question": "Which option?", "context": "Tried both."}),
                &ctx,
            )
            .await
            .expect("answered");
        assert_eq!(answered["status"], "answered");
        assert_eq!(answered["message"], "Use option A.");
        assert_eq!(answered["qid"], "dwfq-3");
        assert_eq!(format_escalate_model_content(&answered), "Use option A.");
        assert_eq!(
            escalate.received.lock().unwrap()[0],
            ("Which option?".to_string(), Some("Tried both.".to_string()))
        );

        *escalate.outcome.lock().unwrap() = EscalateOutcome::Refused {
            message: "Escalation budget exhausted.".to_string(),
            reason: "budget_exhausted".to_string(),
        };
        let refused = EscalateHandler
            .handle(json!({"question": "Another?"}), &ctx)
            .await
            .expect("refused is a normal result");
        assert_eq!(refused["status"], "refused");
        assert_eq!(refused["reason"], "budget_exhausted");
        assert_eq!(
            format_escalate_model_content(&refused),
            "Escalation budget exhausted."
        );

        let missing_port = EscalateHandler
            .handle(
                json!({"question": "Any?"}),
                &context(&tmp, ToolPorts::default()),
            )
            .await
            .unwrap_err();
        match missing_port {
            ToolError::Core(core) => {
                assert_eq!(core.error_type, CoreErrorType::ConfigurationError);
                assert_eq!(
                    core.message,
                    "Workflow escalate port is not configured for escalate"
                );
            }
            other => panic!("unexpected error: {other:?}"),
        }
    }

    #[tokio::test]
    async fn deferred_tool_call_never_executes_directly() {
        let tmp = TempDir::new().unwrap();
        let ctx = context(&tmp, ToolPorts::default());
        let err = DeferredToolCallHandler
            .handle(
                json!({"name": "TaskOutput", "input": {"task_id": "x"}}),
                &ctx,
            )
            .await
            .unwrap_err();
        match err {
            ToolError::Core(core) => {
                assert_eq!(core.error_type, CoreErrorType::ToolExecutionFailed);
                assert_eq!(
                    core.message,
                    "DeferredToolCall must be resolved before tool execution."
                );
            }
            other => panic!("unexpected error: {other:?}"),
        }
        let invalid = DeferredToolCallHandler
            .handle(json!({"name": "TaskOutput"}), &ctx)
            .await
            .unwrap_err();
        let ToolError::HandlerFailure(failure) = invalid else {
            panic!("expected handler failure");
        };
        assert!(failure.message.contains("`input`"));
    }

    #[tokio::test]
    async fn js_handler_forwards_to_node_repl_port_and_formats_output() {
        let tmp = TempDir::new().unwrap();
        let repl = Arc::new(FakeNodeRepl {
            received: Mutex::new(Vec::new()),
        });
        let ctx = context(
            &tmp,
            ToolPorts {
                node_repl: Some(repl.clone()),
                ..ToolPorts::default()
            },
        );
        let output = JsHandler
            .handle(
                json!({"code": "return 40 + 2;", "title": "Add two numbers", "timeout_ms": 5000}),
                &ctx,
            )
            .await
            .expect("js result");
        assert_eq!(output["result"], "42");
        {
            let received = repl.received.lock().unwrap();
            assert_eq!(received[0].code, "return 40 + 2;");
            assert_eq!(received[0].timeout_ms, 5000);
            assert_eq!(received[0].title.as_deref(), Some("Add two numbers"));
            assert_eq!(received[0].working_directory, tmp.path());
        }
        let formatted = format_js_model_content(&output);
        assert!(formatted.contains("hello"));
        assert!(formatted.contains("=> 42"));

        let error_output = json!({
            "logs": "",
            "error": {
                "name": "TypeError",
                "message": "boom",
                "stack": "TypeError: boom\n    at <anonymous>:1:1"
            }
        });
        let formatted_error = format_js_model_content(&error_output);
        assert!(formatted_error.starts_with("TypeError: boom"));
        assert!(!formatted_error.contains("TypeError: boom\nTypeError: boom"));
        assert!(formatted_error.contains("at <anonymous>:1:1"));
        assert_eq!(format_js_model_content(&json!({"logs": ""})), "(no output)");

        let missing_port = JsHandler
            .handle(
                json!({"code": "1+1", "title": "Add"}),
                &context(&tmp, ToolPorts::default()),
            )
            .await
            .unwrap_err();
        match missing_port {
            ToolError::Core(core) => {
                assert_eq!(core.error_type, CoreErrorType::ConfigurationError);
                assert_eq!(
                    core.message,
                    "Node REPL runtime is not available in this process (no JS engine configured)."
                );
            }
            other => panic!("unexpected error: {other:?}"),
        }
    }

    #[test]
    fn format_js_model_content_renders_image_placeholders_without_base64() {
        let huge_base64 = format!("SECRET_IMAGE_BYTES_{}", "A".repeat(200_000));
        let single = json!({
            "logs": "hello",
            "result": "done",
            "images": [{"base64": huge_base64.as_str(), "mimeType": "image/png"}]
        });
        let formatted = format_js_model_content(&single);
        assert_eq!(formatted, "hello\n=> done\n[image omitted: image/png]");
        assert!(!formatted.contains("SECRET_IMAGE_BYTES"));
        assert!(
            formatted.len() < 1024,
            "unexpected output size: {} chars",
            formatted.len()
        );

        let multiple = json!({
            "logs": "",
            "images": [
                {"base64": "QUFB", "mimeType": "image/png"},
                {"base64": "QkJC", "mimeType": "image/jpeg"},
                {"base64": "Q0ND", "mimeType": "image/webp"}
            ]
        });
        let formatted_multiple = format_js_model_content(&multiple);
        assert_eq!(
            formatted_multiple,
            "[image omitted: image/png]\n[image omitted: image/jpeg]\n[image omitted: image/webp]"
        );
        assert!(!formatted_multiple.contains("QUFB"));

        // Empty or malformed images never invent placeholders.
        assert_eq!(
            format_js_model_content(&json!({"logs": "", "images": []})),
            "(no output)"
        );
        assert_eq!(
            format_js_model_content(&json!({"result": "5", "images": []})),
            "=> 5"
        );
        assert_eq!(
            format_js_model_content(&json!({"result": "5", "images": "not-an-array"})),
            "=> 5"
        );

        // Missing MIME falls back to a bare placeholder; oversized MIME is
        // bounded; alternate snake_case input is accepted; base64 is never echoed.
        let odd = json!({
            "images": [
                {"base64": "QkJC"},
                {"base64": 123, "mimeType": "  "},
                {"base64": "Q0ND", "mime_type": "image/gif"},
                {"base64": "RERER", "mimeType": format!("image/png{}", "x".repeat(200))}
            ]
        });
        let formatted_odd = format_js_model_content(&odd);
        assert!(formatted_odd.starts_with("[image omitted]\n[image omitted]\n"));
        assert!(formatted_odd.contains("[image omitted: image/gif]"));
        let truncated_mime = format!(
            "image/png{}",
            "x".repeat(JS_IMAGE_MIME_MAX_CHARS - "image/png".len())
        );
        assert!(formatted_odd.contains(&format!("[image omitted: {truncated_mime}]")));
        assert!(!formatted_odd.contains(&"x".repeat(JS_IMAGE_MIME_MAX_CHARS)));
        assert!(!formatted_odd.contains("Q0ND"));
        assert!(!formatted_odd.contains("RERER"));

        // Error/logs/result/browser paths keep their existing shape and order,
        // with image placeholders appended last.
        let combined = json!({
            "error": {
                "name": "TypeError",
                "message": "boom",
                "stack": "TypeError: boom\n    at <anonymous>:1:1"
            },
            "logs": "warn line",
            "result": "42",
            "browserScreenshotPaths": ["/tmp/shot.png"],
            "images": [{"base64": "QUFB", "mimeType": "image/png"}]
        });
        assert_eq!(
            format_js_model_content(&combined),
            "TypeError: boom\n    at <anonymous>:1:1\nwarn line\n=> 42\nBrowser screenshot saved to: /tmp/shot.png\n[image omitted: image/png]"
        );
    }

    #[test]
    fn actor_tool_specs_match_metadata_contract() {
        let submit = create_submit_result_tool_spec();
        assert_eq!(submit.metadata.name, "submit_result");
        assert_eq!(submit.metadata.stop_turn_on_success, Some(true));
        assert_eq!(submit.metadata.side_effect_scope, SideEffectScope::Session);
        assert_eq!(submit.timeout.default_ms(1), 1);
        assert!(matches!(submit.timeout, ToolTimeoutPolicy::None));
        let permission = submit.permission.as_ref().unwrap();
        assert_eq!(permission.permission, "workflow.submitResult");
        assert!(!permission.needs_approval);

        let escalate = create_escalate_tool_spec();
        assert_eq!(escalate.metadata.name, "escalate");
        assert_eq!(
            escalate.metadata.side_effect_scope,
            SideEffectScope::Session
        );
        assert_eq!(escalate.metadata.should_defer, Some(true));
        assert_eq!(
            escalate.permission.as_ref().unwrap().permission,
            "workflow.escalate"
        );
        assert!(matches!(escalate.timeout, ToolTimeoutPolicy::None));

        let deferred = create_deferred_tool_call_tool_spec();
        assert_eq!(deferred.metadata.name, "DeferredToolCall");
        assert_eq!(deferred.metadata.risk_level, RiskLevel::High);
        assert_eq!(deferred.metadata.side_effect_scope, SideEffectScope::System);
        assert!(deferred.metadata.needs_approval);
        assert_eq!(
            deferred.permission.as_ref().unwrap().permission,
            "tool.deferred_call"
        );

        let js = create_js_tool_spec();
        assert_eq!(js.metadata.name, "js");
        assert!(!js.metadata.read_only);
        assert!(!js.metadata.destructive);
        assert!(!js.metadata.concurrent_safe);
        assert_eq!(js.metadata.risk_level, RiskLevel::High);
        assert_eq!(js.metadata.side_effect_scope, SideEffectScope::System);
        assert!(js.metadata.needs_approval);
        assert_eq!(js.metadata.timeout_ms, Some(30_000));
        assert_eq!(js.metadata.max_output_bytes, Some(1_000_000));
        assert_eq!(js.metadata.should_defer, Some(true));
        assert_eq!(js.metadata.description.as_deref(), Some(JS_DESCRIPTION));
        assert_eq!(
            js.capability,
            "Execute JavaScript in a persistent Node REPL (Code-Act); state persists on globalThis across calls"
        );
        let permission = js.permission.as_ref().unwrap();
        assert_eq!(permission.permission, "node_repl");
        assert_eq!(permission.risk_level, RiskLevel::High);
        assert_eq!(permission.side_effect_scope, SideEffectScope::System);
        assert!(permission.needs_approval);
        assert_eq!(
            permission.deny_priority,
            crate::types::DenyPriority::BeforeAsk
        );
        assert_eq!(permission.always_ask, None);
        assert_eq!(
            permission.pattern_sources,
            vec![ToolPermissionPatternSource::Input]
        );
        assert!(permission.always_allow_pattern_sources.is_empty());
        assert!(js.cancellation.supported);
        assert_eq!(js.cancellation.cleanup, "bestEffort");
        assert_eq!(
            js.cancellation.user_visible_message,
            "JavaScript execution was cancelled"
        );
        let schema = &js.input_schema;
        assert_eq!(schema["type"], "object");
        assert_eq!(schema["additionalProperties"], false);
        let required: Vec<&str> = schema["required"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(Value::as_str)
            .collect();
        assert_eq!(required, vec!["code", "title"]);
        let properties = schema["properties"].as_object().unwrap();
        let mut property_names: Vec<&str> = properties.keys().map(String::as_str).collect();
        property_names.sort_unstable();
        assert_eq!(property_names, vec!["code", "timeout_ms", "title"]);
        assert_eq!(properties["code"], json!({"type": "string"}));
        assert_eq!(
            properties["timeout_ms"],
            json!({"type": "integer", "minimum": 1, "maximum": 120000})
        );
        assert_eq!(
            properties["title"],
            json!({"type": "string", "minLength": 1, "maxLength": 120})
        );
        match &js.timeout {
            ToolTimeoutPolicy::Timed {
                default_ms,
                max_ms,
                allow_call_override,
                cleanup_grace_ms,
            } => {
                assert_eq!(*default_ms, 30_000);
                assert_eq!(*max_ms, Some(120_000));
                assert!(*allow_call_override);
                assert_eq!(*cleanup_grace_ms, Some(2_000));
            }
            other => panic!("unexpected timeout: {other:?}"),
        }
    }
}
