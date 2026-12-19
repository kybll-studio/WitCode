//! OpenAI Responses protocol (`openai-responses`).

use std::collections::BTreeMap;

use serde_json::{json, Map as JsonObject, Value};

use crate::error::LlmError;
use crate::protocol::common::{
    apply_attribution_headers, apply_option_maps, error_from_sse_payload, join_base_url, malformed,
    missing_field, model_message_text, normalize_finish_reason, overlay_custom_headers,
    reasoning_map_writes_object, require_tool_message_fields, set_header, sse_error_payload,
    tool_choice_openai_string, tool_input_arguments_string, validate_options,
    validate_request_capabilities,
};
use crate::protocol::{PreparedRequest, RequestContext};
use crate::sse::SseEvent;
use crate::types::{
    normalize_model_tool_input, normalize_model_tool_name, project_tool_name_for_api, ApiType,
    ChatRequest, ChatResponse, ContentBlock, MessageContent, ModelInputMessage, ModelRole,
    ModelToolCall, ReasoningContentBlock, StreamEvent, TextContentBlock,
};
use crate::usage::ModelUsage as Usage;

// ---------------------------------------------------------------------------
// Request building
// ---------------------------------------------------------------------------

fn openai_options(value: Option<&Value>) -> Option<&Value> {
    value?.get("openai")
}

fn item_id_of_reasoning(block: &ContentBlock) -> Option<String> {
    if let ContentBlock::Reasoning {
        provider_options: Some(options),
        ..
    } = block
    {
        return openai_options(Some(options))
            .and_then(|openai| openai.get("itemId"))
            .and_then(Value::as_str)
            .filter(|id| !id.is_empty())
            .map(str::to_string);
    }
    None
}

fn encrypted_of_reasoning(block: &ContentBlock) -> Option<String> {
    if let ContentBlock::Reasoning {
        provider_options: Some(options),
        ..
    } = block
    {
        return openai_options(Some(options))
            .and_then(|openai| openai.get("reasoningEncryptedContent"))
            .and_then(Value::as_str)
            .filter(|encrypted| !encrypted.is_empty())
            .map(str::to_string);
    }
    None
}

fn reasoning_text(block: &ContentBlock) -> String {
    match block {
        ContentBlock::Reasoning { text, .. } => text.clone(),
        _ => String::new(),
    }
}

fn identity_allows_reasoning(ctx: &RequestContext, message: &ModelInputMessage) -> bool {
    if let Some(model_id) = message.model_id.as_deref() {
        if model_id != ctx.model {
            return false;
        }
    }
    if let (Some(target_provider), Some(source_provider)) =
        (ctx.provider_id.as_deref(), message.provider_id.as_deref())
    {
        if target_provider != source_provider {
            return false;
        }
    }
    true
}

fn block_index_of(block: &ContentBlock) -> Option<u32> {
    match block {
        ContentBlock::Text { block_index, .. } | ContentBlock::Reasoning { block_index, .. } => {
            *block_index
        }
        _ => None,
    }
}

enum PartRef<'a> {
    Block(&'a ContentBlock),
    Call(&'a ModelToolCall),
}

fn ordered_parts<'a>(blocks: &'a [ContentBlock], calls: &'a [ModelToolCall]) -> Vec<PartRef<'a>> {
    let all_indexed = blocks.iter().all(|block| block_index_of(block).is_some())
        && calls.iter().all(|call| call.block_index.is_some());
    if all_indexed {
        let mut items: Vec<(u32, u8, usize, PartRef<'a>)> = Vec::new();
        for (order, block) in blocks.iter().enumerate() {
            items.push((
                block_index_of(block).unwrap_or(0),
                0,
                order,
                PartRef::Block(block),
            ));
        }
        for (order, call) in calls.iter().enumerate() {
            items.push((call.block_index.unwrap_or(0), 1, order, PartRef::Call(call)));
        }
        items.sort_by_key(|(index, kind, order, _)| (*index, *kind, *order));
        items.into_iter().map(|(_, _, _, part)| part).collect()
    } else {
        blocks
            .iter()
            .map(PartRef::Block)
            .chain(calls.iter().map(PartRef::Call))
            .collect()
    }
}

enum ReplayPart {
    Reasoning {
        item_id: String,
        text: String,
        encrypted: String,
    },
    Text(String),
    Call(ModelToolCall),
}

enum OutputItem {
    Reasoning {
        item_id: String,
        encrypted: String,
        summaries: Vec<String>,
    },
    Message {
        texts: Vec<String>,
    },
    FunctionCall {
        call_id: String,
        name: String,
        arguments: String,
    },
}

fn assistant_input_items(
    ctx: &RequestContext,
    message: &ModelInputMessage,
    allow_reasoning: bool,
) -> Result<Vec<Value>, LlmError> {
    let calls: &[ModelToolCall] = message.tool_calls.as_deref().unwrap_or(&[]);
    let blocks = match &message.content {
        MessageContent::Text(_) => Vec::new(),
        MessageContent::Blocks(blocks) => blocks.clone(),
    };

    // Group-level eligibility: all reasoning parts of an itemId are replayed
    // when at least one part in this assistant message carries non-empty
    // encrypted content. Parts without an itemId or without any encrypted
    // content are dropped.
    let mut encrypted_by_item: BTreeMap<String, String> = BTreeMap::new();
    if allow_reasoning && identity_allows_reasoning(ctx, message) {
        for block in &blocks {
            if let Some(item_id) = item_id_of_reasoning(block) {
                if let Some(encrypted) = encrypted_of_reasoning(block) {
                    if !encrypted.is_empty() {
                        encrypted_by_item.entry(item_id).or_insert(encrypted);
                    }
                }
            }
        }
    }

    let mut parts: Vec<ReplayPart> = Vec::new();
    match &message.content {
        MessageContent::Text(text) => {
            if !text.is_empty() {
                parts.push(ReplayPart::Text(text.clone()));
            }
            for call in calls {
                parts.push(ReplayPart::Call(call.clone()));
            }
        }
        MessageContent::Blocks(_) => {
            for part in ordered_parts(&blocks, calls) {
                match part {
                    PartRef::Block(block) => match block {
                        ContentBlock::Reasoning { .. } => {
                            if !allow_reasoning {
                                continue;
                            }
                            let Some(item_id) = item_id_of_reasoning(block) else {
                                continue;
                            };
                            let Some(encrypted) = encrypted_by_item.get(&item_id) else {
                                continue;
                            };
                            parts.push(ReplayPart::Reasoning {
                                item_id,
                                text: reasoning_text(block),
                                encrypted: encrypted.clone(),
                            });
                        }
                        ContentBlock::Text { text, .. } => {
                            if !text.is_empty() {
                                parts.push(ReplayPart::Text(text.clone()));
                            }
                        }
                        other => {
                            let text =
                                crate::types::content_block_to_text(other).unwrap_or_default();
                            if !text.is_empty() {
                                parts.push(ReplayPart::Text(text));
                            }
                        }
                    },
                    PartRef::Call(call) => parts.push(ReplayPart::Call(call.clone())),
                }
            }
        }
    }

    // Responses rejects a trailing reasoning item without a following output
    // item ("provided without its required following item").
    while matches!(parts.last(), Some(ReplayPart::Reasoning { .. })) {
        parts.pop();
    }

    let mut output_items: Vec<OutputItem> = Vec::new();
    for part in parts {
        match part {
            ReplayPart::Reasoning {
                item_id,
                text,
                encrypted,
            } => {
                if let Some(OutputItem::Reasoning {
                    summaries,
                    encrypted: existing_encrypted,
                    ..
                }) = output_items.iter_mut().rev().find(|item| {
                    matches!(item, OutputItem::Reasoning { item_id: id, .. } if *id == item_id)
                }) {
                    if !text.is_empty() {
                        summaries.push(text);
                    }
                    if existing_encrypted.is_empty() {
                        *existing_encrypted = encrypted;
                    }
                } else {
                    output_items.push(OutputItem::Reasoning {
                        item_id,
                        encrypted,
                        summaries: if text.is_empty() {
                            Vec::new()
                        } else {
                            vec![text]
                        },
                    });
                }
            }
            ReplayPart::Text(text) => {
                if let Some(OutputItem::Message { texts }) = output_items.last_mut() {
                    texts.push(text);
                } else {
                    output_items.push(OutputItem::Message { texts: vec![text] });
                }
            }
            ReplayPart::Call(call) => {
                let id = call.id.clone();
                if id.is_empty() {
                    return Err(LlmError::invalid_model_request(
                        "Tool model messages require a non-empty tool call id.",
                    ));
                }
                let name =
                    normalize_model_tool_name(&call.name, call.provider_executed, Some(&id))?;
                let name = project_tool_name_for_api(&name, ApiType::OpenAiResponses);
                output_items.push(OutputItem::FunctionCall {
                    call_id: id,
                    name,
                    arguments: tool_input_arguments_string(&call.input),
                });
            }
        }
    }

    let mut json_items = Vec::new();
    for item in output_items {
        match item {
            OutputItem::Reasoning {
                item_id,
                encrypted,
                summaries,
            } => {
                let summary: Vec<Value> = summaries
                    .into_iter()
                    .filter(|text| !text.is_empty())
                    .map(|text| json!({"type": "summary_text", "text": text}))
                    .collect();
                json_items.push(json!({
                    "type": "reasoning",
                    "id": item_id,
                    "encrypted_content": encrypted,
                    "summary": summary,
                }));
            }
            OutputItem::Message { texts } => {
                let content: Vec<Value> = texts
                    .into_iter()
                    .map(|text| json!({"type": "output_text", "text": text}))
                    .collect();
                if !content.is_empty() {
                    json_items.push(json!({"role": "assistant", "content": content}));
                }
            }
            OutputItem::FunctionCall {
                call_id,
                name,
                arguments,
            } => {
                json_items.push(json!({
                    "type": "function_call",
                    "call_id": call_id,
                    "name": name,
                    "arguments": arguments,
                }));
            }
        }
    }
    Ok(json_items)
}

fn user_content_parts(message: &ModelInputMessage) -> Result<Vec<Value>, LlmError> {
    let mut parts = Vec::new();
    match &message.content {
        MessageContent::Text(text) => {
            let text = if text.is_empty() {
                "(no content)"
            } else {
                text.as_str()
            };
            parts.push(json!({"type": "input_text", "text": text}));
        }
        MessageContent::Blocks(blocks) => {
            for block in blocks {
                match block {
                    ContentBlock::Text { text, .. } | ContentBlock::Reasoning { text, .. } => {
                        if !text.is_empty() {
                            parts.push(json!({"type": "input_text", "text": text}));
                        }
                    }
                    ContentBlock::Image {
                        data_url, detail, ..
                    } => {
                        if crate::types::data_url_to_data_content(data_url).is_none() {
                            parts.push(json!({
                                "type": "input_text",
                                "text": "ERROR: Image file is empty or corrupted. Inform the user.",
                            }));
                        } else {
                            let mut image = JsonObject::new();
                            image.insert("type".into(), Value::String("input_image".into()));
                            image.insert("image_url".into(), Value::String(data_url.clone()));
                            if let Some(detail) = detail {
                                image.insert("detail".into(), Value::String(detail.clone()));
                            }
                            parts.push(Value::Object(image));
                        }
                    }
                    ContentBlock::Video { .. } => {
                        let text = crate::types::content_block_to_text(block)
                            .unwrap_or_else(|| "[Attached video]".into());
                        parts.push(json!({"type": "input_text", "text": text}));
                    }
                    ContentBlock::File {
                        media_type,
                        name,
                        data_url,
                        text,
                        ..
                    } => {
                        if let Some(text) = text.as_deref().filter(|text| !text.is_empty()) {
                            parts.push(json!({"type": "input_text", "text": text}));
                        } else if let Some(data_url) = data_url
                            .as_deref()
                            .filter(|url| crate::types::data_url_to_data_content(url).is_some())
                        {
                            parts.push(json!({
                                "type": "input_file",
                                "filename": name.clone().unwrap_or_else(|| "file".to_string()),
                                "file_data": data_url,
                            }));
                            let _ = media_type;
                        } else {
                            let placeholder = crate::types::content_block_to_text(block)
                                .unwrap_or_else(|| "[Attached file]".into());
                            parts.push(json!({"type": "input_text", "text": placeholder}));
                        }
                    }
                    ContentBlock::ResourceLink { uri, name, title } => {
                        let label = title.as_deref().or(name.as_deref()).unwrap_or(uri);
                        parts.push(
                            json!({"type": "input_text", "text": format!("[Resource: {label}]")}),
                        );
                    }
                    ContentBlock::ToolReference { tool_name } => {
                        return Err(LlmError::invalid_model_request(format!(
                            "Tool references must appear inside tool results (tool: {tool_name})."
                        )));
                    }
                }
            }
        }
    }
    if parts.is_empty() {
        parts.push(json!({"type": "input_text", "text": "(no content)"}));
    }
    if let Some(cache) = &message.cache_control {
        let _ = cache;
    }
    Ok(parts)
}

/// Serialize a tool-role message output for the Responses API.
///
/// Plain text stays a string (preserving the legacy wire shape). Blocks that
/// contain validated media become an array of input items so images are not
/// flattened away.
fn tool_result_output(message: &ModelInputMessage) -> Result<Value, LlmError> {
    match &message.content {
        MessageContent::Text(text) => Ok(Value::String(text.clone())),
        MessageContent::Blocks(blocks) => {
            let mut parts = Vec::new();
            let mut has_media = false;
            for block in blocks {
                match block {
                    ContentBlock::Text { text, .. } | ContentBlock::Reasoning { text, .. } => {
                        if !text.is_empty() {
                            parts.push(json!({"type": "input_text", "text": text}));
                        }
                    }
                    ContentBlock::Image {
                        data_url, detail, ..
                    } => {
                        if crate::types::data_url_to_data_content(data_url).is_none() {
                            parts.push(json!({
                                "type": "input_text",
                                "text": "ERROR: Image file is empty or corrupted. Inform the user.",
                            }));
                        } else {
                            let mut image = JsonObject::new();
                            image.insert("type".into(), Value::String("input_image".into()));
                            image.insert("image_url".into(), Value::String(data_url.clone()));
                            if let Some(detail) = detail {
                                image.insert("detail".into(), Value::String(detail.clone()));
                            }
                            parts.push(Value::Object(image));
                            has_media = true;
                        }
                    }
                    ContentBlock::Video { .. } => {
                        let text = crate::types::content_block_to_text(block)
                            .unwrap_or_else(|| "[Attached video]".into());
                        parts.push(json!({"type": "input_text", "text": text}));
                    }
                    ContentBlock::File {
                        data_url,
                        name,
                        text,
                        ..
                    } => {
                        if let Some(text) = text.as_deref().filter(|text| !text.is_empty()) {
                            parts.push(json!({"type": "input_text", "text": text}));
                        } else if let Some(data_url) = data_url
                            .as_deref()
                            .filter(|url| crate::types::data_url_to_data_content(url).is_some())
                        {
                            parts.push(json!({
                                "type": "input_file",
                                "filename": name.clone().unwrap_or_else(|| "file".to_string()),
                                "file_data": data_url,
                            }));
                            has_media = true;
                        } else {
                            let placeholder = crate::types::content_block_to_text(block)
                                .unwrap_or_else(|| "[Attached file]".into());
                            parts.push(json!({"type": "input_text", "text": placeholder}));
                        }
                    }
                    ContentBlock::ResourceLink { uri, name, title } => {
                        let label = title.as_deref().or(name.as_deref()).unwrap_or(uri);
                        parts.push(
                            json!({"type": "input_text", "text": format!("[Resource: {label}]")}),
                        );
                    }
                    ContentBlock::ToolReference { tool_name } => {
                        return Err(LlmError::invalid_model_request(format!(
                            "Tool references must appear inside tool results (tool: {tool_name})."
                        )));
                    }
                }
            }
            if has_media {
                Ok(Value::Array(parts))
            } else {
                Ok(Value::String(model_message_text(&message.content)))
            }
        }
    }
}

pub(crate) fn convert_input(
    ctx: &RequestContext,
    messages: &[ModelInputMessage],
) -> Result<Vec<Value>, LlmError> {
    let reset_cutoff = messages
        .iter()
        .enumerate()
        .filter(|(_, message)| {
            message.role == ModelRole::Assistant && message.signed_reasoning_reset
        })
        .map(|(index, _)| index)
        .max();
    let mut input = Vec::new();
    for (index, message) in messages.iter().enumerate() {
        match message.role {
            ModelRole::System | ModelRole::Developer => {
                input.push(json!({
                    "role": "developer",
                    "content": model_message_text(&message.content),
                }));
            }
            ModelRole::User => {
                input.push(json!({
                    "role": "user",
                    "content": user_content_parts(message)?,
                }));
            }
            ModelRole::Assistant => {
                let allow_reasoning = reset_cutoff.map(|cutoff| index >= cutoff).unwrap_or(true);
                input.extend(assistant_input_items(ctx, message, allow_reasoning)?);
            }
            ModelRole::Tool => {
                let (call_id, _) = require_tool_message_fields(message)?;
                let output = tool_result_output(message)?;
                input.push(json!({
                    "type": "function_call_output",
                    "call_id": call_id,
                    "output": output,
                }));
            }
        }
    }
    Ok(input)
}

fn tool_schema(tool: &crate::types::ModelToolContract) -> Value {
    let name = project_tool_name_for_api(&tool.name, ApiType::OpenAiResponses);
    let mut object = JsonObject::new();
    object.insert("type".into(), Value::String("function".into()));
    object.insert("name".into(), Value::String(name));
    if let Some(description) = &tool.description {
        object.insert("description".into(), Value::String(description.clone()));
    }
    let parameters = match &tool.input_schema {
        Value::Object(_) => tool.input_schema.clone(),
        _ => json!({"type": "object", "properties": {}}),
    };
    object.insert("parameters".into(), parameters);
    if let Some(strict) = tool.strict {
        object.insert("strict".into(), Value::Bool(strict));
    }
    Value::Object(object)
}

fn tool_choice_json(choice: &crate::types::ModelToolChoice) -> Value {
    match choice {
        crate::types::ModelToolChoice::Mode(_) => tool_choice_openai_string(choice),
        crate::types::ModelToolChoice::Specific(specific) => {
            json!({"type": "function", "name": specific.tool_name})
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
    let url = join_base_url(&ctx.base_url, "/responses")?;
    let mut headers: BTreeMap<String, String> = BTreeMap::new();
    set_header(&mut headers, "content-type", "application/json");
    if let Some(api_key) = ctx.api_key.as_deref().filter(|key| !key.is_empty()) {
        set_header(&mut headers, "authorization", &format!("Bearer {api_key}"));
    }
    overlay_custom_headers(&mut headers, &ctx.headers);
    apply_attribution_headers(ctx, &mut headers);

    let input = convert_input(ctx, &request.messages)?;
    let mut body = JsonObject::new();
    body.insert("model".into(), Value::String(ctx.model.clone()));
    body.insert("input".into(), Value::Array(input));
    body.insert("store".into(), Value::Bool(false));
    if reasoning_map_writes_object(&ctx.model_config, &level)? {
        body.insert("include".into(), json!(["reasoning.encrypted_content"]));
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
            "text".into(),
            json!({
                "format": {
                    "type": "json_schema",
                    "name": "response",
                    "schema": schema,
                    "strict": true,
                }
            }),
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
// Usage / non-streaming response parsing
// ---------------------------------------------------------------------------

fn usage_from_responses(usage: &Value) -> Usage {
    let get = |k: &str| usage.get(k).and_then(Value::as_u64);
    let input = get("input_tokens");
    let output = get("output_tokens");
    let total = get("total_tokens").or_else(|| match (input, output) {
        (None, None) => None,
        _ => Some(input.unwrap_or(0) + output.unwrap_or(0)),
    });
    let cached = usage
        .get("input_tokens_details")
        .and_then(|details| details.get("cached_tokens"))
        .and_then(Value::as_u64);
    let reasoning = usage
        .get("output_tokens_details")
        .and_then(|details| details.get("reasoning_tokens"))
        .and_then(Value::as_u64);
    Usage {
        input_tokens: input,
        output_tokens: output,
        total_tokens: total,
        cache_read_tokens: cached,
        cache_write_tokens: None,
        reasoning_tokens: reasoning,
        server_tool_use: None,
    }
}

fn finish_from_response_object(response: &Value, saw_tool_call: bool) -> (String, Option<String>) {
    let status = response
        .get("status")
        .and_then(Value::as_str)
        .unwrap_or("completed");
    if status == "incomplete" {
        let reason = response
            .get("incomplete_details")
            .and_then(|details| details.get("reason"))
            .and_then(Value::as_str)
            .unwrap_or("incomplete");
        return (
            normalize_finish_reason(Some(reason), "openai-responses"),
            Some(reason.to_string()),
        );
    }
    if status == "requires_action" || saw_tool_call {
        return (
            "tool-calls".to_string(),
            Some(if status == "completed" {
                "tool_calls".to_string()
            } else {
                status.to_string()
            }),
        );
    }
    (
        normalize_finish_reason(Some(status), "openai-responses"),
        Some(status.to_string()),
    )
}

fn response_reasoning_metadata(item_id: Option<&str>, encrypted: Option<&str>) -> Option<Value> {
    let mut openai = JsonObject::new();
    if let Some(item_id) = item_id.filter(|id| !id.is_empty()) {
        openai.insert("itemId".into(), Value::String(item_id.to_string()));
    }
    if let Some(encrypted) = encrypted.filter(|enc| !enc.is_empty()) {
        openai.insert(
            "reasoningEncryptedContent".into(),
            Value::String(encrypted.to_string()),
        );
    }
    if openai.is_empty() {
        None
    } else {
        Some(json!({"openai": openai}))
    }
}

fn response_from_json(value: &Value) -> Result<ChatResponse, LlmError> {
    if value.get("error").is_some() || value.get("status").and_then(Value::as_str) == Some("failed")
    {
        let error_payload = if value.get("error").is_some() {
            value.clone()
        } else {
            json!({"error": value.get("error").cloned().unwrap_or(Value::Null), "type": "error"})
        };
        return Err(error_from_sse_payload(&error_payload));
    }
    let output = value
        .get("output")
        .and_then(Value::as_array)
        .ok_or_else(|| missing_field("output"))?;
    let mut text_blocks: Vec<TextContentBlock> = Vec::new();
    let mut reasoning: Vec<ReasoningContentBlock> = Vec::new();
    let mut tool_calls: Vec<ModelToolCall> = Vec::new();
    let mut block_index = 0u32;
    for item in output {
        let Some(record) = item.as_object() else {
            continue;
        };
        match record.get("type").and_then(Value::as_str).unwrap_or("") {
            "reasoning" => {
                let item_id = record.get("id").and_then(Value::as_str);
                let encrypted = record
                    .get("encrypted_content")
                    .and_then(Value::as_str)
                    .filter(|enc| !enc.is_empty());
                let summary_text: Vec<&str> = record
                    .get("summary")
                    .and_then(Value::as_array)
                    .map(|summaries| {
                        summaries
                            .iter()
                            .filter_map(|summary| summary.get("text").and_then(Value::as_str))
                            .filter(|text| !text.is_empty())
                            .collect()
                    })
                    .unwrap_or_default();
                let text = summary_text.join("\n\n");
                if item_id.is_some() || encrypted.is_some() {
                    let mut block = ReasoningContentBlock::new(
                        text,
                        response_reasoning_metadata(item_id, encrypted),
                    );
                    block.block_index = Some(block_index);
                    reasoning.push(block);
                    block_index += 1;
                }
            }
            "message" => {
                if let Some(content) = record.get("content").and_then(Value::as_array) {
                    for part in content {
                        let kind = part.get("type").and_then(Value::as_str).unwrap_or("");
                        if kind == "output_text" || kind == "text" {
                            if let Some(text) = part.get("text").and_then(Value::as_str) {
                                if !text.is_empty() {
                                    let mut tb = TextContentBlock::new(text, Some(block_index));
                                    tb.provider_replay = None;
                                    text_blocks.push(tb);
                                    block_index += 1;
                                }
                            }
                        }
                    }
                } else if let Some(text) = record.get("content").and_then(Value::as_str) {
                    if !text.is_empty() {
                        let mut tb = TextContentBlock::new(text, Some(block_index));
                        tb.provider_replay = None;
                        text_blocks.push(tb);
                        block_index += 1;
                    }
                }
            }
            "function_call" => {
                let call_id = record
                    .get("call_id")
                    .or_else(|| record.get("id"))
                    .and_then(Value::as_str)
                    .filter(|id| !id.is_empty())
                    .ok_or_else(|| missing_field("output[].call_id"))?
                    .to_string();
                let raw_name = record.get("name").and_then(Value::as_str).unwrap_or("");
                let name = normalize_model_tool_name(raw_name, None, Some(&call_id))?;
                let arguments = record
                    .get("arguments")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                let input =
                    normalize_model_tool_input(Value::String(arguments.to_string()), Some(&name));
                let mut call = ModelToolCall::new(call_id, name, input);
                call.block_index = Some(block_index);
                tool_calls.push(call);
                block_index += 1;
            }
            _ => {}
        }
    }
    let text: String = text_blocks
        .iter()
        .map(|block| block.text.as_str())
        .collect();
    let status = value.get("status").and_then(Value::as_str);
    let saw_tool_call = !tool_calls.is_empty();
    let (finish_reason, raw_finish) =
        finish_from_response_object(value, saw_tool_call || status == Some("requires_action"));
    let usage = usage_from_responses(value.get("usage").unwrap_or(&Value::Null));
    let mut response = ChatResponse::simple(text, finish_reason, usage);
    response.provider_metadata = raw_finish.map(|raw| json!({"rawFinishReason": raw}));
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
struct ActiveReasoning {
    id: String,
}

#[derive(Debug)]
struct ReasoningState {
    active: Option<ActiveReasoning>,
}

#[derive(Debug)]
struct ActiveText {
    id: String,
    started: bool,
    got_delta: bool,
}

#[derive(Debug)]
struct ToolStreamState {
    id: String,
    raw_name: String,
    name: String,
    arguments: String,
    started: bool,
    emitted_args_len: usize,
    block_index: u32,
}

#[derive(Debug)]
pub struct OpenAiResponsesParser {
    usage: Usage,
    raw_finish_reason: Option<String>,
    finish_emitted: bool,
    reasoning_items: BTreeMap<String, ReasoningState>,
    reasoning_by_output_index: BTreeMap<u64, String>,
    text_items: BTreeMap<String, ActiveText>,
    tool_items: BTreeMap<u64, ToolStreamState>,
    saw_tool_call: bool,
    next_id: u64,
    next_block_index: u32,
}

impl OpenAiResponsesParser {
    pub fn new() -> Self {
        Self {
            usage: Usage::default(),
            raw_finish_reason: None,
            finish_emitted: false,
            reasoning_items: BTreeMap::new(),
            reasoning_by_output_index: BTreeMap::new(),
            text_items: BTreeMap::new(),
            tool_items: BTreeMap::new(),
            saw_tool_call: false,
            next_id: 0,
            next_block_index: 0,
        }
    }

    fn next_id(&mut self, prefix: &str) -> String {
        let id = format!("{prefix}-{}", self.next_id);
        self.next_id += 1;
        id
    }

    fn start_reasoning_block(
        &mut self,
        state_key: &str,
        provider_metadata: Option<Value>,
        events: &mut Vec<StreamEvent>,
    ) -> String {
        let id = self.next_id("reasoning");
        if let Some(state) = self.reasoning_items.get_mut(state_key) {
            state.active = Some(ActiveReasoning { id: id.clone() });
        }
        events.push(StreamEvent::ReasoningStart {
            id: id.clone(),
            provider_metadata,
        });
        id
    }

    fn close_reasoning_active(
        &mut self,
        state_key: &str,
        metadata: Option<Value>,
        events: &mut Vec<StreamEvent>,
    ) {
        if let Some(state) = self.reasoning_items.get_mut(state_key) {
            if let Some(active) = state.active.take() {
                events.push(StreamEvent::ReasoningEnd {
                    id: active.id,
                    provider_metadata: metadata,
                });
            }
        }
    }

    fn ensure_reasoning_state(&mut self, item_id: &str, output_index: Option<u64>) -> String {
        if !self.reasoning_items.contains_key(item_id) {
            self.reasoning_items
                .insert(item_id.to_string(), ReasoningState { active: None });
        }
        if let Some(output_index) = output_index {
            self.reasoning_by_output_index
                .insert(output_index, item_id.to_string());
        }
        item_id.to_string()
    }

    fn resolve_reasoning_key(&mut self, payload: &Value, output_index_key: &str) -> String {
        let item_id = payload
            .get("item_id")
            .and_then(Value::as_str)
            .filter(|id| !id.is_empty())
            .or_else(|| {
                payload
                    .get("item")
                    .and_then(|item| item.get("id"))
                    .and_then(Value::as_str)
                    .filter(|id| !id.is_empty())
            });
        if let Some(item_id) = item_id {
            return self.ensure_reasoning_state(
                item_id,
                payload.get("output_index").and_then(Value::as_u64),
            );
        }
        if let Some(output_index) = payload.get("output_index").and_then(Value::as_u64) {
            if let Some(item_id) = self.reasoning_by_output_index.get(&output_index) {
                return item_id.clone();
            }
        }
        let fallback = payload
            .get("item_id")
            .and_then(Value::as_str)
            .filter(|id| !id.is_empty())
            .map(str::to_string)
            .unwrap_or_else(|| output_index_key.to_string());
        self.ensure_reasoning_state(&fallback, None)
    }

    fn ensure_text_state(&mut self, payload: &Value) -> String {
        let key = payload
            .get("item_id")
            .and_then(Value::as_str)
            .filter(|id| !id.is_empty())
            .map(str::to_string)
            .or_else(|| {
                payload
                    .get("output_index")
                    .and_then(Value::as_u64)
                    .map(|index| format!("text-index-{index}"))
            })
            .unwrap_or_else(|| "text-0".to_string());
        let next_id = self.next_id("text");
        let entry = self
            .text_items
            .entry(key.clone())
            .or_insert_with(|| ActiveText {
                id: next_id,
                started: false,
                got_delta: false,
            });
        let _ = entry;
        key
    }

    fn emit_text_start(&mut self, key: &str, events: &mut Vec<StreamEvent>) -> String {
        let id = {
            let state = self.text_items.get_mut(key).unwrap();
            if !state.started {
                state.started = true;
                events.push(StreamEvent::TextStart {
                    id: state.id.clone(),
                    provider_replay: None,
                });
            }
            state.id.clone()
        };
        id
    }

    fn close_text_key(&mut self, key: &str, events: &mut Vec<StreamEvent>) {
        if let Some(state) = self.text_items.remove(key) {
            if !state.started {
                events.push(StreamEvent::TextStart {
                    id: state.id.clone(),
                    provider_replay: None,
                });
            }
            events.push(StreamEvent::TextEnd {
                id: state.id,
                provider_replay: None,
            });
        }
    }

    fn close_all_text(&mut self, events: &mut Vec<StreamEvent>) {
        let keys: Vec<String> = self.text_items.keys().cloned().collect();
        for key in keys {
            self.close_text_key(&key, events);
        }
    }

    fn emit_tool_start(&mut self, state: &mut ToolStreamState, events: &mut Vec<StreamEvent>) {
        if state.started {
            return;
        }
        state.started = true;
        events.push(StreamEvent::ToolInputStart {
            id: state.id.clone(),
            tool_name: state.name.clone(),
            provider_executed: None,
        });
        if !state.arguments.is_empty() {
            state.emitted_args_len = state.arguments.len();
            events.push(StreamEvent::ToolInputDelta {
                id: state.id.clone(),
                delta: state.arguments.clone(),
            });
        }
    }

    fn finalize_tool_state(
        &mut self,
        mut state: ToolStreamState,
        events: &mut Vec<StreamEvent>,
    ) -> Result<(), LlmError> {
        self.emit_tool_start(&mut state, events);
        if state.arguments.len() > state.emitted_args_len {
            let remaining = state.arguments[state.emitted_args_len..].to_string();
            state.emitted_args_len = state.arguments.len();
            events.push(StreamEvent::ToolInputDelta {
                id: state.id.clone(),
                delta: remaining,
            });
        }
        let name = normalize_model_tool_name(&state.raw_name, None, Some(&state.id))?;
        let input = normalize_model_tool_input(Value::String(state.arguments.clone()), Some(&name));
        let mut call = ModelToolCall::new(state.id.clone(), name, input);
        call.block_index = Some(state.block_index);
        self.saw_tool_call = true;
        events.push(StreamEvent::ToolInputEnd {
            id: state.id.clone(),
        });
        events.push(StreamEvent::ToolCall { tool_call: call });
        Ok(())
    }

    fn handle_output_item_added(
        &mut self,
        payload: &Value,
        events: &mut Vec<StreamEvent>,
    ) -> Result<(), LlmError> {
        let output_index = payload
            .get("output_index")
            .and_then(Value::as_u64)
            .unwrap_or(0);
        let item = payload.get("item").cloned().unwrap_or(Value::Null);
        let kind = item.get("type").and_then(Value::as_str).unwrap_or("");
        match kind {
            "reasoning" => {
                let item_id = item
                    .get("id")
                    .and_then(Value::as_str)
                    .filter(|id| !id.is_empty())
                    .map(str::to_string)
                    .unwrap_or_else(|| format!("reasoning-{output_index}"));
                self.ensure_reasoning_state(&item_id, Some(output_index));
            }
            "message" => {
                let id = item
                    .get("id")
                    .and_then(Value::as_str)
                    .filter(|id| !id.is_empty())
                    .map(str::to_string);
                let key = if let Some(id) = id {
                    let next_id = self.next_id("text");
                    self.text_items
                        .entry(id.clone())
                        .or_insert_with(|| ActiveText {
                            id: next_id,
                            started: false,
                            got_delta: false,
                        });
                    id
                } else {
                    let key = format!("text-index-{output_index}");
                    let next_id = self.next_id("text");
                    self.text_items
                        .entry(key.clone())
                        .or_insert_with(|| ActiveText {
                            id: next_id,
                            started: false,
                            got_delta: false,
                        });
                    key
                };
                self.emit_text_start(&key, events);
            }
            "function_call" => {
                let id = item
                    .get("call_id")
                    .or_else(|| item.get("id"))
                    .and_then(Value::as_str)
                    .filter(|id| !id.is_empty())
                    .ok_or_else(|| missing_field("function_call.call_id"))?
                    .to_string();
                let raw_name = item
                    .get("name")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                let name = normalize_model_tool_name(&raw_name, None, Some(&id))?;
                let arguments = item
                    .get("arguments")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                let block_index = self.next_block_index;
                self.next_block_index += 1;
                let mut state = ToolStreamState {
                    id,
                    raw_name,
                    name,
                    arguments,
                    started: false,
                    emitted_args_len: 0,
                    block_index,
                };
                self.emit_tool_start(&mut state, events);
                self.tool_items.insert(output_index, state);
            }
            _ => {}
        }
        Ok(())
    }

    fn handle_output_item_done(
        &mut self,
        payload: &Value,
        events: &mut Vec<StreamEvent>,
    ) -> Result<(), LlmError> {
        let output_index = payload
            .get("output_index")
            .and_then(Value::as_u64)
            .unwrap_or(0);
        let item = payload.get("item").cloned().unwrap_or(Value::Null);
        let kind = item.get("type").and_then(Value::as_str).unwrap_or("");
        match kind {
            "reasoning" => {
                let item_id = item
                    .get("id")
                    .and_then(Value::as_str)
                    .filter(|id| !id.is_empty())
                    .map(str::to_string)
                    .unwrap_or_else(|| {
                        self.reasoning_by_output_index
                            .get(&output_index)
                            .cloned()
                            .unwrap_or_else(|| format!("reasoning-{output_index}"))
                    });
                self.ensure_reasoning_state(&item_id, Some(output_index));
                let encrypted = item
                    .get("encrypted_content")
                    .and_then(Value::as_str)
                    .filter(|enc| !enc.is_empty())
                    .map(str::to_string);
                let has_active = self
                    .reasoning_items
                    .get(&item_id)
                    .and_then(|state| state.active.as_ref())
                    .is_some();
                if !has_active {
                    self.start_reasoning_block(&item_id, None, events);
                }
                let metadata = response_reasoning_metadata(Some(&item_id), encrypted.as_deref());
                self.close_reasoning_active(&item_id, metadata, events);
            }
            "message" => {
                let key = item
                    .get("id")
                    .and_then(Value::as_str)
                    .filter(|id| !id.is_empty())
                    .map(str::to_string)
                    .unwrap_or_else(|| format!("text-index-{output_index}"));
                if self.text_items.contains_key(&key) {
                    self.close_text_key(&key, events);
                }
            }
            "function_call" => {
                let state = self.tool_items.remove(&output_index);
                let mut state = match state {
                    Some(state) => state,
                    None => {
                        let id = item
                            .get("call_id")
                            .or_else(|| item.get("id"))
                            .and_then(Value::as_str)
                            .filter(|id| !id.is_empty())
                            .ok_or_else(|| missing_field("function_call.call_id"))?
                            .to_string();
                        let raw_name = item
                            .get("name")
                            .and_then(Value::as_str)
                            .unwrap_or("")
                            .to_string();
                        let name = normalize_model_tool_name(&raw_name, None, Some(&id))?;
                        let block_index = self.next_block_index;
                        self.next_block_index += 1;
                        ToolStreamState {
                            id,
                            raw_name,
                            name,
                            arguments: String::new(),
                            started: false,
                            emitted_args_len: 0,
                            block_index,
                        }
                    }
                };
                if let Some(final_arguments) = item
                    .get("arguments")
                    .and_then(Value::as_str)
                    .filter(|args| !args.is_empty())
                {
                    if final_arguments.starts_with(&state.arguments) {
                        state.arguments = final_arguments.to_string();
                    }
                }
                self.finalize_tool_state(state, events)?;
            }
            _ => {}
        }
        Ok(())
    }

    fn finalize_open_reasoning(&mut self, events: &mut Vec<StreamEvent>) {
        let keys: Vec<String> = self.reasoning_items.keys().cloned().collect();
        for key in keys {
            let metadata = response_reasoning_metadata(Some(&key), None);
            self.close_reasoning_active(&key, metadata, events);
        }
        self.reasoning_items.clear();
        self.reasoning_by_output_index.clear();
    }

    fn finalize_open_tools(&mut self, events: &mut Vec<StreamEvent>) -> Result<(), LlmError> {
        let states: Vec<ToolStreamState> =
            std::mem::take(&mut self.tool_items).into_values().collect();
        for state in states {
            self.finalize_tool_state(state, events)?;
        }
        Ok(())
    }

    fn handle_event(
        &mut self,
        event: &SseEvent,
        payload: &Value,
    ) -> Result<Vec<StreamEvent>, LlmError> {
        let kind = payload
            .get("type")
            .and_then(Value::as_str)
            .or(event.event.as_deref())
            .unwrap_or("");
        if kind == "error"
            || payload.get("error").is_some()
            || sse_error_payload(payload) && kind != "response.failed"
        {
            return Err(error_from_sse_payload(payload));
        }
        let mut events = Vec::new();
        match kind {
            "response.created" | "response.in_progress" => {
                if let Some(response) = payload.get("response") {
                    if response.get("status").and_then(Value::as_str) == Some("failed") {
                        return Err(error_from_sse_payload(response));
                    }
                }
            }
            "response.output_item.added" => {
                self.handle_output_item_added(payload, &mut events)?;
            }
            "response.output_item.done" => {
                self.handle_output_item_done(payload, &mut events)?;
            }
            "response.reasoning_summary_part.added" => {
                let output_index_key = payload
                    .get("output_index")
                    .and_then(Value::as_u64)
                    .map(|index| format!("reasoning-index-{index}"))
                    .unwrap_or_else(|| "reasoning-0".to_string());
                let key = self.resolve_reasoning_key(payload, &output_index_key);
                if self
                    .reasoning_items
                    .get(&key)
                    .and_then(|state| state.active.as_ref())
                    .is_some()
                {
                    let metadata = response_reasoning_metadata(Some(&key), None);
                    self.close_reasoning_active(&key, metadata, &mut events);
                }
                self.start_reasoning_block(&key, None, &mut events);
            }
            "response.reasoning_summary_text.delta" | "response.reasoning_text.delta" => {
                let output_index_key = payload
                    .get("output_index")
                    .and_then(Value::as_u64)
                    .map(|index| format!("reasoning-index-{index}"))
                    .unwrap_or_else(|| "reasoning-0".to_string());
                let key = self.resolve_reasoning_key(payload, &output_index_key);
                let text = payload
                    .get("delta")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                let active_id = self
                    .reasoning_items
                    .get(&key)
                    .and_then(|state| state.active.as_ref())
                    .map(|active| active.id.clone());
                let active_id = match active_id {
                    Some(id) => id,
                    None => self.start_reasoning_block(&key, None, &mut events),
                };
                if !text.is_empty() {
                    events.push(StreamEvent::ReasoningDelta {
                        id: Some(active_id),
                        text,
                        provider_metadata: None,
                    });
                }
            }
            "response.reasoning_summary_part.done" => {}
            "response.reasoning_summary_text.done" | "response.reasoning_text.done" => {}
            "response.output_text.delta" => {
                let key = self.ensure_text_state(payload);
                let id = self.emit_text_start(&key, &mut events);
                let text = payload
                    .get("delta")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                if !text.is_empty() {
                    if let Some(state) = self.text_items.get_mut(&key) {
                        state.got_delta = true;
                    }
                    events.push(StreamEvent::TextDelta {
                        id: Some(id),
                        text,
                        provider_replay: None,
                    });
                }
            }
            "response.output_text.done" => {
                let key = self.ensure_text_state(payload);
                let needs_delta = self
                    .text_items
                    .get(&key)
                    .map(|state| !state.got_delta)
                    .unwrap_or(false);
                if needs_delta {
                    let text = payload
                        .get("text")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_string();
                    if !text.is_empty() {
                        let id = self.emit_text_start(&key, &mut events);
                        if let Some(state) = self.text_items.get_mut(&key) {
                            state.got_delta = true;
                        }
                        events.push(StreamEvent::TextDelta {
                            id: Some(id),
                            text,
                            provider_replay: None,
                        });
                    }
                }
            }
            "response.function_call_arguments.delta" => {
                let output_index = payload
                    .get("output_index")
                    .and_then(Value::as_u64)
                    .unwrap_or(0);
                let delta = payload
                    .get("delta")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                if let Some(state) = self.tool_items.get_mut(&output_index) {
                    state.arguments.push_str(&delta);
                    if !state.started {
                        let mut state = self.tool_items.remove(&output_index).unwrap();
                        self.emit_tool_start(&mut state, &mut events);
                        self.tool_items.insert(output_index, state);
                    } else if !delta.is_empty() {
                        state.emitted_args_len = state.arguments.len();
                        events.push(StreamEvent::ToolInputDelta {
                            id: state.id.clone(),
                            delta,
                        });
                    }
                }
            }
            "response.function_call_arguments.done" => {
                let output_index = payload
                    .get("output_index")
                    .and_then(Value::as_u64)
                    .unwrap_or(0);
                if let Some(state) = self.tool_items.get_mut(&output_index) {
                    if let Some(arguments) = payload
                        .get("arguments")
                        .and_then(Value::as_str)
                        .filter(|args| !args.is_empty())
                    {
                        if state.arguments.is_empty() {
                            state.arguments = arguments.to_string();
                        }
                    }
                }
            }
            "response.completed" | "response.incomplete" => {
                let response = payload
                    .get("response")
                    .cloned()
                    .unwrap_or_else(|| json!({}));
                let usage = response
                    .get("usage")
                    .map(usage_from_responses)
                    .unwrap_or_default();
                self.usage.merge_from(&usage);
                self.finalize_open_reasoning(&mut events);
                self.close_all_text(&mut events);
                self.finalize_open_tools(&mut events)?;
                let (finish_reason, raw) =
                    finish_from_response_object(&response, self.saw_tool_call);
                if !self.finish_emitted {
                    self.finish_emitted = true;
                    events.push(StreamEvent::Finish {
                        finish_reason,
                        provider_metadata: raw.map(|raw| json!({"rawFinishReason": raw})),
                        usage: self.usage.clone(),
                        signed_reasoning_reset: None,
                    });
                }
            }
            "response.failed" => {
                let error_payload = payload
                    .get("response")
                    .and_then(|response| response.get("error"))
                    .map(|error| json!({"error": error, "type": "error"}))
                    .unwrap_or_else(|| payload.clone());
                return Err(error_from_sse_payload(&error_payload));
            }
            _ => {}
        }
        Ok(events)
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
            .map_err(|_| malformed("OpenAI Responses SSE data was not valid JSON"))?;
        if event.event.as_deref() == Some("error") {
            return Err(error_from_sse_payload(&payload));
        }
        self.handle_event(event, &payload)
    }

    pub fn finalize(&mut self) -> Vec<StreamEvent> {
        let mut events = Vec::new();
        if self.finish_emitted {
            return events;
        }
        self.finalize_open_reasoning(&mut events);
        self.close_all_text(&mut events);
        if let Err(error) = self.finalize_open_tools(&mut events) {
            events.push(StreamEvent::Error { error });
            return events;
        }
        self.finish_emitted = true;
        let raw = self.raw_finish_reason.clone().unwrap_or_else(|| {
            if self.saw_tool_call {
                "tool_calls".into()
            } else {
                "completed".into()
            }
        });
        let finish_reason = if self.saw_tool_call {
            "tool-calls".to_string()
        } else {
            normalize_finish_reason(Some(&raw), "openai-responses")
        };
        events.push(StreamEvent::Finish {
            finish_reason,
            provider_metadata: Some(json!({"rawFinishReason": raw})),
            usage: self.usage.clone(),
            signed_reasoning_reset: None,
        });
        events
    }

    pub fn parse_response(&mut self, value: &Value) -> Result<ChatResponse, LlmError> {
        response_from_json(value)
    }
}

impl Default for OpenAiResponsesParser {
    fn default() -> Self {
        Self::new()
    }
}
