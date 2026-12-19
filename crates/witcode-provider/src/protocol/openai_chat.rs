//! OpenAI Chat Completions protocol (`openai-chat-completions`,
//! OpenAI-compatible providers).

use std::collections::BTreeMap;

use serde_json::{json, Map as JsonObject, Value};

use crate::error::LlmError;
use crate::protocol::common::{
    apply_attribution_headers, apply_option_maps, error_from_sse_payload, join_base_url, malformed,
    model_message_text, normalize_finish_reason, overlay_custom_headers,
    require_tool_message_fields, set_header, sse_error_payload, tool_choice_openai_string,
    tool_input_arguments_string, validate_options, validate_request_capabilities,
};
use crate::protocol::{PreparedRequest, RequestContext};
use crate::sse::SseEvent;
use crate::types::{
    normalize_model_tool_input, normalize_model_tool_name, project_tool_name_for_api, ApiType,
    ChatRequest, ChatResponse, ContentBlock, MessageContent, ModelInputMessage, ModelRole,
    ModelToolCall, ReasoningContentBlock, StreamEvent, TextContentBlock,
};
use crate::usage::ModelUsage as Usage;

fn user_content_value(message: &ModelInputMessage) -> Result<Value, LlmError> {
    match &message.content {
        MessageContent::Text(text) => {
            if text.is_empty() {
                Ok(Value::String("(no content)".into()))
            } else {
                Ok(Value::String(text.clone()))
            }
        }
        MessageContent::Blocks(blocks) => {
            let mut parts = Vec::new();
            for block in blocks {
                match block {
                    ContentBlock::Text { text, .. } => {
                        if !text.is_empty() {
                            parts.push(json!({"type": "text", "text": text}));
                        }
                    }
                    ContentBlock::Reasoning { text, .. } => {
                        if !text.is_empty() {
                            parts.push(json!({"type": "text", "text": text}));
                        }
                    }
                    ContentBlock::Image {
                        media_type,
                        data_url,
                        detail,
                        ..
                    } => {
                        if crate::types::data_url_to_data_content(data_url).is_none() {
                            parts.push(json!({
                                "type": "text",
                                "text": "ERROR: Image file is empty or corrupted. Inform the user."
                            }));
                        } else {
                            let mut image_url = JsonObject::new();
                            image_url.insert("url".into(), Value::String(data_url.clone()));
                            if let Some(detail) = detail {
                                image_url.insert("detail".into(), Value::String(detail.clone()));
                            }
                            let _ = media_type;
                            parts.push(json!({"type": "image_url", "image_url": image_url}));
                        }
                    }
                    ContentBlock::Video { data_url, .. } => {
                        if crate::types::data_url_to_data_content(data_url).is_none() {
                            parts.push(json!({
                                "type": "text",
                                "text": "ERROR: Video file is empty or corrupted. Inform the user."
                            }));
                        } else {
                            parts.push(json!({
                                "type": "video_url",
                                "video_url": {"url": data_url}
                            }));
                        }
                    }
                    ContentBlock::File {
                        media_type,
                        name,
                        data_url,
                        text,
                        ..
                    } => {
                        if let Some(text) = text.as_deref().filter(|text| !text.is_empty()) {
                            parts.push(json!({"type": "text", "text": text}));
                        } else if let Some(data_url) = data_url
                            .as_deref()
                            .filter(|url| crate::types::data_url_to_data_content(url).is_some())
                        {
                            let mut file = JsonObject::new();
                            if let Some(name) = name.as_deref().filter(|name| !name.is_empty()) {
                                file.insert("filename".into(), Value::String(name.to_string()));
                            }
                            file.insert("file_data".into(), Value::String(data_url.to_string()));
                            file.insert(
                                "file_data_mime_type".into(),
                                Value::String(media_type.clone()),
                            );
                            parts.push(json!({"type": "file", "file": file}));
                        } else {
                            let placeholder = crate::types::content_block_to_text(block)
                                .unwrap_or_else(|| "[Attached file]".into());
                            parts.push(json!({"type": "text", "text": placeholder}));
                        }
                    }
                    ContentBlock::ResourceLink { uri, name, title } => {
                        let label = title.as_deref().or(name.as_deref()).unwrap_or(uri);
                        parts.push(json!({"type": "text", "text": format!("[Resource: {label}]")}));
                    }
                    ContentBlock::ToolReference { tool_name } => {
                        return Err(LlmError::invalid_model_request(format!(
                            "Tool references must appear inside tool results (tool: {tool_name})."
                        )));
                    }
                }
            }
            if parts.is_empty() {
                Ok(Value::String("(no content)".into()))
            } else {
                Ok(Value::Array(parts))
            }
        }
    }
}

fn assistant_text(content: &MessageContent) -> String {
    match content {
        MessageContent::Text(text) => text.clone(),
        MessageContent::Blocks(blocks) => {
            let mut out = String::new();
            for block in blocks {
                match block {
                    ContentBlock::Text { text, .. } => out.push_str(text),
                    ContentBlock::Reasoning { .. } => {}
                    other => {
                        if let Some(text) = crate::types::content_block_to_text(other) {
                            out.push_str(&text);
                        }
                    }
                }
            }
            out
        }
    }
}

fn tool_call_json(call: &ModelToolCall) -> Result<Value, LlmError> {
    let name = normalize_model_tool_name(&call.name, call.provider_executed, Some(&call.id))?;
    let name = project_tool_name_for_api(&name, ApiType::OpenAiChatCompletions);
    Ok(json!({
        "id": call.id,
        "type": "function",
        "function": {
            "name": name,
            "arguments": tool_input_arguments_string(&call.input),
        }
    }))
}

pub(crate) fn convert_messages(messages: &[ModelInputMessage]) -> Result<Vec<Value>, LlmError> {
    let mut leading_system_count = 0usize;
    while messages
        .get(leading_system_count)
        .map(|message| message.role == ModelRole::System)
        .unwrap_or(false)
    {
        leading_system_count += 1;
    }
    let mut out = Vec::new();
    if leading_system_count > 1 {
        let joined: String = messages[..leading_system_count]
            .iter()
            .map(|message| model_message_text(&message.content))
            .collect();
        out.push(json!({"role": "system", "content": joined}));
    }
    for (index, message) in messages.iter().enumerate() {
        if index < leading_system_count && leading_system_count > 1 {
            continue;
        }
        match message.role {
            ModelRole::System => {
                out.push(json!({
                    "role": "system",
                    "content": model_message_text(&message.content),
                }));
            }
            ModelRole::Developer => {
                out.push(json!({
                    "role": "developer",
                    "content": model_message_text(&message.content),
                }));
            }
            ModelRole::User => {
                out.push(json!({
                    "role": "user",
                    "content": user_content_value(message)?,
                }));
            }
            ModelRole::Assistant => {
                let text = assistant_text(&message.content);
                let calls = message.tool_calls.as_deref().unwrap_or(&[]);
                let mut object = JsonObject::new();
                object.insert("role".into(), Value::String("assistant".into()));
                if text.is_empty() && !calls.is_empty() {
                    object.insert("content".into(), Value::Null);
                } else {
                    object.insert("content".into(), Value::String(text));
                }
                if !calls.is_empty() {
                    let mut tool_calls = Vec::new();
                    for call in calls {
                        tool_calls.push(tool_call_json(call)?);
                    }
                    object.insert("tool_calls".into(), Value::Array(tool_calls));
                }
                out.push(Value::Object(object));
            }
            ModelRole::Tool => {
                let (tool_call_id, _) = require_tool_message_fields(message)?;
                out.push(json!({
                    "role": "tool",
                    "tool_call_id": tool_call_id,
                    "content": model_message_text(&message.content),
                }));
            }
        }
    }
    Ok(out)
}

fn tool_schema(tool: &crate::types::ModelToolContract) -> Value {
    let name = project_tool_name_for_api(&tool.name, ApiType::OpenAiChatCompletions);
    let mut function = JsonObject::new();
    function.insert("name".into(), Value::String(name));
    if let Some(description) = &tool.description {
        function.insert("description".into(), Value::String(description.clone()));
    }
    let parameters = match &tool.input_schema {
        Value::Object(_) => tool.input_schema.clone(),
        _ => json!({"type": "object", "properties": {}}),
    };
    function.insert("parameters".into(), parameters);
    if let Some(strict) = tool.strict {
        function.insert("strict".into(), Value::Bool(strict));
    }
    json!({"type": "function", "function": function})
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
    let url = join_base_url(&ctx.base_url, "/chat/completions")?;
    let mut headers: BTreeMap<String, String> = BTreeMap::new();
    set_header(&mut headers, "content-type", "application/json");
    if let Some(api_key) = ctx.api_key.as_deref().filter(|key| !key.is_empty()) {
        set_header(&mut headers, "authorization", &format!("Bearer {api_key}"));
    }
    overlay_custom_headers(&mut headers, &ctx.headers);
    apply_attribution_headers(ctx, &mut headers);

    let messages = convert_messages(&request.messages)?;
    let mut body = JsonObject::new();
    body.insert("model".into(), Value::String(ctx.model.clone()));
    body.insert("messages".into(), Value::Array(messages));
    if request.stream {
        body.insert("stream".into(), Value::Bool(true));
        body.insert("stream_options".into(), json!({"include_usage": true}));
    }
    if let Some(temperature) = request.temperature {
        body.insert("temperature".into(), json!(temperature));
    }
    if let Some(top_p) = request.top_p {
        body.insert("top_p".into(), json!(top_p));
    }
    if let Some(presence_penalty) = request.presence_penalty {
        body.insert("presence_penalty".into(), json!(presence_penalty));
    }
    if let Some(frequency_penalty) = request.frequency_penalty {
        body.insert("frequency_penalty".into(), json!(frequency_penalty));
    }
    if let Some(seed) = request.seed {
        body.insert("seed".into(), json!(seed));
    }
    if !request.stop_sequences.is_empty() {
        body.insert(
            "stop".into(),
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
        body.insert("tool_choice".into(), tool_choice_openai_string(choice));
    }
    if let Some(schema) = &request.response_json_schema {
        let supports_json_schema = ctx
            .model_config
            .properties
            .as_ref()
            .and_then(|properties| properties.supports_json_schema_output)
            .unwrap_or(true);
        if supports_json_schema {
            body.insert(
                "response_format".into(),
                json!({
                    "type": "json_schema",
                    "json_schema": {
                        "name": "response",
                        "schema": schema,
                        "strict": true,
                    }
                }),
            );
        } else {
            body.insert("response_format".into(), json!({"type": "json_object"}));
        }
    }
    let body = apply_option_maps(body, &ctx.model_config, &level, max_tokens)?;
    Ok(PreparedRequest {
        url,
        headers,
        body: Value::Object(body),
    })
}

fn usage_from_chat(usage: &Value) -> Usage {
    let get = |k: &str| usage.get(k).and_then(Value::as_u64);
    let prompt = get("prompt_tokens");
    let completion = get("completion_tokens");
    let total = get("total_tokens").or_else(|| match (prompt, completion) {
        (None, None) => None,
        _ => Some(prompt.unwrap_or(0) + completion.unwrap_or(0)),
    });
    let cached = usage
        .get("prompt_tokens_details")
        .and_then(|details| details.get("cached_tokens"))
        .and_then(Value::as_u64)
        .or_else(|| get("prompt_cache_hit_tokens"));
    let reasoning = usage
        .get("completion_tokens_details")
        .and_then(|details| details.get("reasoning_tokens"))
        .and_then(Value::as_u64);
    Usage {
        input_tokens: prompt,
        output_tokens: completion,
        total_tokens: total,
        cache_read_tokens: cached,
        cache_write_tokens: None,
        reasoning_tokens: reasoning,
        server_tool_use: None,
    }
}

fn text_from_chat_content(content: &Value) -> String {
    match content {
        Value::String(text) => text.clone(),
        Value::Array(parts) => parts
            .iter()
            .filter_map(|part| part.get("text").and_then(Value::as_str).map(str::to_string))
            .collect::<Vec<_>>()
            .join(""),
        _ => String::new(),
    }
}

fn parse_chat_tool_calls(calls: &[Value]) -> Result<Vec<ModelToolCall>, LlmError> {
    let mut out = Vec::new();
    for (index, call) in calls.iter().enumerate() {
        let Some(record) = call.as_object() else {
            continue;
        };
        let id = record
            .get("id")
            .and_then(Value::as_str)
            .filter(|id| !id.is_empty())
            .map(str::to_string)
            .unwrap_or_else(|| format!("call_{index}"));
        let function = record.get("function").cloned().unwrap_or(Value::Null);
        let raw_name = function.get("name").and_then(Value::as_str).unwrap_or("");
        let name = normalize_model_tool_name(raw_name, None, Some(&id))?;
        let arguments = function
            .get("arguments")
            .and_then(Value::as_str)
            .unwrap_or("");
        let input = normalize_model_tool_input(Value::String(arguments.to_string()), Some(&name));
        out.push(ModelToolCall::new(id, name, input));
    }
    Ok(out)
}

fn reasoning_from_message(message: &Value) -> Option<String> {
    message
        .get("reasoning_content")
        .or_else(|| message.get("reasoning"))
        .and_then(Value::as_str)
        .filter(|text| !text.is_empty())
        .map(str::to_string)
}

fn response_from_json(value: &Value) -> Result<ChatResponse, LlmError> {
    if value.get("error").is_some() || value.get("type").and_then(Value::as_str) == Some("error") {
        return Err(error_from_sse_payload(value));
    }
    let choice = value
        .get("choices")
        .and_then(Value::as_array)
        .and_then(|choices| choices.first())
        .ok_or_else(|| malformed("missing choices[0]"))?;
    let message = choice
        .get("message")
        .ok_or_else(|| malformed("missing choices[0].message"))?;
    let text = text_from_chat_content(message.get("content").unwrap_or(&Value::Null));
    let raw_finish = choice.get("finish_reason").and_then(Value::as_str);
    let finish_reason = normalize_finish_reason(raw_finish, "openai-chat");
    let usage = usage_from_chat(value.get("usage").unwrap_or(&Value::Null));
    let mut response = ChatResponse::simple(text.clone(), finish_reason, usage);
    response.provider_metadata = raw_finish.map(|raw| json!({"rawFinishReason": raw}));

    let mut block_index = 0u32;
    let mut reasoning_blocks = Vec::new();
    if let Some(reasoning) = reasoning_from_message(message) {
        let mut block = ReasoningContentBlock::new(reasoning, None);
        block.block_index = Some(block_index);
        reasoning_blocks.push(block);
        block_index += 1;
    }
    if !text.is_empty() {
        let mut tb = TextContentBlock::new(text, Some(block_index));
        tb.provider_replay = None;
        response.text_blocks = Some(vec![tb]);
        block_index += 1;
    }
    let tool_calls = match message.get("tool_calls").and_then(Value::as_array) {
        Some(calls) => parse_chat_tool_calls(calls)?,
        None => Vec::new(),
    };
    if !tool_calls.is_empty() {
        let mut calls = tool_calls;
        for call in &mut calls {
            call.block_index = Some(block_index);
            block_index += 1;
        }
        response.tool_calls = Some(calls);
    }
    if !reasoning_blocks.is_empty() {
        response.reasoning = Some(reasoning_blocks);
    }
    Ok(response)
}

#[derive(Debug)]
struct ActiveText {
    id: String,
}

#[derive(Debug)]
struct ActiveReasoning {
    id: String,
}

#[derive(Debug)]
struct ToolAccum {
    index: usize,
    id: String,
    raw_name: String,
    arguments: String,
    started: bool,
    emitted_arguments: bool,
}

#[derive(Debug)]
pub struct OpenAiChatParser {
    usage: Usage,
    raw_finish_reason: Option<String>,
    finish_emitted: bool,
    active_text: Option<ActiveText>,
    active_reasoning: Option<ActiveReasoning>,
    tool_calls: BTreeMap<usize, ToolAccum>,
    next_id: u64,
    next_block_index: u32,
}

impl OpenAiChatParser {
    pub fn new() -> Self {
        Self {
            usage: Usage::default(),
            raw_finish_reason: None,
            finish_emitted: false,
            active_text: None,
            active_reasoning: None,
            tool_calls: BTreeMap::new(),
            next_id: 0,
            next_block_index: 0,
        }
    }

    fn next_id(&mut self, prefix: &str) -> String {
        let id = format!("{prefix}-{}", self.next_id);
        self.next_id += 1;
        id
    }

    fn close_text(&mut self, events: &mut Vec<StreamEvent>) {
        if let Some(text) = self.active_text.take() {
            events.push(StreamEvent::TextEnd {
                id: text.id,
                provider_replay: None,
            });
        }
    }

    fn close_reasoning(&mut self, events: &mut Vec<StreamEvent>) {
        if let Some(reasoning) = self.active_reasoning.take() {
            events.push(StreamEvent::ReasoningEnd {
                id: reasoning.id,
                provider_metadata: None,
            });
        }
    }

    fn push_reasoning_delta(&mut self, text: &str, events: &mut Vec<StreamEvent>) {
        if text.is_empty() {
            return;
        }
        if self.active_reasoning.is_none() {
            self.close_text(events);
            let id = self.next_id("reasoning");
            self.active_reasoning = Some(ActiveReasoning { id: id.clone() });
            events.push(StreamEvent::ReasoningStart {
                id,
                provider_metadata: None,
            });
        }
        let id = self
            .active_reasoning
            .as_ref()
            .map(|reasoning| reasoning.id.clone());
        events.push(StreamEvent::ReasoningDelta {
            id,
            text: text.to_string(),
            provider_metadata: None,
        });
    }

    fn push_text_delta(&mut self, text: &str, events: &mut Vec<StreamEvent>) {
        if text.is_empty() {
            return;
        }
        self.close_reasoning(events);
        if self.active_text.is_none() {
            let id = self.next_id("text");
            self.active_text = Some(ActiveText { id: id.clone() });
            events.push(StreamEvent::TextStart {
                id,
                provider_replay: None,
            });
        }
        let id = self.active_text.as_ref().map(|text| text.id.clone());
        events.push(StreamEvent::TextDelta {
            id,
            text: text.to_string(),
            provider_replay: None,
        });
    }

    fn ensure_tool_start(
        accum: &mut ToolAccum,
        events: &mut Vec<StreamEvent>,
    ) -> Result<(), LlmError> {
        if accum.started {
            return Ok(());
        }
        if accum.id.is_empty() || accum.raw_name.is_empty() {
            return Ok(());
        }
        let name = normalize_model_tool_name(&accum.raw_name, None, Some(&accum.id))?;
        accum.started = true;
        events.push(StreamEvent::ToolInputStart {
            id: accum.id.clone(),
            tool_name: name,
            provider_executed: None,
        });
        if !accum.arguments.is_empty() {
            accum.emitted_arguments = true;
            events.push(StreamEvent::ToolInputDelta {
                id: accum.id.clone(),
                delta: accum.arguments.clone(),
            });
        }
        Ok(())
    }

    fn handle_tool_call_delta(
        &mut self,
        delta_call: &Value,
        events: &mut Vec<StreamEvent>,
    ) -> Result<(), LlmError> {
        let Some(record) = delta_call.as_object() else {
            return Ok(());
        };
        let index = record.get("index").and_then(Value::as_u64).unwrap_or(0) as usize;
        let accum = self.tool_calls.entry(index).or_insert_with(|| ToolAccum {
            index,
            id: String::new(),
            raw_name: String::new(),
            arguments: String::new(),
            started: false,
            emitted_arguments: false,
        });
        if let Some(id) = record
            .get("id")
            .and_then(Value::as_str)
            .filter(|id| !id.is_empty())
        {
            if accum.id.is_empty() {
                accum.id = id.to_string();
            }
        }
        let mut new_arguments: Option<String> = None;
        if let Some(function) = record.get("function").and_then(Value::as_object) {
            if let Some(name) = function.get("name").and_then(Value::as_str) {
                if !name.is_empty() {
                    if accum.raw_name.is_empty() {
                        accum.raw_name = name.to_string();
                    } else if accum.raw_name != name && !accum.raw_name.ends_with(name) {
                        accum.raw_name.push_str(name);
                    }
                }
            }
            if let Some(arguments) = function.get("arguments").and_then(Value::as_str) {
                if !arguments.is_empty() {
                    accum.arguments.push_str(arguments);
                    if accum.started {
                        new_arguments = Some(arguments.to_string());
                    }
                }
            }
        }
        Self::ensure_tool_start(accum, events)?;
        if let Some(new_arguments) = new_arguments {
            if let Some(accum) = self.tool_calls.get_mut(&index) {
                accum.emitted_arguments = true;
                events.push(StreamEvent::ToolInputDelta {
                    id: accum.id.clone(),
                    delta: new_arguments,
                });
            }
        }
        Ok(())
    }

    fn handle_delta(
        &mut self,
        delta: &Value,
        events: &mut Vec<StreamEvent>,
    ) -> Result<(), LlmError> {
        let Some(record) = delta.as_object() else {
            return Ok(());
        };
        for key in ["reasoning_content", "reasoning"] {
            if let Some(text) = record.get(key).and_then(Value::as_str) {
                if !text.is_empty() {
                    self.push_reasoning_delta(text, events);
                    break;
                }
            }
        }
        if let Some(content) = record.get("content") {
            let text = text_from_chat_content(content);
            if !text.is_empty() {
                self.push_text_delta(&text, events);
            }
        }
        if let Some(tool_calls) = record.get("tool_calls").and_then(Value::as_array) {
            if !tool_calls.is_empty() {
                self.close_reasoning(events);
                self.close_text(events);
            }
            for call in tool_calls {
                self.handle_tool_call_delta(call, events)?;
            }
        }
        if let Some(function_call) = record.get("function_call").and_then(Value::as_object) {
            let mut legacy = JsonObject::new();
            legacy.insert(
                "index".into(),
                json!(self.tool_calls.len().saturating_add(1)),
            );
            legacy.insert("id".into(), Value::String("call_legacy_function".into()));
            if let Some(name) = function_call.get("name") {
                legacy.insert(
                    "function".into(),
                    json!({"name": name, "arguments": function_call.get("arguments").cloned().unwrap_or(Value::String(String::new()))}),
                );
            } else if let Some(arguments) = function_call.get("arguments").and_then(Value::as_str) {
                legacy.insert("function".into(), json!({"arguments": arguments}));
            }
            self.handle_tool_call_delta(&Value::Object(legacy), events)?;
        }
        Ok(())
    }

    fn handle_chunk(&mut self, payload: &Value) -> Result<Vec<StreamEvent>, LlmError> {
        if payload.get("error").is_some()
            || payload.get("type").and_then(Value::as_str) == Some("error")
        {
            return Err(error_from_sse_payload(payload));
        }
        if let Some(usage) = payload.get("usage") {
            if !usage.is_null() {
                let update = usage_from_chat(usage);
                self.usage.merge_from(&update);
            }
        }
        let mut events = Vec::new();
        if let Some(choices) = payload.get("choices").and_then(Value::as_array) {
            for choice in choices {
                if let Some(delta) = choice.get("delta") {
                    self.handle_delta(delta, &mut events)?;
                }
                if let Some(reason) = choice.get("finish_reason").and_then(Value::as_str) {
                    if !reason.is_empty() {
                        self.raw_finish_reason = Some(reason.to_string());
                    }
                }
            }
        }
        Ok(events)
    }

    fn finalize_tool_calls(&mut self, events: &mut Vec<StreamEvent>) -> Result<(), LlmError> {
        let accumulators: Vec<ToolAccum> =
            std::mem::take(&mut self.tool_calls).into_values().collect();
        for mut accum in accumulators {
            if accum.id.is_empty() {
                accum.id = format!("call_{}", accum.index);
            }
            Self::ensure_tool_start(&mut accum, events)?;
            if !accum.emitted_arguments && !accum.arguments.is_empty() {
                events.push(StreamEvent::ToolInputDelta {
                    id: accum.id.clone(),
                    delta: accum.arguments.clone(),
                });
            }
            let name = normalize_model_tool_name(&accum.raw_name, None, Some(&accum.id))?;
            let input =
                normalize_model_tool_input(Value::String(accum.arguments.clone()), Some(&name));
            let mut call = ModelToolCall::new(accum.id.clone(), name, input);
            call.block_index = Some(self.next_block_index);
            self.next_block_index += 1;
            events.push(StreamEvent::ToolInputEnd {
                id: accum.id.clone(),
            });
            events.push(StreamEvent::ToolCall { tool_call: call });
        }
        Ok(())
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
            .map_err(|_| malformed("OpenAI chat SSE data was not valid JSON"))?;
        if event.event.as_deref() == Some("error") || sse_error_payload(&payload) {
            return Err(error_from_sse_payload(&payload));
        }
        self.handle_chunk(&payload)
    }

    pub fn finalize(&mut self) -> Vec<StreamEvent> {
        let mut events = Vec::new();
        self.close_reasoning(&mut events);
        self.close_text(&mut events);
        if let Err(error) = self.finalize_tool_calls(&mut events) {
            events.push(StreamEvent::Error { error });
            return events;
        }
        if !self.finish_emitted {
            self.finish_emitted = true;
            let finish_reason =
                normalize_finish_reason(self.raw_finish_reason.as_deref(), "openai-chat");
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

impl Default for OpenAiChatParser {
    fn default() -> Self {
        Self::new()
    }
}
