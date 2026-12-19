//! Anthropic Messages protocol (`anthropic-messages`).

use std::collections::BTreeMap;

use serde_json::{json, Map as JsonObject, Value};

use crate::error::LlmError;
use crate::protocol::common::{
    apply_attribution_headers, apply_option_maps, error_from_sse_payload, has_header, malformed,
    missing_field, model_message_text, normalize_finish_reason, overlay_custom_headers,
    require_tool_message_fields, set_header, tool_input_object, validate_options,
    validate_request_capabilities,
};
use crate::protocol::{PreparedRequest, RequestContext};
use crate::sse::SseEvent;
use crate::types::{
    normalize_model_tool_input, normalize_model_tool_name, project_tool_name_for_api, ApiType,
    ChatRequest, ChatResponse, ContentBlock, MessageContent, ModelCacheControl, ModelInputMessage,
    ModelRole, ModelToolCall, ModelToolChoice, ModelToolChoiceMode, ReasoningContentBlock,
    StreamEvent, TextContentBlock,
};
use crate::usage::{ModelServerToolUsage, ModelUsage as Usage};

fn cache_control_value(cache: &ModelCacheControl) -> Value {
    let mut map = JsonObject::new();
    map.insert("type".into(), Value::String(cache.cache_type.clone()));
    if let Some(ttl) = &cache.ttl {
        map.insert("ttl".into(), Value::String(ttl.clone()));
    }
    if let Some(scope) = &cache.scope {
        map.insert("scope".into(), Value::String(scope.clone()));
    }
    Value::Object(map)
}

fn normalize_anthropic_base_url(base_url: &str) -> Result<String, LlmError> {
    let trimmed = base_url.trim();
    if trimmed.is_empty() {
        return Err(LlmError::invalid_model_request(
            "Anthropic provider baseUrl is missing.",
        ));
    }
    match url::Url::parse(trimmed) {
        Ok(mut url) => {
            let path = url.path().trim_end_matches('/').to_string();
            if !path.to_ascii_lowercase().ends_with("/v1") {
                let next = if path.is_empty() {
                    "/v1".to_string()
                } else {
                    format!("{path}/v1")
                };
                url.set_path(&next);
            } else {
                url.set_path(&path);
            }
            Ok(url.to_string())
        }
        Err(_) => {
            let without_trailing = trimmed.trim_end_matches('/');
            if without_trailing.to_ascii_lowercase().ends_with("/v1") {
                Ok(without_trailing.to_string())
            } else {
                Ok(format!("{without_trailing}/v1"))
            }
        }
    }
}

fn anthropic_url(base_url: &str) -> Result<String, LlmError> {
    let normalized = normalize_anthropic_base_url(base_url)?;
    Ok(format!("{}/messages", normalized.trim_end_matches('/')))
}

fn provider_kind_name() -> &'static str {
    "anthropic"
}

fn data_part_from_block(block: &ContentBlock) -> Option<(String, String)> {
    match block {
        ContentBlock::Image {
            media_type,
            data_url,
            ..
        }
        | ContentBlock::Video {
            media_type,
            data_url,
            ..
        } => crate::types::data_url_to_data_content(data_url)
            .or_else(|| Some((media_type.clone(), String::new()))),
        _ => None,
    }
}

fn error_text_block(text: impl Into<String>) -> Value {
    json!({"type": "text", "text": text.into()})
}

fn user_block_to_part(block: &ContentBlock) -> Result<Vec<Value>, LlmError> {
    match block {
        ContentBlock::Text { text, .. } => {
            if text.is_empty() {
                Ok(vec![])
            } else {
                Ok(vec![json!({"type": "text", "text": text})])
            }
        }
        ContentBlock::Reasoning { text, .. } => {
            if text.is_empty() {
                Ok(vec![])
            } else {
                Ok(vec![json!({"type": "text", "text": text})])
            }
        }
        ContentBlock::Image {
            media_type,
            data_url,
            ..
        } => match crate::types::data_url_to_data_content(data_url) {
            Some((data_media_type, data)) => Ok(vec![json!({
                "type": "image",
                "source": {
                    "type": "base64",
                    "media_type": if data_media_type.is_empty() { media_type } else { &data_media_type },
                    "data": data,
                }
            })]),
            None => Ok(vec![error_text_block(
                "ERROR: Image file is empty or corrupted. Inform the user.",
            )]),
        },
        ContentBlock::Video {
            media_type,
            data_url,
            ..
        } => match crate::types::data_url_to_data_content(data_url) {
            Some((data_media_type, data)) => Ok(vec![json!({
                "type": "video",
                "source": {
                    "type": "base64",
                    "media_type": if data_media_type.is_empty() { media_type } else { &data_media_type },
                    "data": data,
                }
            })]),
            None => Ok(vec![error_text_block(
                "ERROR: Video file is empty or corrupted. Inform the user.",
            )]),
        },
        ContentBlock::File {
            media_type,
            data_url,
            text,
            name,
            uri,
            ..
        } => {
            if let Some(text) = text.as_deref().filter(|text| !text.is_empty()) {
                return Ok(vec![json!({"type": "text", "text": text})]);
            }
            if let Some((_, data)) = data_url
                .as_deref()
                .and_then(crate::types::data_url_to_data_content)
            {
                let source = json!({
                    "type": "base64",
                    "media_type": media_type,
                    "data": data,
                });
                if media_type.eq_ignore_ascii_case("application/pdf") {
                    return Ok(vec![json!({"type": "document", "source": source})]);
                }
                return Ok(vec![
                    json!({"type": "document", "source": source, "title": name.clone().or_else(|| uri.clone()).unwrap_or_default()}),
                ]);
            }
            let placeholder = crate::types::content_block_to_text(block)
                .unwrap_or_else(|| "[Attached file]".to_string());
            Ok(vec![json!({"type": "text", "text": placeholder})])
        }
        ContentBlock::ResourceLink { uri, name, title } => {
            let label = title.as_deref().or(name.as_deref()).unwrap_or(uri);
            Ok(vec![
                json!({"type": "text", "text": format!("[Resource: {label}]")}),
            ])
        }
        ContentBlock::ToolReference { tool_name } => Err(LlmError::invalid_model_request(format!(
            "Tool references must appear inside tool results (tool: {tool_name})."
        ))),
    }
}

fn user_content_blocks(message: &ModelInputMessage) -> Result<Vec<Value>, LlmError> {
    let mut parts = Vec::new();
    match &message.content {
        MessageContent::Text(text) => {
            let text = if text.is_empty() {
                "(no content)"
            } else {
                text.as_str()
            };
            parts.push(json!({"type": "text", "text": text}));
        }
        MessageContent::Blocks(blocks) => {
            for block in blocks {
                parts.extend(user_block_to_part(block)?);
            }
            if parts.is_empty() {
                parts.push(json!({"type": "text", "text": "(no content)"}));
            }
        }
    }
    if let Some(cache) = &message.cache_control {
        if let Some(last) = parts.last_mut().and_then(Value::as_object_mut) {
            last.insert("cache_control".into(), cache_control_value(cache));
        }
    }
    Ok(parts)
}

fn tool_result_content_parts(blocks: &[ContentBlock]) -> Vec<Value> {
    let mut parts = Vec::new();
    for block in blocks {
        match block {
            ContentBlock::Text { text, .. } => {
                if !text.is_empty() {
                    parts.push(json!({"type": "text", "text": text}));
                }
            }
            ContentBlock::Reasoning { .. } => {}
            ContentBlock::Image { .. } | ContentBlock::Video { .. } | ContentBlock::File { .. } => {
                if let Ok(converted) = user_block_to_part(block) {
                    parts.extend(converted);
                }
            }
            ContentBlock::ResourceLink { uri, name, title } => {
                let label = title.as_deref().or(name.as_deref()).unwrap_or(uri);
                parts.push(json!({"type": "text", "text": format!("[Resource: {label}]")}));
            }
            ContentBlock::ToolReference { tool_name } => {
                parts.push(json!({"type": "tool_reference", "tool_name": tool_name}));
            }
        }
    }
    parts
}

fn tool_result_block(message: &ModelInputMessage) -> Result<Value, LlmError> {
    let (tool_call_id, _tool_name) = require_tool_message_fields(message)?;
    let content = match &message.content {
        MessageContent::Text(text) => Value::String(text.clone()),
        MessageContent::Blocks(blocks) => {
            let parts = tool_result_content_parts(blocks);
            let text_only = parts
                .iter()
                .all(|part| part.get("type").and_then(Value::as_str) == Some("text"));
            if text_only {
                let joined: String = parts
                    .iter()
                    .filter_map(|part| part.get("text").and_then(Value::as_str))
                    .collect::<Vec<_>>()
                    .join("\n");
                Value::String(joined)
            } else if parts.is_empty() {
                Value::String(model_message_text(&message.content))
            } else {
                Value::Array(parts)
            }
        }
    };
    let mut block = JsonObject::new();
    block.insert("type".into(), Value::String("tool_result".into()));
    block.insert("tool_use_id".into(), Value::String(tool_call_id));
    block.insert("content".into(), content);
    if message.is_error == Some(true) {
        block.insert("is_error".into(), Value::Bool(true));
    }
    Ok(Value::Object(block))
}

fn block_has_index(block: &ContentBlock) -> Option<u32> {
    match block {
        ContentBlock::Text { block_index, .. } | ContentBlock::Reasoning { block_index, .. } => {
            *block_index
        }
        _ => None,
    }
}

enum AssistantItem<'a> {
    Block(&'a ContentBlock),
    Call(&'a ModelToolCall),
}

fn ordered_assistant_items<'a>(
    blocks: &'a [ContentBlock],
    calls: &'a [ModelToolCall],
) -> Vec<AssistantItem<'a>> {
    let all_indexed = blocks.iter().all(|block| block_has_index(block).is_some())
        && calls.iter().all(|call| call.block_index.is_some());
    if all_indexed {
        let mut items: Vec<(u32, u8, usize, AssistantItem<'a>)> = Vec::new();
        for (order, block) in blocks.iter().enumerate() {
            items.push((
                block_has_index(block).unwrap_or(0),
                0,
                order,
                AssistantItem::Block(block),
            ));
        }
        for (order, call) in calls.iter().enumerate() {
            items.push((
                call.block_index.unwrap_or(0),
                1,
                order,
                AssistantItem::Call(call),
            ));
        }
        items.sort_by_key(|(index, kind, order, _)| (*index, *kind, *order));
        items.into_iter().map(|(_, _, _, item)| item).collect()
    } else {
        blocks
            .iter()
            .map(AssistantItem::Block)
            .chain(calls.iter().map(AssistantItem::Call))
            .collect()
    }
}

fn reasoning_to_blocks(block: &ContentBlock) -> Vec<Value> {
    if let ContentBlock::Reasoning {
        text,
        provider_options,
        ..
    } = block
    {
        let anthropic = provider_options
            .as_ref()
            .and_then(|options| options.get("anthropic"));
        if let Some(redacted) = anthropic
            .and_then(|options| options.get("redactedData"))
            .and_then(Value::as_str)
        {
            if !redacted.is_empty() {
                return vec![json!({"type": "redacted_thinking", "data": redacted})];
            }
        }
        let signature = anthropic
            .and_then(|options| options.get("signature"))
            .and_then(Value::as_str)
            .unwrap_or("");
        return vec![json!({
            "type": "thinking",
            "thinking": text,
            "signature": signature,
        })];
    }
    vec![]
}

fn assistant_content_blocks(message: &ModelInputMessage) -> Result<Vec<Value>, LlmError> {
    let calls = message.tool_calls.as_deref().unwrap_or(&[]);
    let blocks_ref: &[ContentBlock] = match &message.content {
        MessageContent::Text(text) => {
            if text.is_empty() && calls.is_empty() {
                return Ok(vec![json!({"type": "text", "text": ""})]);
            }
            if !text.is_empty() {
                let mut result = vec![json!({"type": "text", "text": text})];
                for call in calls {
                    result.push(tool_call_to_anthropic_block(call)?);
                }
                return Ok(result);
            }
            let mut result = Vec::new();
            for call in calls {
                result.push(tool_call_to_anthropic_block(call)?);
            }
            return Ok(result);
        }
        MessageContent::Blocks(blocks) => blocks.as_slice(),
    };
    let mut result = Vec::new();
    for item in ordered_assistant_items(blocks_ref, calls) {
        match item {
            AssistantItem::Block(block) => match block {
                ContentBlock::Text { text, .. } => {
                    if !text.is_empty() {
                        result.push(json!({"type": "text", "text": text}));
                    }
                }
                ContentBlock::Reasoning { .. } => {
                    result.extend(reasoning_to_blocks(block));
                }
                ContentBlock::ToolReference { tool_name } => {
                    return Err(LlmError::invalid_model_request(format!(
                        "Tool references must appear inside tool results (tool: {tool_name})."
                    )));
                }
                other => {
                    if let Some((media_type, data)) = data_part_from_block(other) {
                        if data.is_empty() {
                            // fall through to text placeholder
                        } else if matches!(other, ContentBlock::Image { .. }) {
                            result.push(json!({
                                "type": "image",
                                "source": {"type": "base64", "media_type": media_type, "data": data}
                            }));
                            continue;
                        } else if matches!(other, ContentBlock::Video { .. }) {
                            result.push(json!({
                                "type": "video",
                                "source": {"type": "base64", "media_type": media_type, "data": data}
                            }));
                            continue;
                        }
                    }
                    let text = crate::types::content_block_to_text(other).unwrap_or_default();
                    if !text.is_empty() {
                        result.push(json!({"type": "text", "text": text}));
                    }
                }
            },
            AssistantItem::Call(call) => result.push(tool_call_to_anthropic_block(call)?),
        }
    }
    Ok(result)
}

fn tool_call_to_anthropic_block(call: &ModelToolCall) -> Result<Value, LlmError> {
    let name = normalize_model_tool_name(&call.name, call.provider_executed, Some(&call.id))?;
    let name = project_tool_name_for_api(&name, ApiType::AnthropicMessages);
    Ok(json!({
        "type": "tool_use",
        "id": call.id,
        "name": name,
        "input": tool_input_object(&call.input),
    }))
}

/// Convert the normalized message list into Anthropic `(system, messages)`
/// preserving leading system cache boundaries, mid-conversation system
/// messages and adjacent same-role merging.
pub(crate) fn convert_messages(
    messages: &[ModelInputMessage],
) -> Result<(Vec<Value>, Vec<Value>), LlmError> {
    let mut system_blocks: Vec<Value> = Vec::new();
    let mut out_messages: Vec<(String, Value)> = Vec::new();
    let mut seen_non_system = false;

    fn push_blocks(out: &mut Vec<(String, Value)>, role: &str, blocks: Vec<Value>) {
        if blocks.is_empty() && role == "assistant" {
            return;
        }
        if let Some((last_role, last_content)) = out.last_mut() {
            if last_role == role {
                if let Some(existing) = last_content.as_array_mut() {
                    existing.extend(blocks);
                    return;
                }
            }
        }
        out.push((role.to_string(), Value::Array(blocks)));
    }

    for message in messages {
        match message.role {
            ModelRole::System => {
                let text = model_message_text(&message.content);
                if !seen_non_system {
                    let mut block = json!({"type": "text", "text": text});
                    if let Some(cache) = &message.cache_control {
                        block
                            .as_object_mut()
                            .unwrap()
                            .insert("cache_control".into(), cache_control_value(cache));
                    }
                    system_blocks.push(block);
                } else if let Some(cache) = &message.cache_control {
                    let mut block = json!({"type": "text", "text": text});
                    block
                        .as_object_mut()
                        .unwrap()
                        .insert("cache_control".into(), cache_control_value(cache));
                    out_messages.push(("system".to_string(), Value::Array(vec![block])));
                } else {
                    // The compat fetch restores single plain-text
                    // mid-conversation system blocks to string content.
                    out_messages.push(("system".to_string(), Value::String(text)));
                }
            }
            ModelRole::Developer => {
                seen_non_system = true;
                let blocks = user_content_blocks(&ModelInputMessage {
                    role: ModelRole::User,
                    ..message.clone()
                })?;
                push_blocks(&mut out_messages, "user", blocks);
            }
            ModelRole::User => {
                seen_non_system = true;
                let blocks = user_content_blocks(message)?;
                push_blocks(&mut out_messages, "user", blocks);
            }
            ModelRole::Assistant => {
                seen_non_system = true;
                let blocks = assistant_content_blocks(message)?;
                push_blocks(&mut out_messages, "assistant", blocks);
            }
            ModelRole::Tool => {
                seen_non_system = true;
                let block = tool_result_block(message)?;
                push_blocks(&mut out_messages, "user", vec![block]);
            }
        }
    }

    let messages_json = out_messages
        .into_iter()
        .map(|(role, content)| json!({"role": role, "content": content}))
        .collect();
    Ok((system_blocks, messages_json))
}

fn tool_schema(tool: &crate::types::ModelToolContract) -> Value {
    let name = project_tool_name_for_api(&tool.name, ApiType::AnthropicMessages);
    let mut object = JsonObject::new();
    object.insert("name".into(), Value::String(name));
    if let Some(description) = &tool.description {
        object.insert("description".into(), Value::String(description.clone()));
    }
    let schema = match &tool.input_schema {
        Value::Object(_) => tool.input_schema.clone(),
        _ => json!({"type": "object", "properties": {}}),
    };
    object.insert("input_schema".into(), schema);
    Value::Object(object)
}

fn tool_choice_json(choice: &ModelToolChoice) -> Value {
    match choice {
        ModelToolChoice::Mode(ModelToolChoiceMode::Auto) => json!({"type": "auto"}),
        ModelToolChoice::Mode(ModelToolChoiceMode::None) => json!({"type": "none"}),
        ModelToolChoice::Mode(ModelToolChoiceMode::Required) => json!({"type": "any"}),
        ModelToolChoice::Specific(specific) => {
            json!({"type": "tool", "name": specific.tool_name})
        }
    }
}

pub(crate) fn build_request(
    ctx: &RequestContext,
    request: &ChatRequest,
) -> Result<PreparedRequest, LlmError> {
    validate_request_capabilities(ctx, request)?;
    let (level, max_tokens) = validate_options(
        &ctx.model_config,
        ctx.options.reasoning_level.as_deref(),
        ctx.options.max_output_tokens,
    )?;
    let url = anthropic_url(&ctx.base_url)?;
    let mut headers: BTreeMap<String, String> = BTreeMap::new();
    set_header(&mut headers, "content-type", "application/json");
    set_header(&mut headers, "anthropic-version", "2023-06-01");
    if let Some(api_key) = ctx.api_key.as_deref().filter(|key| !key.is_empty()) {
        set_header(&mut headers, "x-api-key", api_key);
        if !has_header(&ctx.headers, "authorization") {
            set_header(&mut headers, "authorization", &format!("Bearer {api_key}"));
        }
    }
    overlay_custom_headers(&mut headers, &ctx.headers);
    apply_attribution_headers(ctx, &mut headers);

    let (system_blocks, messages) = convert_messages(&request.messages)?;
    let mut body = JsonObject::new();
    body.insert("model".into(), Value::String(ctx.model.clone()));
    body.insert("messages".into(), Value::Array(messages));
    if !system_blocks.is_empty() {
        body.insert("system".into(), Value::Array(system_blocks));
    }
    if request.stream {
        body.insert("stream".into(), Value::Bool(true));
    }
    if let Some(temperature) = request.temperature {
        body.insert("temperature".into(), json!(temperature));
    }
    if let Some(top_p) = request.top_p {
        body.insert("top_p".into(), json!(top_p));
    }
    if let Some(top_k) = request.top_k {
        body.insert("top_k".into(), json!(top_k));
    }
    if !request.stop_sequences.is_empty() {
        body.insert(
            "stop_sequences".into(),
            Value::Array(
                request
                    .stop_sequences
                    .iter()
                    .cloned()
                    .map(Value::String)
                    .collect(),
            ),
        );
    }
    if !request.tools.is_empty() {
        body.insert(
            "tools".into(),
            Value::Array(request.tools.iter().map(tool_schema).collect()),
        );
    }
    if let Some(choice) = &request.tool_choice {
        body.insert("tool_choice".into(), tool_choice_json(choice));
    }
    if let Some(schema) = &request.response_json_schema {
        body.insert(
            "output_config".into(),
            json!({"format": {"type": "json_schema", "schema": schema}}),
        );
    }
    let body = apply_option_maps(body, &ctx.model_config, &level, max_tokens)?;
    Ok(PreparedRequest {
        url,
        headers,
        body: Value::Object(body),
    })
}

// ---------------------------------------------------------------------------
// Non-streaming response parsing
// ---------------------------------------------------------------------------

fn usage_from_anthropic(usage: &Value) -> Usage {
    let get = |k: &str| usage.get(k).and_then(Value::as_u64);
    let input_tokens = get("input_tokens");
    let output_tokens = get("output_tokens");
    let cache_read_tokens = get("cache_read_input_tokens");
    let cache_write_tokens = get("cache_creation_input_tokens");
    let total_input = input_tokens
        .map(|input| input + cache_read_tokens.unwrap_or(0) + cache_write_tokens.unwrap_or(0));
    let server_tool_use = usage
        .get("server_tool_use")
        .and_then(Value::as_object)
        .map(|server| ModelServerToolUsage {
            web_search_requests: server.get("web_search_requests").and_then(Value::as_u64),
            web_fetch_requests: server.get("web_fetch_requests").and_then(Value::as_u64),
        });
    let total_tokens = match (total_input, output_tokens) {
        (None, None) => None,
        _ => Some(total_input.unwrap_or(0) + output_tokens.unwrap_or(0)),
    };
    Usage {
        input_tokens: total_input,
        output_tokens,
        total_tokens,
        cache_read_tokens,
        cache_write_tokens,
        reasoning_tokens: None,
        server_tool_use,
    }
}

fn reasoning_provider_options(signature: Option<&str>, redacted: Option<&str>) -> Option<Value> {
    let mut anthropic = JsonObject::new();
    if let Some(signature) = signature {
        anthropic.insert("signature".into(), Value::String(signature.to_string()));
    }
    if let Some(redacted) = redacted {
        anthropic.insert("redactedData".into(), Value::String(redacted.to_string()));
    }
    if anthropic.is_empty() {
        None
    } else {
        Some(json!({"anthropic": anthropic}))
    }
}

type ParsedAnthropicContent = (
    Vec<TextContentBlock>,
    Vec<ReasoningContentBlock>,
    Vec<ModelToolCall>,
);

fn parse_anthropic_content(content: &[Value]) -> Result<ParsedAnthropicContent, LlmError> {
    let mut text_blocks = Vec::new();
    let mut reasoning = Vec::new();
    let mut tool_calls = Vec::new();
    let mut block_index = 0u32;
    for block in content {
        let Some(record) = block.as_object() else {
            continue;
        };
        let kind = record.get("type").and_then(Value::as_str).unwrap_or("");
        match kind {
            "text" => {
                let text = record
                    .get("text")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                if !text.is_empty() {
                    let mut tb = TextContentBlock::new(text, Some(block_index));
                    tb.provider_replay = None;
                    text_blocks.push(tb);
                    block_index += 1;
                }
            }
            "thinking" => {
                let signature = record.get("signature").and_then(Value::as_str);
                let redacted_data = record.get("redactedData").and_then(Value::as_str);
                // Non-stream Anthropic-compatible responses with unsigned
                // thinking blocks are dropped (upstream compat sanitizer).
                if signature.is_none() && redacted_data.is_none() {
                    continue;
                }
                let mut block = ReasoningContentBlock::new(
                    record
                        .get("thinking")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_string(),
                    reasoning_provider_options(signature, redacted_data),
                );
                block.block_index = Some(block_index);
                reasoning.push(block);
                block_index += 1;
            }
            "redacted_thinking" => {
                let data = record.get("data").and_then(Value::as_str).unwrap_or("");
                let mut block =
                    ReasoningContentBlock::new("", reasoning_provider_options(None, Some(data)));
                block.block_index = Some(block_index);
                reasoning.push(block);
                block_index += 1;
            }
            "tool_use" | "server_tool_use" => {
                let id = record
                    .get("id")
                    .and_then(Value::as_str)
                    .filter(|id| !id.is_empty())
                    .ok_or_else(|| missing_field("content[].id"))?
                    .to_string();
                let raw_name = record.get("name").and_then(Value::as_str).unwrap_or("");
                let provider_executed = if kind == "server_tool_use" {
                    Some(true)
                } else {
                    None
                };
                let name = normalize_model_tool_name(raw_name, provider_executed, Some(&id))?;
                let input = normalize_model_tool_input(
                    record.get("input").cloned().unwrap_or(Value::Null),
                    Some(&name),
                );
                let mut call = ModelToolCall::new(id, name, input);
                call.provider_executed = provider_executed;
                call.block_index = Some(block_index);
                tool_calls.push(call);
                block_index += 1;
            }
            _ => {}
        }
    }
    Ok((text_blocks, reasoning, tool_calls))
}

fn response_from_json(value: &Value) -> Result<ChatResponse, LlmError> {
    if value.get("type").and_then(Value::as_str) == Some("error") || value.get("error").is_some() {
        return Err(error_from_sse_payload(value));
    }
    let content = value
        .get("content")
        .and_then(Value::as_array)
        .ok_or_else(|| missing_field("content"))?;
    let (text_blocks, reasoning, tool_calls) = parse_anthropic_content(content)?;
    let text: String = text_blocks
        .iter()
        .map(|block| block.text.as_str())
        .collect();
    let raw_reason = value.get("stop_reason").and_then(Value::as_str);
    let finish_reason = normalize_finish_reason(raw_reason, "anthropic");
    let usage = usage_from_anthropic(value.get("usage").unwrap_or(&Value::Null));
    let mut response = ChatResponse::simple(text, finish_reason, usage);
    response.provider_metadata = raw_reason.map(|raw| json!({"rawFinishReason": raw}));
    if !text_blocks.is_empty() {
        response.text_blocks = Some(text_blocks);
    }
    if !reasoning.is_empty() {
        response.reasoning = Some(reasoning);
    }
    if !tool_calls.is_empty() {
        response.tool_calls = Some(tool_calls);
    }
    Ok(response)
}

// ---------------------------------------------------------------------------
// Streaming parser
// ---------------------------------------------------------------------------

#[derive(Debug)]
enum BlockState {
    Text {
        id: String,
    },
    Thinking {
        id: String,
        signature: Option<String>,
        pending_signature: Option<String>,
        redacted: Option<String>,
    },
    Tool {
        id: String,
        name: String,
        raw_name: String,
        args: String,
        initial_input: Value,
        has_initial_input: bool,
        provider_executed: Option<bool>,
        block_index: u32,
    },
    Suppressed,
}

#[derive(Debug)]
pub struct AnthropicParser {
    blocks: BTreeMap<usize, BlockState>,
    usage: Usage,
    raw_finish_reason: Option<String>,
    finish_emitted: bool,
    next_block_index: u32,
    next_id: u64,
}

impl AnthropicParser {
    pub fn new() -> Self {
        Self {
            blocks: BTreeMap::new(),
            usage: Usage::default(),
            raw_finish_reason: None,
            finish_emitted: false,
            next_block_index: 0,
            next_id: 0,
        }
    }

    fn next_id(&mut self, prefix: &str) -> String {
        let id = format!("{prefix}-{}", self.next_id);
        self.next_id += 1;
        id
    }

    fn merge_usage(&mut self, update: &Usage) {
        self.usage.merge_from(update);
    }

    fn handle_message_start(&mut self, payload: &Value) {
        self.blocks.clear();
        self.usage = Usage::default();
        self.raw_finish_reason = None;
        self.next_block_index = 0;
        if let Some(usage) = payload
            .get("message")
            .and_then(|message| message.get("usage"))
        {
            let mapped = usage_from_anthropic(usage);
            // message_start input usage carries the totals; output starts at
            // the initial count and is replaced by message_delta.
            self.usage = mapped;
        }
    }

    fn ensure_text<'a>(
        &'a mut self,
        index: usize,
        events: &mut Vec<StreamEvent>,
    ) -> &'a mut BlockState {
        if !self.blocks.contains_key(&index) {
            let id = self.next_id("text");
            self.blocks
                .insert(index, BlockState::Text { id: id.clone() });
            events.push(StreamEvent::TextStart {
                id,
                provider_replay: None,
            });
        }
        self.blocks.get_mut(&index).unwrap()
    }

    fn ensure_reasoning<'a>(
        &'a mut self,
        index: usize,
        events: &mut Vec<StreamEvent>,
    ) -> &'a mut BlockState {
        if !self.blocks.contains_key(&index) {
            let id = self.next_id("reasoning");
            self.blocks.insert(
                index,
                BlockState::Thinking {
                    id: id.clone(),
                    signature: None,
                    pending_signature: None,
                    redacted: None,
                },
            );
            events.push(StreamEvent::ReasoningStart {
                id,
                provider_metadata: None,
            });
        }
        self.blocks.get_mut(&index).unwrap()
    }

    fn close_block(&mut self, index: usize, events: &mut Vec<StreamEvent>) -> Result<(), LlmError> {
        let Some(state) = self.blocks.remove(&index) else {
            return Ok(());
        };
        match state {
            BlockState::Text { id } => {
                events.push(StreamEvent::TextEnd {
                    id,
                    provider_replay: None,
                });
            }
            BlockState::Thinking {
                id,
                mut signature,
                pending_signature,
                redacted,
                ..
            } => {
                if signature.is_none() {
                    signature = pending_signature;
                }
                let metadata = if let Some(redacted) = redacted {
                    Some(json!({"anthropic": {"redactedData": redacted}}))
                } else {
                    signature.map(|signature| json!({"anthropic": {"signature": signature}}))
                };
                events.push(StreamEvent::ReasoningEnd {
                    id,
                    provider_metadata: metadata,
                });
            }
            BlockState::Tool {
                id,
                name,
                raw_name,
                args,
                initial_input,
                has_initial_input,
                provider_executed,
                block_index,
                ..
            } => {
                let _ = raw_name;
                let input = if !args.trim().is_empty() {
                    normalize_model_tool_input(Value::String(args), Some(&name))
                } else if has_initial_input {
                    normalize_model_tool_input(initial_input, Some(&name))
                } else {
                    normalize_model_tool_input(Value::String(String::new()), Some(&name))
                };
                let final_name = normalize_model_tool_name(&name, provider_executed, Some(&id))?;
                let mut call = ModelToolCall::new(id.clone(), final_name, input);
                call.provider_executed = provider_executed;
                call.block_index = Some(block_index);
                events.push(StreamEvent::ToolInputEnd { id: id.clone() });
                events.push(StreamEvent::ToolCall { tool_call: call });
            }
            BlockState::Suppressed => {}
        }
        Ok(())
    }

    fn handle_block_start(
        &mut self,
        payload: &Value,
        events: &mut Vec<StreamEvent>,
    ) -> Result<(), LlmError> {
        let index = payload.get("index").and_then(Value::as_u64).unwrap_or(0) as usize;
        let block = payload.get("content_block").cloned().unwrap_or(Value::Null);
        let kind = block.get("type").and_then(Value::as_str).unwrap_or("");
        match kind {
            "text" => {
                let id = self.next_id("text");
                let initial = block
                    .get("text")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                self.blocks
                    .insert(index, BlockState::Text { id: id.clone() });
                events.push(StreamEvent::TextStart {
                    id: id.clone(),
                    provider_replay: None,
                });
                if !initial.is_empty() {
                    events.push(StreamEvent::TextDelta {
                        id: Some(id),
                        text: initial,
                        provider_replay: None,
                    });
                }
            }
            "thinking" => {
                let id = self.next_id("reasoning");
                let initial = block
                    .get("thinking")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                let pending_signature = block
                    .get("signature")
                    .and_then(Value::as_str)
                    .filter(|signature| !signature.is_empty())
                    .map(str::to_string);
                self.blocks.insert(
                    index,
                    BlockState::Thinking {
                        id: id.clone(),
                        signature: None,
                        pending_signature,
                        redacted: None,
                    },
                );
                events.push(StreamEvent::ReasoningStart {
                    id: id.clone(),
                    provider_metadata: None,
                });
                if !initial.is_empty() {
                    events.push(StreamEvent::ReasoningDelta {
                        id: Some(id),
                        text: initial,
                        provider_metadata: None,
                    });
                }
            }
            "redacted_thinking" => {
                let id = self.next_id("reasoning");
                let data = block
                    .get("data")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                self.blocks.insert(
                    index,
                    BlockState::Thinking {
                        id: id.clone(),
                        signature: None,
                        pending_signature: None,
                        redacted: Some(data.clone()),
                    },
                );
                let metadata = Some(json!({"anthropic": {"redactedData": data}}));
                events.push(StreamEvent::ReasoningStart {
                    id: id.clone(),
                    provider_metadata: metadata.clone(),
                });
                events.push(StreamEvent::ReasoningEnd {
                    id,
                    provider_metadata: metadata,
                });
            }
            "tool_use" | "server_tool_use" => {
                let id = block
                    .get("id")
                    .and_then(Value::as_str)
                    .filter(|id| !id.is_empty())
                    .ok_or_else(|| missing_field("content_block.id"))?
                    .to_string();
                let raw_name = block
                    .get("name")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                let provider_executed = if kind == "server_tool_use" {
                    Some(true)
                } else {
                    None
                };
                let name = normalize_model_tool_name(&raw_name, provider_executed, Some(&id))?;
                let initial_input = block.get("input").cloned().unwrap_or(Value::Null);
                let has_initial_input = initial_input
                    .as_object()
                    .map(|object| !object.is_empty())
                    .unwrap_or(!initial_input.is_null());
                let block_index = self.next_block_index;
                self.next_block_index += 1;
                self.blocks.insert(
                    index,
                    BlockState::Tool {
                        id: id.clone(),
                        name,
                        raw_name,
                        args: String::new(),
                        initial_input,
                        has_initial_input,
                        provider_executed,
                        block_index,
                    },
                );
                events.push(StreamEvent::ToolInputStart {
                    id,
                    tool_name: block
                        .get("name")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_string(),
                    provider_executed,
                });
            }
            _ => {
                self.blocks.insert(index, BlockState::Suppressed);
            }
        }
        Ok(())
    }

    fn handle_delta(
        &mut self,
        payload: &Value,
        events: &mut Vec<StreamEvent>,
    ) -> Result<(), LlmError> {
        let index = payload.get("index").and_then(Value::as_u64).unwrap_or(0) as usize;
        let delta = payload.get("delta").cloned().unwrap_or(Value::Null);
        let kind = delta.get("type").and_then(Value::as_str).unwrap_or("");
        match kind {
            "text_delta" => {
                let text = delta.get("text").and_then(Value::as_str).unwrap_or("");
                if text.is_empty() {
                    return Ok(());
                }
                let state = self.ensure_text(index, events);
                let id = match state {
                    BlockState::Text { id, .. } => id.clone(),
                    _ => return Ok(()),
                };
                events.push(StreamEvent::TextDelta {
                    id: Some(id),
                    text: text.to_string(),
                    provider_replay: None,
                });
            }
            "thinking_delta" => {
                let text = delta.get("thinking").and_then(Value::as_str).unwrap_or("");
                let _ = self.ensure_reasoning(index, events);
                let id = match self.blocks.get(&index) {
                    Some(BlockState::Thinking { id, .. }) => id.clone(),
                    _ => return Ok(()),
                };
                if !text.is_empty() {
                    events.push(StreamEvent::ReasoningDelta {
                        id: Some(id),
                        text: text.to_string(),
                        provider_metadata: None,
                    });
                }
            }
            "signature_delta" => {
                let signature = delta
                    .get("signature")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                if let Some(BlockState::Thinking {
                    signature: slot,
                    pending_signature,
                    ..
                }) = self.blocks.get_mut(&index)
                {
                    *slot = Some(signature);
                    *pending_signature = None;
                }
            }
            "input_json_delta" => {
                let partial = delta
                    .get("partial_json")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                if partial.is_empty() {
                    return Ok(());
                }
                if !self.blocks.contains_key(&index) {
                    return Ok(());
                }
                let id = match self.blocks.get_mut(&index) {
                    Some(BlockState::Tool { id, args, .. }) => {
                        args.push_str(&partial);
                        id.clone()
                    }
                    _ => return Ok(()),
                };
                events.push(StreamEvent::ToolInputDelta { id, delta: partial });
            }
            _ => {}
        }
        Ok(())
    }

    fn handle_message_delta(&mut self, payload: &Value, _events: &mut Vec<StreamEvent>) {
        if let Some(stop_reason) = payload
            .get("delta")
            .and_then(|delta| delta.get("stop_reason"))
            .and_then(Value::as_str)
        {
            self.raw_finish_reason = Some(stop_reason.to_string());
        }
        if let Some(usage) = payload.get("usage") {
            let mapped = usage_from_anthropic(usage);
            let has_input = usage.get("input_tokens").is_some()
                || usage.get("cache_read_input_tokens").is_some()
                || usage.get("cache_creation_input_tokens").is_some();
            if has_input {
                self.merge_usage(&mapped);
            } else {
                // message_delta only carries output tokens; keep the
                // message_start input totals and recompute the total.
                if let Some(output) = mapped.output_tokens {
                    self.usage.output_tokens = Some(output);
                    if let Some(input) = self.usage.input_tokens {
                        self.usage.total_tokens = Some(input + output);
                    }
                }
                if mapped.reasoning_tokens.is_some() {
                    self.usage.reasoning_tokens = mapped.reasoning_tokens;
                }
                if mapped.server_tool_use.is_some() {
                    self.usage.server_tool_use = mapped.server_tool_use;
                }
            }
        }
    }

    pub fn feed_event(&mut self, event: &SseEvent) -> Result<Vec<StreamEvent>, LlmError> {
        if self.finish_emitted {
            return Ok(Vec::new());
        }
        let data = event.data.trim();
        if data.is_empty() {
            return Ok(Vec::new());
        }
        let payload: Value = serde_json::from_str(data)
            .map_err(|_| malformed("Anthropic SSE data was not valid JSON"))?;
        let kind = payload
            .get("type")
            .and_then(Value::as_str)
            .or(event.event.as_deref())
            .unwrap_or("");
        if kind == "error" || payload.get("error").is_some() && kind != "message_delta" {
            return Err(error_from_sse_payload(&payload));
        }
        let mut events = Vec::new();
        match kind {
            "message_start" => self.handle_message_start(&payload),
            "content_block_start" => self.handle_block_start(&payload, &mut events)?,
            "content_block_delta" => self.handle_delta(&payload, &mut events)?,
            "content_block_stop" => {
                let index = payload.get("index").and_then(Value::as_u64).unwrap_or(0) as usize;
                self.close_block(index, &mut events)?;
            }
            "message_delta" => self.handle_message_delta(&payload, &mut events),
            "message_stop" => {
                let events = self.finalize();
                return Ok(events);
            }
            "ping" => {}
            _ => {
                let _ = provider_kind_name();
            }
        }
        Ok(events)
    }

    pub fn finalize(&mut self) -> Vec<StreamEvent> {
        let mut events = Vec::new();
        let indexes: Vec<usize> = self.blocks.keys().copied().collect();
        for index in indexes {
            if let Err(error) = self.close_block(index, &mut events) {
                events.push(StreamEvent::Error { error });
                return events;
            }
        }
        if !self.finish_emitted {
            self.finish_emitted = true;
            let finish_reason =
                normalize_finish_reason(self.raw_finish_reason.as_deref(), "anthropic");
            let metadata = self
                .raw_finish_reason
                .as_ref()
                .map(|raw| json!({"rawFinishReason": raw}));
            events.push(StreamEvent::Finish {
                finish_reason,
                provider_metadata: metadata,
                usage: self.usage.clone(),
                signed_reasoning_reset: None,
            });
        }
        events
    }

    pub fn parse_response(&mut self, value: &Value) -> Result<ChatResponse, LlmError> {
        response_from_json(value)
    }
}

impl Default for AnthropicParser {
    fn default() -> Self {
        Self::new()
    }
}
