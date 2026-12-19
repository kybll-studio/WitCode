//! TodoRead / TodoWrite pure session-state tools.

use std::sync::Arc;

use async_trait::async_trait;
use serde::Serialize;
use serde_json::{json, Value};

use crate::error::{CoreError, CoreErrorType, ToolError, ToolHandlerFailure};
use crate::tool::context::{TodoItem, TodoPriority, TodoStatus, ToolContext};
use crate::tool::spec::{ToolHandler, ToolSpec};
use crate::types::{
    DenyPriority, RiskLevel, SideEffectScope, ToolMetadata, ToolPermissionPatternSource,
    ToolPermissionSpec,
};

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct TodoSummary {
    total: usize,
    pending: usize,
    in_progress: usize,
    completed: usize,
}

fn parse_todo_items(value: &Value) -> Result<Vec<TodoItem>, String> {
    let Some(array) = value.as_array() else {
        return Err("`todos` must be an array".to_string());
    };
    let mut items = Vec::with_capacity(array.len());
    for item in array {
        let Some(object) = item.as_object() else {
            return Err("Each todo must be an object".to_string());
        };
        for key in object.keys() {
            if !matches!(key.as_str(), "content" | "status" | "priority") {
                return Err(format!("Unknown todo field: {key}"));
            }
        }
        let Some(content) = object.get("content").and_then(Value::as_str) else {
            return Err("`content` must be a string".to_string());
        };
        if content.is_empty() {
            return Err("`content` must contain at least 1 character".to_string());
        }
        let status = match object.get("status").and_then(Value::as_str) {
            Some("pending") => TodoStatus::Pending,
            Some("in_progress") => TodoStatus::InProgress,
            Some("completed") => TodoStatus::Completed,
            _ => return Err("`status` must be pending, in_progress or completed".to_string()),
        };
        let priority = match object.get("priority").and_then(Value::as_str) {
            Some("high") => TodoPriority::High,
            Some("medium") => TodoPriority::Medium,
            Some("low") => TodoPriority::Low,
            _ => return Err("`priority` must be high, medium or low".to_string()),
        };
        items.push(TodoItem {
            content: content.to_string(),
            status,
            priority,
        });
    }
    Ok(items)
}

fn validate_todo_read_input(input: &Value) -> Result<(), ToolHandlerFailure> {
    match input.as_object() {
        Some(object) if object.is_empty() => Ok(()),
        Some(_) => Err(ToolHandlerFailure::new(
            1,
            "TodoRead does not accept any input fields",
        )),
        None => Err(ToolHandlerFailure::new(
            1,
            "TodoRead input must be an object",
        )),
    }
}

fn validate_todo_write_input(input: &Value) -> Result<(), ToolHandlerFailure> {
    let Some(object) = input.as_object() else {
        return Err(ToolHandlerFailure::new(
            1,
            "TodoWrite input must be an object",
        ));
    };
    for key in object.keys() {
        if key != "todos" {
            return Err(ToolHandlerFailure::new(
                1,
                format!("Unknown TodoWrite input field: {key}"),
            ));
        }
    }
    let Some(todos) = object.get("todos") else {
        return Err(ToolHandlerFailure::new(
            1,
            "TodoWrite input requires a `todos` array",
        ));
    };
    parse_todo_items(todos)
        .map(|_| ())
        .map_err(|message| ToolHandlerFailure::new(1, message))
}

fn session_store(
    context: &ToolContext,
    tool_name: &str,
) -> Result<Arc<dyn crate::tool::context::SessionStorePort>, ToolError> {
    context.session_store.clone().ok_or_else(|| {
        ToolError::Core(CoreError::new(
            CoreErrorType::ConfigurationError,
            format!("SessionStorePort is not configured for {tool_name}"),
        ))
    })
}

pub struct TodoReadHandler;

#[async_trait]
impl ToolHandler for TodoReadHandler {
    async fn handle(&self, input: Value, context: &ToolContext) -> Result<Value, ToolError> {
        validate_todo_read_input(&input).map_err(ToolError::HandlerFailure)?;
        let store = session_store(context, "TodoRead")?;
        let todos = store.read_todos(&context.session_id)?;
        Ok(json!({ "todos": todos }))
    }
}

pub struct TodoWriteHandler;

#[async_trait]
impl ToolHandler for TodoWriteHandler {
    async fn handle(&self, input: Value, context: &ToolContext) -> Result<Value, ToolError> {
        validate_todo_write_input(&input).map_err(ToolError::HandlerFailure)?;
        let todos_input = input.get("todos").cloned().unwrap_or(Value::Null);
        let todos = parse_todo_items(&todos_input)
            .map_err(|message| ToolError::HandlerFailure(ToolHandlerFailure::new(1, message)))?;
        let store = session_store(context, "TodoWrite")?;
        let old_todos = store.read_todos(&context.session_id)?;
        store.update_todos(&context.session_id, todos.clone())?;
        let summary = TodoSummary {
            total: todos.len(),
            pending: todos
                .iter()
                .filter(|todo| todo.status == TodoStatus::Pending)
                .count(),
            in_progress: todos
                .iter()
                .filter(|todo| todo.status == TodoStatus::InProgress)
                .count(),
            completed: todos
                .iter()
                .filter(|todo| todo.status == TodoStatus::Completed)
                .count(),
        };
        Ok(json!({
            "oldTodos": old_todos,
            "todos": todos,
            "summary": summary
        }))
    }
}

fn validate_todo_read(input: &Value) -> Result<(), ToolHandlerFailure> {
    validate_todo_read_input(input)
}

fn validate_todo_write(input: &Value) -> Result<(), ToolHandlerFailure> {
    validate_todo_write_input(input)
}

pub fn create_todo_read_tool_spec() -> ToolSpec {
    let metadata = ToolMetadata::new(
        "TodoRead",
        true,
        false,
        true,
        SideEffectScope::None,
        RiskLevel::Low,
        false,
    )
    .description("Read the current session todo list")
    .timeout_ms(30_000)
    .max_output_bytes(100_000);
    let permission = ToolPermissionSpec {
        permission: "todo.read".to_string(),
        reason: "TodoRead only reads session-local task state".to_string(),
        risk_level: RiskLevel::Low,
        side_effect_scope: SideEffectScope::None,
        needs_approval: false,
        pattern_sources: vec![ToolPermissionPatternSource::ToolName],
        always_allow_pattern_sources: vec![ToolPermissionPatternSource::ToolName],
        deny_priority: DenyPriority::BeforeAsk,
        always_ask: None,
        ask_options: None,
        confirmation_handled_by_tool: None,
    };
    let mut spec = ToolSpec::new(
        metadata,
        "todo.read",
        permission,
        Arc::new(TodoReadHandler),
        json!({
            "type": "object",
            "properties": {},
            "additionalProperties": false
        }),
    );
    spec.validate_input = Some(Arc::new(|input, _ctx| validate_todo_read(input)));
    spec
}

pub fn create_todo_write_tool_spec() -> ToolSpec {
    let metadata = ToolMetadata::new(
        "TodoWrite",
        true,
        false,
        false,
        SideEffectScope::Session,
        RiskLevel::Low,
        false,
    )
    .description(
        "Create and update a task list for the current session. The list is rendered to the user as your working plan.\n\n- Each todo has `content`, `status` (\"pending\" | \"in_progress\" | \"completed\"), and `priority` (\"high\" | \"medium\" | \"low\").\n- Send the full list each call; it replaces the previous one.\n- Keep one item `in_progress` at a time and mark it `completed` when done.",
    )
    .timeout_ms(30_000)
    .max_output_bytes(100_000);
    let permission = ToolPermissionSpec {
        permission: "todo.write".to_string(),
        reason: "TodoWrite only updates session-local task state for progress tracking".to_string(),
        risk_level: RiskLevel::Low,
        side_effect_scope: SideEffectScope::Session,
        needs_approval: false,
        pattern_sources: vec![
            ToolPermissionPatternSource::ToolName,
            ToolPermissionPatternSource::Input,
        ],
        always_allow_pattern_sources: vec![ToolPermissionPatternSource::ToolName],
        deny_priority: DenyPriority::BeforeAsk,
        always_ask: None,
        ask_options: None,
        confirmation_handled_by_tool: None,
    };
    let item_schema = json!({
        "type": "object",
        "properties": {
            "content": {"type": "string", "minLength": 1},
            "status": {"type": "string", "enum": ["pending", "in_progress", "completed"]},
            "priority": {"type": "string", "enum": ["high", "medium", "low"]}
        },
        "required": ["content", "status", "priority"],
        "additionalProperties": false
    });
    let mut spec = ToolSpec::new(
        metadata,
        "todo.write",
        permission,
        Arc::new(TodoWriteHandler),
        json!({
            "type": "object",
            "properties": {
                "todos": {
                    "type": "array",
                    "items": item_schema
                }
            },
            "required": ["todos"],
            "additionalProperties": false
        }),
    );
    spec.validate_input = Some(Arc::new(|input, _ctx| validate_todo_write(input)));
    spec
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tool::context::InMemorySessionState;

    #[tokio::test]
    async fn todo_write_and_read_roundtrip() {
        let dir = tempfile::tempdir().unwrap();
        let state = Arc::new(InMemorySessionState::default());
        let ctx = ToolContext::new(dir.path(), dir.path(), "session-todo")
            .with_session_store(state.clone());
        let read_empty = TodoReadHandler.handle(json!({}), &ctx).await.unwrap();
        assert_eq!(read_empty["todos"], json!([]));
        let write = TodoWriteHandler
            .handle(
                json!({"todos": [
                    {"content": "first", "status": "in_progress", "priority": "high"},
                    {"content": "second", "status": "pending", "priority": "low"}
                ]}),
                &ctx,
            )
            .await
            .unwrap();
        assert_eq!(write["oldTodos"], json!([]));
        assert_eq!(write["summary"]["total"], 2);
        assert_eq!(write["summary"]["inProgress"], 1);
        assert_eq!(write["summary"]["pending"], 1);
        assert_eq!(write["summary"]["completed"], 0);
        let read = TodoReadHandler.handle(json!({}), &ctx).await.unwrap();
        assert_eq!(read["todos"].as_array().unwrap().len(), 2);
        assert_eq!(read["todos"][0]["content"], "first");

        // Validation errors.
        assert!(TodoWriteHandler
            .handle(
                json!({"todos": [{"content": "", "status": "pending", "priority": "low"}]}),
                &ctx
            )
            .await
            .is_err());
        assert!(TodoWriteHandler
            .handle(
                json!({"todos": [{"content": "x", "status": "bogus", "priority": "low"}]}),
                &ctx
            )
            .await
            .is_err());
        assert!(TodoReadHandler
            .handle(json!({"extra": 1}), &ctx)
            .await
            .is_err());
    }

    #[tokio::test]
    async fn todo_requires_session_store() {
        let dir = tempfile::tempdir().unwrap();
        let ctx = ToolContext::new(dir.path(), dir.path(), "session-todo");
        let error = TodoReadHandler.handle(json!({}), &ctx).await.unwrap_err();
        match error {
            ToolError::Core(core) => {
                assert_eq!(core.error_type, CoreErrorType::ConfigurationError)
            }
            other => panic!("unexpected {other:?}"),
        }
    }
}
