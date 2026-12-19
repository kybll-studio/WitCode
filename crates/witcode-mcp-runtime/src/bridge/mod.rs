//! Tool bridge between [`McpRuntime`] and the model/tool layers (`witcode-agent` and
//! `witcode-tools`).
//!
//! - [`McpToolBridge`] implements [`witcode_agent::tool::ToolExecutor`] directly.
//! - [`McpToolHandler`] implements [`witcode_tools::ToolHandler`] so MCP tools can be
//!   registered as regular `witcode-tools` specs and executed through `witcode_tools::ToolExecutor`
//!   with the normal permission/approval pipeline.
//! - Formatting helpers mirror upstream `formatMcpToolResult` / `createMcpToolEntry`.

mod agent;
mod tools;

use serde_json::{json, Map, Value};
use witcode_agent::cancel::CancelToken as AgentCancelToken;
use witcode_agent::types::{ContentBlock, MessageContent};
use witcode_mcp::{CallToolResult, McpAppsToolVisibility, McpToolDescriptor};

use crate::error::McpRuntimeError;
use crate::runtime::{McpCallOptions, McpRuntime};

pub use tools::McpToolHandler;

/// Default MCP tool entry timeout when the server descriptor does not declare one.
pub const MCP_TOOL_TIMEOUT_MS: u64 = 30_000;
/// `_meta` key controlling MCP error presentation (upstream contract).
pub const MCP_ERROR_PRESENTATION_META_KEY: &str = "witcode/errorPresentation";
/// `_meta` value meaning the formatted error text should not receive the error prefix.
pub const MCP_ERROR_PRESENTATION_MESSAGE_ONLY: &str = "message-only";

/// Bridge exposing connected MCP tools to `witcode-agent` and `witcode-tools`.
#[derive(Clone)]
pub struct McpToolBridge {
    runtime: McpRuntime,
}

impl McpToolBridge {
    pub fn new(runtime: McpRuntime) -> Self {
        Self { runtime }
    }

    pub fn runtime(&self) -> &McpRuntime {
        &self.runtime
    }

    /// All connected tools (all visibility classes).
    pub fn descriptors(&self) -> Vec<McpToolDescriptor> {
        self.runtime.list_tools()
    }

    /// Connected tools visible to the model (`visibility` contains `model`).
    pub fn model_descriptors(&self) -> Vec<McpToolDescriptor> {
        self.runtime.list_model_tools()
    }

    /// Forward one qualified tool call with explicit runtime options.
    pub async fn call_tool(
        &self,
        qualified_name: &str,
        arguments: Value,
        options: McpCallOptions,
    ) -> Result<CallToolResult, McpRuntimeError> {
        self.runtime
            .call_tool_with_options(qualified_name, arguments, options)
            .await
    }
}

/// Derived tool metadata flags shared by both bridge adapters. Mirrors upstream
/// `createMcpToolEntry`.
#[derive(Debug, Clone)]
pub(crate) struct McpToolFlags {
    pub read_only: bool,
    pub destructive: bool,
    pub concurrent_safe: bool,
    pub timeout_ms: u64,
    pub provider_visible: bool,
    pub capability: String,
    pub permission_reason: String,
}

pub(crate) fn tool_flags(descriptor: &McpToolDescriptor) -> McpToolFlags {
    let annotations = descriptor.annotations.as_ref();
    let read_only = annotations
        .and_then(|annotations| annotations.read_only_hint)
        .unwrap_or(false);
    let destructive = annotations
        .and_then(|annotations| annotations.destructive_hint)
        .unwrap_or(false);
    let idempotent = annotations
        .and_then(|annotations| annotations.idempotent_hint)
        .unwrap_or(false);
    let concurrent_safe = read_only || idempotent;
    let timeout_ms = descriptor.timeout_ms.unwrap_or(MCP_TOOL_TIMEOUT_MS);
    let provider_visible = descriptor
        .visibility
        .contains(&McpAppsToolVisibility::Model);
    McpToolFlags {
        read_only,
        destructive,
        concurrent_safe,
        timeout_ms,
        provider_visible,
        capability: format!(
            "MCP tool exposed by {}: {}",
            descriptor.server_name, descriptor.tool_name
        ),
        permission_reason: format!(
            "MCP tool {}/{} executes through an external server",
            descriptor.server_name, descriptor.tool_name
        ),
    }
}

/// Normalize an MCP input schema to an object schema (upstream
/// `normalizeInputSchema` semantics).
pub fn normalize_mcp_input_schema(schema: &Value) -> Value {
    match schema {
        Value::Object(map) => {
            let mut normalized = map.clone();
            normalized.insert("type".to_string(), Value::String("object".to_string()));
            let properties = match normalized.get("properties") {
                Some(Value::Object(properties)) => Value::Object(properties.clone()),
                _ => Value::Object(Map::new()),
            };
            normalized.insert("properties".to_string(), properties);
            Value::Object(normalized)
        }
        _ => json!({
            "type": "object",
            "properties": {},
            "additionalProperties": true,
        }),
    }
}

/// JSON schema for the serialized [`CallToolResult`] output shape (upstream
/// `McpToolOutputJsonSchema`, with `additionalProperties: true` so passthrough fields from
/// `CallToolResult::extra` are preserved instead of rejected by the tools executor).
pub fn mcp_tool_output_schema() -> Value {
    json!({
        "type": "object",
        "required": ["content"],
        "properties": {
            "content": {
                "type": "array",
                "items": {
                    "type": "object",
                    "additionalProperties": true
                }
            },
            "structuredContent": {},
            "isError": {
                "type": "boolean"
            },
            "_meta": {
                "type": "object",
                "additionalProperties": true
            }
        },
        "additionalProperties": true
    })
}

fn pretty_json(value: &Value) -> String {
    serde_json::to_string_pretty(value).unwrap_or_else(|_| value.to_string())
}

/// Convert an MCP [`CallToolResult`] into model content blocks following upstream
/// `formatMcpToolResult`: text blocks are kept (empty ones skipped), images become image blocks,
/// audio/resource blocks become textual placeholders, structured content is used only when no
/// visible block exists, and `isError` results keep the payload while adding the error prefix.
pub fn model_content_from_result(result: &CallToolResult) -> MessageContent {
    let mut blocks: Vec<ContentBlock> = Vec::new();
    for block in &result.content {
        blocks.extend(format_content_block(block));
    }
    if blocks.is_empty() {
        if let Some(structured) = &result.structured_content {
            blocks.push(ContentBlock::text(format!(
                "Structured content:\n{}",
                pretty_json(structured)
            )));
        }
    }
    let content = if blocks.is_empty() {
        let value = serde_json::to_value(result).unwrap_or(Value::Null);
        MessageContent::Text(pretty_json(&value))
    } else if blocks
        .iter()
        .all(|block| matches!(block, ContentBlock::Text { .. }))
    {
        let joined = blocks
            .iter()
            .filter_map(|block| match block {
                ContentBlock::Text { text, .. } => Some(text.as_str()),
                _ => None,
            })
            .collect::<Vec<_>>()
            .join("\n\n");
        MessageContent::Text(joined)
    } else {
        MessageContent::Blocks(blocks)
    };
    if !result.is_error() {
        return content;
    }
    let message_only = result
        .meta
        .as_ref()
        .and_then(|meta| meta.get(MCP_ERROR_PRESENTATION_META_KEY))
        .and_then(Value::as_str)
        == Some(MCP_ERROR_PRESENTATION_MESSAGE_ONLY);
    if message_only {
        return content;
    }
    let text = witcode_agent::types::model_message_content_to_text(&content);
    MessageContent::Text(format!("MCP tool returned an error:\n{text}"))
}

fn format_content_block(block: &Value) -> Vec<ContentBlock> {
    let Some(object) = block.as_object() else {
        return vec![ContentBlock::text(pretty_json(block))];
    };
    let block_type = object.get("type").and_then(Value::as_str).unwrap_or("");
    if block_type == "text" {
        if let Some(text) = object.get("text").and_then(Value::as_str) {
            if text.is_empty() {
                return Vec::new();
            }
            return vec![ContentBlock::Text {
                text: text.to_string(),
                block_index: None,
                provider_replay: None,
            }];
        }
    }
    if block_type == "image" {
        let mime = object
            .get("mimeType")
            .and_then(Value::as_str)
            .unwrap_or("unknown");
        let has_mime_type = object.get("mimeType").and_then(Value::as_str).is_some();
        if let Some(data) = object.get("data").and_then(Value::as_str) {
            if has_mime_type {
                return vec![ContentBlock::Image {
                    media_type: mime.to_string(),
                    data_url: format!("data:{mime};base64,{data}"),
                    detail: None,
                    source: None,
                }];
            }
        }
        return vec![ContentBlock::text(format!(
            "[MCP image content omitted: {mime}]"
        ))];
    }
    if block_type == "audio" {
        let mime = object
            .get("mimeType")
            .and_then(Value::as_str)
            .unwrap_or("unknown");
        return vec![ContentBlock::text(format!(
            "[MCP audio content omitted: {mime}]"
        ))];
    }
    if block_type == "resource" {
        let resource = object.get("resource").unwrap_or(block);
        return vec![ContentBlock::text(format!(
            "MCP resource content:\n{}",
            pretty_json(resource)
        ))];
    }
    vec![ContentBlock::text(pretty_json(block))]
}

/// Text projection of [`model_content_from_result`].
pub fn format_mcp_result_text(result: &CallToolResult) -> String {
    witcode_agent::types::model_message_content_to_text(&model_content_from_result(result))
}

/// Format a serialized JSON tool output value as model text. Falls back to pretty JSON (or the
/// raw string) when the value is not an MCP `CallToolResult`.
pub fn format_mcp_output_value(output: &Value) -> String {
    if output.get("content").is_some_and(Value::is_array) {
        if let Ok(result) = serde_json::from_value::<CallToolResult>(output.clone()) {
            return format_mcp_result_text(&result);
        }
    }
    match output {
        Value::String(text) => text.clone(),
        other => pretty_json(other),
    }
}

/// Cancellation adapter that bridges an outer cancellation token (`witcode-agent` or
/// `witcode-tools`) onto an [`witcode_mcp::CancelToken`] passed to the MCP client.
///
/// The spawned watcher task is aborted on drop. Cancellation is best-effort and sticky: once
/// either side is cancelled, the MCP request observes it and emits `notifications/cancelled`
/// while still pending.
pub struct McpCancelBridge {
    token: witcode_mcp::CancelToken,
    task: Option<tokio::task::JoinHandle<()>>,
}

impl McpCancelBridge {
    pub fn new(token: witcode_mcp::CancelToken) -> Self {
        Self { token, task: None }
    }

    pub fn token(&self) -> witcode_mcp::CancelToken {
        self.token.clone()
    }

    pub fn cancel(&self, reason: Option<String>) {
        if !self.token.is_cancelled() {
            self.token.cancel(reason);
        }
    }

    /// Bridge a `witcode-agent` cancellation token.
    pub fn from_agent(parent: &AgentCancelToken) -> Self {
        let token = witcode_mcp::CancelToken::new();
        if parent.is_cancelled() {
            token.cancel(Some("cancelled by caller".to_string()));
            return Self { token, task: None };
        }
        let mut bridge = Self { token, task: None };
        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            let parent = parent.clone();
            let child = bridge.token.clone();
            bridge.task = Some(handle.spawn(async move {
                parent.cancelled().await;
                if !child.is_cancelled() {
                    child.cancel(Some("cancelled by caller".to_string()));
                }
            }));
        }
        bridge
    }

    /// Bridge a `witcode-tools` cancellation token.
    pub fn from_tools(parent: &witcode_tools::CancelToken) -> Self {
        let token = witcode_mcp::CancelToken::new();
        if parent.is_cancelled() {
            token.cancel(Some("cancelled by caller".to_string()));
            return Self { token, task: None };
        }
        let mut bridge = Self { token, task: None };
        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            let parent = parent.clone();
            let child = bridge.token.clone();
            bridge.task = Some(handle.spawn(async move {
                parent.cancelled().await;
                if !child.is_cancelled() {
                    child.cancel(Some("cancelled by caller".to_string()));
                }
            }));
        }
        bridge
    }
}

impl Drop for McpCancelBridge {
    fn drop(&mut self) {
        if let Some(task) = self.task.take() {
            task.abort();
        }
    }
}
