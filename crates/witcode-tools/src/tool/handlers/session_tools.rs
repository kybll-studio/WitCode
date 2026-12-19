//! Session and discovery tools: GoalRead, ReadTopicResource, ReplyToChannel,
//! ListModels, ToolSearch, WaitForMcpServers, SearchPlugins, SuggestPluginInstall.

use std::sync::Arc;

use async_trait::async_trait;
use serde_json::{json, Value};

use crate::error::{CoreError, CoreErrorType, ToolError, ToolHandlerFailure};
use crate::tool::context::{
    validate_topic_input_source, RuntimeScope, ToolContext, TopicContextMessage, TopicInputIntent,
    TopicResourceMessageCount,
};
use crate::tool::ports::{TopicResourceOutput, TopicResourceRequest};
use crate::tool::spec::{ToolCancellationPolicy, ToolHandler, ToolSpec, ToolTimeoutPolicy};
use crate::types::{RiskLevel, SideEffectScope, ToolMetadata, ToolPermissionPatternSource};

use super::support::{
    check_allowed_fields, configuration_error, execution_error, handler_failure, permission_denied,
    with_timeout, PermBuilder,
};

pub const GOAL_READ_TOOL_NAME: &str = "GoalRead";
pub const READ_TOPIC_RESOURCE_TOOL_NAME: &str = "ReadTopicResource";
pub const REPLY_TO_CHANNEL_TOOL_NAME: &str = "ReplyToChannel";
pub const LIST_MODELS_TOOL_NAME: &str = "ListModels";
pub const TOOL_SEARCH_TOOL_NAME: &str = "ToolSearch";
pub const TOOL_SEARCH_ALIAS: &str = "LocalToolSearch";
pub const WAIT_FOR_MCP_SERVERS_TOOL_NAME: &str = "WaitForMcpServers";
pub const SEARCH_PLUGINS_TOOL_NAME: &str = "SearchPlugins";
pub const SUGGEST_PLUGIN_INSTALL_TOOL_NAME: &str = "SuggestPluginInstall";

const LIST_MODELS_CATALOG_UNAVAILABLE_CODE: i32 = 31;
const WAIT_FOR_MCP_SERVERS_UNAVAILABLE_CODE: i32 = 41;
const WAIT_FOR_MCP_SERVERS_PORT_TIMEOUT_MS: u64 = 5_000;
const REPLY_TO_CHANNEL_OUTPUT_BYTES: usize = 2 * 1024 * 1024;
const NO_MATCHING_TOOLS_MESSAGE: &str = "No matching deferred tools found. Loaded tools are not searchable here and need no loading. Check your loaded tool list and query; try corrected spelling, alternative names, or broader keywords before concluding a tool is missing.";

// -----------------------------------------------
// GoalRead
// -----------------------------------------------

fn validate_empty_object(input: &Value) -> Result<(), String> {
    check_allowed_fields(input, &[])
}

pub struct GoalReadHandler;

#[async_trait]
impl ToolHandler for GoalReadHandler {
    async fn handle(&self, input: Value, context: &ToolContext) -> Result<Value, ToolError> {
        validate_empty_object(&input).map_err(|message| handler_failure(1, message))?;
        let Some(store) = context.session_store.clone() else {
            return Err(configuration_error(
                "SessionStorePort is not configured for GoalRead",
            ));
        };
        let goal = store.read_goal(&context.session_id)?;
        Ok(json!({
            "goal": goal.unwrap_or(Value::Null)
        }))
    }
}

pub fn create_goal_read_tool_spec() -> ToolSpec {
    let metadata = ToolMetadata::new(
        GOAL_READ_TOOL_NAME,
        true,
        false,
        true,
        SideEffectScope::None,
        RiskLevel::Low,
        false,
    )
    .description("Read the current session goal and status.")
    .timeout_ms(30_000)
    .max_output_bytes(100_000);
    let permission = PermBuilder::new(
        "target.read",
        "GoalRead only reads session-local goal state",
    )
    .risk(RiskLevel::Low)
    .scope(SideEffectScope::None)
    .needs_approval(false)
    .patterns(&[ToolPermissionPatternSource::ToolName])
    .allow_patterns(&[ToolPermissionPatternSource::ToolName])
    .build();
    let schema = json!({
        "type": "object",
        "properties": {},
        "additionalProperties": false
    });
    let mut spec = with_timeout(
        ToolSpec::new(
            metadata,
            "Read the current session goal without modifying external state",
            permission,
            Arc::new(GoalReadHandler),
            schema,
        ),
        30_000,
        Some(30_000),
    );
    spec.validate_input = Some(Arc::new(|input, _ctx| {
        validate_empty_object(input).map_err(|message| ToolHandlerFailure::new(1, message))
    }));
    spec
}

// -----------------------------------------------
// ReadTopicResource
// -----------------------------------------------

struct TopicResourceInput {
    input_id: Option<String>,
    message_id: String,
    index: Option<i64>,
}

/// Upstream `inputId`/`messageId` bounds (`contract.ts`: `min(1).max(256)`).
const READ_TOPIC_RESOURCE_ID_MAX_UTF16: usize = 256;

/// Count string length in UTF-16 code units to match upstream Zod
/// `z.string().max(256)` (JavaScript `.length`), where an astral character such
/// as an emoji counts as 2. `schema.rs` keeps JSON Schema's code-point
/// `maxLength` semantics, so the handler/`validate_input` check is the
/// authoritative runtime bound and also runs on the executor path.
fn utf16_len(value: &str) -> usize {
    value.encode_utf16().count()
}

fn parse_read_topic_resource_input(input: &Value) -> Result<TopicResourceInput, String> {
    check_allowed_fields(input, &["inputId", "messageId", "index"])?;
    let object = input.as_object().expect("checked object");
    let message_id = match object.get("messageId") {
        Some(Value::String(value))
            if !value.is_empty() && utf16_len(value) <= READ_TOPIC_RESOURCE_ID_MAX_UTF16 =>
        {
            value.clone()
        }
        Some(Value::String(_)) => {
            return Err("`messageId` must contain between 1 and 256 characters".to_string())
        }
        Some(_) => return Err("`messageId` must be a string".to_string()),
        None => return Err("`messageId` is required".to_string()),
    };
    // Upstream Zod `.optional()` accepts only `undefined` (an absent key), not
    // JSON `null`; treat only an absent key as `None`.
    let input_id = match object.get("inputId") {
        None => None,
        Some(Value::String(value))
            if !value.is_empty() && utf16_len(value) <= READ_TOPIC_RESOURCE_ID_MAX_UTF16 =>
        {
            Some(value.clone())
        }
        Some(Value::String(_)) => {
            return Err("`inputId` must contain between 1 and 256 characters".to_string())
        }
        Some(_) => return Err("`inputId` must be a string".to_string()),
    };
    let index = match object.get("index") {
        None => None,
        Some(Value::Number(number)) => {
            // Known upstream divergence: Zod `z.number().int()` accepts JSON
            // `1.0`, while JSON Schema `integer` (used by the executor and
            // serde_json's `as_i64`) rejects floating-point numbers. Keep
            // rejecting floats; `index: null` is rejected above like upstream.
            let Some(value) = number.as_i64() else {
                return Err("`index` must be a non-negative integer".to_string());
            };
            if value < 0 {
                return Err("`index` must be a non-negative integer".to_string());
            }
            Some(value)
        }
        Some(_) => return Err("`index` must be a non-negative integer".to_string()),
    };
    Ok(TopicResourceInput {
        input_id,
        message_id,
        index,
    })
}

/// Upstream `PROTOCOL_V4_LIMITS.attachmentMaxBytes` (20 MiB).
const TOPIC_ATTACHMENT_MAX_BYTES: u64 = 20 * 1024 * 1024;
/// Upstream protocol port result bounds (`fileName` 1..=1024, `mime` 1..=256).
const TOPIC_ATTACHMENT_FILE_NAME_MAX_CHARS: usize = 1024;
const TOPIC_ATTACHMENT_MIME_MAX_CHARS: usize = 256;
/// Defensive bound for the managed local path returned to the model.
const TOPIC_ATTACHMENT_PATH_MAX_CHARS: usize = 4096;
const NO_ADMITTED_TOPIC_AUTHORIZATION_MESSAGE: &str =
    "No admitted topic authorization is available for this input";
const TOPIC_RESOURCE_NOT_INDEXED_MESSAGE: &str =
    "Resource is not indexed in the selected history snapshot";
const READ_TOPIC_RESOURCE_CANCELLED_MESSAGE: &str =
    "ReadTopicResource was cancelled before the resource was saved";

/// Authorization fields resolved from the trusted input intent after
/// validating every field required by upstream `identitySchema`.
struct ResolvedTopicAuthorization {
    source_command_id: String,
    authorization_id: String,
    bot_id: String,
    chat_id: String,
    thread_id: String,
    resource_messages: Option<Vec<TopicResourceMessageCount>>,
    topic_context_messages: Option<Vec<TopicContextMessage>>,
}

/// Stricter than upstream `min(1)`: whitespace-only authorization fields are
/// rejected as untrusted (fail-closed). This intentional divergence is covered
/// by tests; do not relax it without a design decision.
fn non_blank(value: &str) -> bool {
    !value.trim().is_empty()
}

fn resolve_topic_authorization(
    intent: Option<TopicInputIntent>,
    requested_input_id: Option<&str>,
) -> Result<ResolvedTopicAuthorization, ToolError> {
    let no_authorization = || permission_denied(NO_ADMITTED_TOPIC_AUTHORIZATION_MESSAGE);
    let Some(intent) = intent else {
        return Err(no_authorization());
    };
    if !non_blank(&intent.source_command_id) {
        return Err(no_authorization());
    }
    if let Some(requested) = requested_input_id {
        if intent.source_command_id != requested {
            return Err(no_authorization());
        }
    }
    let Some(source) = intent.bot_group_source else {
        return Err(no_authorization());
    };
    // Upstream `identitySchema` rejects `resourceMessages[].count <= 0` (and
    // malformed authorization fields) while selecting the identity, before any
    // `inputId` branch; mirror that fail-closed even when `inputId` is absent.
    if validate_topic_input_source(&source).is_err() {
        return Err(no_authorization());
    }
    if !non_blank(&source.bot_id) || !non_blank(&source.chat_id) {
        return Err(no_authorization());
    }
    let Some(authorization_id) = source
        .authorization_id
        .as_deref()
        .filter(|value| non_blank(value))
        .map(str::to_owned)
    else {
        return Err(no_authorization());
    };
    let Some(thread_id) = source
        .thread_id
        .as_deref()
        .filter(|value| non_blank(value))
        .map(str::to_owned)
    else {
        return Err(no_authorization());
    };
    Ok(ResolvedTopicAuthorization {
        source_command_id: intent.source_command_id,
        authorization_id,
        bot_id: source.bot_id,
        chat_id: source.chat_id,
        thread_id,
        resource_messages: source.resource_messages,
        topic_context_messages: source.topic_context_messages,
    })
}

fn is_resource_indexed(
    authorization: &ResolvedTopicAuthorization,
    message_id: &str,
    index: i64,
) -> bool {
    // Upstream `reader.ts`: when a topicHistory snapshot is present the
    // resource must be listed there; otherwise fall back to topicContext.
    if let Some(records) = &authorization.resource_messages {
        return records
            .iter()
            .any(|record| record.message_id == message_id && index < record.count);
    }
    let Some(messages) = &authorization.topic_context_messages else {
        return false;
    };
    let Ok(index) = usize::try_from(index) else {
        return false;
    };
    messages
        .iter()
        .find(|record| record.id == message_id)
        .map(|record| index < record.attachment_count)
        .unwrap_or(false)
}

fn validate_topic_resource_output(
    output: &TopicResourceOutput,
    message_id: &str,
    index: i64,
) -> Result<(), ToolError> {
    let invalid = |message: &str| ToolError::Core(CoreError::tool_execution(message));
    if output.status != "success" {
        // Never echo the raw port-provided status (unbounded / control chars).
        return Err(invalid(
            "Invalid topic attachment output: unexpected status",
        ));
    }
    if output.path.trim().is_empty() {
        return Err(invalid("Topic attachment could not be materialized"));
    }
    if output.path.contains('\0') || output.path.chars().count() > TOPIC_ATTACHMENT_PATH_MAX_CHARS {
        return Err(invalid("Invalid topic attachment output: invalid path"));
    }
    if output.file_name.is_empty()
        || output.file_name.chars().count() > TOPIC_ATTACHMENT_FILE_NAME_MAX_CHARS
    {
        return Err(invalid(
            "Invalid topic attachment output: invalid file name",
        ));
    }
    if output.mime.is_empty() || output.mime.chars().count() > TOPIC_ATTACHMENT_MIME_MAX_CHARS {
        return Err(invalid(
            "Invalid topic attachment output: invalid mime type",
        ));
    }
    if output.bytes > TOPIC_ATTACHMENT_MAX_BYTES {
        return Err(invalid("Invalid topic attachment size"));
    }
    if output.message_id != message_id {
        return Err(invalid(
            "Topic attachment output does not match the requested message",
        ));
    }
    if output.index != index {
        return Err(invalid(
            "Topic attachment output does not match the requested index",
        ));
    }
    Ok(())
}

fn topic_resource_cancelled_error() -> ToolError {
    ToolError::Core(
        CoreError::new(
            CoreErrorType::ToolCancelled,
            READ_TOPIC_RESOURCE_CANCELLED_MESSAGE,
        )
        .recoverable(true),
    )
}

pub struct ReadTopicResourceHandler;

#[async_trait]
impl ToolHandler for ReadTopicResourceHandler {
    async fn handle(&self, input: Value, context: &ToolContext) -> Result<Value, ToolError> {
        // Upstream `reader.ts` checks `abortSignal.throwIfAborted()` on entry
        // and before/after port work; fail closed without touching store/ports.
        if context.cancel.is_cancelled() {
            return Err(topic_resource_cancelled_error());
        }
        let parsed = parse_read_topic_resource_input(&input)
            .map_err(|message| handler_failure(1, message))?;
        let Some(store) = context.session_store.clone() else {
            return Err(configuration_error(
                "SessionStorePort is not configured for ReadTopicResource",
            ));
        };
        // 授权只从当前会话的可信输入意图读取，模型不能指定其他会话。
        let intent =
            store.read_topic_input_intent(&context.session_id, parsed.input_id.as_deref())?;
        let authorization = resolve_topic_authorization(intent, parsed.input_id.as_deref())?;
        let index = parsed.index.unwrap_or(0);
        if parsed.input_id.is_some()
            && !is_resource_indexed(&authorization, &parsed.message_id, index)
        {
            return Err(ToolError::Core(CoreError::tool_execution(
                TOPIC_RESOURCE_NOT_INDEXED_MESSAGE,
            )));
        }
        let Some(port) = context.ports.topic_resource.clone() else {
            return Err(configuration_error(
                "Topic attachment retrieval is unavailable on this runtime",
            ));
        };
        let request = TopicResourceRequest {
            task_id: context.session_id.clone(),
            input_id: authorization.source_command_id,
            authorization_id: authorization.authorization_id,
            bot_id: authorization.bot_id,
            chat_id: authorization.chat_id,
            thread_id: Some(authorization.thread_id),
            message_id: parsed.message_id.clone(),
            resource_index: index,
            workspace_path: context.workspace_root.to_string_lossy().into_owned(),
            workspace_identity: None,
            tool_call_id: context.tool_call_id.clone(),
            trace_id: context.trace_id.clone(),
        };
        if context.cancel.is_cancelled() {
            return Err(topic_resource_cancelled_error());
        }
        let output = port.read(request, context).await.map_err(ToolError::Core)?;
        if context.cancel.is_cancelled() {
            return Err(topic_resource_cancelled_error());
        }
        validate_topic_resource_output(&output, &parsed.message_id, index)?;
        serde_json::to_value(output).map_err(|error| {
            ToolError::Core(CoreError::tool_execution(format!(
                "Failed to serialize topic attachment output: {error}"
            )))
        })
    }
}

pub fn create_read_topic_resource_tool_spec() -> ToolSpec {
    let metadata = ToolMetadata::new(
        READ_TOPIC_RESOURCE_TOOL_NAME,
        false,
        false,
        true,
        SideEffectScope::Session,
        RiskLevel::Low,
        false,
    )
    .description(
        "Download a file or image listed in the current task's topic history resource index to a managed local file.",
    )
    .should_defer(true)
    .timeout_ms(300_000)
    .max_output_bytes(4_096);
    let permission = PermBuilder::new(
        "session.topic_resource.read",
        "Download an authorized resource from the current task's topic",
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
            "inputId": {"type": "string", "minLength": 1, "maxLength": 256},
            "messageId": {"type": "string", "minLength": 1, "maxLength": 256},
            "index": {"type": "integer", "minimum": 0}
        },
        "required": ["messageId"],
        "additionalProperties": false
    });
    // Upstream `ReadTopicResourceOutputJsonSchema` success shape.
    let output_schema = json!({
        "type": "object",
        "properties": {
            "status": {"const": "success"},
            "path": {"type": "string", "minLength": 1},
            "fileName": {"type": "string"},
            "mime": {"type": "string"},
            "bytes": {"type": "integer", "minimum": 0, "maximum": TOPIC_ATTACHMENT_MAX_BYTES},
            "messageId": {"type": "string"},
            "index": {"type": "integer", "minimum": 0}
        },
        "required": ["status", "path", "fileName", "mime", "bytes", "messageId", "index"],
        "additionalProperties": false
    });
    let mut spec = with_timeout(
        ToolSpec::new(
            metadata,
            "Materialize an authorized resource from the current task's archived topic",
            permission,
            Arc::new(ReadTopicResourceHandler),
            schema,
        ),
        300_000,
        Some(300_000),
    );
    spec.output_schema = Some(output_schema);
    spec.cancellation = ToolCancellationPolicy {
        supported: true,
        cleanup: "none".to_string(),
        user_visible_message: READ_TOPIC_RESOURCE_CANCELLED_MESSAGE.to_string(),
    };
    spec.validate_input = Some(Arc::new(|input, _ctx| {
        parse_read_topic_resource_input(input)
            .map(|_| ())
            .map_err(|message| ToolHandlerFailure::new(1, message))
    }));
    spec
}

// -----------------------------------------------
// ReplyToChannel
// -----------------------------------------------

fn validate_reply_part(part: &Value, index: usize) -> Result<(), String> {
    let Some(object) = part.as_object() else {
        return Err(format!("parts[{index}] must be an object"));
    };
    let Some(kind) = object.get("type").and_then(Value::as_str) else {
        return Err(format!("parts[{index}].type must be a string"));
    };
    match kind {
        "text" => {
            for key in object.keys() {
                if !matches!(key.as_str(), "type" | "text") {
                    return Err(format!(
                        "Unknown field in text reply part parts[{index}]: {key}"
                    ));
                }
            }
            let Some(text) = object.get("text").and_then(Value::as_str) else {
                return Err(format!("parts[{index}].text must be a string"));
            };
            if text.chars().count() > 2000 {
                return Err(format!(
                    "parts[{index}].text must be at most 2000 characters"
                ));
            }
        }
        "mention" => {
            for key in object.keys() {
                if !matches!(key.as_str(), "type" | "refId") {
                    return Err(format!(
                        "Unknown field in mention reply part parts[{index}]: {key}"
                    ));
                }
            }
            let Some(ref_id) = object.get("refId").and_then(Value::as_str) else {
                return Err(format!("parts[{index}].refId must be a string"));
            };
            if ref_id.is_empty() || ref_id.chars().count() > 200 {
                return Err(format!(
                    "parts[{index}].refId must contain between 1 and 200 characters"
                ));
            }
        }
        "mentionName" => {
            for key in object.keys() {
                if !matches!(key.as_str(), "type" | "name" | "candidateRef") {
                    return Err(format!(
                        "Unknown field in mentionName reply part parts[{index}]: {key}"
                    ));
                }
            }
            let Some(name) = object.get("name").and_then(Value::as_str) else {
                return Err(format!("parts[{index}].name must be a string"));
            };
            let trimmed = name.trim();
            if trimmed.is_empty() || trimmed.chars().count() > 200 {
                return Err(format!(
                    "parts[{index}].name must contain between 1 and 200 characters"
                ));
            }
            if let Some(candidate) = object.get("candidateRef") {
                let Some(candidate) = candidate.as_str() else {
                    return Err(format!("parts[{index}].candidateRef must be a string"));
                };
                if candidate.is_empty() || candidate.chars().count() > 200 {
                    return Err(format!(
                        "parts[{index}].candidateRef must contain between 1 and 200 characters"
                    ));
                }
            }
        }
        other => {
            return Err(format!(
                "parts[{index}].type must be one of text, mention, mentionName (got {other})"
            ))
        }
    }
    Ok(())
}

fn parse_reply_to_channel_input(input: &Value) -> Result<Value, String> {
    check_allowed_fields(input, &["parts"])?;
    let object = input.as_object().expect("checked object");
    let Some(parts) = object.get("parts").and_then(Value::as_array) else {
        return Err("`parts` must be an array".to_string());
    };
    if parts.is_empty() || parts.len() > 50 {
        return Err("parts must contain between 1 and 50 items".to_string());
    }
    for (index, part) in parts.iter().enumerate() {
        validate_reply_part(part, index)?;
    }
    Ok(Value::Array(parts.clone()))
}

pub struct ReplyToChannelHandler;

#[async_trait]
impl ToolHandler for ReplyToChannelHandler {
    async fn handle(&self, input: Value, context: &ToolContext) -> Result<Value, ToolError> {
        let parts =
            parse_reply_to_channel_input(&input).map_err(|message| handler_failure(1, message))?;
        let Some(port) = context.ports.channel_reply.clone() else {
            return Err(configuration_error("Channel reply is unavailable"));
        };
        port.reply(&parts, context).await.map_err(ToolError::Core)
    }
}

pub fn create_reply_to_channel_tool_spec() -> ToolSpec {
    let metadata = ToolMetadata::new(
        REPLY_TO_CHANNEL_TOOL_NAME,
        false,
        false,
        false,
        SideEffectScope::Network,
        RiskLevel::Medium,
        false,
    )
    .description("Send an additional reply to the current Feishu/Lark conversation ONLY when the user explicitly asks you to send or mention someone. No additional tool approval is needed for this authorized conversation. Prefer trusted mention refIds; when the user supplies only a name, use mentionName and let Host resolve the current group directory and trusted task mentions. Preserve spaces inside a full name (Alex Smith is one recipient); split multiple recipients only on explicit list delimiters such as 、, commas, or newlines, never whitespace alone. Host uses name containment and automatically selects a unique candidate or a unique exact name among multiple matches. Never guess platform IDs. needs_clarification lists ALL unresolved names after checking every requested name and means NOTHING was sent. Only report the returned facts; never claim delivery or invent a match. Keep all original recipients when retrying after clarification: show candidate labels and ask the user to choose; never select an ambiguous candidate yourself. After an explicit choice use a new call with name and the returned candidateRef. For not_found/unavailable/selection_expired or truncated candidates, explain the issue and ask for a native @ mention. Group member APIs do not enumerate bots; unknown bots need a native mention first. Normal final answers are delivered automatically. After sent, do not duplicate that request. A sent message does not mean another bot responded.")
    .should_defer(true)
    .timeout_ms(60_000)
    .max_output_bytes(REPLY_TO_CHANNEL_OUTPUT_BYTES);
    let permission = PermBuilder::new(
        "channel.reply",
        "Reply through the current authorized bot conversation",
    )
    .risk(RiskLevel::Medium)
    .scope(SideEffectScope::Network)
    .needs_approval(false)
    .patterns(&[
        ToolPermissionPatternSource::ToolName,
        ToolPermissionPatternSource::Input,
    ])
    .allow_patterns(&[ToolPermissionPatternSource::ToolName])
    .build();
    let schema = json!({
        "type": "object",
        "additionalProperties": false,
        "required": ["parts"],
        "properties": {
            "parts": {
                "type": "array",
                "minItems": 1,
                "maxItems": 50,
                "items": {
                    "type": "object",
                    "additionalProperties": false,
                    "required": ["type"],
                    "properties": {
                        "type": {"type": "string", "enum": ["text", "mention", "mentionName"]},
                        "text": {"type": "string", "maxLength": 2000},
                        "refId": {"type": "string", "minLength": 1, "maxLength": 200},
                        "name": {"type": "string", "minLength": 1, "maxLength": 200},
                        "candidateRef": {"type": "string", "minLength": 1, "maxLength": 200}
                    }
                }
            }
        }
    });
    let mut spec = with_timeout(
        ToolSpec::new(
            metadata,
            "Reply to the current bot conversation with native mentions",
            permission,
            Arc::new(ReplyToChannelHandler),
            schema,
        ),
        60_000,
        Some(60_000),
    );
    spec.validate_input = Some(Arc::new(|input, _ctx| {
        parse_reply_to_channel_input(input)
            .map(|_| ())
            .map_err(|message| ToolHandlerFailure::new(1, message))
    }));
    spec
}

// -----------------------------------------------
// ListModels
// -----------------------------------------------

pub struct ListModelsHandler;

#[async_trait]
impl ToolHandler for ListModelsHandler {
    async fn handle(&self, input: Value, context: &ToolContext) -> Result<Value, ToolError> {
        validate_empty_object(&input).map_err(|message| handler_failure(1, message))?;
        let Some(port) = context.ports.model_catalog.clone() else {
            return Err(handler_failure(
                LIST_MODELS_CATALOG_UNAVAILABLE_CODE,
                "model_catalog_unavailable: this session cannot list models — the host did not provide a model catalog. This is a capability gap, not an empty configuration. Omit `subagent_model` on CreateWorkflow and AmendWorkflow; the workflow's subagents will run on the session model.",
            ));
        };
        let catalog = port.list_models().await?;
        let mut output = serde_json::Map::new();
        if let Some(current) = &catalog.current {
            output.insert("current".into(), json!(current));
        }
        let models: Vec<Value> = catalog
            .models
            .iter()
            .map(|entry| {
                let mut row = serde_json::Map::new();
                row.insert(
                    "id".into(),
                    json!(format!("{}/{}", entry.provider, entry.model)),
                );
                row.insert("providerId".into(), json!(entry.provider));
                row.insert("modelId".into(), json!(entry.model));
                if let Some(label) = &entry.display_name {
                    row.insert("providerLabel".into(), json!(label));
                }
                row.insert("reasoningLevels".into(), json!(entry.reasoning_levels));
                if let Some(level) = &entry.default_reasoning_level {
                    row.insert("defaultReasoningLevel".into(), json!(level));
                }
                if let Some(context_window) = entry.context_window {
                    row.insert("contextWindow".into(), json!(context_window));
                }
                if let Some(reason) = &entry.disabled_reason {
                    row.insert("disabledReason".into(), json!(reason));
                }
                Value::Object(row)
            })
            .collect();
        output.insert("models".into(), Value::Array(models));
        Ok(Value::Object(output))
    }
}

pub fn format_list_models_model_content(output: &Value) -> String {
    let models = output
        .get("models")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    if models.is_empty() {
        return "<models count=\"0\">\nNo models are configured on this host. Omit `subagent_model`: the workflow's subagents run on the session model.\n</models>".to_string();
    }
    let current = output.get("current").and_then(Value::as_str);
    let lines: Vec<String> = models
        .iter()
        .map(|model| {
            let id = model.get("id").and_then(Value::as_str).unwrap_or("");
            let mut parts = vec![id.to_string()];
            if let Some(label) = model.get("providerLabel").and_then(Value::as_str) {
                parts.push(format!(" — {label}"));
            }
            if let Some(levels) = model.get("reasoningLevels").and_then(Value::as_array) {
                if !levels.is_empty() {
                    let level_names = levels
                        .iter()
                        .filter_map(Value::as_str)
                        .collect::<Vec<_>>()
                        .join(",");
                    let fallback = model
                        .get("defaultReasoningLevel")
                        .and_then(Value::as_str)
                        .map(|level| format!(" (default {level})"))
                        .unwrap_or_default();
                    parts.push(format!("; levels: {level_names}{fallback}"));
                }
            }
            if Some(id) == current {
                parts.push(" [current]".to_string());
            }
            if let Some(reason) = model.get("disabledReason").and_then(Value::as_str) {
                parts.push(format!(" [disabled: {reason}]"));
            }
            parts.join("")
        })
        .collect();
    format!(
        "<models count=\"{}\">\n{}\n</models>",
        models.len(),
        lines.join("\n")
    )
}

pub fn create_list_models_tool_spec() -> ToolSpec {
    let metadata = ToolMetadata::new(
        LIST_MODELS_TOOL_NAME,
        true,
        false,
        true,
        SideEffectScope::None,
        RiskLevel::Low,
        false,
    )
    .description(
        "Lists the models this host has configured, so another tool can be pointed at one.\n\n- Each row's `id` (`providerId/modelId`) pastes verbatim into the `model` field of CreateSession, or the `subagent_model` field of CreateWorkflow or AmendWorkflow. Append `$<level>` to pick a reasoning level from that row's `reasoningLevels`.\n- This tool does NOT change the model you are running on, and no tool changes an existing session's model. It only picks the model for a session or a workflow subagent you are about to create.\n- The model the session is on right now is marked `[current]`. Omitting the field uses the configured default, which is not necessarily that one.\n- A row marked `disabled` cannot be used (no API key, disabled by policy). Resolve that with the user rather than picking around it silently.",
    )
    .should_defer(true)
    .timeout_ms(10_000)
    .max_output_bytes(24_000);
    let permission = PermBuilder::new(
        "listModels",
        "ListModels reads the host's configured model catalog",
    )
    .risk(RiskLevel::Low)
    .scope(SideEffectScope::None)
    .needs_approval(false)
    .patterns(&[ToolPermissionPatternSource::ToolName])
    .allow_patterns(&[ToolPermissionPatternSource::ToolName])
    .build();
    let schema = json!({
        "type": "object",
        "properties": {},
        "additionalProperties": false
    });
    let mut spec = with_timeout(
        ToolSpec::new(
            metadata,
            "List the models this host has configured, for choosing a new session or subagent model",
            permission,
            Arc::new(ListModelsHandler),
            schema,
        ),
        10_000,
        Some(10_000),
    );
    spec.validate_input = Some(Arc::new(|input, _ctx| {
        validate_empty_object(input).map_err(|message| ToolHandlerFailure::new(1, message))
    }));
    spec.format_model_content = Some(Arc::new(format_list_models_model_content));
    spec
}

// -----------------------------------------------
// ToolSearch
// -----------------------------------------------

fn parse_tool_search_input(input: &Value) -> Result<(String, u32), String> {
    check_allowed_fields(input, &["query", "max_results"])?;
    let object = input.as_object().expect("checked object");
    let Some(query) = object.get("query").and_then(Value::as_str) else {
        return Err("`query` must be a string".to_string());
    };
    let max_results = match object.get("max_results") {
        None | Some(Value::Null) => 5,
        Some(Value::Number(number)) => {
            let Some(value) = number.as_f64().filter(|value| value.is_finite()) else {
                return Err("`max_results` must be a finite number".to_string());
            };
            if value < 0.0 {
                return Err("`max_results` must not be negative".to_string());
            }
            value.min(100.0) as u32
        }
        Some(_) => return Err("`max_results` must be a number".to_string()),
    };
    Ok((query.to_string(), max_results))
}

pub struct ToolSearchHandler;

#[async_trait]
impl ToolHandler for ToolSearchHandler {
    async fn handle(&self, input: Value, context: &ToolContext) -> Result<Value, ToolError> {
        let (query, max_results) =
            parse_tool_search_input(&input).map_err(|message| handler_failure(1, message))?;
        let Some(port) = context.ports.tool_search.clone() else {
            return Err(configuration_error(
                "ToolSearch is not enabled for this request.",
            ));
        };
        let payload = port.search(&query, max_results, context).await?;
        let Some(object) = payload.as_object() else {
            return Err(execution_error(
                "tool_search_invalid_response",
                "ToolSearchPort returned a non-object payload",
            ));
        };
        let mut output = serde_json::Map::new();
        output.insert("query".into(), json!(query));
        output.insert(
            "matches".into(),
            match object.get("matches").and_then(Value::as_array) {
                Some(matches) => Value::Array(matches.clone()),
                None => Value::Array(Vec::new()),
            },
        );
        output.insert(
            "total_deferred_tools".into(),
            json!(object
                .get("total_deferred_tools")
                .and_then(Value::as_u64)
                .unwrap_or(0)),
        );
        // Deferred-tool definitions (name/description/schema) are forwarded so
        // the model can call a matched tool immediately in `local`/`auto`
        // tool-search mode, where the contract itself is not visible.
        if let Some(tools) = object.get("tools").and_then(Value::as_array) {
            output.insert("tools".into(), Value::Array(tools.clone()));
        }
        for key in ["pending_mcp_servers", "failed_mcp_servers"] {
            if let Some(value) = object.get(key) {
                output.insert(key.to_string(), value.clone());
            }
        }
        Ok(Value::Object(output))
    }
}

pub fn format_tool_search_model_content(output: &Value) -> String {
    // When the port supplied full definitions, render them as a `<functions>`
    // block so the model can invoke a deferred tool right away.
    if let Some(tools) = output
        .get("tools")
        .and_then(Value::as_array)
        .filter(|tools| !tools.is_empty())
    {
        let mut text = String::from("<functions>\n");
        for tool in tools {
            let Some(name) = tool.get("name").and_then(Value::as_str) else {
                continue;
            };
            let description = tool
                .get("description")
                .and_then(Value::as_str)
                .unwrap_or_default();
            let schema = tool
                .get("inputSchema")
                .cloned()
                .unwrap_or_else(|| json!({"type": "object"}));
            text.push_str(&format!(
                "<function name=\"{name}\">\n{description}\nParameters: {schema}\n</function>\n"
            ));
        }
        text.push_str("</functions>");
        return text;
    }
    let matches: Vec<String> = output
        .get("matches")
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(Value::as_str)
                .map(|name| name.to_string())
                .collect()
        })
        .unwrap_or_default();
    if !matches.is_empty() {
        return matches.join("\n");
    }
    let pending: Vec<String> = output
        .get("pending_mcp_servers")
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(Value::as_str)
                .map(|name| name.to_string())
                .collect()
        })
        .unwrap_or_default();
    let failed: Vec<String> = output
        .get("failed_mcp_servers")
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(|item| {
                    let name = item.get("name").and_then(Value::as_str)?;
                    Some(match item.get("error").and_then(Value::as_str) {
                        Some(error) => format!("{name}: \"{error}\""),
                        None => name.to_string(),
                    })
                })
                .collect()
        })
        .unwrap_or_default();
    if pending.is_empty() && failed.is_empty() {
        return NO_MATCHING_TOOLS_MESSAGE.to_string();
    }
    let mut text = String::from("No matching deferred tools found");
    if !pending.is_empty() {
        text.push_str(&format!(
            ". Some MCP servers are still connecting: {}. Their tools will become available shortly — try searching again.",
            pending.join(", ")
        ));
    }
    if !failed.is_empty() {
        text.push_str(&format!(
            ". Note: these configured MCP servers failed to connect, so their tools are unavailable for this session: {}. Treat this as a connection failure — do not conclude the capability is unconfigured.",
            failed.join("; ")
        ));
    }
    text
}

pub fn create_tool_search_tool_spec() -> ToolSpec {
    let description = [
        "Fetches full schema definitions for deferred tools so they can be called.",
        "",
        "Deferred tools appear by name in <system-reminder> messages. Until fetched, only the name is known — there is no parameter schema, so the tool cannot be invoked. This tool takes a query, matches it against the deferred tool list, and returns the matched tools' complete JSONSchema definitions inside a <functions> block. Once a tool's schema appears in that result, it is callable exactly like any tool defined at the top of the prompt.",
        "",
        "Query forms:",
        "Regular expressions are not supported. Use space-separated keywords for broad searches, or \"select:<name>[,<name>...]\" for exact tool names.",
        "",
        "- \"select:TaskStop,mcp__byob__browser_navigate\" — fetch these exact deferred tools by name",
        "- \"notebook jupyter\" — keyword search, up to max_results best matches",
    ]
    .join("\n");
    let metadata = ToolMetadata::new(
        TOOL_SEARCH_TOOL_NAME,
        true,
        false,
        true,
        SideEffectScope::None,
        RiskLevel::Low,
        false,
    )
    .description(description)
    .timeout_ms(10_000)
    .max_output_bytes(100_000);
    let permission = PermBuilder::new("tool.search", "Search the current allowed tool catalog")
        .risk(RiskLevel::Low)
        .scope(SideEffectScope::None)
        .needs_approval(false)
        .patterns(&[ToolPermissionPatternSource::ToolName])
        .allow_patterns(&[ToolPermissionPatternSource::ToolName])
        .build();
    let schema = json!({
        "type": "object",
        "properties": {
            "query": {
                "type": "string",
                "description": "Query to find deferred tools. Use \"select:<tool_name>\" for direct selection, or keywords to search. Regular expressions are not supported."
            },
            "max_results": {
                "type": "number",
                "description": "Maximum number of results to return (default: 5)"
            }
        },
        "required": ["query"],
        "additionalProperties": false
    });
    let mut spec = with_timeout(
        ToolSpec::new(
            metadata,
            "Search available tools and load their definitions",
            permission,
            Arc::new(ToolSearchHandler),
            schema,
        ),
        10_000,
        Some(10_000),
    );
    spec.aliases = vec![TOOL_SEARCH_ALIAS.to_string()];
    spec.validate_input = Some(Arc::new(|input, _ctx| {
        parse_tool_search_input(input)
            .map(|_| ())
            .map_err(|message| ToolHandlerFailure::new(1, message))
    }));
    spec.format_model_content = Some(Arc::new(format_tool_search_model_content));
    spec
}

// -----------------------------------------------
// WaitForMcpServers
// -----------------------------------------------

fn parse_wait_for_mcp_input(input: &Value) -> Result<Option<Vec<String>>, String> {
    let Some(object) = input.as_object() else {
        return Err("WaitForMcpServers input must be an object".to_string());
    };
    match object.get("servers") {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Array(items)) => {
            let mut servers = Vec::with_capacity(items.len());
            for item in items {
                let Some(name) = item.as_str() else {
                    return Err("`servers` must be an array of strings".to_string());
                };
                servers.push(name.to_string());
            }
            Ok(Some(servers))
        }
        Some(_) => Err("`servers` must be an array of strings".to_string()),
    }
}

fn string_array(value: Option<&Value>) -> Vec<String> {
    value
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(Value::as_str)
                .map(|item| item.to_string())
                .collect()
        })
        .unwrap_or_default()
}

pub struct WaitForMcpServersHandler;

#[async_trait]
impl ToolHandler for WaitForMcpServersHandler {
    async fn handle(&self, input: Value, context: &ToolContext) -> Result<Value, ToolError> {
        let servers =
            parse_wait_for_mcp_input(&input).map_err(|message| handler_failure(1, message))?;
        let Some(port) = context.ports.mcp_server_wait.clone() else {
            return Err(handler_failure(
                WAIT_FOR_MCP_SERVERS_UNAVAILABLE_CODE,
                "mcp_server_wait_unavailable: this session has no MCP servers to wait for.",
            ));
        };
        let payload = port
            .wait(
                servers.as_deref(),
                WAIT_FOR_MCP_SERVERS_PORT_TIMEOUT_MS,
                context,
            )
            .await?;
        let object = payload.as_object();
        Ok(json!({
            "ready": object.and_then(|map| map.get("ready")).and_then(Value::as_bool).unwrap_or(false),
            "connected": string_array(object.and_then(|map| map.get("connected"))),
            "failed": string_array(object.and_then(|map| map.get("failed"))),
            "stillPending": string_array(object.and_then(|map| map.get("stillPending"))),
            "needsAuth": string_array(object.and_then(|map| map.get("needsAuth"))),
            "disabled": string_array(object.and_then(|map| map.get("disabled"))),
            "unknown": string_array(object.and_then(|map| map.get("unknown"))),
            "isError": object.and_then(|map| map.get("isError")).and_then(Value::as_bool).unwrap_or(false),
        }))
    }
}

pub fn format_wait_for_mcp_model_content(output: &Value) -> String {
    let ready = output
        .get("ready")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let groups = [
        (
            "connected",
            "Connected (their tools are now available — call them directly)",
        ),
        ("failed", "Failed to connect"),
        (
            "stillPending",
            "Still connecting (try again or proceed without)",
        ),
        (
            "needsAuth",
            "Needs authentication (ask the user to authorize them in the WitCode MCP settings)",
        ),
        (
            "disabled",
            "Disabled (ask the user to enable them in the WitCode MCP settings)",
        ),
        (
            "unknown",
            "Unknown (no MCP server with this name is configured)",
        ),
    ];
    let mut lines = vec![format!("ready: {ready}")];
    for (key, label) in groups {
        let names = string_array(output.get(key));
        if !names.is_empty() {
            lines.push(format!("{label}: {}", names.join(", ")));
        }
    }
    lines.join("\n")
}

pub fn create_wait_for_mcp_servers_tool_spec() -> ToolSpec {
    let metadata = ToolMetadata::new(
        WAIT_FOR_MCP_SERVERS_TOOL_NAME,
        true,
        false,
        false,
        SideEffectScope::None,
        RiskLevel::Low,
        false,
    )
    .description(
        "Wait for MCP servers that are still connecting and whose tools are not\nyet in your tool list. Pass `servers` to wait for specific ones, or omit\nit to wait for all pending servers (once none is pending, a call without\n`servers` reports any server that failed to connect or is not configured).\n\nIf the user's request needs tools from a still-connecting server, call this\ntool to wait for it. Once it connects, its tools will be added to your tool\nlist and you can use them directly. Returns ready=true when servers are\nready, ready=false if they failed to connect, need authentication, or are\ndisabled.\n\nYou do not need to ask the user for confirmation to use this tool.",
    )
    .should_defer(false)
    .timeout_ms(15_000)
    .max_output_bytes(10_000);
    let permission = PermBuilder::new(
        "waitForMcpServers",
        "WaitForMcpServers only waits for configured MCP servers that are already connecting",
    )
    .risk(RiskLevel::Low)
    .scope(SideEffectScope::None)
    .needs_approval(false)
    .patterns(&[ToolPermissionPatternSource::ToolName])
    .allow_patterns(&[ToolPermissionPatternSource::ToolName])
    .build();
    let schema = json!({
        "type": "object",
        "properties": {
            "servers": {
                "type": "array",
                "items": {"type": "string"},
                "description": "Server names to wait for (default: all pending)"
            }
        }
    });
    let mut spec = with_timeout(
        ToolSpec::new(
            metadata,
            "Wait for MCP servers that are still connecting",
            permission,
            Arc::new(WaitForMcpServersHandler),
            schema,
        ),
        15_000,
        Some(15_000),
    );
    spec.validate_input = Some(Arc::new(|input, _ctx| {
        parse_wait_for_mcp_input(input)
            .map(|_| ())
            .map_err(|message| ToolHandlerFailure::new(1, message))
    }));
    spec.format_model_content = Some(Arc::new(format_wait_for_mcp_model_content));
    spec
}

// -----------------------------------------------
// SearchPlugins / SuggestPluginInstall
// -----------------------------------------------

fn require_plugin_discovery(
    context: &ToolContext,
) -> Result<Arc<dyn crate::tool::ports::PluginDiscoveryPort>, ToolError> {
    if context.runtime_scope == RuntimeScope::Subagent {
        return Err(configuration_error(
            "Plugin discovery is unavailable in this client.",
        ));
    }
    context
        .ports
        .plugin_discovery
        .clone()
        .ok_or_else(|| configuration_error("Plugin discovery is unavailable in this client."))
}

fn parse_search_plugins_input(input: &Value) -> Result<(String, Option<String>), String> {
    check_allowed_fields(input, &["query", "cursor"])?;
    let object = input.as_object().expect("checked object");
    let Some(query) = object.get("query").and_then(Value::as_str) else {
        return Err("`query` must be a string".to_string());
    };
    let trimmed = query.trim();
    if trimmed.is_empty() || trimmed.chars().count() > 2000 {
        return Err("`query` must contain between 1 and 2000 characters".to_string());
    }
    let cursor = match object.get("cursor") {
        None | Some(Value::Null) => None,
        Some(Value::String(value)) if value.chars().count() <= 2000 => Some(value.clone()),
        Some(Value::String(_)) => {
            return Err("`cursor` must contain at most 2000 characters".to_string())
        }
        Some(_) => return Err("`cursor` must be a string".to_string()),
    };
    Ok((trimmed.to_string(), cursor))
}

pub struct SearchPluginsHandler;

#[async_trait]
impl ToolHandler for SearchPluginsHandler {
    async fn handle(&self, input: Value, context: &ToolContext) -> Result<Value, ToolError> {
        let port = require_plugin_discovery(context)?;
        let (query, cursor) =
            parse_search_plugins_input(&input).map_err(|message| handler_failure(1, message))?;
        let payload = port.search(&query, cursor.as_deref()).await?;
        let Some(object) = payload.as_object() else {
            return Err(execution_error(
                "plugin_discovery_invalid_response",
                "PluginDiscoveryPort returned a non-object search response",
            ));
        };
        let Some(plugins) = object.get("plugins").and_then(Value::as_array) else {
            return Err(execution_error(
                "plugin_discovery_invalid_response",
                "PluginDiscoveryPort returned a search response without a plugins array",
            ));
        };
        let mut output = serde_json::Map::new();
        output.insert(
            "plugins".into(),
            Value::Array(plugins.iter().take(10).cloned().collect()),
        );
        if let Some(cursor) = object.get("cursor").and_then(Value::as_str) {
            output.insert("cursor".into(), json!(cursor));
        }
        output.insert(
            "stale".into(),
            json!(object
                .get("stale")
                .and_then(Value::as_bool)
                .unwrap_or(false)),
        );
        Ok(Value::Object(output))
    }
}

pub fn create_search_plugins_tool_spec() -> ToolSpec {
    let metadata = ToolMetadata::new(
        SEARCH_PLUGINS_TOOL_NAME,
        true,
        false,
        true,
        SideEffectScope::Network,
        RiskLevel::Low,
        false,
    )
    .description(
        "Search the official WitCode plugin marketplace for capabilities that would materially help the user's current task.",
    )
    .should_defer(true)
    .timeout_ms(30_000)
    .max_output_bytes(24_000);
    let permission = PermBuilder::new("plugins.search", "Read official plugin catalog")
        .risk(RiskLevel::Low)
        .scope(SideEffectScope::Network)
        .needs_approval(false)
        .patterns(&[ToolPermissionPatternSource::ToolName])
        .build();
    let schema = json!({
        "type": "object",
        "properties": {
            "query": {"type": "string", "minLength": 1, "maxLength": 2000},
            "cursor": {"type": "string", "maxLength": 2000}
        },
        "required": ["query"],
        "additionalProperties": false
    });
    let mut spec = with_timeout(
        ToolSpec::new(
            metadata,
            "Discover official plugins for the current task",
            permission,
            Arc::new(SearchPluginsHandler),
            schema,
        ),
        30_000,
        Some(30_000),
    );
    spec.validate_input = Some(Arc::new(|input, _ctx| {
        parse_search_plugins_input(input)
            .map(|_| ())
            .map_err(|message| ToolHandlerFailure::new(1, message))
    }));
    spec
}

struct SuggestPluginInput {
    plugin_id: String,
    reason: String,
    reconsider: bool,
}

fn parse_suggest_plugin_input(input: &Value) -> Result<SuggestPluginInput, String> {
    check_allowed_fields(input, &["pluginId", "reason", "reconsider"])?;
    let object = input.as_object().expect("checked object");
    let plugin_id = object
        .get("pluginId")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty() && value.chars().count() <= 2000)
        .ok_or_else(|| "`pluginId` must contain between 1 and 2000 characters".to_string())?
        .to_string();
    let reason = object
        .get("reason")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty() && value.chars().count() <= 2000)
        .ok_or_else(|| "`reason` must contain between 1 and 2000 characters".to_string())?
        .to_string();
    let reconsider = match object.get("reconsider") {
        None | Some(Value::Null) => false,
        Some(Value::Bool(value)) => *value,
        Some(_) => return Err("`reconsider` must be a boolean".to_string()),
    };
    Ok(SuggestPluginInput {
        plugin_id,
        reason,
        reconsider,
    })
}

pub struct SuggestPluginInstallHandler;

#[async_trait]
impl ToolHandler for SuggestPluginInstallHandler {
    async fn handle(&self, input: Value, context: &ToolContext) -> Result<Value, ToolError> {
        let port = require_plugin_discovery(context)?;
        let parsed =
            parse_suggest_plugin_input(&input).map_err(|message| handler_failure(1, message))?;
        let payload = port
            .suggest_install(&parsed.plugin_id, &parsed.reason, parsed.reconsider)
            .await?;
        let Some(object) = payload.as_object() else {
            return Err(execution_error(
                "plugin_discovery_invalid_response",
                "PluginDiscoveryPort returned a non-object suggest response",
            ));
        };
        let Some(status) = object.get("status").and_then(Value::as_str) else {
            return Err(execution_error(
                "plugin_discovery_invalid_response",
                "PluginDiscoveryPort returned a suggest response without status",
            ));
        };
        let message = object
            .get("message")
            .and_then(Value::as_str)
            .ok_or_else(|| {
                execution_error(
                    "plugin_discovery_invalid_response",
                    "PluginDiscoveryPort returned a suggest response without message",
                )
            })?;
        let mut output = serde_json::Map::new();
        output.insert("pluginId".into(), json!(parsed.plugin_id));
        output.insert("status".into(), json!(status));
        output.insert("message".into(), json!(message));
        if let Some(activation) = object.get("activation") {
            output.insert("activation".into(), activation.clone());
        }
        Ok(Value::Object(output))
    }
}

pub fn create_suggest_plugin_install_tool_spec() -> ToolSpec {
    let metadata = ToolMetadata::new(
        SUGGEST_PLUGIN_INSTALL_TOOL_NAME,
        false,
        false,
        false,
        SideEffectScope::System,
        RiskLevel::Medium,
        false,
    )
    .description(
        "Show an official plugin card and wait for explicit confirmation or skip. Confirming installation installs the plugin and enables it in the current workspace; an installed plugin is enabled only in the current workspace.",
    )
    .should_defer(true)
    .max_output_bytes(24_000);
    let permission = PermBuilder::new(
        "plugins.suggestInstall",
        "Show the explicit installation confirmation card",
    )
    .risk(RiskLevel::Medium)
    .scope(SideEffectScope::System)
    .needs_approval(false)
    .confirmation_handled_by_tool(true)
    .patterns(&[ToolPermissionPatternSource::ToolName])
    .build();
    let schema = json!({
        "type": "object",
        "properties": {
            "pluginId": {"type": "string", "minLength": 1, "maxLength": 2000},
            "reason": {"type": "string", "minLength": 1, "maxLength": 2000},
            "reconsider": {"type": "boolean"}
        },
        "required": ["pluginId", "reason"],
        "additionalProperties": false
    });
    let mut spec = ToolSpec::new(
        metadata,
        "Request explicit installation or enablement of an official plugin",
        permission,
        Arc::new(SuggestPluginInstallHandler),
        schema,
    );
    spec.timeout = ToolTimeoutPolicy::None;
    spec.validate_input = Some(Arc::new(|input, _ctx| {
        parse_suggest_plugin_input(input)
            .map(|_| ())
            .map_err(|message| ToolHandlerFailure::new(1, message))
    }));
    spec
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::error::{CoreError, CoreErrorType};
    use crate::tool::cancel::CancelToken;
    use crate::tool::context::{
        validate_topic_input_source, InMemorySessionState, SessionStorePort, ToolValidationContext,
        TopicContextMessage, TopicInputBotGroupSource, TopicInputIntent, TopicResourceMessageCount,
    };
    use crate::tool::ports::{
        ChannelReplyPort, McpServerWaitPort, ModelCatalog, ModelCatalogPort, ModelEntry,
        PluginDiscoveryPort, ToolPorts, ToolSearchPort, TopicResourceOutput, TopicResourcePort,
        TopicResourceRequest,
    };
    use crate::tool::schema::validate_json_schema_value;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Mutex;

    struct GoalStore;

    impl SessionStorePort for GoalStore {
        fn read_todos(
            &self,
            _session_id: &str,
        ) -> Result<Vec<crate::tool::context::TodoItem>, CoreError> {
            Ok(Vec::new())
        }

        fn update_todos(
            &self,
            _session_id: &str,
            _todos: Vec<crate::tool::context::TodoItem>,
        ) -> Result<(), CoreError> {
            Ok(())
        }

        fn read_goal(&self, session_id: &str) -> Result<Option<Value>, CoreError> {
            Ok(Some(json!({
                "sessionID": session_id,
                "targetID": "goal_1",
                "objective": "ship it",
                "summaryTitle": null,
                "status": "active",
                "tokenBudget": null,
                "tokensUsed": 0,
                "timeUsedSeconds": 0,
                "time": {"created": 1, "updated": 1}
            })))
        }
    }

    #[tokio::test]
    async fn goal_read_reads_session_goal_and_requires_store() {
        let dir = tempfile::tempdir().unwrap();
        let ctx = ToolContext::new(dir.path(), dir.path(), "session-goal");
        let error = GoalReadHandler.handle(json!({}), &ctx).await.unwrap_err();
        match error {
            ToolError::Core(core) => {
                assert_eq!(core.error_type, CoreErrorType::ConfigurationError);
                assert_eq!(
                    core.message,
                    "SessionStorePort is not configured for GoalRead"
                );
            }
            other => panic!("unexpected {other:?}"),
        }
        let ctx = ctx.with_session_store(Arc::new(GoalStore));
        let output = GoalReadHandler.handle(json!({}), &ctx).await.unwrap();
        assert_eq!(output["goal"]["objective"], "ship it");
        assert_eq!(output["goal"]["sessionID"], "session-goal");
        assert!(GoalReadHandler.handle(json!({"x": 1}), &ctx).await.is_err());
        let empty_ctx = ToolContext::new(dir.path(), dir.path(), "session-goal")
            .with_session_store(Arc::new(InMemorySessionState::default()));
        let output = GoalReadHandler.handle(json!({}), &empty_ctx).await.unwrap();
        assert_eq!(output["goal"], Value::Null);
    }

    struct TopicIntentStore {
        session_id: String,
        intent: Option<TopicInputIntent>,
        ignore_input_filter: bool,
        error: Option<CoreError>,
        calls: Arc<AtomicUsize>,
        cancel_on_read: Option<CancelToken>,
    }

    impl TopicIntentStore {
        fn new(session_id: &str, intent: Option<TopicInputIntent>) -> Self {
            Self {
                session_id: session_id.to_string(),
                intent,
                ignore_input_filter: false,
                error: None,
                calls: Arc::new(AtomicUsize::new(0)),
                cancel_on_read: None,
            }
        }

        fn ignoring_input_filter(mut self) -> Self {
            self.ignore_input_filter = true;
            self
        }

        fn with_error(mut self, error: CoreError) -> Self {
            self.error = Some(error);
            self
        }

        fn cancelling_on_read(mut self, cancel: CancelToken) -> Self {
            self.cancel_on_read = Some(cancel);
            self
        }

        fn calls(&self) -> Arc<AtomicUsize> {
            Arc::clone(&self.calls)
        }
    }

    impl SessionStorePort for TopicIntentStore {
        fn read_todos(
            &self,
            _session_id: &str,
        ) -> Result<Vec<crate::tool::context::TodoItem>, CoreError> {
            Ok(Vec::new())
        }

        fn update_todos(
            &self,
            _session_id: &str,
            _todos: Vec<crate::tool::context::TodoItem>,
        ) -> Result<(), CoreError> {
            Ok(())
        }

        fn read_topic_input_intent(
            &self,
            session_id: &str,
            input_id: Option<&str>,
        ) -> Result<Option<TopicInputIntent>, CoreError> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            if let Some(cancel) = &self.cancel_on_read {
                cancel.cancel();
            }
            if let Some(error) = &self.error {
                return Err(error.clone());
            }
            if session_id != self.session_id {
                return Ok(None);
            }
            let Some(intent) = &self.intent else {
                return Ok(None);
            };
            if !self.ignore_input_filter {
                if let Some(filter) = input_id {
                    if filter != intent.source_command_id {
                        return Ok(None);
                    }
                }
            }
            Ok(Some(intent.clone()))
        }
    }

    struct RecordingTopicResourcePort {
        requests: Arc<Mutex<Vec<TopicResourceRequest>>>,
        output: TopicResourceOutput,
        error: Option<CoreError>,
        cancel_on_read: Option<CancelToken>,
    }

    #[async_trait]
    impl TopicResourcePort for RecordingTopicResourcePort {
        async fn read(
            &self,
            request: TopicResourceRequest,
            _context: &ToolContext,
        ) -> Result<TopicResourceOutput, CoreError> {
            self.requests.lock().unwrap().push(request);
            if let Some(cancel) = &self.cancel_on_read {
                cancel.cancel();
            }
            if let Some(error) = &self.error {
                return Err(error.clone());
            }
            Ok(self.output.clone())
        }
    }

    fn sample_output(message_id: &str, index: i64) -> TopicResourceOutput {
        TopicResourceOutput {
            status: "success".into(),
            path: "/managed/attachments/topic-resource.txt".into(),
            file_name: "resource.txt".into(),
            mime: "text/plain".into(),
            bytes: 5,
            message_id: message_id.into(),
            index,
        }
    }

    fn recording_port(
        output: TopicResourceOutput,
    ) -> (
        Arc<dyn TopicResourcePort>,
        Arc<Mutex<Vec<TopicResourceRequest>>>,
    ) {
        let requests = Arc::new(Mutex::new(Vec::new()));
        let port: Arc<dyn TopicResourcePort> = Arc::new(RecordingTopicResourcePort {
            requests: Arc::clone(&requests),
            output,
            error: None,
            cancel_on_read: None,
        });
        (port, requests)
    }

    fn failing_port(
        error: CoreError,
    ) -> (
        Arc<dyn TopicResourcePort>,
        Arc<Mutex<Vec<TopicResourceRequest>>>,
    ) {
        let requests = Arc::new(Mutex::new(Vec::new()));
        let port: Arc<dyn TopicResourcePort> = Arc::new(RecordingTopicResourcePort {
            requests: Arc::clone(&requests),
            output: sample_output("msg_1", 0),
            error: Some(error),
            cancel_on_read: None,
        });
        (port, requests)
    }

    fn cancelling_port(
        output: TopicResourceOutput,
        cancel: CancelToken,
    ) -> (
        Arc<dyn TopicResourcePort>,
        Arc<Mutex<Vec<TopicResourceRequest>>>,
    ) {
        let requests = Arc::new(Mutex::new(Vec::new()));
        let port: Arc<dyn TopicResourcePort> = Arc::new(RecordingTopicResourcePort {
            requests: Arc::clone(&requests),
            output,
            error: None,
            cancel_on_read: Some(cancel),
        });
        (port, requests)
    }

    fn trusted_source() -> TopicInputBotGroupSource {
        TopicInputBotGroupSource {
            bot_id: "bot_1".into(),
            chat_id: "chat_1".into(),
            thread_id: Some("thread_1".into()),
            authorization_id: Some("auth_1".into()),
            resource_messages: None,
            topic_context_messages: None,
        }
    }

    fn trusted_intent(source: TopicInputBotGroupSource) -> TopicInputIntent {
        TopicInputIntent {
            source_command_id: "A1".into(),
            bot_group_source: Some(source),
        }
    }

    fn topic_context_with_port(
        dir: &std::path::Path,
        intent: Option<TopicInputIntent>,
        port: Option<Arc<dyn TopicResourcePort>>,
    ) -> ToolContext {
        let store = TopicIntentStore::new("session-topic", intent);
        let mut context =
            ToolContext::new(dir, dir, "session-topic").with_session_store(Arc::new(store));
        context.ports.topic_resource = port;
        context
    }

    fn assert_core_message(error: &ToolError, expected: &str) {
        match error {
            ToolError::Core(core) => assert_eq!(core.message, expected),
            other => panic!("unexpected {other:?}"),
        }
    }

    #[tokio::test]
    async fn read_topic_resource_fails_closed_without_session_store() {
        let dir = tempfile::tempdir().unwrap();
        let ctx = ToolContext::new(dir.path(), dir.path(), "session-topic");
        let error = ReadTopicResourceHandler
            .handle(json!({"messageId": "msg_1"}), &ctx)
            .await
            .unwrap_err();
        match error {
            ToolError::Core(core) => {
                assert_eq!(core.error_type, CoreErrorType::ConfigurationError);
                assert_eq!(
                    core.message,
                    "SessionStorePort is not configured for ReadTopicResource"
                );
            }
            other => panic!("unexpected {other:?}"),
        }
        for invalid in [
            json!({"messageId": ""}),
            json!({"messageId": "m", "index": -1}),
            json!({"messageId": "m", "inputId": ""}),
            json!({"messageId": "m", "extra": true}),
            json!({}),
        ] {
            assert!(ReadTopicResourceHandler
                .handle(invalid, &ctx)
                .await
                .is_err());
        }
    }

    #[tokio::test]
    async fn read_topic_resource_fails_closed_without_port() {
        let dir = tempfile::tempdir().unwrap();
        let ctx = topic_context_with_port(dir.path(), Some(trusted_intent(trusted_source())), None);
        let error = ReadTopicResourceHandler
            .handle(json!({"messageId": "msg_1"}), &ctx)
            .await
            .unwrap_err();
        match error {
            ToolError::Core(core) => {
                assert_eq!(core.error_type, CoreErrorType::ConfigurationError);
                assert_eq!(
                    core.message,
                    "Topic attachment retrieval is unavailable on this runtime"
                );
            }
            other => panic!("unexpected {other:?}"),
        }
        // 无可信意图时，在检查 port 之前就以授权错误 fail-closed。
        let no_intent = topic_context_with_port(dir.path(), None, None);
        let error = ReadTopicResourceHandler
            .handle(json!({"messageId": "msg_1"}), &no_intent)
            .await
            .unwrap_err();
        assert_core_message(&error, NO_ADMITTED_TOPIC_AUTHORIZATION_MESSAGE);
    }

    #[tokio::test]
    async fn read_topic_resource_requires_trusted_bot_group_intent() {
        let dir = tempfile::tempdir().unwrap();
        let (port, requests) = recording_port(sample_output("msg_1", 0));
        let cases = vec![
            (None, "missing intent"),
            (
                Some(TopicInputIntent {
                    source_command_id: "A1".into(),
                    bot_group_source: None,
                }),
                "missing botGroupSource",
            ),
            (
                Some(TopicInputIntent {
                    source_command_id: String::new(),
                    bot_group_source: Some(trusted_source()),
                }),
                "empty sourceCommandId",
            ),
            (
                Some(TopicInputIntent {
                    source_command_id: "   ".into(),
                    bot_group_source: Some(trusted_source()),
                }),
                "blank sourceCommandId",
            ),
            (
                Some(trusted_intent(TopicInputBotGroupSource {
                    authorization_id: None,
                    ..trusted_source()
                })),
                "missing authorizationId",
            ),
            (
                Some(trusted_intent(TopicInputBotGroupSource {
                    authorization_id: Some(String::new()),
                    ..trusted_source()
                })),
                "empty authorizationId",
            ),
            (
                Some(trusted_intent(TopicInputBotGroupSource {
                    authorization_id: Some("  ".into()),
                    ..trusted_source()
                })),
                "blank authorizationId",
            ),
            (
                Some(trusted_intent(TopicInputBotGroupSource {
                    thread_id: None,
                    ..trusted_source()
                })),
                "missing threadId",
            ),
            (
                Some(trusted_intent(TopicInputBotGroupSource {
                    thread_id: Some(String::new()),
                    ..trusted_source()
                })),
                "empty threadId",
            ),
            (
                Some(trusted_intent(TopicInputBotGroupSource {
                    thread_id: Some("  ".into()),
                    ..trusted_source()
                })),
                "blank threadId",
            ),
            (
                Some(trusted_intent(TopicInputBotGroupSource {
                    bot_id: String::new(),
                    ..trusted_source()
                })),
                "empty botId",
            ),
            (
                Some(trusted_intent(TopicInputBotGroupSource {
                    bot_id: "  ".into(),
                    ..trusted_source()
                })),
                "blank botId",
            ),
            (
                Some(trusted_intent(TopicInputBotGroupSource {
                    chat_id: String::new(),
                    ..trusted_source()
                })),
                "empty chatId",
            ),
            (
                Some(trusted_intent(TopicInputBotGroupSource {
                    chat_id: " ".into(),
                    ..trusted_source()
                })),
                "blank chatId",
            ),
        ];
        for (intent, label) in cases {
            let ctx = topic_context_with_port(dir.path(), intent, Some(Arc::clone(&port)));
            let error = ReadTopicResourceHandler
                .handle(json!({"messageId": "msg_1"}), &ctx)
                .await
                .unwrap_err();
            match error {
                ToolError::Core(core) => {
                    assert_eq!(core.error_type, CoreErrorType::PermissionDenied, "{label}");
                    assert_eq!(
                        core.message, NO_ADMITTED_TOPIC_AUTHORIZATION_MESSAGE,
                        "{label}"
                    );
                }
                other => panic!("{label}: unexpected {other:?}"),
            }
        }
        assert!(requests.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn read_topic_resource_filters_by_input_id() {
        let dir = tempfile::tempdir().unwrap();
        let (port, requests) = recording_port(sample_output("msg_1", 0));
        // store 按 inputId 过滤：不匹配返回 None → 授权错误
        let ctx = topic_context_with_port(
            dir.path(),
            Some(trusted_intent(trusted_source())),
            Some(Arc::clone(&port)),
        );
        let error = ReadTopicResourceHandler
            .handle(json!({"inputId": "B2", "messageId": "msg_1"}), &ctx)
            .await
            .unwrap_err();
        assert_core_message(&error, NO_ADMITTED_TOPIC_AUTHORIZATION_MESSAGE);
        assert!(requests.lock().unwrap().is_empty());

        // store 忽略过滤时，handler 仍拒绝与 inputId 不匹配的意图
        let store = TopicIntentStore::new("session-topic", Some(trusted_intent(trusted_source())))
            .ignoring_input_filter();
        let ctx = ToolContext::new(dir.path(), dir.path(), "session-topic")
            .with_session_store(Arc::new(store))
            .with_ports(ToolPorts {
                topic_resource: Some(Arc::clone(&port)),
                ..Default::default()
            });
        let error = ReadTopicResourceHandler
            .handle(json!({"inputId": "B2", "messageId": "msg_1"}), &ctx)
            .await
            .unwrap_err();
        assert_core_message(&error, NO_ADMITTED_TOPIC_AUTHORIZATION_MESSAGE);
        assert!(requests.lock().unwrap().is_empty());

        // 匹配的 inputId 通过，并把可信 sourceCommandId 透传给 port
        let mut source = trusted_source();
        source.resource_messages = Some(vec![TopicResourceMessageCount {
            message_id: "msg_1".into(),
            count: 1,
        }]);
        let ctx = topic_context_with_port(dir.path(), Some(trusted_intent(source)), Some(port));
        let output = ReadTopicResourceHandler
            .handle(json!({"inputId": "A1", "messageId": "msg_1"}), &ctx)
            .await
            .unwrap();
        assert_eq!(output["status"], "success");
        let captured = requests.lock().unwrap();
        assert_eq!(captured.len(), 1);
        assert_eq!(captured[0].input_id, "A1");
    }

    #[tokio::test]
    async fn read_topic_resource_validates_snapshot_index_with_input_id() {
        let dir = tempfile::tempdir().unwrap();
        let mut history_source = trusted_source();
        history_source.resource_messages = Some(vec![TopicResourceMessageCount {
            message_id: "msg_1".into(),
            count: 2,
        }]);
        let history_intent = Some(trusted_intent(history_source));

        let (port, requests) = recording_port(sample_output("msg_1", 1));
        let ctx =
            topic_context_with_port(dir.path(), history_intent.clone(), Some(Arc::clone(&port)));
        let output = ReadTopicResourceHandler
            .handle(
                json!({"inputId": "A1", "messageId": "msg_1", "index": 1}),
                &ctx,
            )
            .await
            .unwrap();
        assert_eq!(output["index"], 1);
        assert_eq!(requests.lock().unwrap()[0].resource_index, 1);

        for input in [
            json!({"inputId": "A1", "messageId": "msg_1", "index": 2}),
            json!({"inputId": "A1", "messageId": "msg_1", "index": i64::MAX}),
            json!({"inputId": "A1", "messageId": "msg_other", "index": 0}),
        ] {
            let ctx = topic_context_with_port(
                dir.path(),
                history_intent.clone(),
                Some(Arc::clone(&port)),
            );
            let error = ReadTopicResourceHandler
                .handle(input, &ctx)
                .await
                .unwrap_err();
            assert_core_message(&error, TOPIC_RESOURCE_NOT_INDEXED_MESSAGE);
        }
        assert_eq!(requests.lock().unwrap().len(), 1);

        // topicHistory 存在时不得回退到 topicContext
        let mut history_empty_source = trusted_source();
        history_empty_source.resource_messages = Some(Vec::new());
        history_empty_source.topic_context_messages = Some(vec![TopicContextMessage {
            id: "msg_1".into(),
            attachment_count: 3,
        }]);
        let ctx = topic_context_with_port(
            dir.path(),
            Some(trusted_intent(history_empty_source)),
            Some(Arc::clone(&port)),
        );
        let error = ReadTopicResourceHandler
            .handle(json!({"inputId": "A1", "messageId": "msg_1"}), &ctx)
            .await
            .unwrap_err();
        assert_core_message(&error, TOPIC_RESOURCE_NOT_INDEXED_MESSAGE);
        assert_eq!(requests.lock().unwrap().len(), 1);

        // topicContext 快照
        let mut context_source = trusted_source();
        context_source.topic_context_messages = Some(vec![
            TopicContextMessage {
                id: "msg_1".into(),
                attachment_count: 2,
            },
            TopicContextMessage {
                id: "msg_empty".into(),
                attachment_count: 0,
            },
        ]);
        let context_intent = Some(trusted_intent(context_source));
        let (context_port, context_requests) = recording_port(sample_output("msg_1", 1));
        let ctx = topic_context_with_port(
            dir.path(),
            context_intent.clone(),
            Some(Arc::clone(&context_port)),
        );
        let output = ReadTopicResourceHandler
            .handle(
                json!({"inputId": "A1", "messageId": "msg_1", "index": 1}),
                &ctx,
            )
            .await
            .unwrap();
        assert_eq!(output["index"], 1);
        assert_eq!(context_requests.lock().unwrap()[0].resource_index, 1);
        for input in [
            json!({"inputId": "A1", "messageId": "msg_1", "index": 2}),
            json!({"inputId": "A1", "messageId": "msg_empty", "index": 0}),
            json!({"inputId": "A1", "messageId": "missing", "index": 0}),
        ] {
            let ctx = topic_context_with_port(
                dir.path(),
                context_intent.clone(),
                Some(Arc::clone(&context_port)),
            );
            let error = ReadTopicResourceHandler
                .handle(input, &ctx)
                .await
                .unwrap_err();
            assert_core_message(&error, TOPIC_RESOURCE_NOT_INDEXED_MESSAGE);
        }
        assert_eq!(context_requests.lock().unwrap().len(), 1);

        // 无任何快照却带了 inputId
        let ctx = topic_context_with_port(
            dir.path(),
            Some(trusted_intent(trusted_source())),
            Some(Arc::clone(&port)),
        );
        let error = ReadTopicResourceHandler
            .handle(json!({"inputId": "A1", "messageId": "msg_1"}), &ctx)
            .await
            .unwrap_err();
        assert_core_message(&error, TOPIC_RESOURCE_NOT_INDEXED_MESSAGE);
        assert_eq!(requests.lock().unwrap().len(), 1);

        // 未提供 inputId 时跳过索引校验，index 默认 0
        let (no_filter_port, no_filter_requests) = recording_port(sample_output("msg_any", 3));
        let ctx = topic_context_with_port(
            dir.path(),
            Some(trusted_intent(trusted_source())),
            Some(no_filter_port),
        );
        let output = ReadTopicResourceHandler
            .handle(json!({"messageId": "msg_any", "index": 3}), &ctx)
            .await
            .unwrap();
        assert_eq!(output["index"], 3);
        assert_eq!(no_filter_requests.lock().unwrap()[0].resource_index, 3);

        let (default_port, default_requests) = recording_port(sample_output("msg_any", 0));
        let ctx = topic_context_with_port(
            dir.path(),
            Some(trusted_intent(trusted_source())),
            Some(default_port),
        );
        ReadTopicResourceHandler
            .handle(json!({"messageId": "msg_any"}), &ctx)
            .await
            .unwrap();
        assert_eq!(default_requests.lock().unwrap()[0].resource_index, 0);
    }

    #[tokio::test]
    async fn read_topic_resource_forwards_scoped_request() {
        let dir = tempfile::tempdir().unwrap();
        let (port, requests) = recording_port(TopicResourceOutput {
            status: "success".into(),
            path: "/managed/attachments/topic_1.bin".into(),
            file_name: "report.pdf".into(),
            mime: "application/pdf".into(),
            bytes: 5,
            message_id: "msg_1".into(),
            index: 2,
        });
        let mut source = trusted_source();
        source.resource_messages = Some(vec![TopicResourceMessageCount {
            message_id: "msg_1".into(),
            count: 3,
        }]);
        let store = TopicIntentStore::new(
            "session-topic",
            Some(TopicInputIntent {
                source_command_id: "A1".into(),
                bot_group_source: Some(source),
            }),
        );
        let mut ctx = ToolContext::new(dir.path(), dir.path(), "session-topic")
            .with_session_store(Arc::new(store))
            .with_ports(ToolPorts {
                topic_resource: Some(port),
                ..Default::default()
            });
        ctx.tool_call_id = "call_topic".into();
        ctx.trace_id = "trace_topic".into();

        let response = ReadTopicResourceHandler
            .handle(
                json!({"inputId": "A1", "messageId": "msg_1", "index": 2}),
                &ctx,
            )
            .await
            .unwrap();
        assert_eq!(
            response,
            json!({
                "status": "success",
                "path": "/managed/attachments/topic_1.bin",
                "fileName": "report.pdf",
                "mime": "application/pdf",
                "bytes": 5,
                "messageId": "msg_1",
                "index": 2
            })
        );
        let captured = requests.lock().unwrap();
        assert_eq!(captured.len(), 1);
        let request = &captured[0];
        assert_eq!(request.task_id, "session-topic");
        assert_eq!(request.input_id, "A1");
        assert_eq!(request.authorization_id, "auth_1");
        assert_eq!(request.bot_id, "bot_1");
        assert_eq!(request.chat_id, "chat_1");
        assert_eq!(request.thread_id.as_deref(), Some("thread_1"));
        assert_eq!(request.message_id, "msg_1");
        assert_eq!(request.resource_index, 2);
        assert_eq!(
            request.workspace_path,
            dir.path().to_string_lossy().to_string()
        );
        assert_eq!(request.workspace_identity, None);
        assert_eq!(request.tool_call_id, "call_topic");
        assert_eq!(request.trace_id, "trace_topic");
    }

    #[tokio::test]
    async fn read_topic_resource_rejects_bad_output() {
        let dir = tempfile::tempdir().unwrap();
        let intent = Some(trusted_intent(trusted_source()));
        let bad_outputs = [
            (
                "non-success status",
                TopicResourceOutput {
                    status: "failed".into(),
                    ..sample_output("msg_1", 0)
                },
            ),
            (
                "empty status",
                TopicResourceOutput {
                    status: String::new(),
                    ..sample_output("msg_1", 0)
                },
            ),
            (
                "blank path",
                TopicResourceOutput {
                    path: "  ".into(),
                    ..sample_output("msg_1", 0)
                },
            ),
            (
                "empty path",
                TopicResourceOutput {
                    path: String::new(),
                    ..sample_output("msg_1", 0)
                },
            ),
            (
                "path with NUL",
                TopicResourceOutput {
                    path: "/managed/topic\0file.bin".into(),
                    ..sample_output("msg_1", 0)
                },
            ),
            (
                "oversized path",
                TopicResourceOutput {
                    path: format!("/{}", "p".repeat(TOPIC_ATTACHMENT_PATH_MAX_CHARS)),
                    ..sample_output("msg_1", 0)
                },
            ),
            (
                "empty file name",
                TopicResourceOutput {
                    file_name: String::new(),
                    ..sample_output("msg_1", 0)
                },
            ),
            (
                "oversized file name",
                TopicResourceOutput {
                    file_name: "n".repeat(TOPIC_ATTACHMENT_FILE_NAME_MAX_CHARS + 1),
                    ..sample_output("msg_1", 0)
                },
            ),
            (
                "empty mime",
                TopicResourceOutput {
                    mime: String::new(),
                    ..sample_output("msg_1", 0)
                },
            ),
            (
                "oversized mime",
                TopicResourceOutput {
                    mime: "m".repeat(TOPIC_ATTACHMENT_MIME_MAX_CHARS + 1),
                    ..sample_output("msg_1", 0)
                },
            ),
            (
                "oversized bytes",
                TopicResourceOutput {
                    bytes: TOPIC_ATTACHMENT_MAX_BYTES + 1,
                    ..sample_output("msg_1", 0)
                },
            ),
            ("message mismatch", sample_output("msg_other", 0)),
            ("index mismatch", sample_output("msg_1", 1)),
        ];
        for (label, output) in bad_outputs {
            let (port, requests) = recording_port(output);
            let ctx = topic_context_with_port(dir.path(), intent.clone(), Some(port));
            let error = ReadTopicResourceHandler
                .handle(json!({"messageId": "msg_1"}), &ctx)
                .await
                .unwrap_err();
            match &error {
                ToolError::Core(core) => {
                    assert_eq!(
                        core.error_type,
                        CoreErrorType::ToolExecutionFailed,
                        "{label}"
                    );
                }
                other => panic!("{label}: unexpected {other:?}"),
            }
            assert_eq!(requests.lock().unwrap().len(), 1, "{label}");
        }

        // 上限边界值允许通过
        let (port, _) = recording_port(TopicResourceOutput {
            bytes: TOPIC_ATTACHMENT_MAX_BYTES,
            ..sample_output("msg_1", 0)
        });
        let ctx = topic_context_with_port(dir.path(), intent.clone(), Some(port));
        let output = ReadTopicResourceHandler
            .handle(json!({"messageId": "msg_1"}), &ctx)
            .await
            .unwrap();
        assert_eq!(output["bytes"], TOPIC_ATTACHMENT_MAX_BYTES);

        // `bytes = 0` and max-length fileName/mime/path boundaries are allowed.
        let max_path = format!("/{}", "p".repeat(TOPIC_ATTACHMENT_PATH_MAX_CHARS - 1));
        let max_file_name = "n".repeat(TOPIC_ATTACHMENT_FILE_NAME_MAX_CHARS);
        let max_mime = "m".repeat(TOPIC_ATTACHMENT_MIME_MAX_CHARS);
        let (port, _) = recording_port(TopicResourceOutput {
            path: max_path.clone(),
            file_name: max_file_name.clone(),
            mime: max_mime.clone(),
            bytes: 0,
            ..sample_output("msg_1", 0)
        });
        let ctx = topic_context_with_port(dir.path(), intent.clone(), Some(port));
        let output = ReadTopicResourceHandler
            .handle(json!({"messageId": "msg_1"}), &ctx)
            .await
            .unwrap();
        assert_eq!(output["bytes"], 0);
        assert_eq!(output["path"].as_str().unwrap().chars().count(), 4096);
        assert_eq!(
            output["fileName"].as_str().unwrap().chars().count(),
            TOPIC_ATTACHMENT_FILE_NAME_MAX_CHARS
        );
        assert_eq!(
            output["mime"].as_str().unwrap().chars().count(),
            TOPIC_ATTACHMENT_MIME_MAX_CHARS
        );

        // port 的错误原样透传
        let (port, requests) = failing_port(CoreError::new(
            CoreErrorType::PermissionDenied,
            "Topic resource authorization unavailable",
        ));
        let ctx = topic_context_with_port(dir.path(), intent, Some(port));
        let error = ReadTopicResourceHandler
            .handle(json!({"messageId": "msg_1"}), &ctx)
            .await
            .unwrap_err();
        match error {
            ToolError::Core(core) => {
                assert_eq!(core.error_type, CoreErrorType::PermissionDenied);
                assert_eq!(core.message, "Topic resource authorization unavailable");
            }
            other => panic!("unexpected {other:?}"),
        }
        assert_eq!(requests.lock().unwrap().len(), 1);
    }

    #[test]
    fn validate_topic_input_source_enforces_identity_schema() {
        assert!(validate_topic_input_source(&trusted_source()).is_ok());

        let mut empty_history = trusted_source();
        empty_history.resource_messages = Some(Vec::new());
        assert!(validate_topic_input_source(&empty_history).is_ok());

        let mut valid_history = trusted_source();
        valid_history.resource_messages = Some(vec![TopicResourceMessageCount {
            message_id: "msg_1".into(),
            count: 1,
        }]);
        assert!(validate_topic_input_source(&valid_history).is_ok());

        for invalid in [
            TopicInputBotGroupSource {
                bot_id: " ".into(),
                ..trusted_source()
            },
            TopicInputBotGroupSource {
                chat_id: String::new(),
                ..trusted_source()
            },
            TopicInputBotGroupSource {
                thread_id: None,
                ..trusted_source()
            },
            TopicInputBotGroupSource {
                thread_id: Some(" ".into()),
                ..trusted_source()
            },
            TopicInputBotGroupSource {
                authorization_id: None,
                ..trusted_source()
            },
            TopicInputBotGroupSource {
                authorization_id: Some(String::new()),
                ..trusted_source()
            },
            TopicInputBotGroupSource {
                resource_messages: Some(vec![TopicResourceMessageCount {
                    message_id: "msg_1".into(),
                    count: 0,
                }]),
                ..trusted_source()
            },
            TopicInputBotGroupSource {
                resource_messages: Some(vec![
                    TopicResourceMessageCount {
                        message_id: "msg_1".into(),
                        count: 2,
                    },
                    TopicResourceMessageCount {
                        message_id: "msg_2".into(),
                        count: -1,
                    },
                ]),
                ..trusted_source()
            },
        ] {
            assert!(validate_topic_input_source(&invalid).is_err());
        }
    }

    #[tokio::test]
    async fn read_topic_resource_rejects_untrusted_snapshot_structure() {
        let dir = tempfile::tempdir().unwrap();
        for bad_count in [0i64, -1] {
            let mut source = trusted_source();
            source.resource_messages = Some(vec![TopicResourceMessageCount {
                message_id: "msg_1".into(),
                count: bad_count,
            }]);
            // Even with a matching topicContext fallback, the malformed
            // topicHistory snapshot rejects the whole authorization.
            source.topic_context_messages = Some(vec![TopicContextMessage {
                id: "msg_1".into(),
                attachment_count: 3,
            }]);
            let intent = Some(trusted_intent(source));
            for input in [
                json!({"inputId": "A1", "messageId": "msg_1"}),
                json!({"messageId": "msg_1"}),
                json!({"inputId": "A1", "messageId": "msg_1", "index": 0}),
            ] {
                let (port, requests) = recording_port(sample_output("msg_1", 0));
                let ctx = topic_context_with_port(dir.path(), intent.clone(), Some(port));
                let error = ReadTopicResourceHandler
                    .handle(input.clone(), &ctx)
                    .await
                    .unwrap_err();
                match error {
                    ToolError::Core(core) => {
                        assert_eq!(
                            core.error_type,
                            CoreErrorType::PermissionDenied,
                            "{bad_count} {input}"
                        );
                        assert_eq!(
                            core.message, NO_ADMITTED_TOPIC_AUTHORIZATION_MESSAGE,
                            "{bad_count} {input}"
                        );
                    }
                    other => panic!("{bad_count} {input}: unexpected {other:?}"),
                }
                assert!(requests.lock().unwrap().is_empty(), "{bad_count} {input}");
            }
        }

        // `Some(vec![])` stays a valid snapshot with an empty index: with
        // inputId it fails the index check; without inputId it still runs.
        let mut empty_source = trusted_source();
        empty_source.resource_messages = Some(Vec::new());
        let empty_intent = Some(trusted_intent(empty_source));
        let (port, requests) = recording_port(sample_output("msg_1", 0));
        let ctx =
            topic_context_with_port(dir.path(), empty_intent.clone(), Some(Arc::clone(&port)));
        let error = ReadTopicResourceHandler
            .handle(json!({"inputId": "A1", "messageId": "msg_1"}), &ctx)
            .await
            .unwrap_err();
        assert_core_message(&error, TOPIC_RESOURCE_NOT_INDEXED_MESSAGE);
        assert!(requests.lock().unwrap().is_empty());

        let ctx = topic_context_with_port(dir.path(), empty_intent, Some(port));
        let output = ReadTopicResourceHandler
            .handle(json!({"messageId": "msg_1"}), &ctx)
            .await
            .unwrap();
        assert_eq!(output["status"], "success");
        assert_eq!(requests.lock().unwrap().len(), 1);
    }

    #[tokio::test]
    async fn read_topic_resource_propagates_store_error() {
        let dir = tempfile::tempdir().unwrap();
        let (port, requests) = recording_port(sample_output("msg_1", 0));
        let store = TopicIntentStore::new("session-topic", Some(trusted_intent(trusted_source())))
            .with_error(CoreError::new(
                CoreErrorType::StorageError,
                "intent metadata unavailable",
            ));
        let ctx = ToolContext::new(dir.path(), dir.path(), "session-topic")
            .with_session_store(Arc::new(store))
            .with_ports(ToolPorts {
                topic_resource: Some(port),
                ..Default::default()
            });
        let error = ReadTopicResourceHandler
            .handle(json!({"messageId": "msg_1"}), &ctx)
            .await
            .unwrap_err();
        match error {
            ToolError::Core(core) => {
                assert_eq!(core.error_type, CoreErrorType::StorageError);
                assert_eq!(core.message, "intent metadata unavailable");
            }
            other => panic!("unexpected {other:?}"),
        }
        assert!(requests.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn read_topic_resource_honors_cancellation() {
        let dir = tempfile::tempdir().unwrap();
        let assert_cancelled = |error: ToolError, label: &str| match error {
            ToolError::Core(core) => {
                assert_eq!(core.error_type, CoreErrorType::ToolCancelled, "{label}");
                assert_eq!(
                    core.message, READ_TOPIC_RESOURCE_CANCELLED_MESSAGE,
                    "{label}"
                );
            }
            other => panic!("{label}: unexpected {other:?}"),
        };

        // Pre-cancelled token fails before store or port are touched.
        let cancel = CancelToken::new();
        cancel.cancel();
        let store = TopicIntentStore::new("session-topic", Some(trusted_intent(trusted_source())));
        let calls = store.calls();
        let (port, requests) = recording_port(sample_output("msg_1", 0));
        let ctx = ToolContext::new(dir.path(), dir.path(), "session-topic")
            .with_session_store(Arc::new(store))
            .with_ports(ToolPorts {
                topic_resource: Some(port),
                ..Default::default()
            })
            .with_cancel(cancel);
        let error = ReadTopicResourceHandler
            .handle(json!({"messageId": "msg_1"}), &ctx)
            .await
            .unwrap_err();
        assert_cancelled(error, "pre-cancelled");
        assert_eq!(calls.load(Ordering::SeqCst), 0);
        assert!(requests.lock().unwrap().is_empty());

        // Cancelled while reading the intent: checked before port.read.
        let cancel = CancelToken::new();
        let store = TopicIntentStore::new("session-topic", Some(trusted_intent(trusted_source())))
            .cancelling_on_read(cancel.clone());
        let (port, requests) = recording_port(sample_output("msg_1", 0));
        let ctx = ToolContext::new(dir.path(), dir.path(), "session-topic")
            .with_session_store(Arc::new(store))
            .with_ports(ToolPorts {
                topic_resource: Some(port),
                ..Default::default()
            })
            .with_cancel(cancel);
        let error = ReadTopicResourceHandler
            .handle(json!({"messageId": "msg_1"}), &ctx)
            .await
            .unwrap_err();
        assert_cancelled(error, "cancelled before port");
        assert!(requests.lock().unwrap().is_empty());

        // Cancelled while the port is running: post-port check rejects success.
        let cancel = CancelToken::new();
        let (port, requests) = cancelling_port(sample_output("msg_1", 0), cancel.clone());
        let ctx = topic_context_with_port(
            dir.path(),
            Some(trusted_intent(trusted_source())),
            Some(port),
        )
        .with_cancel(cancel);
        let error = ReadTopicResourceHandler
            .handle(json!({"messageId": "msg_1"}), &ctx)
            .await
            .unwrap_err();
        assert_cancelled(error, "cancelled after port");
        assert_eq!(requests.lock().unwrap().len(), 1);
    }

    #[tokio::test]
    async fn read_topic_resource_parses_input_boundaries() {
        let parsed = parse_read_topic_resource_input(&json!({"messageId": "m"})).unwrap();
        assert_eq!(parsed.message_id, "m");
        assert_eq!(parsed.input_id, None);
        assert_eq!(parsed.index, None);

        // 256 ASCII chars and 128 emoji (UTF-16 length 256) are accepted.
        let ascii_256 = "a".repeat(256);
        let emoji_128 = "😀".repeat(128);
        assert_eq!(emoji_128.chars().count(), 128);
        assert_eq!(emoji_128.encode_utf16().count(), 256);
        assert!(parse_read_topic_resource_input(&json!({
            "messageId": ascii_256.clone(),
            "inputId": ascii_256.clone()
        }))
        .is_ok());
        assert!(parse_read_topic_resource_input(&json!({
            "messageId": emoji_128.clone(),
            "inputId": emoji_128.clone()
        }))
        .is_ok());
        let max_index = i64::MAX;
        assert!(parse_read_topic_resource_input(&json!({"messageId": "m", "index": 0})).is_ok());
        assert!(
            parse_read_topic_resource_input(&json!({"messageId": "m", "index": max_index})).is_ok()
        );

        let emoji_129 = "😀".repeat(129);
        let ascii_257 = "a".repeat(257);
        assert_eq!(emoji_129.encode_utf16().count(), 258);
        let too_big_index = 9223372036854775808u64;
        for invalid in [
            json!(null),
            json!([]),
            json!("msg_1"),
            json!(5),
            json!({"messageId": null}),
            json!({"messageId": ""}),
            json!({"messageId": ascii_257.clone()}),
            json!({"messageId": emoji_129.clone()}),
            json!({"messageId": "m", "inputId": null}),
            json!({"messageId": "m", "inputId": ""}),
            json!({"messageId": "m", "inputId": ascii_257.clone()}),
            json!({"messageId": "m", "inputId": emoji_129.clone()}),
            json!({"messageId": "m", "inputId": true}),
            json!({"messageId": "m", "index": null}),
            json!({"messageId": "m", "index": -1}),
            json!({"messageId": "m", "index": 1.0}),
            json!({"messageId": "m", "index": "1"}),
            json!({"messageId": "m", "index": too_big_index}),
            json!({"messageId": "m", "index": u64::MAX}),
            json!({"messageId": "m", "extra": 1}),
        ] {
            assert!(
                parse_read_topic_resource_input(&invalid).is_err(),
                "expected rejection for {invalid}"
            );
        }

        // Direct handler calls reject the same malformed inputs as
        // HandlerFailure (code 1) before touching the store.
        let dir = tempfile::tempdir().unwrap();
        let ctx = ToolContext::new(dir.path(), dir.path(), "session-topic");
        for invalid in [
            json!(null),
            json!([]),
            json!("msg_1"),
            json!({"messageId": "m", "index": null}),
            json!({"messageId": "m", "inputId": null}),
            json!({"messageId": "m", "index": 1.0}),
            json!({"messageId": "m", "index": "1"}),
            json!({"messageId": "m", "index": too_big_index}),
        ] {
            match ReadTopicResourceHandler
                .handle(invalid.clone(), &ctx)
                .await
                .unwrap_err()
            {
                ToolError::HandlerFailure(failure) => {
                    assert_eq!(failure.error_code, 1, "{invalid}");
                }
                other => panic!("{invalid}: unexpected {other:?}"),
            }
        }
    }

    #[tokio::test]
    async fn read_topic_resource_does_not_echo_raw_status() {
        let dir = tempfile::tempdir().unwrap();
        let raw_status = format!("{}\u{1b}[31m", "X".repeat(8_192));
        let (port, _) = recording_port(TopicResourceOutput {
            status: raw_status,
            ..sample_output("msg_1", 0)
        });
        let ctx = topic_context_with_port(
            dir.path(),
            Some(trusted_intent(trusted_source())),
            Some(port),
        );
        let error = ReadTopicResourceHandler
            .handle(json!({"messageId": "msg_1"}), &ctx)
            .await
            .unwrap_err();
        match &error {
            ToolError::Core(core) => {
                assert_eq!(core.error_type, CoreErrorType::ToolExecutionFailed);
                assert_eq!(
                    core.message,
                    "Invalid topic attachment output: unexpected status"
                );
                assert!(!core.message.contains('X'));
                assert!(!core.message.contains('\u{1b}'));
            }
            other => panic!("unexpected {other:?}"),
        }
    }

    #[test]
    fn read_topic_resource_spec_cancellation_output_schema_and_input_schema() {
        let spec = create_read_topic_resource_tool_spec();
        assert!(spec.cancellation.supported);
        assert_eq!(spec.cancellation.cleanup, "none");
        assert_eq!(
            spec.cancellation.user_visible_message,
            READ_TOPIC_RESOURCE_CANCELLED_MESSAGE
        );
        let output_schema = spec.output_schema.as_ref().expect("output schema");
        assert!(
            validate_json_schema_value(
                &json!({
                    "status": "success",
                    "path": "/managed/x.bin",
                    "fileName": "x.bin",
                    "mime": "application/octet-stream",
                    "bytes": 0,
                    "messageId": "msg_1",
                    "index": 0
                }),
                Some(output_schema)
            )
            .valid
        );
        let oversized_bytes = TOPIC_ATTACHMENT_MAX_BYTES + 1;
        for bad in [
            json!({"status": "failed", "path": "/x", "fileName": "x", "mime": "text/plain", "bytes": 0, "messageId": "m", "index": 0}),
            json!({"status": "success", "path": "", "fileName": "x", "mime": "text/plain", "bytes": 0, "messageId": "m", "index": 0}),
            json!({"status": "success", "path": "/x", "fileName": "x", "mime": "text/plain", "bytes": 0, "messageId": "m", "index": 0, "extra": 1}),
            json!({"status": "success", "path": "/x", "fileName": "x", "mime": "text/plain", "bytes": oversized_bytes, "messageId": "m", "index": 0}),
        ] {
            assert!(
                !validate_json_schema_value(&bad, Some(output_schema)).valid,
                "{bad}"
            );
        }

        // JSON Schema rejects explicit nulls and floats as before.
        for bad_input in [
            json!({"messageId": "m", "inputId": null}),
            json!({"messageId": "m", "index": null}),
            json!({"messageId": "m", "index": 1.0}),
        ] {
            assert!(
                !validate_json_schema_value(&bad_input, Some(&spec.input_schema)).valid,
                "{bad_input}"
            );
        }
        // 129 emoji pass JSON Schema code-point maxLength but fail the runtime
        // validate_input check (UTF-16 length 258 > 256).
        let emoji_129 = "😀".repeat(129);
        let emoji_input = json!({"messageId": emoji_129});
        assert!(validate_json_schema_value(&emoji_input, Some(&spec.input_schema)).valid);
        assert!(spec
            .validate_input(&emoji_input, &ToolValidationContext::default())
            .is_err());
    }

    struct FakeChannelReplyPort;

    #[async_trait]
    impl ChannelReplyPort for FakeChannelReplyPort {
        async fn reply(&self, parts: &Value, _context: &ToolContext) -> Result<Value, CoreError> {
            Ok(json!({
                "status": "sent",
                "deliveryId": "delivery_1",
                "providerMessageId": format!("sent-{}", parts.as_array().unwrap().len())
            }))
        }
    }

    #[tokio::test]
    async fn reply_to_channel_validates_parts_and_uses_port() {
        let dir = tempfile::tempdir().unwrap();
        let ctx = ToolContext::new(dir.path(), dir.path(), "session-reply");
        let error = ReplyToChannelHandler
            .handle(json!({"parts": [{"type": "text", "text": "hi"}]}), &ctx)
            .await
            .unwrap_err();
        assert!(matches!(error, ToolError::Core(_)));
        let ctx = ctx.with_ports(ToolPorts {
            channel_reply: Some(Arc::new(FakeChannelReplyPort)),
            ..Default::default()
        });
        let output = ReplyToChannelHandler
            .handle(
                json!({"parts": [
                    {"type": "text", "text": "hello "},
                    {"type": "mention", "refId": "ou_1"},
                    {"type": "mentionName", "name": "Alex Smith", "candidateRef": "c1"}
                ]}),
                &ctx,
            )
            .await
            .unwrap();
        assert_eq!(output["deliveryId"], "delivery_1");
        assert_eq!(output["providerMessageId"], "sent-3");

        for invalid in [
            json!({"parts": []}),
            json!({"parts": [{"type": "text", "text": "x", "refId": "bad"}]}),
            json!({"parts": [{"type": "mention"}]}),
            json!({"parts": [{"type": "mentionName", "name": "   "}]}),
            json!({"parts": [{"type": "text", "text": "a".repeat(2001)}]}),
            json!({"parts": [{"type": "unknown"}]}),
        ] {
            assert!(validate_reply_to_channel_input_for_test(&invalid).is_err());
        }
    }

    fn validate_reply_to_channel_input_for_test(input: &Value) -> Result<(), String> {
        parse_reply_to_channel_input(input).map(|_| ())
    }

    struct FakeModelCatalogPort;

    #[async_trait]
    impl ModelCatalogPort for FakeModelCatalogPort {
        async fn list_models(&self) -> Result<ModelCatalog, CoreError> {
            Ok(ModelCatalog {
                current: Some("zai/glm-5".to_string()),
                models: vec![
                    ModelEntry {
                        provider: "zai".to_string(),
                        model: "glm-5".to_string(),
                        display_name: Some("ZAI".to_string()),
                        reasoning_levels: vec!["low".to_string(), "high".to_string()],
                        vision: false,
                        default_reasoning_level: Some("high".to_string()),
                        context_window: Some(200_000),
                        disabled_reason: None,
                    },
                    ModelEntry {
                        provider: "other".to_string(),
                        model: "model-x".to_string(),
                        display_name: None,
                        reasoning_levels: Vec::new(),
                        vision: false,
                        default_reasoning_level: None,
                        context_window: None,
                        disabled_reason: Some("no API key".to_string()),
                    },
                ],
            })
        }
    }

    #[tokio::test]
    async fn list_models_formats_catalog_and_reports_unavailable() {
        let dir = tempfile::tempdir().unwrap();
        let ctx = ToolContext::new(dir.path(), dir.path(), "session-models");
        let error = ListModelsHandler.handle(json!({}), &ctx).await.unwrap_err();
        match error {
            ToolError::HandlerFailure(failure) => {
                assert_eq!(failure.error_code, 31);
                assert!(failure.message.starts_with("model_catalog_unavailable:"));
            }
            other => panic!("unexpected {other:?}"),
        }
        let ctx = ctx.with_ports(ToolPorts {
            model_catalog: Some(Arc::new(FakeModelCatalogPort)),
            ..Default::default()
        });
        let output = ListModelsHandler.handle(json!({}), &ctx).await.unwrap();
        assert_eq!(output["current"], "zai/glm-5");
        assert_eq!(output["models"][0]["id"], "zai/glm-5");
        assert_eq!(output["models"][0]["reasoningLevels"][0], "low");
        assert_eq!(output["models"][1]["disabledReason"], "no API key");
        let formatted = format_list_models_model_content(&output);
        assert!(formatted.contains("<models count=\"2\">"));
        assert!(formatted.contains("zai/glm-5 — ZAI; levels: low,high (default high) [current]"));
        assert!(formatted.contains("[disabled: no API key]"));
    }

    struct FakeToolSearchPort;

    #[async_trait]
    impl ToolSearchPort for FakeToolSearchPort {
        async fn search(
            &self,
            query: &str,
            max_results: u32,
            _context: &ToolContext,
        ) -> Result<Value, CoreError> {
            let matches = if query.starts_with("select:") {
                vec!["TaskOutput"]
            } else if query.contains("kill") {
                vec!["TaskStop"]
            } else {
                Vec::new()
            };
            Ok(json!({
                "matches": matches.into_iter().take(max_results as usize).collect::<Vec<_>>(),
                "query": query,
                "total_deferred_tools": 20
            }))
        }
    }

    #[tokio::test]
    async fn tool_search_uses_port_and_formats_matches() {
        let dir = tempfile::tempdir().unwrap();
        let ctx = ToolContext::new(dir.path(), dir.path(), "session-search");
        let error = ToolSearchHandler
            .handle(json!({"query": "kill"}), &ctx)
            .await
            .unwrap_err();
        match error {
            ToolError::Core(core) => assert!(core.message.contains("not enabled")),
            other => panic!("unexpected {other:?}"),
        }
        let ctx = ctx.with_ports(ToolPorts {
            tool_search: Some(Arc::new(FakeToolSearchPort)),
            ..Default::default()
        });
        let output = ToolSearchHandler
            .handle(json!({"query": "select:TaskStop", "max_results": 3}), &ctx)
            .await
            .unwrap();
        assert_eq!(output["matches"][0], "TaskOutput");
        assert_eq!(output["total_deferred_tools"], 20);
        assert_eq!(format_tool_search_model_content(&output), "TaskOutput");
        let miss = ToolSearchHandler
            .handle(json!({"query": "zzz"}), &ctx)
            .await
            .unwrap();
        assert_eq!(
            format_tool_search_model_content(&miss),
            NO_MATCHING_TOOLS_MESSAGE
        );
        assert_eq!(
            create_tool_search_tool_spec().aliases,
            vec!["LocalToolSearch"]
        );
    }

    struct FakeDefinitionsToolSearchPort;

    #[async_trait]
    impl ToolSearchPort for FakeDefinitionsToolSearchPort {
        async fn search(
            &self,
            _query: &str,
            _max_results: u32,
            _context: &ToolContext,
        ) -> Result<Value, CoreError> {
            Ok(json!({
                "matches": ["mcp__mock__echo"],
                "tools": [{
                    "name": "mcp__mock__echo",
                    "description": "Echo text back",
                    "inputSchema": {
                        "type": "object",
                        "properties": {"text": {"type": "string"}},
                        "required": ["text"]
                    }
                }],
                "total_deferred_tools": 1
            }))
        }
    }

    #[tokio::test]
    async fn tool_search_forwards_definitions_and_formats_schema_for_model() {
        let dir = tempfile::tempdir().unwrap();
        let ctx =
            ToolContext::new(dir.path(), dir.path(), "session-search-defs").with_ports(ToolPorts {
                tool_search: Some(Arc::new(FakeDefinitionsToolSearchPort)),
                ..Default::default()
            });
        let output = ToolSearchHandler
            .handle(json!({"query": "select:mcp__mock__echo"}), &ctx)
            .await
            .unwrap();
        assert_eq!(output["matches"][0], "mcp__mock__echo");
        assert_eq!(output["tools"][0]["name"], "mcp__mock__echo");
        assert_eq!(
            output["tools"][0]["inputSchema"]["required"][0],
            json!("text")
        );
        let formatted = format_tool_search_model_content(&output);
        assert!(formatted.starts_with("<functions>"));
        assert!(formatted.ends_with("</functions>"));
        assert!(formatted.contains("<function name=\"mcp__mock__echo\">"));
        assert!(formatted.contains("Echo text back"));
        assert!(formatted.contains("\"properties\":{\"text\":{\"type\":\"string\"}}"));
    }

    struct FakeMcpPort;

    #[async_trait]
    impl McpServerWaitPort for FakeMcpPort {
        async fn wait(
            &self,
            servers: Option<&[String]>,
            _timeout_ms: u64,
            _context: &ToolContext,
        ) -> Result<Value, CoreError> {
            assert_eq!(
                servers.map(|items| items.to_vec()),
                Some(vec!["github".to_string()])
            );
            Ok(json!({
                "ready": true,
                "connected": ["github"],
                "failed": [],
                "stillPending": [],
                "needsAuth": [],
                "disabled": [],
                "unknown": [],
                "isError": false
            }))
        }
    }

    #[tokio::test]
    async fn wait_for_mcp_servers_projects_status_and_reports_unavailable() {
        let dir = tempfile::tempdir().unwrap();
        let ctx = ToolContext::new(dir.path(), dir.path(), "session-mcp");
        let error = WaitForMcpServersHandler
            .handle(json!({}), &ctx)
            .await
            .unwrap_err();
        match error {
            ToolError::HandlerFailure(failure) => {
                assert_eq!(failure.error_code, 41);
                assert!(failure.message.starts_with("mcp_server_wait_unavailable:"));
            }
            other => panic!("unexpected {other:?}"),
        }
        let ctx = ctx.with_ports(ToolPorts {
            mcp_server_wait: Some(Arc::new(FakeMcpPort)),
            ..Default::default()
        });
        let output = WaitForMcpServersHandler
            .handle(json!({"servers": ["github"]}), &ctx)
            .await
            .unwrap();
        assert_eq!(output["ready"], true);
        assert_eq!(output["connected"][0], "github");
        let formatted = format_wait_for_mcp_model_content(&output);
        assert!(formatted.starts_with("ready: true"));
        assert!(formatted.contains("Connected"));
        assert!(WaitForMcpServersHandler
            .handle(json!({"servers": "github"}), &ctx)
            .await
            .is_err());
    }

    struct FakePluginPort;

    #[async_trait]
    impl PluginDiscoveryPort for FakePluginPort {
        async fn search(&self, query: &str, _cursor: Option<&str>) -> Result<Value, CoreError> {
            assert_eq!(query, "slack");
            Ok(json!({
                "plugins": [{
                    "pluginId": "slack@zcode-plugins-official",
                    "name": "slack",
                    "installed": false,
                    "enabled": false,
                    "action": "install",
                    "scope": "workspace"
                }],
                "stale": false
            }))
        }

        async fn suggest_install(
            &self,
            plugin_id: &str,
            reason: &str,
            reconsider: bool,
        ) -> Result<Value, CoreError> {
            assert!(!reconsider);
            assert!(reason.contains("task"));
            Ok(json!({
                "pluginId": plugin_id,
                "status": "installed",
                "activation": "ready",
                "message": "Installed plugin."
            }))
        }
    }

    #[tokio::test]
    async fn plugin_discovery_requires_port_and_rejects_subagent_scope() {
        let dir = tempfile::tempdir().unwrap();
        let ctx = ToolContext::new(dir.path(), dir.path(), "session-plugin");
        let error = SearchPluginsHandler
            .handle(json!({"query": "slack"}), &ctx)
            .await
            .unwrap_err();
        match error {
            ToolError::Core(core) => {
                assert_eq!(core.error_type, CoreErrorType::ConfigurationError);
                assert_eq!(
                    core.message,
                    "Plugin discovery is unavailable in this client."
                );
            }
            other => panic!("unexpected {other:?}"),
        }
        let mut subagent_ctx = ToolContext::new(dir.path(), dir.path(), "session-plugin")
            .with_ports(ToolPorts {
                plugin_discovery: Some(Arc::new(FakePluginPort)),
                ..Default::default()
            });
        subagent_ctx.runtime_scope = RuntimeScope::Subagent;
        let error = SearchPluginsHandler
            .handle(json!({"query": "slack"}), &subagent_ctx)
            .await
            .unwrap_err();
        assert!(matches!(error, ToolError::Core(_)));
        let ctx = ctx.with_ports(ToolPorts {
            plugin_discovery: Some(Arc::new(FakePluginPort)),
            ..Default::default()
        });
        let output = SearchPluginsHandler
            .handle(json!({"query": " slack "}), &ctx)
            .await
            .unwrap();
        assert_eq!(
            output["plugins"][0]["pluginId"],
            "slack@zcode-plugins-official"
        );
        assert_eq!(output["stale"], false);
        let suggested = SuggestPluginInstallHandler
            .handle(
                json!({"pluginId": "slack@zcode-plugins-official", "reason": "helps with task"}),
                &ctx,
            )
            .await
            .unwrap();
        assert_eq!(suggested["status"], "installed");
        assert_eq!(suggested["activation"], "ready");
        assert!(parse_search_plugins_input(&json!({"query": " "})).is_err());
        assert!(parse_suggest_plugin_input(&json!({"pluginId": "", "reason": "r"})).is_err());
    }

    #[test]
    fn session_tool_specs_match_contract_metadata() {
        let goal = create_goal_read_tool_spec();
        assert_eq!(goal.metadata.name, "GoalRead");
        assert!(goal.metadata.read_only);
        assert_eq!(goal.permission.as_ref().unwrap().permission, "target.read");
        let topic = create_read_topic_resource_tool_spec();
        assert_eq!(topic.metadata.should_defer, Some(true));
        assert_eq!(topic.metadata.max_output_bytes, Some(4096));
        let reply = create_reply_to_channel_tool_spec();
        assert_eq!(reply.metadata.side_effect_scope, SideEffectScope::Network);
        assert_eq!(
            reply.metadata.max_output_bytes,
            Some(REPLY_TO_CHANNEL_OUTPUT_BYTES)
        );
        assert!(!reply.metadata.needs_approval);
        assert_eq!(reply.permission.as_ref().unwrap().pattern_sources.len(), 2);
        let wait = create_wait_for_mcp_servers_tool_spec();
        assert_eq!(wait.metadata.should_defer, Some(false));
        assert!(!wait.metadata.concurrent_safe);
        let suggest = create_suggest_plugin_install_tool_spec();
        assert!(matches!(suggest.timeout, ToolTimeoutPolicy::None));
        assert_eq!(
            suggest
                .permission
                .as_ref()
                .unwrap()
                .confirmation_handled_by_tool,
            Some(true)
        );
    }
}
