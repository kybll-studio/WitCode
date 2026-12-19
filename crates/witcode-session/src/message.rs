//! Session message storage/mapping and imported-history planning.
//!
//! Messages and parts are persisted in the upstream-compatible SQLite `message`
//! and `part` tables using the core (`MessageInfo` / `MessagePart`) JSON shape.
//! Protocol output (`WitCodeMessageWithParts`) is mapped on read following the
//! upstream `message-mapper.ts` field renames.

use serde_json::{json, Map, Value as Json};
use uuid::Uuid;

use crate::error::invalid_params;
use crate::model::{
    legacy_model_from_selection, message_model_selection, normalize_model_selection,
    selection_reasoning_level, set_selection_reasoning_level,
};

/// Core message with its ordered parts (`info` carries `id` + `sessionID`,
/// each part carries `id` + `sessionID` + `messageID`).
#[derive(Debug, Clone)]
pub(crate) struct CoreMessageWithParts {
    pub info: Json,
    pub parts: Vec<Json>,
}

/// Everything needed to persist imported history for a created session.
#[derive(Debug, Clone)]
pub(crate) struct ImportedHistoryPlan {
    pub title: String,
    pub title_source: String,
    pub created_at: i64,
    pub updated_at: i64,
    pub messages: Vec<CoreMessageWithParts>,
    pub shared_context_entry: Option<(String, Json)>,
}

pub(crate) fn total_parts(messages: &[CoreMessageWithParts]) -> usize {
    messages.iter().map(|message| message.parts.len()).sum()
}

fn zero_tokens() -> Json {
    json!({
        "input": 0,
        "output": 0,
        "reasoning": 0,
        "cache": { "read": 0, "write": 0 }
    })
}

fn json_integer(value: &Json) -> Option<i64> {
    if let Some(integer) = value.as_i64() {
        return Some(integer);
    }
    if let Some(integer) = value.as_u64() {
        return i64::try_from(integer).ok();
    }
    let float = value.as_f64()?;
    if float.is_finite() && float.fract() == 0.0 && float.abs() <= 9_007_199_254_740_991.0 {
        Some(float as i64)
    } else {
        None
    }
}

fn read_optional_timestamp(
    object: &Map<String, Json>,
    key: &str,
    context: &str,
) -> Result<Option<i64>, witcode_rpc::Error> {
    match object.get(key) {
        None | Some(Json::Null) => Ok(None),
        Some(value) => match json_integer(value) {
            Some(number) if number >= 0 => Ok(Some(number)),
            _ => Err(invalid_params(format!(
                "{context}.{key} must be a non-negative integer timestamp"
            ))),
        },
    }
}

/// Plans persistence for a `WitCodeSessionImportHistory` value.
pub(crate) fn plan_imported_history(
    session_id: &str,
    workspace_path: &str,
    imported: &Json,
    model: Option<&Json>,
    mode: &str,
    now: i64,
) -> Result<Option<ImportedHistoryPlan>, witcode_rpc::Error> {
    if imported.is_null() {
        return Ok(None);
    }
    let object = imported
        .as_object()
        .ok_or_else(|| invalid_params("importedHistory must be an object"))?;
    let source = object
        .get("source")
        .and_then(Json::as_str)
        .ok_or_else(|| invalid_params("importedHistory.source must be a string"))?;
    match source {
        "claudeCode" => {
            plan_claude_code_history(session_id, workspace_path, object, model, mode, now)
        }
        "sharedContext" => plan_shared_context_history(session_id, object, model, now).map(Some),
        other => Err(invalid_params(format!(
            "Unsupported importedHistory.source: {other}"
        ))),
    }
}

fn plan_claude_code_history(
    session_id: &str,
    workspace_path: &str,
    object: &Map<String, Json>,
    model: Option<&Json>,
    mode: &str,
    now: i64,
) -> Result<Option<ImportedHistoryPlan>, witcode_rpc::Error> {
    let messages_value = object
        .get("messages")
        .and_then(Json::as_array)
        .ok_or_else(|| invalid_params("importedHistory.messages must be an array"))?;
    if messages_value.is_empty() {
        return Err(invalid_params("importedHistory.messages must not be empty"));
    }
    let mut parsed_messages: Vec<(&str, String, Option<i64>)> =
        Vec::with_capacity(messages_value.len());
    for (index, message) in messages_value.iter().enumerate() {
        let entry = message.as_object().ok_or_else(|| {
            invalid_params(format!(
                "importedHistory.messages[{index}] must be an object"
            ))
        })?;
        let role = entry.get("role").and_then(Json::as_str).ok_or_else(|| {
            invalid_params(format!(
                "importedHistory.messages[{index}].role must be a string"
            ))
        })?;
        if role != "user" && role != "assistant" {
            return Err(invalid_params(format!(
                "importedHistory.messages[{index}].role must be user or assistant"
            )));
        }
        let content = entry.get("content").and_then(Json::as_str).ok_or_else(|| {
            invalid_params(format!(
                "importedHistory.messages[{index}].content must be a string"
            ))
        })?;
        let timestamp = read_optional_timestamp(
            entry,
            "timestamp",
            &format!("importedHistory.messages[{index}]"),
        )?;
        parsed_messages.push((role, content.to_string(), timestamp));
    }
    let created_at = read_optional_timestamp(object, "createdAt", "importedHistory")?
        .or(parsed_messages.iter().find_map(|(_, _, ts)| *ts))
        .unwrap_or(now);
    let updated_at = read_optional_timestamp(object, "updatedAt", "importedHistory")?
        .or_else(|| parsed_messages.iter().rev().find_map(|(_, _, ts)| *ts))
        .unwrap_or(created_at);
    let title = object
        .get("title")
        .and_then(Json::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .unwrap_or("Imported session")
        .to_string();
    let mut messages = Vec::with_capacity(parsed_messages.len());
    let mut last_user_id: Option<String> = None;
    let mut last_timestamp = created_at - 1;
    for (index, (role, content, timestamp)) in parsed_messages.into_iter().enumerate() {
        let raw_timestamp = timestamp.unwrap_or(created_at + index as i64);
        let timestamp = if raw_timestamp > last_timestamp {
            raw_timestamp
        } else {
            last_timestamp + 1
        };
        last_timestamp = timestamp;
        let message_id = format!("msg_{}", Uuid::new_v4());
        let part_id = format!("part_{}", Uuid::new_v4());
        let mut info = Map::new();
        info.insert("id".to_string(), Json::String(message_id.clone()));
        info.insert(
            "sessionID".to_string(),
            Json::String(session_id.to_string()),
        );
        info.insert("role".to_string(), Json::String(role.to_string()));
        info.insert(
            "agent".to_string(),
            Json::String("witcode-agent".to_string()),
        );
        if role == "user" {
            info.insert("time".to_string(), json!({ "created": timestamp }));
            if let Some(selection) = model {
                info.insert("modelSelection".to_string(), selection.clone());
                info.insert("model".to_string(), legacy_model_from_selection(selection));
            }
            info.insert(
                "metadata".to_string(),
                json!({ "migrationSource": "claudeCode" }),
            );
            last_user_id = Some(message_id.clone());
        } else {
            let parent_id = last_user_id
                .clone()
                .unwrap_or_else(|| format!("msg_{}", Uuid::new_v4()));
            info.insert(
                "time".to_string(),
                json!({ "created": timestamp, "completed": timestamp }),
            );
            info.insert("parentID".to_string(), Json::String(parent_id));
            info.insert("mode".to_string(), Json::String(mode.to_string()));
            info.insert(
                "path".to_string(),
                json!({ "cwd": workspace_path, "root": workspace_path }),
            );
            info.insert("cost".to_string(), json!(0));
            info.insert("tokens".to_string(), zero_tokens());
            info.insert("finish".to_string(), Json::String("stop".to_string()));
            if let Some(selection) = model {
                info.insert(
                    "providerId".to_string(),
                    Json::String(
                        selection
                            .get("providerId")
                            .and_then(Json::as_str)
                            .unwrap_or_default()
                            .to_string(),
                    ),
                );
                info.insert(
                    "modelId".to_string(),
                    Json::String(
                        selection
                            .get("modelId")
                            .and_then(Json::as_str)
                            .unwrap_or_default()
                            .to_string(),
                    ),
                );
                if let Some(level) = selection_reasoning_level(selection) {
                    info.insert(
                        "reasoningLevel".to_string(),
                        Json::String(level.to_string()),
                    );
                }
            }
        }
        let part = json!({
            "id": part_id,
            "sessionID": session_id,
            "messageID": message_id,
            "type": "text",
            "text": content,
            "time": { "start": timestamp, "end": timestamp },
            "metadata": { "migrationSource": "claudeCode" }
        });
        messages.push(CoreMessageWithParts {
            info: Json::Object(info),
            parts: vec![part],
        });
    }
    Ok(Some(ImportedHistoryPlan {
        title,
        title_source: "custom".to_string(),
        created_at,
        updated_at: updated_at.max(created_at),
        messages,
        shared_context_entry: None,
    }))
}

fn plan_shared_context_history(
    session_id: &str,
    object: &Map<String, Json>,
    model: Option<&Json>,
    now: i64,
) -> Result<ImportedHistoryPlan, witcode_rpc::Error> {
    let title = object
        .get("title")
        .and_then(Json::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .ok_or_else(|| invalid_params("importedHistory.title must be a non-empty string"))?
        .to_string();
    let markdown = object
        .get("markdown")
        .and_then(Json::as_str)
        .filter(|value| !value.is_empty())
        .ok_or_else(|| invalid_params("importedHistory.markdown must be a non-empty string"))?
        .to_string();
    let provenance = object
        .get("provenance")
        .and_then(Json::as_object)
        .ok_or_else(|| invalid_params("importedHistory.provenance must be an object"))?;
    let share_id = provenance
        .get("shareId")
        .and_then(Json::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .ok_or_else(|| {
            invalid_params("importedHistory.provenance.shareId must be a non-empty string")
        })?
        .to_string();
    let imported_at =
        read_optional_timestamp(object, "createdAt", "importedHistory")?.unwrap_or(now);
    let context_id = provenance
        .get("contextId")
        .and_then(Json::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| format!("legacy-shared-context-{session_id}"));
    let status = provenance
        .get("status")
        .and_then(Json::as_str)
        .unwrap_or("pending")
        .to_string();
    let message_id = format!("msg_{}", Uuid::new_v4());
    let part_id = format!("part_{}", Uuid::new_v4());
    let mut info = Map::new();
    info.insert("id".to_string(), Json::String(message_id.clone()));
    info.insert(
        "sessionID".to_string(),
        Json::String(session_id.to_string()),
    );
    info.insert("role".to_string(), Json::String("user".to_string()));
    info.insert("time".to_string(), json!({ "created": imported_at }));
    info.insert(
        "agent".to_string(),
        Json::String("witcode-agent".to_string()),
    );
    if let Some(selection) = model {
        info.insert("modelSelection".to_string(), selection.clone());
        info.insert("model".to_string(), legacy_model_from_selection(selection));
    }
    info.insert("synthetic".to_string(), Json::Bool(true));
    info.insert(
        "source".to_string(),
        Json::String("shared_context".to_string()),
    );
    info.insert(
        "visibility".to_string(),
        Json::String("model-only".to_string()),
    );
    info.insert(
        "semantics".to_string(),
        json!({
            "origin": "import",
            "kind": "shared_context",
            "source": "conversation_share",
            "uiVisibility": "hidden",
            "providerVisibility": "visible",
            "transcriptVisibility": "visible"
        }),
    );
    info.insert(
        "metadata".to_string(),
        json!({
            "shareId": share_id,
            "contextId": context_id,
            "sharedContextStatus": status
        }),
    );
    let part = json!({
        "id": part_id,
        "sessionID": session_id,
        "messageID": message_id,
        "type": "text",
        "text": markdown,
        "time": { "start": imported_at, "end": imported_at },
        "metadata": { "sharedContext": true }
    });
    let mut entry_data = provenance.clone();
    entry_data.insert("contextId".to_string(), Json::String(context_id));
    entry_data.insert("status".to_string(), Json::String(status));
    let entry_id = format!("v4_shared_context_import:{session_id}:{share_id}");
    Ok(ImportedHistoryPlan {
        title,
        title_source: "custom".to_string(),
        created_at: imported_at,
        updated_at: imported_at,
        messages: vec![CoreMessageWithParts {
            info: Json::Object(info),
            parts: vec![part],
        }],
        shared_context_entry: Some((entry_id, Json::Object(entry_data))),
    })
}

// ── Core → protocol mapping ─────────────────────────────────────────────────

pub(crate) fn map_core_message_to_protocol(message: &CoreMessageWithParts) -> Json {
    let info = &message.info;
    let id = info
        .get("id")
        .and_then(Json::as_str)
        .unwrap_or("unknown-message");
    let session_id = info
        .get("sessionID")
        .and_then(Json::as_str)
        .unwrap_or("unknown-session");
    let role = info.get("role").and_then(Json::as_str).unwrap_or("user");
    let mapped_info = if role == "assistant" {
        map_assistant_info(info, id, session_id)
    } else {
        map_user_info(info, id, session_id)
    };
    let parts: Vec<Json> = message
        .parts
        .iter()
        .map(|part| map_core_part_to_protocol(part, id, session_id))
        .collect();
    json!({ "info": mapped_info, "parts": parts })
}

fn copy_optional_keys(source: &Map<String, Json>, target: &mut Map<String, Json>, keys: &[&str]) {
    for key in keys {
        if let Some(value) = source.get(*key) {
            if !value.is_null() {
                target.insert((*key).to_string(), value.clone());
            }
        }
    }
}

fn map_user_info(info: &Json, id: &str, session_id: &str) -> Json {
    let source = info.as_object().cloned().unwrap_or_default();
    let mut out = Map::new();
    out.insert("messageId".to_string(), Json::String(id.to_string()));
    out.insert(
        "sessionId".to_string(),
        Json::String(session_id.to_string()),
    );
    out.insert("role".to_string(), Json::String("user".to_string()));
    out.insert("time".to_string(), normalized_message_time(&source, false));
    out.insert(
        "agent".to_string(),
        Json::String(
            source
                .get("agent")
                .and_then(Json::as_str)
                .unwrap_or("witcode-agent")
                .to_string(),
        ),
    );
    if let Some(selection) = message_model_selection(info) {
        out.insert("model".to_string(), selection);
    }
    copy_optional_keys(
        &source,
        &mut out,
        &[
            "system",
            "tools",
            "synthetic",
            "source",
            "visibility",
            "semantics",
            "metadata",
        ],
    );
    Json::Object(out)
}

fn map_assistant_info(info: &Json, id: &str, session_id: &str) -> Json {
    let source = info.as_object().cloned().unwrap_or_default();
    let mut out = Map::new();
    out.insert("messageId".to_string(), Json::String(id.to_string()));
    out.insert(
        "sessionId".to_string(),
        Json::String(session_id.to_string()),
    );
    out.insert("role".to_string(), Json::String("assistant".to_string()));
    out.insert("time".to_string(), normalized_message_time(&source, true));
    let parent_id = source
        .get("parentID")
        .or_else(|| source.get("parentId"))
        .and_then(Json::as_str)
        .filter(|value| !value.is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| format!("msg_parent_{id}"));
    out.insert("parentMessageId".to_string(), Json::String(parent_id));
    out.insert(
        "agent".to_string(),
        Json::String(
            source
                .get("agent")
                .and_then(Json::as_str)
                .unwrap_or("witcode-agent")
                .to_string(),
        ),
    );
    if let Some(model) = assistant_model_selection(&source) {
        out.insert("model".to_string(), model);
    }
    let path = source
        .get("path")
        .and_then(Json::as_object)
        .map(|path| {
            json!({
                "cwd": path.get("cwd").and_then(Json::as_str).unwrap_or("/"),
                "root": path.get("root").and_then(Json::as_str).unwrap_or("/")
            })
        })
        .unwrap_or_else(|| json!({ "cwd": "/", "root": "/" }));
    out.insert("path".to_string(), path);
    let cost = source
        .get("cost")
        .and_then(Json::as_f64)
        .map(|value| json!(value))
        .unwrap_or_else(|| json!(0));
    out.insert("cost".to_string(), cost);
    let tokens = source
        .get("tokens")
        .filter(|value| value.is_object())
        .cloned()
        .unwrap_or_else(zero_tokens);
    out.insert("tokens".to_string(), tokens);
    copy_optional_keys(
        &source,
        &mut out,
        &["finish", "error", "semantics", "structured"],
    );
    Json::Object(out)
}

fn normalized_message_time(source: &Map<String, Json>, assistant: bool) -> Json {
    let time = source.get("time").and_then(Json::as_object);
    let created = time
        .and_then(|time| time.get("created"))
        .and_then(Json::as_i64)
        .unwrap_or(0);
    let mut out = Map::new();
    out.insert("created".to_string(), json!(created));
    if let Some(completed) = time
        .and_then(|time| time.get("completed"))
        .and_then(Json::as_i64)
    {
        out.insert("completed".to_string(), json!(completed));
    } else if assistant && source.get("finish").is_some() {
        out.insert("completed".to_string(), json!(created));
    }
    Json::Object(out)
}

fn assistant_model_selection(source: &Map<String, Json>) -> Option<Json> {
    if let Some(value) = source.get("modelSelection") {
        if let Ok(selection) = normalize_model_selection(value) {
            return Some(selection);
        }
    }
    let provider = source.get("providerId").and_then(Json::as_str)?;
    let model = source.get("modelId").and_then(Json::as_str)?;
    if provider.trim().is_empty() || model.trim().is_empty() {
        return None;
    }
    let mut selection = json!({ "providerId": provider, "modelId": model });
    if let Some(level) = source
        .get("reasoningLevel")
        .or_else(|| source.get("variant"))
        .and_then(Json::as_str)
    {
        set_selection_reasoning_level(&mut selection, Some(level));
    }
    Some(selection)
}

fn map_core_part_to_protocol(part: &Json, message_id: &str, session_id: &str) -> Json {
    let source = part.as_object().cloned().unwrap_or_default();
    let part_id = source
        .get("id")
        .and_then(Json::as_str)
        .unwrap_or("unknown-part");
    let part_message_id = source
        .get("messageID")
        .and_then(Json::as_str)
        .unwrap_or(message_id);
    let part_session_id = source
        .get("sessionID")
        .and_then(Json::as_str)
        .unwrap_or(session_id);
    let part_type = source.get("type").and_then(Json::as_str).unwrap_or("text");
    let mut out = Map::new();
    out.insert("partId".to_string(), Json::String(part_id.to_string()));
    out.insert(
        "sessionId".to_string(),
        Json::String(part_session_id.to_string()),
    );
    out.insert(
        "messageId".to_string(),
        Json::String(part_message_id.to_string()),
    );
    match part_type {
        "text" => {
            out.insert("type".to_string(), Json::String("text".to_string()));
            out.insert(
                "text".to_string(),
                Json::String(
                    source
                        .get("text")
                        .and_then(Json::as_str)
                        .unwrap_or_default()
                        .to_string(),
                ),
            );
            copy_optional_keys(&source, &mut out, &["synthetic", "ignored", "metadata"]);
        }
        "reasoning" => {
            out.insert("type".to_string(), Json::String("reasoning".to_string()));
            out.insert(
                "text".to_string(),
                Json::String(
                    source
                        .get("text")
                        .and_then(Json::as_str)
                        .unwrap_or_default()
                        .to_string(),
                ),
            );
            copy_optional_keys(&source, &mut out, &["metadata"]);
        }
        "file" => {
            out.insert("type".to_string(), Json::String("file".to_string()));
            out.insert(
                "mime".to_string(),
                Json::String(
                    source
                        .get("mime")
                        .and_then(Json::as_str)
                        .filter(|value| !value.is_empty())
                        .unwrap_or("application/octet-stream")
                        .to_string(),
                ),
            );
            out.insert(
                "url".to_string(),
                Json::String(
                    source
                        .get("url")
                        .and_then(Json::as_str)
                        .unwrap_or_default()
                        .to_string(),
                ),
            );
            copy_optional_keys(&source, &mut out, &["filename", "metadata"]);
        }
        "tool" => {
            out.insert("type".to_string(), Json::String("tool".to_string()));
            out.insert(
                "callId".to_string(),
                Json::String(
                    source
                        .get("callID")
                        .or_else(|| source.get("callId"))
                        .and_then(Json::as_str)
                        .unwrap_or_default()
                        .to_string(),
                ),
            );
            out.insert(
                "tool".to_string(),
                Json::String(
                    source
                        .get("tool")
                        .and_then(Json::as_str)
                        .unwrap_or_default()
                        .to_string(),
                ),
            );
            let state = source
                .get("state")
                .map(map_tool_state_to_protocol)
                .unwrap_or_else(|| json!({ "status": "pending", "input": {}, "raw": "" }));
            out.insert("state".to_string(), state);
            copy_optional_keys(&source, &mut out, &["metadata"]);
        }
        "step-start" => {
            out.insert("type".to_string(), Json::String("step-start".to_string()));
            copy_optional_keys(&source, &mut out, &["snapshot"]);
        }
        "step-finish" => {
            out.insert("type".to_string(), Json::String("step-finish".to_string()));
            out.insert(
                "reason".to_string(),
                Json::String(
                    source
                        .get("reason")
                        .and_then(Json::as_str)
                        .unwrap_or_default()
                        .to_string(),
                ),
            );
            out.insert(
                "cost".to_string(),
                source
                    .get("cost")
                    .and_then(Json::as_f64)
                    .map(|value| json!(value))
                    .unwrap_or_else(|| json!(0)),
            );
            out.insert(
                "tokens".to_string(),
                source
                    .get("tokens")
                    .filter(|value| value.is_object())
                    .cloned()
                    .unwrap_or_else(zero_tokens),
            );
            copy_optional_keys(&source, &mut out, &["snapshot"]);
        }
        "snapshot" => {
            out.insert("type".to_string(), Json::String("snapshot".to_string()));
            out.insert(
                "snapshot".to_string(),
                Json::String(
                    source
                        .get("snapshot")
                        .and_then(Json::as_str)
                        .unwrap_or_default()
                        .to_string(),
                ),
            );
        }
        "patch" => {
            out.insert("type".to_string(), Json::String("patch".to_string()));
            out.insert(
                "hash".to_string(),
                Json::String(
                    source
                        .get("hash")
                        .and_then(Json::as_str)
                        .unwrap_or_default()
                        .to_string(),
                ),
            );
            out.insert(
                "files".to_string(),
                source
                    .get("files")
                    .and_then(Json::as_array)
                    .cloned()
                    .map(Json::Array)
                    .unwrap_or_else(|| json!([])),
            );
        }
        "compaction" => {
            out.insert("type".to_string(), Json::String("compaction".to_string()));
            out.insert(
                "auto".to_string(),
                Json::Bool(source.get("auto").and_then(Json::as_bool).unwrap_or(false)),
            );
            copy_optional_keys(
                &source,
                &mut out,
                &["reason", "summaryMessageId", "metadata"],
            );
        }
        "timeline" => {
            for (key, value) in &source {
                if matches!(key.as_str(), "id" | "sessionID" | "messageID" | "type") {
                    continue;
                }
                out.insert(key.clone(), value.clone());
            }
            out.insert("type".to_string(), Json::String("timeline".to_string()));
        }
        "subtask" => {
            out.insert("type".to_string(), Json::String("subagent".to_string()));
            out.insert(
                "agent".to_string(),
                Json::String(
                    source
                        .get("agent")
                        .and_then(Json::as_str)
                        .filter(|value| !value.is_empty())
                        .unwrap_or("subagent")
                        .to_string(),
                ),
            );
            out.insert(
                "prompt".to_string(),
                Json::String(
                    source
                        .get("prompt")
                        .and_then(Json::as_str)
                        .unwrap_or_default()
                        .to_string(),
                ),
            );
            out.insert(
                "description".to_string(),
                Json::String(
                    source
                        .get("description")
                        .and_then(Json::as_str)
                        .unwrap_or_default()
                        .to_string(),
                ),
            );
            let model = source
                .get("modelSelection")
                .and_then(|value| normalize_model_selection(value).ok())
                .or_else(|| {
                    source
                        .get("model")
                        .and_then(|value| normalize_model_selection(value).ok())
                });
            if let Some(model) = model {
                out.insert("model".to_string(), model);
            }
            copy_optional_keys(&source, &mut out, &["command"]);
        }
        "agent" => {
            out.insert("type".to_string(), Json::String("agent".to_string()));
            out.insert(
                "name".to_string(),
                Json::String(
                    source
                        .get("name")
                        .and_then(Json::as_str)
                        .unwrap_or_default()
                        .to_string(),
                ),
            );
        }
        "retry" => {
            out.insert("type".to_string(), Json::String("retry".to_string()));
            out.insert(
                "attempt".to_string(),
                json!(source.get("attempt").and_then(Json::as_i64).unwrap_or(0)),
            );
            out.insert(
                "error".to_string(),
                source
                    .get("error")
                    .filter(|value| value.is_object())
                    .cloned()
                    .unwrap_or_else(|| json!({})),
            );
        }
        other => {
            out.insert("type".to_string(), Json::String(other.to_string()));
            for (key, value) in &source {
                if matches!(key.as_str(), "id" | "sessionID" | "messageID" | "type") {
                    continue;
                }
                out.insert(key.clone(), value.clone());
            }
            out.insert(
                "text".to_string(),
                source
                    .get("text")
                    .and_then(Json::as_str)
                    .map(|text| Json::String(text.to_string()))
                    .unwrap_or_else(|| Json::String(String::new())),
            );
        }
    }
    Json::Object(out)
}

fn map_tool_state_to_protocol(state: &Json) -> Json {
    let source = state.as_object().cloned().unwrap_or_default();
    let status = source
        .get("status")
        .and_then(Json::as_str)
        .unwrap_or("pending");
    let input = source
        .get("input")
        .filter(|value| value.is_object())
        .cloned()
        .unwrap_or_else(|| json!({}));
    let start = source
        .get("time")
        .and_then(|time| time.get("start"))
        .and_then(Json::as_i64)
        .or_else(|| source.get("startedAt").and_then(Json::as_i64))
        .unwrap_or(0);
    let end = source
        .get("time")
        .and_then(|time| time.get("end"))
        .and_then(Json::as_i64)
        .or_else(|| source.get("completedAt").and_then(Json::as_i64))
        .unwrap_or(0);
    match status {
        "running" => {
            let mut out = Map::new();
            out.insert("status".to_string(), Json::String("running".to_string()));
            out.insert("input".to_string(), input);
            out.insert("startedAt".to_string(), json!(start));
            if let Some(title) = source.get("title").and_then(Json::as_str) {
                out.insert("title".to_string(), Json::String(title.to_string()));
            }
            if let Some(metadata) = source.get("metadata").filter(|value| value.is_object()) {
                out.insert("metadata".to_string(), metadata.clone());
            }
            Json::Object(out)
        }
        "completed" => {
            let mut out = Map::new();
            out.insert("status".to_string(), Json::String("completed".to_string()));
            out.insert("input".to_string(), input);
            out.insert(
                "output".to_string(),
                Json::String(
                    source
                        .get("output")
                        .and_then(Json::as_str)
                        .unwrap_or_default()
                        .to_string(),
                ),
            );
            out.insert(
                "title".to_string(),
                Json::String(
                    source
                        .get("title")
                        .and_then(Json::as_str)
                        .unwrap_or_default()
                        .to_string(),
                ),
            );
            out.insert(
                "metadata".to_string(),
                source
                    .get("metadata")
                    .filter(|value| value.is_object())
                    .cloned()
                    .unwrap_or_else(|| json!({})),
            );
            out.insert("startedAt".to_string(), json!(start));
            out.insert("completedAt".to_string(), json!(end));
            Json::Object(out)
        }
        "error" => {
            let mut out = Map::new();
            out.insert("status".to_string(), Json::String("error".to_string()));
            out.insert("input".to_string(), input);
            out.insert(
                "error".to_string(),
                Json::String(
                    source
                        .get("error")
                        .and_then(Json::as_str)
                        .unwrap_or_default()
                        .to_string(),
                ),
            );
            if let Some(metadata) = source.get("metadata").filter(|value| value.is_object()) {
                out.insert("metadata".to_string(), metadata.clone());
            }
            out.insert("startedAt".to_string(), json!(start));
            out.insert("completedAt".to_string(), json!(end));
            Json::Object(out)
        }
        _ => json!({
            "status": "pending",
            "input": input,
            "raw": source.get("raw").and_then(Json::as_str).unwrap_or_default()
        }),
    }
}

/// Whether a mapped protocol message should appear in transcript-visible reads.
///
/// This is a compact approximation of upstream
/// `getConversationMessageProjectionPolicy(...)` → `isTranscriptVisibleMessage`:
/// model-only/shared-context/synthetic hidden messages are filtered while real
/// user prompts and normal assistant responses stay visible.
pub(crate) fn is_transcript_visible_protocol_message(message: &Json) -> bool {
    let info = match message.get("info").and_then(Json::as_object) {
        Some(info) => info,
        None => return false,
    };
    if let Some(semantics) = info.get("semantics").and_then(Json::as_object) {
        let kind = semantics.get("kind").and_then(Json::as_str).unwrap_or("");
        let ui_visibility = semantics
            .get("uiVisibility")
            .and_then(Json::as_str)
            .unwrap_or("visible");
        let transcript_visibility = semantics
            .get("transcriptVisibility")
            .and_then(Json::as_str)
            .unwrap_or("visible");
        if matches!(
            kind,
            "compact_summary"
                | "system_reminder"
                | "background_notification"
                | "subagent_notification"
                | "todo_reminder"
                | "rewind_notice"
                | "fork_notice"
        ) {
            return false;
        }
        if ui_visibility == "hidden" || transcript_visibility == "hidden" {
            return false;
        }
        if transcript_visibility == "visible"
            || (kind == "timeline_event" && ui_visibility != "hidden")
        {
            return true;
        }
    }
    if let Some(visibility) = info.get("visibility").and_then(Json::as_str) {
        if visibility == "model-only" {
            return false;
        }
    }
    if let Some(source) = info.get("source").and_then(Json::as_str) {
        if matches!(
            source,
            "shared_context" | "agent_listing_delta" | "background_task" | "todo_reminder"
        ) {
            return false;
        }
    }
    true
}
