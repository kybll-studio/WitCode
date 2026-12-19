//! Google Interactions protocol (`google-interactions`), stateless mode.
//!
//! The adapter always sends `store: false`, never sends
//! `previous_interaction_id`, and replays thought signatures plus
//! `function_result` items in the `input` history.

use std::collections::BTreeMap;

use serde_json::{json, Map as JsonObject, Value};

use crate::error::LlmError;
use crate::protocol::common::{
    apply_attribution_headers, apply_option_maps, error_from_sse_payload, extract_google_signature,
    join_base_url, malformed, model_message_text, normalize_finish_reason, overlay_custom_headers,
    require_tool_message_fields, set_header, tool_input_object, validate_options,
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

fn project_tool_name(name: &str) -> String {
    project_tool_name_for_api(name, ApiType::GoogleInteractions)
}

fn signature_metadata(signature: &str) -> Value {
    json!({"google": {"signature": signature}})
}

// ---------------------------------------------------------------------------
// Request building
// ---------------------------------------------------------------------------

fn text_schema_parts(tool: &crate::types::ModelToolContract) -> Value {
    match &tool.input_schema {
        Value::Object(_) => tool.input_schema.clone(),
        _ => json!({"type": "object", "properties": {}}),
    }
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

fn ordered_items<'a>(blocks: &'a [ContentBlock], calls: &'a [ModelToolCall]) -> Vec<PartRef<'a>> {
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

fn input_text_item(text: &str) -> Value {
    if text.is_empty() {
        json!({"type": "text", "text": "(no content)"})
    } else {
        json!({"type": "text", "text": text})
    }
}

fn user_input_items(message: &ModelInputMessage) -> Result<Vec<Value>, LlmError> {
    let mut items = Vec::new();
    match &message.content {
        MessageContent::Text(text) => items.push(input_text_item(text)),
        MessageContent::Blocks(blocks) => {
            for block in blocks {
                match block {
                    ContentBlock::Text { text, .. } | ContentBlock::Reasoning { text, .. } => {
                        if !text.is_empty() {
                            items.push(json!({"type": "text", "text": text}));
                        }
                    }
                    ContentBlock::Image {
                        media_type,
                        data_url,
                        ..
                    } => {
                        if let Some((resolved_type, data)) =
                            crate::types::data_url_to_data_content(data_url)
                        {
                            items.push(json!({
                                "type": "image",
                                "mime_type": if resolved_type.is_empty() { media_type } else { &resolved_type },
                                "data": data,
                            }));
                        } else {
                            items.push(json!({
                                "type": "text",
                                "text": "ERROR: Image file is empty or corrupted. Inform the user.",
                            }));
                        }
                    }
                    ContentBlock::Video { .. } | ContentBlock::File { .. } => {
                        let text = crate::types::content_block_to_text(block)
                            .unwrap_or_else(|| "[Attached media]".into());
                        items.push(json!({"type": "text", "text": text}));
                    }
                    ContentBlock::ResourceLink { uri, name, title } => {
                        let label = title.as_deref().or(name.as_deref()).unwrap_or(uri);
                        items.push(json!({"type": "text", "text": format!("[Resource: {label}]")}));
                    }
                    ContentBlock::ToolReference { tool_name } => {
                        return Err(LlmError::invalid_model_request(format!(
                            "Tool references must appear inside tool results (tool: {tool_name})."
                        )));
                    }
                }
            }
            if items.is_empty() {
                items.push(input_text_item(""));
            }
        }
    }
    Ok(items)
}

fn assistant_input_items(message: &ModelInputMessage) -> Result<Vec<Value>, LlmError> {
    let calls: &[ModelToolCall] = message.tool_calls.as_deref().unwrap_or(&[]);
    let blocks = match &message.content {
        MessageContent::Text(text) => {
            let mut items = Vec::new();
            if !text.is_empty() {
                items.push(json!({"type": "text", "text": text}));
            }
            for call in calls {
                items.push(function_call_item(call)?);
            }
            return Ok(items);
        }
        MessageContent::Blocks(blocks) => blocks.as_slice(),
    };
    let mut items = Vec::new();
    for part in ordered_items(blocks, calls) {
        match part {
            PartRef::Block(block) => match block {
                ContentBlock::Reasoning {
                    text,
                    provider_options,
                    ..
                } => {
                    let signature = extract_google_signature(provider_options.as_ref());
                    if let Some(signature) = signature {
                        let summary = if text.is_empty() {
                            Vec::new()
                        } else {
                            vec![json!({"type": "text", "text": text})]
                        };
                        items.push(json!({
                            "type": "thought",
                            "signature": signature,
                            "summary": summary,
                        }));
                    }
                }
                ContentBlock::Text { text, .. } => {
                    if !text.is_empty() {
                        items.push(json!({"type": "text", "text": text}));
                    }
                }
                other => {
                    let text = crate::types::content_block_to_text(other).unwrap_or_default();
                    if !text.is_empty() {
                        items.push(json!({"type": "text", "text": text}));
                    }
                }
            },
            PartRef::Call(call) => items.push(function_call_item(call)?),
        }
    }
    Ok(items)
}

fn function_call_item(call: &ModelToolCall) -> Result<Value, LlmError> {
    let name = normalize_model_tool_name(&call.name, call.provider_executed, Some(&call.id))?;
    let name = project_tool_name(&name);
    let mut item = JsonObject::new();
    item.insert("type".into(), Value::String("function_call".into()));
    item.insert("id".into(), Value::String(call.id.clone()));
    item.insert("name".into(), Value::String(name));
    item.insert("arguments".into(), tool_input_object(&call.input));
    if let Some(signature) = extract_google_signature(call.provider_replay.as_ref()) {
        item.insert("signature".into(), Value::String(signature));
    }
    Ok(Value::Object(item))
}

fn function_result_content_items(content: &MessageContent) -> Vec<Value> {
    let MessageContent::Blocks(blocks) = content else {
        return Vec::new();
    };
    let mut items = Vec::new();
    let mut has_media = false;
    for block in blocks {
        match block {
            ContentBlock::Text { text, .. } | ContentBlock::Reasoning { text, .. } => {
                if !text.is_empty() {
                    items.push(json!({"type": "text", "text": text}));
                }
            }
            ContentBlock::Image {
                media_type,
                data_url,
                ..
            } => {
                if let Some((resolved_type, data)) =
                    crate::types::data_url_to_data_content(data_url)
                {
                    items.push(json!({
                        "type": "image",
                        "mime_type": if resolved_type.is_empty() { media_type } else { &resolved_type },
                        "data": data,
                    }));
                    has_media = true;
                } else {
                    items.push(json!({
                        "type": "text",
                        "text": "ERROR: Image file is empty or corrupted. Inform the user.",
                    }));
                }
            }
            other => {
                let text = crate::types::content_block_to_text(other)
                    .unwrap_or_else(|| "[Attached media]".into());
                if !text.is_empty() {
                    items.push(json!({"type": "text", "text": text}));
                }
            }
        }
    }
    if has_media {
        items
    } else {
        Vec::new()
    }
}

fn function_result_item(message: &ModelInputMessage) -> Result<Value, LlmError> {
    let (call_id, tool_name) = require_tool_message_fields(message)?;
    let text = model_message_text(&message.content);
    let result = if message.is_error == Some(true) {
        json!({"error": text})
    } else {
        let items = function_result_content_items(&message.content);
        if items.is_empty() {
            json!({"result": text})
        } else {
            Value::Array(items)
        }
    };
    Ok(json!({
        "type": "function_result",
        "call_id": call_id,
        "name": project_tool_name(&tool_name),
        "result": result,
    }))
}

fn build_input(messages: &[ModelInputMessage]) -> Result<(Option<String>, Vec<Value>), LlmError> {
    let mut system_texts: Vec<String> = Vec::new();
    let mut seen_non_system = false;
    let mut input = Vec::new();
    for message in messages {
        match message.role {
            ModelRole::System => {
                if seen_non_system {
                    return Err(LlmError::invalid_model_request(
                        "Google Interactions only supports leading system messages.",
                    ));
                }
                system_texts.push(model_message_text(&message.content));
            }
            ModelRole::Developer => {
                seen_non_system = true;
                input.push(input_text_item(&model_message_text(&message.content)));
            }
            ModelRole::User => {
                seen_non_system = true;
                input.extend(user_input_items(message)?);
            }
            ModelRole::Assistant => {
                seen_non_system = true;
                input.extend(assistant_input_items(message)?);
            }
            ModelRole::Tool => {
                seen_non_system = true;
                input.push(function_result_item(message)?);
            }
        }
    }
    let system_instruction = if system_texts.is_empty() {
        None
    } else {
        Some(system_texts.join("\n\n"))
    };
    Ok((system_instruction, input))
}

fn tool_schema(tool: &crate::types::ModelToolContract) -> Value {
    let mut object = JsonObject::new();
    object.insert("type".into(), Value::String("function".into()));
    object.insert("name".into(), Value::String(project_tool_name(&tool.name)));
    if let Some(description) = &tool.description {
        object.insert("description".into(), Value::String(description.clone()));
    }
    object.insert("parameters".into(), text_schema_parts(tool));
    Value::Object(object)
}

fn tool_choice_json(choice: &crate::types::ModelToolChoice) -> Value {
    match choice {
        crate::types::ModelToolChoice::Mode(crate::types::ModelToolChoiceMode::Auto) => {
            Value::String("auto".into())
        }
        crate::types::ModelToolChoice::Mode(crate::types::ModelToolChoiceMode::None) => {
            Value::String("none".into())
        }
        crate::types::ModelToolChoice::Mode(crate::types::ModelToolChoiceMode::Required) => {
            Value::String("required".into())
        }
        crate::types::ModelToolChoice::Specific(specific) => json!({
            "type": "function",
            "name": project_tool_name(&specific.tool_name),
        }),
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
    let url = join_base_url(&ctx.base_url, "/interactions")?;
    let mut headers: BTreeMap<String, String> = BTreeMap::new();
    set_header(&mut headers, "content-type", "application/json");
    if let Some(api_key) = ctx.api_key.as_deref().filter(|key| !key.is_empty()) {
        set_header(&mut headers, "x-goog-api-key", api_key);
    }
    overlay_custom_headers(&mut headers, &ctx.headers);
    apply_attribution_headers(ctx, &mut headers);

    let (system_instruction, input) = build_input(&request.messages)?;
    let mut body = JsonObject::new();
    body.insert("model".into(), Value::String(ctx.model.clone()));
    body.insert("store".into(), Value::Bool(false));
    if request.stream {
        body.insert("stream".into(), Value::Bool(true));
    }
    body.insert("input".into(), Value::Array(input));
    if let Some(system_instruction) = system_instruction {
        body.insert(
            "system_instruction".into(),
            Value::String(system_instruction),
        );
    }
    let mut generation_config = JsonObject::new();
    if let Some(schema) = &request.response_json_schema {
        generation_config.insert(
            "response_mime_type".into(),
            Value::String("application/json".into()),
        );
        generation_config.insert("response_json_schema".into(), schema.clone());
    }
    if let Some(temperature) = request.temperature {
        generation_config.insert("temperature".into(), json!(temperature));
    }
    if let Some(top_p) = request.top_p {
        generation_config.insert("top_p".into(), json!(top_p));
    }
    if let Some(top_k) = request.top_k {
        generation_config.insert("top_k".into(), json!(top_k));
    }
    if let Some(presence_penalty) = request.presence_penalty {
        generation_config.insert("presence_penalty".into(), json!(presence_penalty));
    }
    if let Some(frequency_penalty) = request.frequency_penalty {
        generation_config.insert("frequency_penalty".into(), json!(frequency_penalty));
    }
    if let Some(seed) = request.seed {
        generation_config.insert("seed".into(), json!(seed));
    }
    if !request.stop_sequences.is_empty() {
        generation_config.insert("stop_sequences".into(), json!(request.stop_sequences));
    }
    if !generation_config.is_empty() {
        body.insert("generation_config".into(), Value::Object(generation_config));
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
    let body = apply_option_maps(body, &ctx.model_config, &level, max_tokens)?;
    Ok(PreparedRequest {
        url,
        headers,
        body: Value::Object(body),
    })
}

// ---------------------------------------------------------------------------
// Usage / finish / non-streaming response parsing
// ---------------------------------------------------------------------------

fn usage_from_interactions(usage: &Value) -> Usage {
    let get = |k: &str| usage.get(k).and_then(Value::as_u64);
    let input = get("total_input_tokens").or_else(|| get("input_tokens"));
    let output = get("total_output_tokens").or_else(|| get("output_tokens"));
    let total = get("total_tokens").or_else(|| match (input, output) {
        (None, None) => None,
        _ => Some(input.unwrap_or(0) + output.unwrap_or(0)),
    });
    Usage {
        input_tokens: input,
        output_tokens: output,
        total_tokens: total,
        cache_read_tokens: get("total_cached_tokens").or_else(|| get("cached_tokens")),
        cache_write_tokens: None,
        reasoning_tokens: get("total_thought_tokens"),
        server_tool_use: None,
    }
}

fn finish_from_status(status: Option<&str>, saw_tool_call: bool) -> (String, String) {
    let status = status.unwrap_or("completed");
    let lower = status.to_ascii_lowercase();
    match lower.as_str() {
        "requires_action" | "requires_action_pending" => {
            ("tool-calls".to_string(), status.to_string())
        }
        "completed" | "complete" => {
            if saw_tool_call {
                ("tool-calls".to_string(), status.to_string())
            } else {
                ("stop".to_string(), status.to_string())
            }
        }
        "failed" | "error" | "cancelled" | "canceled" => ("other".to_string(), status.to_string()),
        "incomplete" => ("length".to_string(), status.to_string()),
        _ => (
            normalize_finish_reason(Some(status), "google"),
            status.to_string(),
        ),
    }
}

fn response_from_json(value: &Value) -> Result<ChatResponse, LlmError> {
    if value.get("error").is_some()
        || value.get("type").and_then(Value::as_str) == Some("error")
        || value
            .get("status")
            .and_then(Value::as_str)
            .map(|status| status == "failed")
            .unwrap_or(false)
    {
        return Err(error_from_sse_payload(value));
    }
    let steps = value
        .get("steps")
        .or_else(|| value.get("outputs"))
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let mut text_blocks: Vec<TextContentBlock> = Vec::new();
    let mut reasoning: Vec<ReasoningContentBlock> = Vec::new();
    let mut tool_calls: Vec<ModelToolCall> = Vec::new();
    let mut block_index = 0u32;
    let mut tool_counter = 0usize;
    for step in &steps {
        let kind = step.get("type").and_then(Value::as_str).unwrap_or("");
        match kind {
            "thought" => {
                let signature = step
                    .get("signature")
                    .and_then(Value::as_str)
                    .filter(|sig| !sig.is_empty());
                let summary = step
                    .get("summary")
                    .and_then(Value::as_array)
                    .map(|summaries| {
                        summaries
                            .iter()
                            .filter_map(|summary| summary.get("text").and_then(Value::as_str))
                            .filter(|text| !text.is_empty())
                            .collect::<Vec<_>>()
                            .join("\n\n")
                    })
                    .unwrap_or_default();
                if signature.is_some() || !summary.is_empty() {
                    let mut block =
                        ReasoningContentBlock::new(summary, signature.map(signature_metadata));
                    block.block_index = Some(block_index);
                    block_index += 1;
                    reasoning.push(block);
                }
            }
            "model_output" => {
                let content = step
                    .get("content")
                    .and_then(Value::as_array)
                    .cloned()
                    .unwrap_or_default();
                for part in content {
                    if let Some(text) = part.get("text").and_then(Value::as_str) {
                        let part_type = part.get("type").and_then(Value::as_str);
                        if part_type == Some("thought") {
                            let signature = part
                                .get("signature")
                                .and_then(Value::as_str)
                                .filter(|sig| !sig.is_empty());
                            let mut block = ReasoningContentBlock::new(
                                text.to_string(),
                                signature.map(signature_metadata),
                            );
                            block.block_index = Some(block_index);
                            block_index += 1;
                            reasoning.push(block);
                        } else if !text.is_empty() {
                            let mut tb = TextContentBlock::new(text.to_string(), Some(block_index));
                            tb.provider_replay = part
                                .get("signature")
                                .and_then(Value::as_str)
                                .filter(|sig| !sig.is_empty())
                                .map(signature_metadata);
                            block_index += 1;
                            text_blocks.push(tb);
                        }
                    } else if let Some(text) = step.get("text").and_then(Value::as_str) {
                        if !text.is_empty() {
                            let tb = TextContentBlock::new(text.to_string(), Some(block_index));
                            block_index += 1;
                            text_blocks.push(tb);
                        }
                    }
                }
                if let Some(text) = step.get("text").and_then(Value::as_str) {
                    if !text.is_empty() && text_blocks.is_empty() {
                        let tb = TextContentBlock::new(text.to_string(), Some(block_index));
                        block_index += 1;
                        text_blocks.push(tb);
                    }
                }
            }
            "function_call" => {
                let id = step
                    .get("id")
                    .and_then(Value::as_str)
                    .filter(|id| !id.is_empty())
                    .map(str::to_string)
                    .unwrap_or_else(|| {
                        let id = format!("call_interaction_{tool_counter}");
                        tool_counter += 1;
                        id
                    });
                let raw_name = step.get("name").and_then(Value::as_str).unwrap_or("");
                let name = normalize_model_tool_name(raw_name, None, Some(&id))?;
                let arguments = step.get("arguments").cloned().unwrap_or(Value::Null);
                let input = normalize_model_tool_input(arguments, Some(&name));
                let mut call = ModelToolCall::new(id, name, input);
                call.provider_replay = step
                    .get("signature")
                    .and_then(Value::as_str)
                    .filter(|sig| !sig.is_empty())
                    .map(signature_metadata);
                call.block_index = Some(block_index);
                block_index += 1;
                tool_calls.push(call);
            }
            _ => {
                if let Some(content) = step.get("content").and_then(Value::as_array) {
                    for part in content {
                        if let Some(text) = part.get("text").and_then(Value::as_str) {
                            if !text.is_empty() {
                                let tb = TextContentBlock::new(text.to_string(), Some(block_index));
                                block_index += 1;
                                text_blocks.push(tb);
                            }
                        }
                    }
                }
            }
        }
    }
    let text: String = text_blocks
        .iter()
        .map(|block| block.text.as_str())
        .collect();
    let status = value.get("status").and_then(Value::as_str);
    let (finish_reason, raw) = finish_from_status(status, !tool_calls.is_empty());
    let usage = usage_from_interactions(value.get("usage").unwrap_or(&Value::Null));
    let mut response = ChatResponse::simple(text, finish_reason, usage);
    response.provider_metadata = Some(json!({"rawFinishReason": raw}));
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
enum StepState {
    Text {
        id: String,
        started: bool,
    },
    Reasoning {
        id: String,
        signature: Option<String>,
        started: bool,
    },
    Tool {
        id: String,
        raw_name: String,
        name: String,
        arguments: String,
        started: bool,
        emitted_args_len: usize,
        signature: Option<String>,
        block_index: u32,
    },
    Other,
}

#[derive(Debug)]
pub struct GoogleInteractionsParser {
    steps: BTreeMap<u64, StepState>,
    usage: Usage,
    interaction_status: Option<String>,
    saw_requires_action: bool,
    saw_tool_call: bool,
    finish_emitted: bool,
    next_id: u64,
    next_block_index: u32,
    tool_counter: usize,
}

impl GoogleInteractionsParser {
    pub fn new() -> Self {
        Self {
            steps: BTreeMap::new(),
            usage: Usage::default(),
            interaction_status: None,
            saw_requires_action: false,
            saw_tool_call: false,
            finish_emitted: false,
            next_id: 0,
            next_block_index: 0,
            tool_counter: 0,
        }
    }

    fn next_id(&mut self, prefix: &str) -> String {
        let id = format!("{prefix}-{}", self.next_id);
        self.next_id += 1;
        id
    }

    fn ensure_text_step(&mut self, index: u64, events: &mut Vec<StreamEvent>) -> (String, bool) {
        let state = self.steps.entry(index).or_insert_with(|| {
            let id = format!("interaction-text-{index}");
            StepState::Text { id, started: false }
        });
        if let StepState::Text { id, started } = state {
            if !*started {
                *started = true;
                events.push(StreamEvent::TextStart {
                    id: id.clone(),
                    provider_replay: None,
                });
            }
            (id.clone(), true)
        } else {
            let id = self.next_id("text");
            events.push(StreamEvent::TextStart {
                id: id.clone(),
                provider_replay: None,
            });
            self.steps.insert(
                index,
                StepState::Text {
                    id: id.clone(),
                    started: true,
                },
            );
            (id, true)
        }
    }

    fn ensure_reasoning_step(
        &mut self,
        index: u64,
        signature: Option<String>,
        events: &mut Vec<StreamEvent>,
    ) -> String {
        let needs_insert = !matches!(self.steps.get(&index), Some(StepState::Reasoning { .. }));
        if needs_insert {
            let id = self.next_id("reasoning");
            let metadata = signature.as_deref().map(signature_metadata);
            events.push(StreamEvent::ReasoningStart {
                id: id.clone(),
                provider_metadata: metadata,
            });
            self.steps.insert(
                index,
                StepState::Reasoning {
                    id: id.clone(),
                    signature,
                    started: true,
                },
            );
            return id;
        }
        if let Some(StepState::Reasoning {
            id,
            signature: existing,
            started,
        }) = self.steps.get_mut(&index)
        {
            if signature.is_some() {
                *existing = signature;
            }
            let id = id.clone();
            if !*started {
                *started = true;
                events.push(StreamEvent::ReasoningStart {
                    id: id.clone(),
                    provider_metadata: existing.as_deref().map(signature_metadata),
                });
            }
            return id;
        }
        String::new()
    }

    fn close_step(&mut self, index: u64, events: &mut Vec<StreamEvent>) -> Result<(), LlmError> {
        let Some(state) = self.steps.remove(&index) else {
            return Ok(());
        };
        match state {
            StepState::Text { id, started } => {
                if !started {
                    events.push(StreamEvent::TextStart {
                        id: id.clone(),
                        provider_replay: None,
                    });
                }
                events.push(StreamEvent::TextEnd {
                    id,
                    provider_replay: None,
                });
            }
            StepState::Reasoning {
                id,
                signature,
                started,
            } => {
                if !started {
                    events.push(StreamEvent::ReasoningStart {
                        id: id.clone(),
                        provider_metadata: signature.as_deref().map(signature_metadata),
                    });
                }
                events.push(StreamEvent::ReasoningEnd {
                    id,
                    provider_metadata: signature.as_deref().map(signature_metadata),
                });
            }
            StepState::Tool {
                id,
                raw_name,
                name,
                arguments,
                started,
                emitted_args_len,
                signature,
                block_index,
            } => {
                if !started {
                    events.push(StreamEvent::ToolInputStart {
                        id: id.clone(),
                        tool_name: name.clone(),
                        provider_executed: None,
                    });
                }
                if arguments.len() > emitted_args_len {
                    events.push(StreamEvent::ToolInputDelta {
                        id: id.clone(),
                        delta: arguments[emitted_args_len..].to_string(),
                    });
                }
                let final_name = normalize_model_tool_name(&raw_name, None, Some(&id))?;
                let input = normalize_model_tool_input(Value::String(arguments), Some(&final_name));
                let mut call = ModelToolCall::new(id.clone(), final_name, input);
                call.provider_replay = signature.as_deref().map(signature_metadata);
                call.block_index = Some(block_index);
                self.saw_tool_call = true;
                events.push(StreamEvent::ToolInputEnd { id });
                events.push(StreamEvent::ToolCall { tool_call: call });
            }
            StepState::Other => {}
        }
        Ok(())
    }

    fn close_all_steps(&mut self, events: &mut Vec<StreamEvent>) -> Result<(), LlmError> {
        let indexes: Vec<u64> = self.steps.keys().copied().collect();
        for index in indexes {
            self.close_step(index, events)?;
        }
        Ok(())
    }

    fn handle_step_start(
        &mut self,
        payload: &Value,
        events: &mut Vec<StreamEvent>,
    ) -> Result<(), LlmError> {
        let index = payload.get("index").and_then(Value::as_u64).unwrap_or(0);
        let step = payload.get("step").cloned().unwrap_or(Value::Null);
        let kind = step.get("type").and_then(Value::as_str).unwrap_or("");
        match kind {
            "model_output" => {
                let id = format!("interaction-text-{index}");
                if !matches!(self.steps.get(&index), Some(StepState::Text { .. })) {
                    events.push(StreamEvent::TextStart {
                        id: id.clone(),
                        provider_replay: None,
                    });
                    self.steps.insert(
                        index,
                        StepState::Text {
                            id: id.clone(),
                            started: true,
                        },
                    );
                }
                if let Some(content) = step.get("content").and_then(Value::as_array) {
                    for part in content {
                        if let Some(text) = part.get("text").and_then(Value::as_str) {
                            if !text.is_empty() {
                                events.push(StreamEvent::TextDelta {
                                    id: Some(id.clone()),
                                    text: text.to_string(),
                                    provider_replay: None,
                                });
                            }
                        }
                    }
                }
                if let Some(text) = step.get("text").and_then(Value::as_str) {
                    if !text.is_empty() {
                        events.push(StreamEvent::TextDelta {
                            id: Some(id),
                            text: text.to_string(),
                            provider_replay: None,
                        });
                    }
                }
            }
            "thought" => {
                let signature = step
                    .get("signature")
                    .and_then(Value::as_str)
                    .filter(|sig| !sig.is_empty())
                    .map(str::to_string);
                let id = self.ensure_reasoning_step(index, signature.clone(), events);
                if let Some(summary) = step.get("summary").and_then(Value::as_array) {
                    for entry in summary {
                        if let Some(text) = entry.get("text").and_then(Value::as_str) {
                            if !text.is_empty() {
                                events.push(StreamEvent::ReasoningDelta {
                                    id: Some(id.clone()),
                                    text: text.to_string(),
                                    provider_metadata: None,
                                });
                            }
                        }
                    }
                }
                if let Some(text) = step.get("text").and_then(Value::as_str) {
                    if !text.is_empty() {
                        events.push(StreamEvent::ReasoningDelta {
                            id: Some(id),
                            text: text.to_string(),
                            provider_metadata: None,
                        });
                    }
                }
            }
            "function_call" => {
                let raw_name = step
                    .get("name")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                let id = step
                    .get("id")
                    .and_then(Value::as_str)
                    .filter(|id| !id.is_empty())
                    .map(str::to_string)
                    .unwrap_or_else(|| {
                        let id = format!("call_interaction_{}", self.tool_counter);
                        self.tool_counter += 1;
                        id
                    });
                let name = normalize_model_tool_name(&raw_name, None, Some(&id))?;
                let signature = step
                    .get("signature")
                    .and_then(Value::as_str)
                    .filter(|sig| !sig.is_empty())
                    .map(str::to_string);
                let initial_arguments = match step.get("arguments") {
                    None | Some(Value::Null) => String::new(),
                    Some(Value::String(text)) => text.clone(),
                    Some(other) => serde_json::to_string(other).unwrap_or_default(),
                };
                let block_index = self.next_block_index;
                self.next_block_index += 1;
                events.push(StreamEvent::ToolInputStart {
                    id: id.clone(),
                    tool_name: name.clone(),
                    provider_executed: None,
                });
                let emitted_args_len = initial_arguments.len();
                if !initial_arguments.is_empty() {
                    events.push(StreamEvent::ToolInputDelta {
                        id: id.clone(),
                        delta: initial_arguments.clone(),
                    });
                }
                self.steps.insert(
                    index,
                    StepState::Tool {
                        id,
                        raw_name,
                        name,
                        arguments: initial_arguments,
                        started: true,
                        emitted_args_len,
                        signature,
                        block_index,
                    },
                );
            }
            _ => {
                self.steps.insert(index, StepState::Other);
            }
        }
        Ok(())
    }

    fn handle_event(
        &mut self,
        event: &SseEvent,
        payload: &Value,
    ) -> Result<Vec<StreamEvent>, LlmError> {
        let event_type = payload
            .get("event_type")
            .or_else(|| payload.get("type"))
            .and_then(Value::as_str)
            .or(event.event.as_deref())
            .unwrap_or("");
        if event_type == "error"
            || event_type == "interaction.failed"
            || payload.get("error").is_some()
        {
            let error_payload = payload
                .get("interaction")
                .and_then(|interaction| interaction.get("error"))
                .map(|error| json!({"error": error, "type": "error"}))
                .unwrap_or_else(|| payload.clone());
            return Err(error_from_sse_payload(&error_payload));
        }
        let mut events = Vec::new();
        match event_type {
            "interaction.created" | "interaction.in_progress" => {}
            "step.start" => self.handle_step_start(payload, &mut events)?,
            "step.delta" => {
                let index = payload.get("index").and_then(Value::as_u64).unwrap_or(0);
                let delta = payload.get("delta").cloned().unwrap_or(Value::Null);
                let kind = delta.get("type").and_then(Value::as_str).unwrap_or("");
                match kind {
                    "thought_summary" => {
                        let text = delta
                            .get("content")
                            .and_then(|content| content.get("text"))
                            .and_then(Value::as_str)
                            .or_else(|| delta.get("text").and_then(Value::as_str))
                            .unwrap_or("")
                            .to_string();
                        let id = self.ensure_reasoning_step(index, None, &mut events);
                        if !text.is_empty() {
                            events.push(StreamEvent::ReasoningDelta {
                                id: Some(id),
                                text,
                                provider_metadata: None,
                            });
                        }
                    }
                    "text" => {
                        let text = delta
                            .get("text")
                            .and_then(Value::as_str)
                            .unwrap_or("")
                            .to_string();
                        if !text.is_empty() {
                            let (id, _) = self.ensure_text_step(index, &mut events);
                            events.push(StreamEvent::TextDelta {
                                id: Some(id),
                                text,
                                provider_replay: None,
                            });
                        }
                    }
                    "arguments_delta" => {
                        let fragment = delta
                            .get("arguments")
                            .and_then(Value::as_str)
                            .unwrap_or("")
                            .to_string();
                        if !fragment.is_empty() {
                            if let Some(StepState::Tool {
                                id,
                                arguments,
                                started,
                                emitted_args_len,
                                ..
                            }) = self.steps.get_mut(&index)
                            {
                                arguments.push_str(&fragment);
                                if *started {
                                    *emitted_args_len = arguments.len();
                                    events.push(StreamEvent::ToolInputDelta {
                                        id: id.clone(),
                                        delta: fragment,
                                    });
                                }
                            }
                        }
                    }
                    _ => {
                        if let Some(text) = delta.get("text").and_then(Value::as_str) {
                            if !text.is_empty() {
                                if let Some(StepState::Text { id, .. }) = self.steps.get(&index) {
                                    events.push(StreamEvent::TextDelta {
                                        id: Some(id.clone()),
                                        text: text.to_string(),
                                        provider_replay: None,
                                    });
                                }
                            }
                        }
                    }
                }
            }
            "step.stop" => {
                let index = payload.get("index").and_then(Value::as_u64).unwrap_or(0);
                self.close_step(index, &mut events)?;
            }
            "interaction.requires_action" => {
                self.saw_requires_action = true;
                if let Some(status) = payload.get("status").and_then(Value::as_str) {
                    self.interaction_status = Some(status.to_string());
                }
            }
            "interaction.completed" => {
                let interaction = payload.get("interaction").cloned().unwrap_or(Value::Null);
                let status = interaction
                    .get("status")
                    .and_then(Value::as_str)
                    .map(str::to_string)
                    .or_else(|| {
                        payload
                            .get("status")
                            .and_then(Value::as_str)
                            .map(str::to_string)
                    });
                if let Some(status) = status.clone() {
                    self.interaction_status = Some(status);
                }
                if let Some(usage) = interaction.get("usage").or_else(|| payload.get("usage")) {
                    let update = usage_from_interactions(usage);
                    self.usage.merge_from(&update);
                }
                self.close_all_steps(&mut events)?;
                self.emit_finish(&mut events);
            }
            _ => {}
        }
        Ok(events)
    }

    fn emit_finish(&mut self, events: &mut Vec<StreamEvent>) {
        if self.finish_emitted {
            return;
        }
        self.finish_emitted = true;
        let status = self.interaction_status.clone().or_else(|| {
            if self.saw_requires_action || self.saw_tool_call {
                Some("requires_action".to_string())
            } else {
                None
            }
        });
        let (finish_reason, raw) = match status.as_deref() {
            Some(status) => {
                if status == "completed" && self.saw_tool_call && !self.saw_requires_action {
                    ("tool-calls".to_string(), status.to_string())
                } else {
                    finish_from_status(Some(status), self.saw_tool_call)
                }
            }
            None => {
                if self.saw_tool_call || self.saw_requires_action {
                    ("tool-calls".to_string(), "requires_action".to_string())
                } else {
                    (
                        normalize_finish_reason(Some("completed"), "google"),
                        "completed".to_string(),
                    )
                }
            }
        };
        events.push(StreamEvent::Finish {
            finish_reason,
            provider_metadata: Some(json!({"rawFinishReason": raw})),
            usage: self.usage.clone(),
            signed_reasoning_reset: None,
        });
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
            .map_err(|_| malformed("Google Interactions SSE data was not valid JSON"))?;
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
        if let Err(error) = self.close_all_steps(&mut events) {
            events.push(StreamEvent::Error { error });
            return events;
        }
        self.emit_finish(&mut events);
        events
    }

    pub fn parse_response(&mut self, value: &Value) -> Result<ChatResponse, LlmError> {
        response_from_json(value)
    }
}

impl Default for GoogleInteractionsParser {
    fn default() -> Self {
        Self::new()
    }
}
