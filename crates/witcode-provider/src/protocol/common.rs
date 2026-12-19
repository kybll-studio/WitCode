//! Shared helpers for the five protocol request builders and parsers.

use std::collections::BTreeMap;

use serde_json::Value;

type JsonObject = serde_json::Map<String, Value>;

use crate::config::ModelConfig;
use crate::error::{
    classify_provider_business_failure, extract_provider_details_from_body,
    read_provider_business_failure_from_body, LlmError, ProviderBusinessFailure,
};
use crate::option_map::{CompiledModelOptionMaps, ModelOptionValues};
use crate::types::{
    ContentBlock, MessageContent, ModelInputMessage, ModelToolChoice, ModelToolChoiceMode,
};

/// Validate effective model options against the model's option specs, the way
/// upstream `ExecutableModel.prepareRequest` validates before execution.
pub(crate) fn validate_options(
    model_config: &ModelConfig,
    reasoning_level: Option<&str>,
    max_output_tokens: Option<u32>,
) -> Result<(String, u64), LlmError> {
    let specs = model_config.option_specs.as_ref().ok_or_else(|| {
        LlmError::invalid_model_request(
            "Model option specs are missing; reasoningLevel/maxOutputTokens cannot be applied.",
        )
    })?;
    let reasoning_spec = specs.reasoning_level.as_ref().ok_or_else(|| {
        LlmError::invalid_model_request("Model reasoningLevel option spec is missing.")
    })?;
    let max_spec = specs.max_output_tokens.as_ref().ok_or_else(|| {
        LlmError::invalid_model_request("Model maxOutputTokens option spec is missing.")
    })?;
    let level = reasoning_level
        .map(str::trim)
        .filter(|level| !level.is_empty())
        .ok_or_else(|| {
            LlmError::invalid_model_request("reasoningLevel is required for this model.")
        })?;
    let values = reasoning_spec.values_slice();
    if !values.iter().any(|value| value == level) {
        return Err(LlmError::invalid_model_request(format!(
            "reasoningLevel `{level}` is not supported by the model."
        )));
    }
    let max_tokens = max_output_tokens.ok_or_else(|| {
        LlmError::invalid_model_request("maxOutputTokens is required for this model.")
    })?;
    let max_limit = max_spec.max.ok_or_else(|| {
        LlmError::invalid_model_request("Model maxOutputTokens limit is missing.")
    })?;
    let max_tokens = u64::from(max_tokens);
    if max_tokens == 0 || max_tokens > max_limit {
        return Err(LlmError::invalid_model_request(format!(
            "maxOutputTokens {max_tokens} is outside the model option range (1..={max_limit})."
        )));
    }
    Ok((level.to_string(), max_tokens))
}

/// Compile and apply both model option maps to a base body in upstream order.
pub(crate) fn apply_option_maps(
    base: JsonObject,
    model_config: &ModelConfig,
    reasoning_level: &str,
    max_output_tokens: u64,
) -> Result<JsonObject, LlmError> {
    let specs = model_config
        .option_specs
        .as_ref()
        .ok_or_else(|| LlmError::invalid_model_request("Model option specs are missing."))?;
    let reasoning = specs.reasoning_level.as_ref().ok_or_else(|| {
        LlmError::invalid_model_request("Model reasoningLevel option spec is missing.")
    })?;
    let max_spec = specs.max_output_tokens.as_ref().ok_or_else(|| {
        LlmError::invalid_model_request("Model maxOutputTokens option spec is missing.")
    })?;
    let reasoning_map = reasoning
        .map
        .as_deref()
        .ok_or_else(|| LlmError::invalid_model_request("reasoningLevel.map is missing."))?;
    let max_map = max_spec
        .map
        .as_deref()
        .ok_or_else(|| LlmError::invalid_model_request("maxOutputTokens.map is missing."))?;
    let maps = CompiledModelOptionMaps::compile(reasoning_map, max_map).map_err(|error| {
        LlmError::invalid_model_request(format!("Invalid model option map: {error}"))
    })?;
    maps.apply(
        &base,
        &ModelOptionValues {
            reasoning_level: reasoning_level.to_string(),
            max_output_tokens,
        },
    )
    .map_err(|error| LlmError::invalid_model_request(error.to_string()))
}

/// Whether the reasoning option map writes an object-valued `reasoning` field
/// (used to add `include: ["reasoning.encrypted_content"]` for Responses).
pub(crate) fn reasoning_map_writes_object(
    model_config: &ModelConfig,
    reasoning_level: &str,
) -> Result<bool, LlmError> {
    let specs = model_config
        .option_specs
        .as_ref()
        .ok_or_else(|| LlmError::invalid_model_request("Model option specs are missing."))?;
    let reasoning = specs.reasoning_level.as_ref().ok_or_else(|| {
        LlmError::invalid_model_request("Model reasoningLevel option spec is missing.")
    })?;
    let reasoning_map = reasoning
        .map
        .as_deref()
        .ok_or_else(|| LlmError::invalid_model_request("reasoningLevel.map is missing."))?;
    let maps = CompiledModelOptionMaps::compile(reasoning_map, "{}").map_err(|error| {
        LlmError::invalid_model_request(format!("Invalid model option map: {error}"))
    })?;
    let patch = maps
        .reasoning_level_patch(reasoning_level)
        .map_err(|error| {
            LlmError::invalid_model_request(format!("Invalid model option map: {error}"))
        })?;
    Ok(matches!(patch.get("reasoning"), Some(Value::Object(_))))
}

/// Validate request capability declarations before serialization.
pub(crate) fn validate_request_capabilities(
    ctx: &crate::protocol::RequestContext,
    request: &crate::types::ChatRequest,
) -> Result<(), LlmError> {
    let Some(properties) = ctx.model_config.properties.as_ref() else {
        return Ok(());
    };
    if !request.tools.is_empty() && properties.supports_tool_call == Some(false) {
        return Err(LlmError::invalid_model_request(
            "Model does not support tool calls.",
        ));
    }
    if request.response_json_schema.is_some()
        && properties.supports_json_schema_output == Some(false)
    {
        return Err(LlmError::invalid_model_request(
            "Model does not support structured output.",
        ));
    }
    let supports_image = properties
        .input_format
        .as_ref()
        .and_then(|format| format.supports_image);
    let supports_pdf = properties
        .input_format
        .as_ref()
        .and_then(|format| format.supports_pdf);
    let supports_video = properties
        .input_format
        .as_ref()
        .and_then(|format| format.supports_video);
    for message in &request.messages {
        if let MessageContent::Blocks(blocks) = &message.content {
            for block in blocks {
                match block {
                    ContentBlock::Image { .. } if supports_image == Some(false) => {
                        return Err(LlmError::invalid_model_request(
                            "Model does not support image input.",
                        ));
                    }
                    ContentBlock::File { media_type, .. }
                        if media_type.eq_ignore_ascii_case("application/pdf")
                            && supports_pdf == Some(false) =>
                    {
                        return Err(LlmError::invalid_model_request(
                            "Model does not support PDF input.",
                        ));
                    }
                    ContentBlock::File { media_type, .. }
                    | ContentBlock::Video { media_type, .. }
                        if media_type.to_ascii_lowercase().starts_with("video/")
                            && supports_video == Some(false) =>
                    {
                        return Err(LlmError::invalid_model_request(
                            "Model does not support video input.",
                        ));
                    }
                    _ => {}
                }
            }
        }
    }
    Ok(())
}

/// Insert a header replacing any existing key that matches case-insensitively.
pub(crate) fn set_header(headers: &mut BTreeMap<String, String>, name: &str, value: &str) {
    let lower = name.to_ascii_lowercase();
    if let Some(existing) = headers
        .keys()
        .find(|key| key.to_ascii_lowercase() == lower)
        .cloned()
    {
        headers.remove(&existing);
    }
    headers.insert(name.to_string(), value.to_string());
}

pub(crate) fn has_header(headers: &BTreeMap<String, String>, name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    headers.keys().any(|key| key.to_ascii_lowercase() == lower)
}

pub(crate) fn overlay_custom_headers(
    headers: &mut BTreeMap<String, String>,
    custom: &BTreeMap<String, String>,
) {
    for (name, value) in custom {
        set_header(headers, name, value);
    }
}

/// Build a protocol error from an SSE error payload (`event: error` frames,
/// Anthropic error events, Responses failed events, Google/OpenCode error
/// bodies). Keeps the provider message visible and classifies retryability
/// through the shared business-code mapping.
pub(crate) fn error_from_sse_payload(payload: &Value) -> LlmError {
    if let Some(failure) = read_provider_business_failure_from_body(payload) {
        let status = failure.status_code.or_else(|| {
            failure
                .provider_code
                .as_deref()
                .and_then(crate::error::provider_code_to_status)
        });
        let mut error = classify_provider_business_failure(&failure, status, None);
        error = error.with_provider_details(extract_provider_details_from_body(payload));
        return error;
    }
    let details = extract_provider_details_from_body(payload);
    let error_obj = payload.get("error").and_then(Value::as_object);
    let provider_type = error_obj
        .and_then(|error| error.get("type"))
        .or_else(|| error_obj.and_then(|error| error.get("status")))
        .or_else(|| payload.get("status"))
        .and_then(Value::as_str);
    let provider_code = error_obj
        .and_then(|error| error.get("code"))
        .or_else(|| payload.get("code"))
        .and_then(|code| match code {
            Value::String(text) => Some(text.clone()),
            Value::Number(number) => Some(number.to_string()),
            _ => None,
        })
        .or_else(|| {
            provider_type
                .filter(|kind| *kind != "error")
                .map(str::to_string)
        })
        .or_else(|| {
            payload
                .get("type")
                .and_then(Value::as_str)
                .filter(|kind| *kind != "error")
                .map(str::to_string)
        });
    let failure = ProviderBusinessFailure {
        provider_code: provider_code.clone(),
        provider_message: details.provider_error_message.clone(),
        provider_request_id: details.provider_request_id.clone(),
        response_body_summary: payload.clone(),
        status_code: provider_code
            .as_deref()
            .and_then(crate::error::provider_code_to_status),
    };
    let mut error = classify_provider_business_failure(&failure, failure.status_code, None);
    error = error.with_provider_details(details);
    if error.provider_message.is_none() {
        let fallback = error_obj
            .and_then(|error| error.get("message"))
            .or_else(|| payload.get("message"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|message| !message.is_empty())
            .map(str::to_string);
        if let Some(message) = fallback {
            error.provider_message = Some(message.clone());
            error.message = message;
        }
    }
    error.source = Some("provider".to_string());
    error
}

/// Extract an error message from a failed stream payload without classifying.
pub(crate) fn sse_error_payload(payload: &Value) -> bool {
    let event_type = payload.get("type").and_then(Value::as_str);
    let event_name = payload.get("event_type").and_then(Value::as_str);
    event_type == Some("error")
        || event_name == Some("error")
        || event_name == Some("interaction.failed")
        || matches!(event_type, Some("response.failed"))
        || payload.get("error").is_some()
}

/// Build the protocol-neutral `LlmError` for a malformed model response.
pub(crate) fn malformed(detail: &str) -> LlmError {
    LlmError::invalid_model_response(format!("Model returned an invalid response: {detail}"))
}

pub(crate) fn missing_field(field: &str) -> LlmError {
    LlmError::invalid_model_response(format!(
        "Model returned an invalid response: missing `{field}`."
    ))
}

pub(crate) fn invalid_request(message: impl Into<String>) -> LlmError {
    LlmError::invalid_model_request(message)
}

/// Map protocol finish reasons to the upstream normalized values.
pub(crate) fn normalize_finish_reason(raw: Option<&str>, protocol: &str) -> String {
    let Some(raw) = raw else {
        return "other".to_string();
    };
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return "other".to_string();
    }
    let lower = trimmed.to_ascii_lowercase();
    let mapped = match protocol {
        "anthropic" => match lower.as_str() {
            "end_turn" | "stop_sequence" | "stop" => "stop",
            "max_tokens" | "length" => "length",
            "tool_use" | "tool_calls" => "tool-calls",
            "refusal" | "content_filter" => "content-filter",
            _ => "other",
        },
        "openai-chat" => match lower.as_str() {
            "stop" => "stop",
            "length" => "length",
            "tool_calls" | "function_call" => "tool-calls",
            "content_filter" => "content-filter",
            _ => "other",
        },
        "openai-responses" => match lower.as_str() {
            "stop" | "completed" => "stop",
            "length" | "max_output_tokens" => "length",
            "tool_calls" | "tool-calls" | "requires_action" => "tool-calls",
            "content_filter" | "content-filter" => "content-filter",
            _ => "other",
        },
        "google" => match lower.as_str() {
            "stop" => "stop",
            "max_tokens" => "length",
            "tool_calls" | "tool-calls" => "tool-calls",
            "safety" | "recitation" | "blocklist" | "prohibited_content" | "spii"
            | "image_safety" | "content_filter" => "content-filter",
            _ => "other",
        },
        _ => match lower.as_str() {
            "stop" | "end_turn" | "completed" => "stop",
            "length" | "max_tokens" | "max_output_tokens" => "length",
            "tool_calls" | "tool-calls" | "function_call" | "tool_use" | "requires_action" => {
                "tool-calls"
            }
            "content_filter" | "content-filter" | "refusal" => "content-filter",
            _ => "other",
        },
    };
    mapped.to_string()
}

pub(crate) fn model_message_text(content: &MessageContent) -> String {
    crate::types::model_message_content_to_text(content)
}

pub(crate) fn require_tool_message_fields(
    message: &ModelInputMessage,
) -> Result<(String, String), LlmError> {
    let id = message
        .tool_call_id
        .as_deref()
        .filter(|id| !id.is_empty())
        .ok_or_else(|| invalid_request("Tool model messages require toolCallId and toolName"))?;
    let name = message
        .tool_name
        .as_deref()
        .ok_or_else(|| invalid_request("Tool model messages require toolCallId and toolName"))?;
    Ok((id.to_string(), name.to_string()))
}

/// Serialize a model tool-call input value into the OpenAI `arguments`
/// JSON-string form (`null` becomes `{}`).
pub(crate) fn tool_input_arguments_string(input: &Value) -> String {
    match input {
        Value::Null => "{}".to_string(),
        other => serde_json::to_string(other).unwrap_or_else(|_| "{}".to_string()),
    }
}

/// Normalize a tool-call input value for Google's `args`/`arguments` object
/// form: string JSON is parsed when valid, null becomes `{}`.
pub(crate) fn tool_input_object(input: &Value) -> Value {
    match input {
        Value::Null => Value::Object(JsonObject::new()),
        Value::String(text) => serde_json::from_str::<Value>(text)
            .ok()
            .filter(|value| !value.is_null())
            .unwrap_or_else(|| Value::Object(JsonObject::new())),
        other => other.clone(),
    }
}

pub(crate) fn tool_choice_openai_string(choice: &ModelToolChoice) -> Value {
    match choice {
        ModelToolChoice::Mode(ModelToolChoiceMode::Auto) => Value::String("auto".into()),
        ModelToolChoice::Mode(ModelToolChoiceMode::None) => Value::String("none".into()),
        ModelToolChoice::Mode(ModelToolChoiceMode::Required) => Value::String("required".into()),
        ModelToolChoice::Specific(specific) => {
            serde_json::json!({"type":"function","function":{"name":specific.tool_name}})
        }
    }
}

/// Extract a Google signature (`thoughtSignature` or `signature`) from a
/// provider options/replay/metadata JSON value, accepting both namespaced
/// (`{"google":{...}}`) and flat legacy shapes.
pub(crate) fn extract_google_signature(value: Option<&Value>) -> Option<String> {
    let value = value?;
    let google = value.get("google").unwrap_or(value);
    for key in ["thoughtSignature", "signature"] {
        if let Some(signature) = google
            .get(key)
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|signature| !signature.is_empty())
        {
            return Some(signature.to_string());
        }
    }
    None
}

pub(crate) fn extract_google_signature_keyed(value: Option<&Value>) -> Option<(String, String)> {
    let value = value?;
    let google = value.get("google").unwrap_or(value);
    for key in ["thoughtSignature", "signature"] {
        if let Some(signature) = google
            .get(key)
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|signature| !signature.is_empty())
        {
            return Some((key.to_string(), signature.to_string()));
        }
    }
    None
}

/// Normalize internal session-id prefixes for network attribution headers
/// (strip `sess_` then `subagent_agent_`; keep the original when stripping
/// would leave an empty value).
pub(crate) fn normalize_session_header_value(session_id: &str) -> String {
    let mut value = session_id;
    for prefix in ["sess_", "subagent_agent_"] {
        if let Some(stripped) = value.strip_prefix(prefix) {
            if !stripped.is_empty() {
                value = stripped;
            }
        }
    }
    if value.is_empty() {
        session_id.to_string()
    } else {
        value.to_string()
    }
}

/// Whether `base_url` is an OpenCode Go endpoint (host is `opencode.ai` or a
/// subdomain, path is `/zen/go/v1` or starts with `/inference/go/`).
pub(crate) fn is_opencode_go_base_url(base_url: &str) -> bool {
    let Ok(url) = url::Url::parse(base_url.trim()) else {
        return false;
    };
    let Some(host) = url.host_str().map(str::to_ascii_lowercase) else {
        return false;
    };
    let host_matches = host == "opencode.ai" || host.ends_with(".opencode.ai");
    let path = url.path().trim_end_matches('/').to_ascii_lowercase();
    let path_matches = path == "/zen/go/v1" || format!("{path}/").starts_with("/inference/go/");
    host_matches && path_matches
}

/// Add the attempt attribution headers used by upstream requests
/// (`x-request-id`, `x-witcode-trace-id`, `x-session-id`, and the OpenCode Go
/// `x-opencode-session` header). Overrides static headers of the same name.
pub(crate) fn apply_attribution_headers(
    ctx: &crate::protocol::RequestContext,
    headers: &mut BTreeMap<String, String>,
) {
    if let Some(request_id) = ctx.request_id.as_deref().filter(|id| !id.is_empty()) {
        set_header(headers, "x-request-id", request_id);
    }
    if let Some(trace_id) = ctx.trace_id.as_deref().filter(|id| !id.is_empty()) {
        set_header(headers, "x-witcode-trace-id", trace_id);
    }
    if let Some(session_id) = ctx.session_id.as_deref().filter(|id| !id.is_empty()) {
        let normalized = normalize_session_header_value(session_id);
        set_header(headers, "x-session-id", &normalized);
        if is_opencode_go_base_url(&ctx.base_url) {
            set_header(headers, "x-opencode-session", &normalized);
        }
    }
}

/// Append a protocol path to a base URL after trimming trailing slashes.
pub(crate) fn join_base_url(base_url: &str, suffix: &str) -> Result<String, LlmError> {
    let trimmed = base_url.trim().trim_end_matches('/');
    if trimmed.is_empty() {
        return Err(LlmError::invalid_model_request(
            "Provider baseUrl is missing.",
        ));
    }
    Ok(format!("{trimmed}{suffix}"))
}
