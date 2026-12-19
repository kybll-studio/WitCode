//! Model trajectory reader (`~/.witcode/cli/{debug,rollout}/model-io-*.jsonl`),
//! mirroring upstream `witcode-agent/modelTrajectory.ts`.

use std::collections::HashSet;
use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};

use chrono::DateTime;
use serde_json::{json, Map, Value as Json};
use witcode_storage::paths::{WitcodePaths, DATA_ROOT_DIR_NAME};

const DEFAULT_TRAJECTORY_LIMIT: usize = 200;
const MAX_TRAJECTORY_READ_BYTES: u64 = 32 * 1024 * 1024;
const SESSION_TITLE_PROMPT_PREFIX: &str = "Generate a concise title for this coding session.";

pub(crate) fn resolve_model_io_dirs(paths: &WitcodePaths) -> Vec<PathBuf> {
    let mut roots: Vec<PathBuf> = Vec::new();
    let home_root = paths.os_home_dir().join(DATA_ROOT_DIR_NAME).join("cli");
    let data_root = paths.data_root_dir().join("cli");
    for root in [home_root, data_root] {
        if !roots.contains(&root) {
            roots.push(root);
        }
    }
    let mut dirs = Vec::new();
    for root in roots {
        for sub in ["debug", "rollout"] {
            let dir = root.join(sub);
            if !dirs.contains(&dir) {
                dirs.push(dir);
            }
        }
    }
    dirs
}

pub(crate) fn sanitize_session_segment(value: &str) -> String {
    let mut out = String::new();
    let mut last_dash = false;
    for ch in value.chars() {
        if ch.is_ascii_alphanumeric() || ch == '_' || ch == '-' {
            out.push(ch);
            last_dash = false;
        } else if !last_dash {
            out.push('-');
            last_dash = true;
        }
    }
    let trimmed = out.trim_matches('-');
    trimmed.chars().take(80).collect()
}

struct TailRead {
    text: String,
    truncated: bool,
}

fn read_trajectory_file_tail(file_path: &Path) -> Result<TailRead, String> {
    let mut file = File::open(file_path).map_err(|error| error.to_string())?;
    let size = file.metadata().map_err(|error| error.to_string())?.len();
    let start = size.saturating_sub(MAX_TRAJECTORY_READ_BYTES);
    file.seek(SeekFrom::Start(start))
        .map_err(|error| error.to_string())?;
    let mut buffer = Vec::with_capacity((size - start) as usize);
    file.read_to_end(&mut buffer)
        .map_err(|error| error.to_string())?;
    let mut text = String::from_utf8_lossy(&buffer).to_string();
    if start > 0 {
        match text.find('\n') {
            Some(index) => {
                text = text[index + 1..].to_string();
            }
            None => text.clear(),
        }
    }
    Ok(TailRead {
        text,
        truncated: start > 0,
    })
}

fn as_string(value: Option<&Json>) -> Option<String> {
    value.and_then(Json::as_str).map(str::to_string)
}

fn as_number(value: Option<&Json>) -> Option<f64> {
    value
        .and_then(Json::as_f64)
        .filter(|value| value.is_finite())
}

fn as_non_negative_integer(value: Option<&Json>) -> Option<usize> {
    let value = value?.as_f64()?;
    if value.is_finite() && value.fract() == 0.0 && value >= 0.0 {
        Some(value as usize)
    } else {
        None
    }
}

fn as_string_array(value: Option<&Json>) -> Vec<String> {
    value
        .and_then(Json::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(|item| item.as_str().map(str::to_string))
                .collect()
        })
        .unwrap_or_default()
}

fn to_time(value: Option<String>) -> i64 {
    let Some(value) = value.filter(|value| !value.is_empty()) else {
        return 0;
    };
    if let Ok(parsed) = DateTime::parse_from_rfc3339(&value) {
        return parsed.timestamp_millis();
    }
    for format in ["%Y-%m-%dT%H:%M:%S%.f", "%Y-%m-%d %H:%M:%S"] {
        if let Ok(naive) = chrono::NaiveDateTime::parse_from_str(&value, format) {
            return naive.and_utc().timestamp_millis();
        }
    }
    0
}

fn json_number(value: f64) -> Json {
    serde_json::Number::from_f64(value)
        .map(Json::Number)
        .unwrap_or(Json::Null)
}

fn clone_record_with_request(
    record: &Map<String, Json>,
    request: Map<String, Json>,
) -> Map<String, Json> {
    let mut next = record.clone();
    next.insert("request".to_string(), Json::Object(request));
    next
}

fn expand_model_io_record(
    record: &Map<String, Json>,
    previous_record: Option<&Map<String, Json>>,
) -> Map<String, Json> {
    let Some(request) = record.get("request").and_then(Json::as_object) else {
        return record.clone();
    };
    let previous_request = previous_record
        .and_then(|previous| previous.get("request"))
        .and_then(Json::as_object);
    let expanded_request = expand_model_io_request(request, previous_request);
    clone_record_with_request(record, expanded_request)
}

fn expand_model_io_request(
    request: &Map<String, Json>,
    previous_request: Option<&Map<String, Json>>,
) -> Map<String, Json> {
    let mut next = request.clone();
    expand_message_collection(
        &mut next,
        previous_request,
        "messages",
        "messagesKind",
        "messageOffset",
        None,
    );
    expand_message_collection(
        &mut next,
        previous_request,
        "sdkMessages",
        "sdkMessagesKind",
        "sdkMessageOffset",
        None,
    );
    if let Some(body) = next.get("body").and_then(Json::as_object).cloned() {
        let mut next_body = body;
        let previous_body = previous_request
            .and_then(|previous| previous.get("body"))
            .and_then(Json::as_object);
        let metadata = next.clone();
        expand_message_collection(
            &mut next_body,
            previous_body,
            "messages",
            "bodyMessagesKind",
            "bodyMessageOffset",
            Some(&metadata),
        );
        next.insert("body".to_string(), Json::Object(next_body));
    }
    next
}

fn expand_message_collection(
    target: &mut Map<String, Json>,
    previous: Option<&Map<String, Json>>,
    collection_key: &str,
    kind_key: &str,
    offset_key: &str,
    metadata_source: Option<&Map<String, Json>>,
) {
    let metadata = metadata_source.unwrap_or(target);
    if metadata.get(kind_key).and_then(Json::as_str) == Some("tail") {
        return;
    }
    if metadata.get(kind_key).and_then(Json::as_str) != Some("delta") {
        return;
    }
    let Some(delta_messages) = target.get(collection_key).and_then(Json::as_array).cloned() else {
        return;
    };
    let Some(previous_messages) = previous
        .and_then(|previous| previous.get(collection_key))
        .and_then(Json::as_array)
        .cloned()
    else {
        return;
    };
    let Some(offset) = as_non_negative_integer(metadata.get(offset_key)) else {
        return;
    };
    let take = offset.min(previous_messages.len());
    let mut merged: Vec<Json> = previous_messages[..take].to_vec();
    merged.extend(delta_messages);
    target.insert(collection_key.to_string(), Json::Array(merged));
}

fn expand_model_io_delta_records(records: Vec<Map<String, Json>>) -> Vec<Map<String, Json>> {
    let mut expanded: Vec<Map<String, Json>> = Vec::with_capacity(records.len());
    let mut previous: Option<Map<String, Json>> = None;
    for record in records {
        let next = expand_model_io_record(&record, previous.as_ref());
        expanded.push(next.clone());
        previous = Some(next);
    }
    expanded
}

fn infer_query_source_from_request(request: Option<&Map<String, Json>>) -> Option<String> {
    let messages = request?.get("messages")?.as_array()?;
    let first = messages.first()?.as_object()?;
    if first.get("role").and_then(Json::as_str) != Some("system") {
        return None;
    }
    let content = first.get("content").and_then(Json::as_str)?;
    if content.starts_with(SESSION_TITLE_PROMPT_PREFIX) {
        Some("session_title".to_string())
    } else {
        None
    }
}

fn classify_call_source(query_source: Option<&str>, model_role: Option<&str>) -> Json {
    if query_source == Some("main_turn") {
        return json!({ "kind": "main", "querySource": "main_turn" });
    }
    if query_source == Some("subagent") {
        return json!({ "kind": "subagent", "querySource": "subagent" });
    }
    if query_source == Some("compact") || model_role == Some("compact") {
        let mut map = Map::new();
        map.insert("kind".to_string(), Json::String("compact".to_string()));
        if let Some(source) = query_source {
            map.insert("querySource".to_string(), Json::String(source.to_string()));
        }
        return Json::Object(map);
    }
    if let Some(source) = query_source {
        return json!({ "kind": "sidecar", "querySource": source });
    }
    if model_role == Some("subagent") {
        return json!({ "kind": "subagent" });
    }
    json!({ "kind": "main" })
}

fn try_parse_json(value: &str, is_error: bool) -> Json {
    if is_error {
        return json!({ "type": "error-text", "value": value });
    }
    serde_json::from_str::<Json>(value).unwrap_or_else(|_| Json::String(value.to_string()))
}

fn map_part(raw_part: &Json, message_tool: Option<&MessageTool>) -> Json {
    let Some(part) = raw_part.as_object() else {
        return json!({ "kind": "unknown", "raw": raw_part });
    };
    match part.get("type").and_then(Json::as_str) {
        Some("text") => json!({
            "kind": "text",
            "text": as_string(part.get("text")).unwrap_or_default(),
        }),
        Some("reasoning") => json!({
            "kind": "reasoning",
            "text": as_string(part.get("text")).unwrap_or_default(),
        }),
        Some("tool-call") => {
            let mut mapped = Map::new();
            mapped.insert("kind".to_string(), Json::String("tool-call".to_string()));
            if let Some(id) = as_string(part.get("toolCallId")) {
                mapped.insert("toolCallId".to_string(), Json::String(id));
            }
            mapped.insert(
                "toolName".to_string(),
                Json::String(as_string(part.get("toolName")).unwrap_or_else(|| "tool".to_string())),
            );
            if let Some(input) = part
                .get("input")
                .filter(|value| !value.is_null())
                .or_else(|| part.get("args").filter(|value| !value.is_null()))
            {
                mapped.insert("input".to_string(), input.clone());
            }
            Json::Object(mapped)
        }
        Some("tool-result") => {
            let mut mapped = Map::new();
            mapped.insert("kind".to_string(), Json::String("tool-result".to_string()));
            let tool_call_id = as_string(part.get("toolCallId"))
                .or_else(|| message_tool.and_then(|tool| tool.tool_call_id.clone()));
            if let Some(id) = tool_call_id {
                mapped.insert("toolCallId".to_string(), Json::String(id));
            }
            let tool_name = as_string(part.get("toolName"))
                .or_else(|| message_tool.and_then(|tool| tool.tool_name.clone()));
            if let Some(name) = tool_name {
                mapped.insert("toolName".to_string(), Json::String(name));
            }
            if let Some(output) = part
                .get("output")
                .filter(|value| !value.is_null())
                .or_else(|| part.get("result").filter(|value| !value.is_null()))
            {
                mapped.insert("output".to_string(), output.clone());
            }
            Json::Object(mapped)
        }
        Some("image") | Some("file") => {
            let mut mapped = Map::new();
            mapped.insert("kind".to_string(), Json::String("image".to_string()));
            if let Some(media_type) = as_string(part.get("mediaType")) {
                mapped.insert("mediaType".to_string(), Json::String(media_type));
            }
            Json::Object(mapped)
        }
        _ => json!({ "kind": "unknown", "raw": raw_part }),
    }
}

struct MessageTool {
    tool_call_id: Option<String>,
    tool_name: Option<String>,
    is_error: bool,
}

fn map_content(
    content: Option<&Json>,
    role: &str,
    message_tool: Option<&MessageTool>,
) -> Vec<Json> {
    match content {
        Some(Json::String(text)) => {
            if text.is_empty() {
                return Vec::new();
            }
            if role == "tool" {
                let is_error = message_tool.map(|tool| tool.is_error).unwrap_or(false);
                let mut mapped = Map::new();
                mapped.insert("kind".to_string(), Json::String("tool-result".to_string()));
                if let Some(id) = message_tool.and_then(|tool| tool.tool_call_id.clone()) {
                    mapped.insert("toolCallId".to_string(), Json::String(id));
                }
                if let Some(name) = message_tool.and_then(|tool| tool.tool_name.clone()) {
                    mapped.insert("toolName".to_string(), Json::String(name));
                }
                mapped.insert("output".to_string(), try_parse_json(text, is_error));
                return vec![Json::Object(mapped)];
            }
            vec![json!({ "kind": "text", "text": text })]
        }
        Some(Json::Array(items)) => {
            let tool = if role == "tool" { message_tool } else { None };
            items.iter().map(|item| map_part(item, tool)).collect()
        }
        _ => Vec::new(),
    }
}

fn map_messages(value: Option<&Json>) -> Vec<Json> {
    let Some(items) = value.and_then(Json::as_array) else {
        return Vec::new();
    };
    items
        .iter()
        .map(|entry| {
            let message = entry.as_object();
            let role = message
                .and_then(|message| as_string(message.get("role")))
                .unwrap_or_else(|| "unknown".to_string());
            let message_tool = message.map(|message| MessageTool {
                tool_call_id: as_string(message.get("toolCallId"))
                    .or_else(|| as_string(message.get("tool_call_id")))
                    .or_else(|| as_string(message.get("tool_use_id"))),
                tool_name: as_string(message.get("toolName"))
                    .or_else(|| as_string(message.get("name"))),
                is_error: message.get("isError").and_then(Json::as_bool) == Some(true)
                    || message.get("is_error").and_then(Json::as_bool) == Some(true),
            });
            let parts = map_content(
                message.and_then(|message| message.get("content")),
                &role,
                message_tool.as_ref(),
            );
            json!({ "role": role, "parts": Json::Array(parts) })
        })
        .collect()
}

fn map_response_tool_call(raw_tool_call: &Json) -> Json {
    let Some(tool_call) = raw_tool_call.as_object() else {
        return json!({ "kind": "unknown", "raw": raw_tool_call });
    };
    let mut mapped = Map::new();
    mapped.insert("kind".to_string(), Json::String("tool-call".to_string()));
    if let Some(id) =
        as_string(tool_call.get("id")).or_else(|| as_string(tool_call.get("toolCallId")))
    {
        mapped.insert("toolCallId".to_string(), Json::String(id));
    }
    mapped.insert(
        "toolName".to_string(),
        Json::String(
            as_string(tool_call.get("name"))
                .or_else(|| as_string(tool_call.get("toolName")))
                .unwrap_or_else(|| "tool".to_string()),
        ),
    );
    if let Some(input) = tool_call
        .get("input")
        .filter(|value| !value.is_null())
        .or_else(|| tool_call.get("args").filter(|value| !value.is_null()))
    {
        mapped.insert("input".to_string(), input.clone());
    }
    Json::Object(mapped)
}

fn map_usage(value: Option<&Json>) -> Option<Json> {
    let usage = value?.as_object()?;
    let mut mapped = Map::new();
    for (key, source_key) in [
        ("inputTokens", "inputTokens"),
        ("outputTokens", "outputTokens"),
        ("totalTokens", "totalTokens"),
        ("cacheReadTokens", "cacheReadTokens"),
        ("reasoningTokens", "reasoningTokens"),
    ] {
        if let Some(number) = as_number(usage.get(source_key)) {
            mapped.insert(key.to_string(), json_number(number));
        }
    }
    Some(Json::Object(mapped))
}

fn map_record(record: &Map<String, Json>) -> Json {
    let request = record.get("request").and_then(Json::as_object);
    let response = record.get("response").and_then(Json::as_object);
    let model = record.get("model").and_then(Json::as_object);
    let error = record.get("error").and_then(Json::as_object);
    let query_source =
        as_string(record.get("querySource")).or_else(|| infer_query_source_from_request(request));
    let model_role = model.and_then(|model| as_string(model.get("role")));

    let mut mapped = Map::new();
    mapped.insert(
        "requestId".to_string(),
        Json::String(as_string(record.get("requestId")).unwrap_or_default()),
    );
    mapped.insert(
        "attempt".to_string(),
        record
            .get("attempt")
            .and_then(|value| value.as_f64())
            .filter(|value| value.is_finite() && value.fract() == 0.0 && *value >= 1.0)
            .map(|value| Json::from(value as i64))
            .unwrap_or_else(|| Json::from(1)),
    );
    mapped.insert(
        "startedAt".to_string(),
        Json::String(as_string(record.get("startedAt")).unwrap_or_default()),
    );
    if let Some(value) = as_string(record.get("completedAt")) {
        mapped.insert("completedAt".to_string(), Json::String(value));
    }
    if let Some(value) = as_number(record.get("durationMs")) {
        mapped.insert("durationMs".to_string(), json_number(value));
    }
    if let Some(value) = as_string(record.get("turnId")) {
        mapped.insert("turnId".to_string(), Json::String(value));
    }
    if let Some(value) = as_string(record.get("traceId")) {
        mapped.insert("traceId".to_string(), Json::String(value));
    }
    mapped.insert(
        "callSource".to_string(),
        classify_call_source(query_source.as_deref(), model_role.as_deref()),
    );
    let mut model_map = Map::new();
    if let Some(model) = model {
        if let Some(value) = as_string(model.get("modelId")) {
            model_map.insert("modelId".to_string(), Json::String(value));
        }
        if let Some(value) = as_string(model.get("providerId")) {
            model_map.insert("providerId".to_string(), Json::String(value));
        }
        if let Some(value) = as_string(model.get("role")) {
            model_map.insert("role".to_string(), Json::String(value));
        }
        if let Some(value) = as_string(model.get("source")) {
            model_map.insert("source".to_string(), Json::String(value));
        }
    }
    mapped.insert("model".to_string(), Json::Object(model_map));
    mapped.insert(
        "request".to_string(),
        json!({
            "messages": Json::Array(map_messages(request.and_then(|request| request.get("messages")))),
            "toolNames": Json::Array(
                as_string_array(request.and_then(|request| request.get("toolNames")))
                    .into_iter()
                    .map(Json::String)
                    .collect::<Vec<_>>()
            ),
        }),
    );
    if let Some(response) = response {
        let mut response_map = Map::new();
        if let Some(value) = as_string(response.get("finishReason")) {
            response_map.insert("finishReason".to_string(), Json::String(value));
        }
        if let Some(value) = as_string(response.get("text")) {
            response_map.insert("text".to_string(), Json::String(value));
        }
        if let Some(value) = as_string(response.get("reasoningText")) {
            response_map.insert("reasoningText".to_string(), Json::String(value));
        }
        let tool_calls: Vec<Json> = response
            .get("toolCalls")
            .and_then(Json::as_array)
            .map(|items| items.iter().map(map_response_tool_call).collect())
            .unwrap_or_default();
        response_map.insert("toolCalls".to_string(), Json::Array(tool_calls));
        if let Some(usage) = map_usage(response.get("usage")) {
            response_map.insert("usage".to_string(), usage);
        }
        if let Some(value) = as_string(response.get("responseId")) {
            response_map.insert("responseId".to_string(), Json::String(value));
        }
        if let Some(value) = as_string(response.get("modelId")) {
            response_map.insert("modelId".to_string(), Json::String(value));
        }
        mapped.insert("response".to_string(), Json::Object(response_map));
    }
    if let Some(error) = error {
        let message = as_string(error.get("message"));
        let name = as_string(error.get("name"));
        if message.is_some() || name.is_some() {
            let mut error_map = Map::new();
            error_map.insert(
                "name".to_string(),
                Json::String(name.unwrap_or_else(|| "Error".to_string())),
            );
            error_map.insert(
                "message".to_string(),
                Json::String(message.unwrap_or_default()),
            );
            if let Some(stack) = as_string(error.get("stack")) {
                error_map.insert("stack".to_string(), Json::String(stack));
            }
            mapped.insert("error".to_string(), Json::Object(error_map));
        }
    }
    Json::Object(mapped)
}

pub(crate) fn read_model_trajectory(dirs: &[PathBuf], task_id: &str, limit: Option<f64>) -> Json {
    let safe_limit = limit
        .filter(|value| value.is_finite() && *value > 0.0)
        .map(|value| value.trunc() as usize)
        .unwrap_or(DEFAULT_TRAJECTORY_LIMIT)
        .max(1);
    let sanitized = sanitize_session_segment(task_id);
    let file_name = format!(
        "model-io-{}.jsonl",
        if sanitized.is_empty() {
            "no-session"
        } else {
            sanitized.as_str()
        }
    );
    let mut source_files: Vec<String> = Vec::new();
    let mut raw_records: Vec<Map<String, Json>> = Vec::new();
    let mut input_truncated = false;
    let mut seen_dirs: HashSet<PathBuf> = HashSet::new();
    for dir in dirs {
        if !seen_dirs.insert(dir.clone()) {
            continue;
        }
        let Ok(names) = std::fs::read_dir(dir) else {
            continue;
        };
        let exists = names
            .flatten()
            .any(|entry| entry.file_name().to_string_lossy() == file_name);
        if !exists {
            continue;
        }
        let file_path = dir.join(&file_name);
        let Ok(tail) = read_trajectory_file_tail(&file_path) else {
            continue;
        };
        input_truncated |= tail.truncated;
        let mut matched_in_file = false;
        for line in tail.text.split('\n') {
            let trimmed = line.trim();
            if trimmed.is_empty() {
                continue;
            }
            let Ok(parsed) = serde_json::from_str::<Json>(trimmed) else {
                continue;
            };
            let Some(object) = parsed.as_object() else {
                continue;
            };
            if object.get("type").and_then(Json::as_str) != Some("model_io")
                || object.get("sessionId").and_then(Json::as_str) != Some(task_id)
            {
                continue;
            }
            raw_records.push(object.clone());
            matched_in_file = true;
        }
        if matched_in_file {
            source_files.push(file_path.to_string_lossy().to_string());
        }
    }
    raw_records.sort_by(|left, right| {
        let start_diff = to_time(as_string(left.get("startedAt")))
            .cmp(&to_time(as_string(right.get("startedAt"))));
        if start_diff != std::cmp::Ordering::Equal {
            return start_diff;
        }
        let left_id = as_string(left.get("requestId")).unwrap_or_default();
        let right_id = as_string(right.get("requestId")).unwrap_or_default();
        left_id.cmp(&right_id)
    });
    let records: Vec<Json> = expand_model_io_delta_records(raw_records)
        .iter()
        .map(map_record)
        .collect();
    let truncated = input_truncated || records.len() > safe_limit;
    let trimmed: Vec<Json> = if truncated {
        records[records.len() - safe_limit..].to_vec()
    } else {
        records
    };
    json!({
        "taskId": task_id,
        "available": true,
        "records": Json::Array(trimmed),
        "sourceFiles": Json::Array(source_files.into_iter().map(Json::String).collect::<Vec<_>>()),
        "truncated": truncated,
    })
}
