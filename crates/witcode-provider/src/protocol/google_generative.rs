//! Google Gemini generateContent protocol (`google-generative-ai`).

use std::collections::BTreeMap;

use serde_json::{json, Map as JsonObject, Value};

use crate::error::LlmError;
use crate::protocol::common::{
    apply_attribution_headers, apply_option_maps, error_from_sse_payload,
    extract_google_signature_keyed, join_base_url, malformed, model_message_text,
    normalize_finish_reason, overlay_custom_headers, require_tool_message_fields, set_header,
    tool_input_arguments_string, tool_input_object, validate_options,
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

fn project_tool_name(name: &str) -> String {
    project_tool_name_for_api(name, ApiType::GoogleGenerativeAi)
}

fn google_generate_url(base_url: &str, model: &str, stream: bool) -> Result<String, LlmError> {
    let suffix = if stream {
        format!("/models/{model}:streamGenerateContent?alt=sse")
    } else {
        format!("/models/{model}:generateContent")
    };
    join_base_url(base_url, &suffix)
}

fn inline_part_from_media(media_type: &str, data_url: &str) -> Option<Value> {
    let (resolved_media_type, data) = crate::types::data_url_to_data_content(data_url)?;
    let mime = if resolved_media_type.is_empty() {
        media_type.to_string()
    } else {
        resolved_media_type
    };
    Some(json!({
        "inlineData": {
            "mimeType": mime,
            "data": data,
        }
    }))
}

fn user_parts(message: &ModelInputMessage) -> Result<Vec<Value>, LlmError> {
    let mut parts = Vec::new();
    match &message.content {
        MessageContent::Text(text) => {
            let text = if text.is_empty() {
                "(no content)"
            } else {
                text.as_str()
            };
            parts.push(json!({"text": text}));
        }
        MessageContent::Blocks(blocks) => {
            for block in blocks {
                match block {
                    ContentBlock::Text { text, .. } | ContentBlock::Reasoning { text, .. } => {
                        if !text.is_empty() {
                            parts.push(json!({"text": text}));
                        }
                    }
                    ContentBlock::Image {
                        media_type,
                        data_url,
                        ..
                    } => match inline_part_from_media(media_type, data_url) {
                        Some(part) => parts.push(part),
                        None => parts.push(json!({
                            "text": "ERROR: Image file is empty or corrupted. Inform the user."
                        })),
                    },
                    ContentBlock::Video {
                        media_type,
                        data_url,
                        ..
                    } => match inline_part_from_media(media_type, data_url) {
                        Some(part) => parts.push(part),
                        None => parts.push(json!({
                            "text": "ERROR: Video file is empty or corrupted. Inform the user."
                        })),
                    },
                    ContentBlock::File {
                        media_type,
                        data_url,
                        text,
                        ..
                    } => {
                        if let Some(text) = text.as_deref().filter(|text| !text.is_empty()) {
                            parts.push(json!({"text": text}));
                        } else if let Some(part) = data_url
                            .as_deref()
                            .and_then(|url| inline_part_from_media(media_type, url))
                        {
                            parts.push(part);
                        } else {
                            let placeholder = crate::types::content_block_to_text(block)
                                .unwrap_or_else(|| "[Attached file]".into());
                            parts.push(json!({"text": placeholder}));
                        }
                    }
                    ContentBlock::ResourceLink { uri, name, title } => {
                        let label = title.as_deref().or(name.as_deref()).unwrap_or(uri);
                        parts.push(json!({"text": format!("[Resource: {label}]")}));
                    }
                    ContentBlock::ToolReference { tool_name } => {
                        return Err(LlmError::invalid_model_request(format!(
                            "Tool references must appear inside tool results (tool: {tool_name})."
                        )));
                    }
                }
            }
            if parts.is_empty() {
                parts.push(json!({"text": "(no content)"}));
            }
        }
    }
    Ok(parts)
}

fn function_response_media_parts(content: &MessageContent) -> Vec<Value> {
    let MessageContent::Blocks(blocks) = content else {
        return Vec::new();
    };
    let mut parts = Vec::new();
    for block in blocks {
        if let ContentBlock::Image {
            media_type,
            data_url,
            ..
        } = block
        {
            if let Some(part) = inline_part_from_media(media_type, data_url) {
                parts.push(part);
            }
        }
    }
    parts
}

fn function_response_part(message: &ModelInputMessage) -> Result<Value, LlmError> {
    let (call_id, tool_name) = require_tool_message_fields(message)?;
    let text = model_message_text(&message.content);
    let response = if message.is_error == Some(true) {
        json!({"error": text})
    } else {
        json!({"result": text})
    };
    let mut function_response = JsonObject::new();
    function_response.insert("id".into(), Value::String(call_id));
    function_response.insert("name".into(), Value::String(project_tool_name(&tool_name)));
    function_response.insert("response".into(), response);
    // Error results never carry image data; successful multimodal tool results
    // attach validated inline images via functionResponse.parts.
    if message.is_error != Some(true) {
        let media_parts = function_response_media_parts(&message.content);
        if !media_parts.is_empty() {
            function_response.insert("parts".into(), Value::Array(media_parts));
        }
    }
    Ok(json!({"functionResponse": function_response}))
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

fn signature_from_replay(value: Option<&Value>) -> Option<String> {
    extract_google_signature_keyed(value).map(|(_, signature)| signature)
}

fn tool_call_part(call: &ModelToolCall) -> Result<Value, LlmError> {
    let name = normalize_model_tool_name(&call.name, call.provider_executed, Some(&call.id))?;
    let name = project_tool_name(&name);
    let mut part = JsonObject::new();
    part.insert(
        "functionCall".into(),
        json!({
            "id": call.id,
            "name": name,
            "args": tool_input_object(&call.input),
        }),
    );
    if let Some(signature) = signature_from_replay(call.provider_replay.as_ref()) {
        part.insert("thoughtSignature".into(), Value::String(signature));
    }
    Ok(Value::Object(part))
}

fn assistant_parts(message: &ModelInputMessage) -> Result<Vec<Value>, LlmError> {
    let calls: &[ModelToolCall] = message.tool_calls.as_deref().unwrap_or(&[]);
    let blocks = match &message.content {
        MessageContent::Text(text) => {
            let mut parts = Vec::new();
            if !text.is_empty() {
                parts.push(json!({"text": text}));
            }
            for call in calls {
                parts.push(tool_call_part(call)?);
            }
            return Ok(parts);
        }
        MessageContent::Blocks(blocks) => blocks.as_slice(),
    };
    let mut parts = Vec::new();
    for item in ordered_items(blocks, calls) {
        match item {
            PartRef::Block(block) => match block {
                // Gemini thinking summaries are not replayed as model input;
                // the replayable data is the signature on text/functionCall.
                ContentBlock::Reasoning { .. } => {}
                ContentBlock::Text {
                    text,
                    provider_replay,
                    ..
                } => {
                    let signature = signature_from_replay(provider_replay.as_ref());
                    if text.is_empty() && signature.is_none() {
                        continue;
                    }
                    let mut part = JsonObject::new();
                    part.insert("text".into(), Value::String(text.clone()));
                    if let Some(signature) = signature {
                        part.insert("thoughtSignature".into(), Value::String(signature));
                    }
                    parts.push(Value::Object(part));
                }
                other => {
                    let text = crate::types::content_block_to_text(other).unwrap_or_default();
                    if !text.is_empty() {
                        parts.push(json!({"text": text}));
                    }
                }
            },
            PartRef::Call(call) => parts.push(tool_call_part(call)?),
        }
    }
    Ok(parts)
}

fn tool_declaration(tool: &crate::types::ModelToolContract) -> Value {
    let name = project_tool_name(&tool.name);
    let mut declaration = JsonObject::new();
    declaration.insert("name".into(), Value::String(name));
    if let Some(description) = &tool.description {
        declaration.insert("description".into(), Value::String(description.clone()));
    }
    let parameters = match &tool.input_schema {
        Value::Object(_) => tool.input_schema.clone(),
        _ => json!({"type": "object", "properties": {}}),
    };
    declaration.insert("parameters".into(), parameters);
    Value::Object(declaration)
}

fn tool_config(choice: &crate::types::ModelToolChoice) -> Value {
    match choice {
        crate::types::ModelToolChoice::Mode(crate::types::ModelToolChoiceMode::Auto) => {
            json!({"functionCallingConfig": {"mode": "AUTO"}})
        }
        crate::types::ModelToolChoice::Mode(crate::types::ModelToolChoiceMode::None) => {
            json!({"functionCallingConfig": {"mode": "NONE"}})
        }
        crate::types::ModelToolChoice::Mode(crate::types::ModelToolChoiceMode::Required) => {
            json!({"functionCallingConfig": {"mode": "ANY"}})
        }
        crate::types::ModelToolChoice::Specific(specific) => json!({
            "functionCallingConfig": {
                "mode": "ANY",
                "allowedFunctionNames": [project_tool_name(&specific.tool_name)],
            }
        }),
    }
}

fn push_content(contents: &mut Vec<(String, Vec<Value>)>, role: &str, parts: Vec<Value>) {
    if parts.is_empty() {
        return;
    }
    if let Some((last_role, last_parts)) = contents.last_mut() {
        if last_role == role {
            last_parts.extend(parts);
            return;
        }
    }
    contents.push((role.to_string(), parts));
}

pub(crate) fn convert_contents(
    ctx: &RequestContext,
    messages: &[ModelInputMessage],
) -> Result<(Vec<Value>, Vec<Value>), LlmError> {
    let mut system_parts: Vec<Value> = Vec::new();
    let mut contents: Vec<(String, Vec<Value>)> = Vec::new();
    let mut seen_non_system = false;
    for message in messages {
        match message.role {
            ModelRole::System => {
                if seen_non_system {
                    return Err(LlmError::invalid_model_request(
                        "Google generateContent only supports leading system messages.",
                    ));
                }
                system_parts.push(json!({"text": model_message_text(&message.content)}));
            }
            ModelRole::Developer => {
                seen_non_system = true;
                push_content(
                    &mut contents,
                    "user",
                    vec![json!({"text": model_message_text(&message.content)})],
                );
            }
            ModelRole::User => {
                seen_non_system = true;
                let parts = user_parts(message)?;
                push_content(&mut contents, "user", parts);
            }
            ModelRole::Assistant => {
                seen_non_system = true;
                let parts = assistant_parts(message)?;
                push_content(&mut contents, "model", parts);
            }
            ModelRole::Tool => {
                seen_non_system = true;
                let part = function_response_part(message)?;
                push_content(&mut contents, "user", vec![part]);
            }
        }
    }
    let _ = ctx;
    let contents_json = contents
        .into_iter()
        .map(|(role, parts)| json!({"role": role, "parts": parts}))
        .collect();
    Ok((system_parts, contents_json))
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
    let url = google_generate_url(&ctx.base_url, &ctx.model, request.stream)?;
    let mut headers: BTreeMap<String, String> = BTreeMap::new();
    set_header(&mut headers, "content-type", "application/json");
    if let Some(api_key) = ctx.api_key.as_deref().filter(|key| !key.is_empty()) {
        set_header(&mut headers, "x-goog-api-key", api_key);
    }
    overlay_custom_headers(&mut headers, &ctx.headers);
    apply_attribution_headers(ctx, &mut headers);

    let (system_parts, contents) = convert_contents(ctx, &request.messages)?;
    let mut body = JsonObject::new();
    body.insert("contents".into(), Value::Array(contents));
    if !system_parts.is_empty() {
        body.insert("systemInstruction".into(), json!({"parts": system_parts}));
    }
    if !request.tools.is_empty() {
        let declarations: Vec<Value> = request.tools.iter().map(tool_declaration).collect();
        body.insert(
            "tools".into(),
            json!([{"functionDeclarations": declarations}]),
        );
    }
    if let Some(choice) = &request.tool_choice {
        body.insert("toolConfig".into(), tool_config(choice));
    }
    let mut generation_config = JsonObject::new();
    if let Some(schema) = &request.response_json_schema {
        generation_config.insert(
            "responseMimeType".into(),
            Value::String("application/json".into()),
        );
        generation_config.insert("responseJsonSchema".into(), schema.clone());
    }
    if let Some(temperature) = request.temperature {
        generation_config.insert("temperature".into(), json!(temperature));
    }
    if let Some(top_p) = request.top_p {
        generation_config.insert("topP".into(), json!(top_p));
    }
    if let Some(top_k) = request.top_k {
        generation_config.insert("topK".into(), json!(top_k));
    }
    if let Some(presence_penalty) = request.presence_penalty {
        generation_config.insert("presencePenalty".into(), json!(presence_penalty));
    }
    if let Some(frequency_penalty) = request.frequency_penalty {
        generation_config.insert("frequencyPenalty".into(), json!(frequency_penalty));
    }
    if let Some(seed) = request.seed {
        generation_config.insert("seed".into(), json!(seed));
    }
    if !request.stop_sequences.is_empty() {
        generation_config.insert("stopSequences".into(), json!(request.stop_sequences));
    }
    if !generation_config.is_empty() {
        body.insert("generationConfig".into(), Value::Object(generation_config));
    }
    let body = apply_option_maps(body, &ctx.model_config, &level, max_tokens)?;
    Ok(PreparedRequest {
        url,
        headers,
        body: Value::Object(body),
    })
}

// ---------------------------------------------------------------------------
// Response parsing helpers
// ---------------------------------------------------------------------------

fn usage_from_google(usage: &Value) -> Usage {
    let get = |k: &str| usage.get(k).and_then(Value::as_u64);
    let input = get("promptTokenCount");
    let output = get("candidatesTokenCount");
    let total = get("totalTokenCount").or_else(|| match (input, output) {
        (None, None) => None,
        _ => Some(input.unwrap_or(0) + output.unwrap_or(0)),
    });
    Usage {
        input_tokens: input,
        output_tokens: output,
        total_tokens: total,
        cache_read_tokens: get("cachedContentTokenCount"),
        cache_write_tokens: None,
        reasoning_tokens: get("thoughtsTokenCount"),
        server_tool_use: None,
    }
}

fn signature_metadata(signature: Option<&str>) -> Option<Value> {
    signature
        .filter(|sig| !sig.is_empty())
        .map(|sig| json!({"google": {"thoughtSignature": sig}}))
}

fn finish_for_google(raw: Option<&str>, saw_tool_call: bool) -> String {
    if saw_tool_call && matches!(raw, None | Some("") | Some("STOP") | Some("stop")) {
        return "tool-calls".to_string();
    }
    if raw.is_none() && saw_tool_call {
        return "tool-calls".to_string();
    }
    match raw {
        None => "stop".to_string(),
        Some(raw) => normalize_finish_reason(Some(raw), "google"),
    }
}

fn response_from_json(value: &Value) -> Result<ChatResponse, LlmError> {
    if value.get("error").is_some() || value.get("type").and_then(Value::as_str) == Some("error") {
        return Err(error_from_sse_payload(value));
    }
    let mut text_blocks: Vec<TextContentBlock> = Vec::new();
    let mut reasoning: Vec<ReasoningContentBlock> = Vec::new();
    let mut tool_calls: Vec<ModelToolCall> = Vec::new();
    let mut block_index = 0u32;
    let mut tool_counter = 0usize;
    let mut saw_tool_call = false;
    let mut raw_finish: Option<String> = None;

    if let Some(candidate) = value
        .get("candidates")
        .and_then(Value::as_array)
        .and_then(|candidates| candidates.first())
    {
        raw_finish = candidate
            .get("finishReason")
            .and_then(Value::as_str)
            .map(str::to_string);
        if let Some(parts) = candidate
            .get("content")
            .and_then(|content| content.get("parts"))
            .and_then(Value::as_array)
        {
            for part in parts {
                let thought = part.get("thought").and_then(Value::as_bool) == Some(true);
                let signature = part
                    .get("thoughtSignature")
                    .and_then(Value::as_str)
                    .filter(|sig| !sig.is_empty());
                if let Some(function_call) = part.get("functionCall") {
                    let raw_name = function_call
                        .get("name")
                        .and_then(Value::as_str)
                        .unwrap_or("");
                    let id = function_call
                        .get("id")
                        .and_then(Value::as_str)
                        .filter(|id| !id.is_empty())
                        .map(str::to_string)
                        .unwrap_or_else(|| {
                            let id = format!("call_google_{tool_counter}");
                            tool_counter += 1;
                            id
                        });
                    let name = normalize_model_tool_name(raw_name, None, Some(&id))?;
                    let input = normalize_model_tool_input(
                        function_call.get("args").cloned().unwrap_or(Value::Null),
                        Some(&name),
                    );
                    let mut call = ModelToolCall::new(id, name, input);
                    call.provider_replay = signature_metadata(signature);
                    call.block_index = Some(block_index);
                    block_index += 1;
                    tool_calls.push(call);
                    saw_tool_call = true;
                } else if let Some(text) = part.get("text").and_then(Value::as_str) {
                    if thought {
                        let mut block = ReasoningContentBlock::new(
                            text.to_string(),
                            signature_metadata(signature),
                        );
                        block.block_index = Some(block_index);
                        block_index += 1;
                        reasoning.push(block);
                    } else if !text.is_empty() || signature.is_some() {
                        let mut tb = TextContentBlock::new(text.to_string(), Some(block_index));
                        tb.provider_replay = signature_metadata(signature);
                        block_index += 1;
                        text_blocks.push(tb);
                    }
                }
            }
        }
    }

    let text: String = text_blocks
        .iter()
        .map(|block| block.text.as_str())
        .collect();
    let finish_reason = finish_for_google(raw_finish.as_deref(), saw_tool_call);
    let usage = usage_from_google(value.get("usageMetadata").unwrap_or(&Value::Null));
    let mut response = ChatResponse::simple(text, finish_reason, usage);
    response.provider_metadata = raw_finish
        .clone()
        .or_else(|| Some("STOP".to_string()))
        .map(|raw| json!({"rawFinishReason": raw}));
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
struct ActiveText {
    id: String,
}

#[derive(Debug)]
struct ActiveReasoning {
    id: String,
    signature: Option<String>,
}

#[derive(Debug)]
pub struct GoogleGenerativeParser {
    usage: Usage,
    raw_finish_reason: Option<String>,
    finish_emitted: bool,
    active_text: Option<ActiveText>,
    active_reasoning: Option<ActiveReasoning>,
    saw_tool_call: bool,
    next_id: u64,
    next_block_index: u32,
    tool_counter: usize,
}

impl GoogleGenerativeParser {
    pub fn new() -> Self {
        Self {
            usage: Usage::default(),
            raw_finish_reason: None,
            finish_emitted: false,
            active_text: None,
            active_reasoning: None,
            saw_tool_call: false,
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
            let metadata = reasoning
                .signature
                .as_deref()
                .map(|signature| json!({"google": {"thoughtSignature": signature}}));
            events.push(StreamEvent::ReasoningEnd {
                id: reasoning.id,
                provider_metadata: metadata,
            });
        }
    }

    fn push_reasoning(
        &mut self,
        text: &str,
        signature: Option<&str>,
        events: &mut Vec<StreamEvent>,
    ) {
        self.close_text(events);
        if let Some(sig) = signature {
            if let Some(active) = self.active_reasoning.as_mut() {
                active.signature = Some(sig.to_string());
            }
        }
        if self.active_reasoning.is_none() {
            let id = self.next_id("reasoning");
            let start_metadata = signature.map(|sig| json!({"google": {"thoughtSignature": sig}}));
            self.active_reasoning = Some(ActiveReasoning {
                id: id.clone(),
                signature: signature.map(str::to_string),
            });
            events.push(StreamEvent::ReasoningStart {
                id: id.clone(),
                provider_metadata: start_metadata,
            });
        }
        let id = self
            .active_reasoning
            .as_ref()
            .map(|active| active.id.clone());
        if !text.is_empty() {
            events.push(StreamEvent::ReasoningDelta {
                id,
                text: text.to_string(),
                provider_metadata: None,
            });
        }
    }

    fn push_text(&mut self, text: &str, signature: Option<&str>, events: &mut Vec<StreamEvent>) {
        self.close_reasoning(events);
        let provider_replay = signature_metadata(signature);
        let id = if let Some(active) = self.active_text.as_ref() {
            active.id.clone()
        } else {
            if text.is_empty() && provider_replay.is_none() {
                return;
            }
            let id = self.next_id("text");
            self.active_text = Some(ActiveText { id: id.clone() });
            events.push(StreamEvent::TextStart {
                id: id.clone(),
                provider_replay: provider_replay.clone(),
            });
            id
        };
        if !text.is_empty() || provider_replay.is_some() {
            events.push(StreamEvent::TextDelta {
                id: Some(id),
                text: text.to_string(),
                provider_replay,
            });
        }
    }

    fn push_tool_call(
        &mut self,
        function_call: &Value,
        signature: Option<&str>,
        events: &mut Vec<StreamEvent>,
    ) -> Result<(), LlmError> {
        self.close_text(events);
        self.close_reasoning(events);
        let raw_name = function_call
            .get("name")
            .and_then(Value::as_str)
            .unwrap_or("");
        let id = function_call
            .get("id")
            .and_then(Value::as_str)
            .filter(|id| !id.is_empty())
            .map(str::to_string)
            .unwrap_or_else(|| {
                let id = format!("call_google_{}", self.tool_counter);
                self.tool_counter += 1;
                id
            });
        let name = normalize_model_tool_name(raw_name, None, Some(&id))?;
        let input = normalize_model_tool_input(
            function_call.get("args").cloned().unwrap_or(Value::Null),
            Some(&name),
        );
        let arguments_string = tool_input_arguments_string(&input);
        events.push(StreamEvent::ToolInputStart {
            id: id.clone(),
            tool_name: name.clone(),
            provider_executed: None,
        });
        if !arguments_string.is_empty() && arguments_string != "{}" {
            events.push(StreamEvent::ToolInputDelta {
                id: id.clone(),
                delta: arguments_string,
            });
        }
        events.push(StreamEvent::ToolInputEnd { id: id.clone() });
        let mut call = ModelToolCall::new(id, name, input);
        call.provider_replay = signature_metadata(signature);
        call.block_index = Some(self.next_block_index);
        self.next_block_index += 1;
        self.saw_tool_call = true;
        events.push(StreamEvent::ToolCall { tool_call: call });
        Ok(())
    }

    fn handle_chunk(&mut self, payload: &Value) -> Result<Vec<StreamEvent>, LlmError> {
        let mut events = Vec::new();
        if let Some(usage) = payload.get("usageMetadata") {
            let update = usage_from_google(usage);
            self.usage.merge_from(&update);
        }
        if let Some(block_reason) = payload
            .get("promptFeedback")
            .and_then(|feedback| feedback.get("blockReason"))
            .and_then(Value::as_str)
        {
            self.raw_finish_reason = Some(block_reason.to_string());
        }
        if let Some(candidate) = payload
            .get("candidates")
            .and_then(Value::as_array)
            .and_then(|candidates| candidates.first())
        {
            if let Some(reason) = candidate.get("finishReason").and_then(Value::as_str) {
                self.raw_finish_reason = Some(reason.to_string());
            }
            if let Some(parts) = candidate
                .get("content")
                .and_then(|content| content.get("parts"))
                .and_then(Value::as_array)
            {
                for part in parts {
                    let signature = part
                        .get("thoughtSignature")
                        .and_then(Value::as_str)
                        .filter(|sig| !sig.is_empty());
                    let thought = part.get("thought").and_then(Value::as_bool) == Some(true);
                    if let Some(function_call) = part.get("functionCall") {
                        self.push_tool_call(function_call, signature, &mut events)?;
                    } else if let Some(text) = part.get("text").and_then(Value::as_str) {
                        if thought {
                            self.push_reasoning(text, signature, &mut events);
                        } else {
                            self.push_text(text, signature, &mut events);
                        }
                    }
                }
            }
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
            .map_err(|_| malformed("Google generateContent SSE data was not valid JSON"))?;
        if event.event.as_deref() == Some("error")
            || payload.get("error").is_some()
            || payload.get("type").and_then(Value::as_str) == Some("error")
        {
            return Err(error_from_sse_payload(&payload));
        }
        self.handle_chunk(&payload)
    }

    pub fn finalize(&mut self) -> Vec<StreamEvent> {
        let mut events = Vec::new();
        if self.finish_emitted {
            return events;
        }
        self.close_reasoning(&mut events);
        self.close_text(&mut events);
        self.finish_emitted = true;
        let raw = self
            .raw_finish_reason
            .clone()
            .unwrap_or_else(|| "STOP".to_string());
        let finish_reason = finish_for_google(Some(&raw), self.saw_tool_call);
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

impl Default for GoogleGenerativeParser {
    fn default() -> Self {
        Self::new()
    }
}
