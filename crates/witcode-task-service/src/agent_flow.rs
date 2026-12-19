//! Agent turn execution loop and `AgentRuntimeUpdate` → `WitCodeStreamEvent`
//! mapping for the `witcode-task` service.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;

use serde::de::DeserializeOwned;
use serde_json::{json, Map, Value as Json};
use tokio::sync::oneshot;

use witcode_agent::cancel::CancelToken;
use witcode_agent::error::CoreError;
use witcode_agent::events::{
    ModelCompletePayload, ModelStreamingKind, ModelStreamingPayload, PermissionDeniedPayload,
    PermissionRequestedPayload, PermissionResolvedPayload, SessionEvent, SessionEventType,
    ToolCallErrorPayload, ToolCallProgressPayload, ToolCallResultPayload, ToolCallScheduledPayload,
    ToolCallStartedPayload, TurnCompletePayload, TurnErrorPayload, TurnStartedPayload,
};
use witcode_agent::turn::{TurnAttachment, TurnAttachmentType};
use witcode_agent::types::ModelUsage;
use witcode_host::{AgentModelRef, AgentRuntimeUpdate, AgentTurnRequest, AgentTurnResult};

use crate::methods::collaboration_mode_from_str;
use crate::service::{lock_unpoisoned, ActiveTurn, Inner, PendingInput, TaskTarget};
use crate::session_aux::RecordModelUsageInput;
use crate::wire::{derive_session_title, now_ms, selection_model_id, selection_provider_id};

fn parse_payload<T: DeserializeOwned>(payload: &Json) -> Option<T> {
    serde_json::from_value(payload.clone()).ok()
}

fn base_stream_event(
    kind: &str,
    task_id: &str,
    trace_id: &str,
    input_id: &str,
) -> Map<String, Json> {
    let mut event = Map::new();
    event.insert("type".to_string(), Json::String(kind.to_string()));
    event.insert("taskId".to_string(), Json::String(task_id.to_string()));
    event.insert("traceId".to_string(), Json::String(trace_id.to_string()));
    event.insert("inputId".to_string(), Json::String(input_id.to_string()));
    event
}

fn turn_attachments_from_json(attachments: &[Json]) -> Vec<TurnAttachment> {
    let mut result = Vec::with_capacity(attachments.len());
    for attachment in attachments {
        if let Ok(parsed) = serde_json::from_value::<TurnAttachment>(attachment.clone()) {
            result.push(parsed);
            continue;
        }
        let Some(object) = attachment.as_object() else {
            continue;
        };
        let path = object
            .get("path")
            .or_else(|| object.get("url"))
            .and_then(Json::as_str)
            .map(str::to_string);
        let content = object
            .get("content")
            .and_then(Json::as_str)
            .map(str::to_string);
        let filename = object
            .get("filename")
            .or_else(|| object.get("name"))
            .and_then(Json::as_str)
            .map(str::to_string);
        let mime_type = object
            .get("mimeType")
            .or_else(|| object.get("mime_type"))
            .and_then(Json::as_str)
            .map(str::to_string);
        let size_bytes = object
            .get("sizeBytes")
            .or_else(|| object.get("size"))
            .and_then(crate::wire::as_u64_lossy);
        let attachment_type = match object.get("type").and_then(Json::as_str) {
            Some("image") => TurnAttachmentType::Image,
            Some("video") => TurnAttachmentType::Video,
            Some("pdf") => TurnAttachmentType::Pdf,
            Some("url") => TurnAttachmentType::Url,
            Some("file") => TurnAttachmentType::File,
            _ => {
                if object.get("url").is_some() && object.get("path").is_none() {
                    TurnAttachmentType::Url
                } else if mime_type.as_deref().unwrap_or("").starts_with("image/") {
                    TurnAttachmentType::Image
                } else {
                    TurnAttachmentType::File
                }
            }
        };
        if path.is_none() && content.is_none() && filename.is_none() {
            continue;
        }
        result.push(TurnAttachment {
            attachment_type,
            path,
            content,
            source_kind: None,
            message_count: None,
            filename,
            mime_type,
            size_bytes,
        });
    }
    result
}

impl Inner {
    /// Synchronous listener called by `WorkspaceAgentRuntime` while a turn runs.
    pub(crate) fn handle_agent_update(&self, update: &AgentRuntimeUpdate) {
        let AgentRuntimeUpdate::AgentEvent(event) = update else {
            return;
        };
        self.handle_agent_event(event);
    }

    fn handle_agent_event(&self, event: &SessionEvent) {
        let task_id = event.session_id.clone();
        let target = {
            let stored = lock_unpoisoned(&self.state).targets.get(&task_id).cloned();
            stored.or_else(|| {
                lock_unpoisoned(&self.tasks)
                    .find_unique_task_meta(&task_id)
                    .ok()
                    .flatten()
                    .and_then(|(_, meta)| Self::target_from_meta(&meta))
            })
        };
        let Some(target) = target else {
            return;
        };
        let task_key = target.task_key();
        let active_info = {
            let state = lock_unpoisoned(&self.state);
            state
                .active_turns
                .get(&task_key)
                .map(|active| (active.input_id.clone(), active.trace_id.clone()))
        };
        let Some((input_id, trace_id)) = active_info else {
            return;
        };
        let payload = &event.payload;
        match event.event_type {
            SessionEventType::TurnStarted => {
                if let Some(p) = parse_payload::<TurnStartedPayload>(payload) {
                    let started_at = p.execution_started_at.unwrap_or_else(now_ms);
                    {
                        let mut state = lock_unpoisoned(&self.state);
                        if let Some(active) = state.active_turns.get_mut(&task_key) {
                            active.started_at = started_at;
                        }
                    }
                    let mut stream =
                        base_stream_event("task_run_started", &task_id, &trace_id, &input_id);
                    stream.insert("startedAt".to_string(), Json::from(started_at));
                    if let Some(turn_id) = &event.turn_id {
                        stream.insert("turnId".to_string(), Json::String(turn_id.clone()));
                    }
                    self.emit_stream_event(&target, &Json::Object(stream));
                }
            }
            SessionEventType::UserMessage => {
                self.emit_task_snapshot_updated(
                    &target,
                    &trace_id,
                    Some("user_message_saved"),
                    None,
                );
            }
            SessionEventType::ModelStreaming => {
                if let Some(p) = parse_payload::<ModelStreamingPayload>(payload) {
                    if let Some(message_id) = &p.assistant_message_id {
                        let mut state = lock_unpoisoned(&self.state);
                        if let Some(active) = state.active_turns.get_mut(&task_key) {
                            active.current_assistant_message_id = Some(message_id.clone());
                        }
                    }
                    let kind = p.kind.unwrap_or(ModelStreamingKind::Start);
                    match kind {
                        ModelStreamingKind::TextDelta if !p.delta.is_empty() => {
                            let mut stream = base_stream_event(
                                "agent_message_chunk",
                                &task_id,
                                &trace_id,
                                &input_id,
                            );
                            stream.insert("content".to_string(), Json::String(p.delta.clone()));
                            if let Some(message_id) = &p.assistant_message_id {
                                stream.insert(
                                    "messageId".to_string(),
                                    Json::String(message_id.clone()),
                                );
                            }
                            self.emit_stream_event(&target, &Json::Object(stream));
                        }
                        ModelStreamingKind::ReasoningDelta if !p.delta.is_empty() => {
                            let mut stream = base_stream_event(
                                "agent_thought_chunk",
                                &task_id,
                                &trace_id,
                                &input_id,
                            );
                            stream.insert("content".to_string(), Json::String(p.delta.clone()));
                            self.emit_stream_event(&target, &Json::Object(stream));
                        }
                        _ => {}
                    }
                }
            }
            SessionEventType::ModelComplete => {
                if let Some(p) = parse_payload::<ModelCompletePayload>(payload) {
                    if let Some(window) = p.context_window.filter(|value| *value > 0) {
                        let used = p
                            .usage
                            .context_tokens()
                            .unwrap_or_else(|| p.usage.total_tokens_value());
                        let mut stream =
                            base_stream_event("usage_update", &task_id, &trace_id, &input_id);
                        stream.insert("size".to_string(), Json::from(window));
                        stream.insert("used".to_string(), Json::from(used));
                        self.emit_stream_event(&target, &Json::Object(stream));
                    }
                    self.record_model_complete_usage(&task_id, &task_key, &trace_id, event, &p);
                }
            }
            SessionEventType::ToolCallScheduled => {
                if let Some(p) = parse_payload::<ToolCallScheduledPayload>(payload) {
                    {
                        let mut state = lock_unpoisoned(&self.state);
                        if let Some(active) = state.active_turns.get_mut(&task_key) {
                            active
                                .tool_names
                                .insert(p.tool_call_id.clone(), p.tool_name.clone());
                        }
                    }
                    let mut stream = base_stream_event("tool_call", &task_id, &trace_id, &input_id);
                    stream.insert("toolId".to_string(), Json::String(p.tool_call_id));
                    stream.insert("toolName".to_string(), Json::String(p.tool_name.clone()));
                    stream.insert("kind".to_string(), Json::String(p.tool_name.clone()));
                    stream.insert("title".to_string(), Json::String(p.tool_name));
                    stream.insert("input".to_string(), p.input);
                    stream.insert("raw".to_string(), payload.clone());
                    self.emit_stream_event(&target, &Json::Object(stream));
                }
            }
            SessionEventType::ToolCallStarted => {
                if let Some(p) = parse_payload::<ToolCallStartedPayload>(payload) {
                    let tool_name = {
                        let mut state = lock_unpoisoned(&self.state);
                        match state.active_turns.get_mut(&task_key) {
                            Some(active) => {
                                if let Some(name) = p.tool_name.clone() {
                                    active.tool_names.insert(p.tool_call_id.clone(), name);
                                }
                                active.tool_names.get(&p.tool_call_id).cloned()
                            }
                            None => None,
                        }
                    };
                    let mut stream =
                        base_stream_event("tool_call_update", &task_id, &trace_id, &input_id);
                    stream.insert("toolId".to_string(), Json::String(p.tool_call_id));
                    stream.insert(
                        "status".to_string(),
                        Json::String("in_progress".to_string()),
                    );
                    if let Some(name) = tool_name {
                        stream.insert("toolName".to_string(), Json::String(name.clone()));
                        stream.insert("title".to_string(), Json::String(name));
                    }
                    stream.insert("raw".to_string(), payload.clone());
                    self.emit_stream_event(&target, &Json::Object(stream));
                }
            }
            SessionEventType::ToolCallProgress => {
                if let Some(p) = parse_payload::<ToolCallProgressPayload>(payload) {
                    let tool_name = self.tool_name_for(&task_key, &p.tool_call_id);
                    let mut stream =
                        base_stream_event("tool_call_update", &task_id, &trace_id, &input_id);
                    stream.insert("toolId".to_string(), Json::String(p.tool_call_id));
                    stream.insert(
                        "status".to_string(),
                        Json::String("in_progress".to_string()),
                    );
                    if let Some(name) = p.tool_name.or(tool_name) {
                        stream.insert("toolName".to_string(), Json::String(name));
                    }
                    stream.insert("raw".to_string(), payload.clone());
                    self.emit_stream_event(&target, &Json::Object(stream));
                }
            }
            SessionEventType::ToolCallResult => {
                if let Some(p) = parse_payload::<ToolCallResultPayload>(payload) {
                    let tool_name = self.tool_name_for(&task_key, &p.tool_call_id);
                    let mut stream =
                        base_stream_event("tool_call_update", &task_id, &trace_id, &input_id);
                    stream.insert("toolId".to_string(), Json::String(p.tool_call_id));
                    let was_permission_denied = !p.result.success
                        && p.result
                            .error
                            .as_ref()
                            .map(|error| {
                                error.error_type == "permission_denied"
                                    || error.code.as_deref() == Some("PERMISSION_DENIED")
                            })
                            .unwrap_or(false);
                    stream.insert(
                        "status".to_string(),
                        Json::String(if p.result.success {
                            "completed".to_string()
                        } else if was_permission_denied {
                            "denied".to_string()
                        } else {
                            "failed".to_string()
                        }),
                    );
                    if let Some(name) = tool_name {
                        stream.insert("toolName".to_string(), Json::String(name));
                    }
                    stream.insert(
                        "content".to_string(),
                        Json::String(p.result.content.clone()),
                    );
                    if let Some(error) = &p.result.error {
                        stream.insert("error".to_string(), Json::String(error.message.clone()));
                        if let Some(code) = &error.code {
                            stream.insert("errorCode".to_string(), Json::String(code.clone()));
                        }
                    }
                    stream.insert("raw".to_string(), payload.clone());
                    self.emit_stream_event(&target, &Json::Object(stream));
                }
            }
            SessionEventType::ToolCallError => {
                if let Some(p) = parse_payload::<ToolCallErrorPayload>(payload) {
                    let tool_name = self.tool_name_for(&task_key, &p.tool_call_id);
                    let mut stream =
                        base_stream_event("tool_call_update", &task_id, &trace_id, &input_id);
                    stream.insert("toolId".to_string(), Json::String(p.tool_call_id));
                    stream.insert("status".to_string(), Json::String("failed".to_string()));
                    if let Some(name) = tool_name {
                        stream.insert("toolName".to_string(), Json::String(name));
                    }
                    stream.insert("error".to_string(), Json::String(p.error.message.clone()));
                    if let Some(code) = &p.error.code {
                        stream.insert("errorCode".to_string(), Json::String(code.clone()));
                    }
                    stream.insert("raw".to_string(), payload.clone());
                    self.emit_stream_event(&target, &Json::Object(stream));
                }
            }
            SessionEventType::PermissionRequested => {
                if let Some(p) = parse_payload::<PermissionRequestedPayload>(payload) {
                    let request_id = p
                        .request_id
                        .clone()
                        .filter(|value| !value.is_empty())
                        .unwrap_or_else(|| p.tool_call_id.clone());
                    let mut stream =
                        base_stream_event("permission_request", &task_id, &trace_id, &input_id);
                    stream.insert("requestId".to_string(), Json::String(request_id));
                    stream.insert("description".to_string(), Json::String(p.reason.clone()));
                    stream.insert("kind".to_string(), Json::String(p.tool_name.clone()));
                    stream.insert("title".to_string(), Json::String(p.tool_name.clone()));
                    stream.insert(
                        "options".to_string(),
                        json!([
                            {
                                "optionId": "allow",
                                "kind": "allow_once",
                                "name": "Allow",
                                "response": { "decision": "allow" }
                            },
                            {
                                "optionId": "deny",
                                "kind": "reject_once",
                                "name": "Deny",
                                "response": { "decision": "deny" }
                            }
                        ]),
                    );
                    stream.insert("freeText".to_string(), Json::Bool(true));
                    stream.insert("raw".to_string(), payload.clone());
                    let event_value = Json::Object(stream);
                    {
                        let mut state = lock_unpoisoned(&self.state);
                        state
                            .pending_permissions
                            .entry(task_key.clone())
                            .or_default()
                            .push(event_value.clone());
                    }
                    self.emit_stream_event(&target, &event_value);
                    self.emit_task_snapshot_updated(
                        &target,
                        &trace_id,
                        Some("task_status_changed"),
                        None,
                    );
                }
            }
            SessionEventType::PermissionResolved => {
                if let Some(p) = parse_payload::<PermissionResolvedPayload>(payload) {
                    self.remove_pending_permission(
                        &task_key,
                        p.request_id.as_deref(),
                        &p.tool_call_id,
                    );
                    let request_id = p
                        .request_id
                        .clone()
                        .filter(|value| !value.is_empty())
                        .unwrap_or_else(|| p.tool_call_id.clone());
                    let (decision, option_id) = match p.decision {
                        witcode_agent::permission::PermissionDecision::Allow => ("allow", "allow"),
                        witcode_agent::permission::PermissionDecision::Deny => ("deny", "deny"),
                        witcode_agent::permission::PermissionDecision::Modify => {
                            ("modify", "modify")
                        }
                        witcode_agent::permission::PermissionDecision::Escalate => {
                            ("escalate", "escalate")
                        }
                    };
                    let mut response = Map::new();
                    response.insert("decision".to_string(), Json::String(decision.to_string()));
                    if let Some(reason) = &p.reason {
                        response.insert("reason".to_string(), Json::String(reason.clone()));
                    }
                    if let Some(modified_input) = &p.modified_input {
                        response.insert("modifiedInput".to_string(), modified_input.clone());
                    }
                    let mut stream =
                        base_stream_event("permission_response", &task_id, &trace_id, &input_id);
                    stream.insert("requestId".to_string(), Json::String(request_id));
                    stream.insert("optionId".to_string(), Json::String(option_id.to_string()));
                    stream.insert("response".to_string(), Json::Object(response));
                    self.emit_stream_event(&target, &Json::Object(stream));
                }
            }
            SessionEventType::PermissionDenied => {
                if let Some(p) = parse_payload::<PermissionDeniedPayload>(payload) {
                    self.remove_pending_permission(&task_key, None, &p.tool_call_id);
                    let tool_name = self.tool_name_for(&task_key, &p.tool_call_id);
                    let mut stream =
                        base_stream_event("tool_call_update", &task_id, &trace_id, &input_id);
                    stream.insert("toolId".to_string(), Json::String(p.tool_call_id));
                    stream.insert("status".to_string(), Json::String("denied".to_string()));
                    if let Some(name) = tool_name.or(Some(p.tool_name)) {
                        stream.insert("toolName".to_string(), Json::String(name));
                    }
                    stream.insert("error".to_string(), Json::String(p.reason));
                    stream.insert("raw".to_string(), payload.clone());
                    self.emit_stream_event(&target, &Json::Object(stream));
                }
            }
            SessionEventType::TurnComplete => {
                if let Some(p) = parse_payload::<TurnCompletePayload>(payload) {
                    let mut stream =
                        base_stream_event("task_complete", &task_id, &trace_id, &input_id);
                    stream.insert(
                        "stopReason".to_string(),
                        Json::String(p.result_type.as_str().to_string()),
                    );
                    if let Some(usage) = &p.usage {
                        stream.insert(
                            "usage".to_string(),
                            json!({
                                "inputTokens": usage.input_tokens,
                                "outputTokens": usage.output_tokens,
                                "totalTokens": usage.total_tokens,
                                "reasoningTokens": usage.reasoning_tokens,
                                "cachedInputTokens": usage.cache_read_tokens,
                                "cachedWriteInputTokens": usage.cache_write_tokens,
                            }),
                        );
                    }
                    self.emit_stream_event(&target, &Json::Object(stream));
                    let (status, outcome, error) = match p.result_type {
                        witcode_agent::turn::TurnResultType::Success => {
                            ("completed", "succeeded", None)
                        }
                        witcode_agent::turn::TurnResultType::Cancelled => {
                            ("stopped", "stopped", None)
                        }
                        other => {
                            let code = other.as_str();
                            (
                                "error",
                                "failed",
                                Some(json!({
                                    "message": format!("Turn ended with {code}"),
                                    "code": code,
                                })),
                            )
                        }
                    };
                    let assistant_text = if p.response.is_empty() {
                        None
                    } else {
                        Some(p.response.as_str())
                    };
                    self.finalize_active_turn(
                        &target,
                        Some(&input_id),
                        status,
                        outcome,
                        error.as_ref(),
                        assistant_text,
                        Some(&trace_id),
                    );
                }
            }
            SessionEventType::TurnError => {
                if let Some(p) = parse_payload::<TurnErrorPayload>(payload) {
                    let mut error_json = Map::new();
                    error_json.insert("message".to_string(), Json::String(p.error.message.clone()));
                    let code = p
                        .error
                        .code
                        .clone()
                        .unwrap_or_else(|| p.error.error_type.clone());
                    error_json.insert("code".to_string(), Json::String(code.clone()));
                    if let Some(detail) = &p.error.detail {
                        error_json.insert("detail".to_string(), Json::String(detail.clone()));
                    }
                    let mut stream =
                        base_stream_event("task_error", &task_id, &trace_id, &input_id);
                    stream.insert("error".to_string(), Json::String(p.error.message.clone()));
                    stream.insert("code".to_string(), Json::String(code));
                    if let Some(detail) = &p.error.detail {
                        stream.insert("detail".to_string(), Json::String(detail.clone()));
                    }
                    if let Some(attribution) = &p.error.attribution {
                        if let Ok(value) = serde_json::to_value(attribution) {
                            stream.insert("attribution".to_string(), value);
                        }
                    }
                    self.emit_stream_event(&target, &Json::Object(stream));
                    let error_value = Json::Object(error_json);
                    self.finalize_active_turn(
                        &target,
                        Some(&input_id),
                        "error",
                        "failed",
                        Some(&error_value),
                        None,
                        Some(&trace_id),
                    );
                }
            }
            SessionEventType::CompactCompleted | SessionEventType::SessionCompacted => {
                self.emit_task_snapshot_updated(
                    &target,
                    &trace_id,
                    Some("task_status_changed"),
                    None,
                );
            }
            SessionEventType::CompactFailed => {
                let warning = payload
                    .get("reason")
                    .and_then(Json::as_str)
                    .unwrap_or("Compaction failed")
                    .to_string();
                let mut stream = base_stream_event("task_warning", &task_id, &trace_id, &input_id);
                stream.insert("warning".to_string(), Json::String(warning));
                stream.insert(
                    "code".to_string(),
                    Json::String("compact_failed".to_string()),
                );
                self.emit_stream_event(&target, &Json::Object(stream));
            }
            _ => {}
        }
    }

    fn tool_name_for(&self, task_key: &str, tool_call_id: &str) -> Option<String> {
        let mut state = lock_unpoisoned(&self.state);
        let active = state.active_turns.get_mut(task_key)?;
        active.tool_names.get(tool_call_id).cloned()
    }

    fn remove_pending_permission(
        &self,
        task_key: &str,
        request_id: Option<&str>,
        tool_call_id: &str,
    ) {
        let mut state = lock_unpoisoned(&self.state);
        let Some(list) = state.pending_permissions.get_mut(task_key) else {
            return;
        };
        list.retain(|entry| {
            let entry_request_id = entry.get("requestId").and_then(Json::as_str).unwrap_or("");
            let entry_tool_call_id = entry
                .get("raw")
                .and_then(|raw| raw.get("toolCallId"))
                .and_then(Json::as_str)
                .unwrap_or("");
            let matches_request = request_id
                .filter(|value| !value.is_empty())
                .map(|value| value == entry_request_id)
                .unwrap_or(false);
            let matches_tool = tool_call_id == entry_tool_call_id
                || (request_id.is_none() && tool_call_id == entry_request_id);
            !(matches_request || matches_tool)
        });
        if list.is_empty() {
            state.pending_permissions.remove(task_key);
        }
    }

    fn record_model_complete_usage(
        &self,
        task_id: &str,
        task_key: &str,
        trace_id: &str,
        event: &SessionEvent,
        payload: &ModelCompletePayload,
    ) {
        let (provider_id, model_id, mode, started_at) = {
            let state = lock_unpoisoned(&self.state);
            match state.active_turns.get(task_key) {
                Some(active) => (
                    active
                        .provider_id
                        .clone()
                        .unwrap_or_else(|| "glm".to_string()),
                    active.model_id.clone().unwrap_or_default(),
                    active.mode.clone(),
                    active.started_at,
                ),
                None => ("glm".to_string(), String::new(), None, now_ms()),
            }
        };
        let usage: &ModelUsage = &payload.usage;
        let input = RecordModelUsageInput {
            session_id: task_id.to_string(),
            event_id: event.id.clone(),
            turn_id: event.turn_id.clone(),
            trace_id: Some(trace_id.to_string()),
            query_source: payload
                .query_source
                .clone()
                .unwrap_or_else(|| "main".to_string()),
            provider_id,
            model_id,
            mode,
            status: "completed".to_string(),
            started_at,
            completed_at: Some(now_ms()),
            finish_reason: Some(payload.stop_reason.clone()),
            input_tokens: usage.input_tokens.unwrap_or(0) as i64,
            output_tokens: usage.output_tokens.unwrap_or(0) as i64,
            reasoning_tokens: usage.reasoning_tokens.unwrap_or(0) as i64,
            cache_creation_input_tokens: usage.cache_write_tokens.unwrap_or(0) as i64,
            cache_read_input_tokens: usage.cache_read_tokens.unwrap_or(0) as i64,
            provider_total_tokens: usage.total_tokens.map(|value| value as i64),
            computed_total_tokens: usage.total_tokens_value() as i64,
            error_type: None,
            error_code: None,
            error_message: None,
            raw_usage_json: serde_json::to_string(usage).ok(),
        };
        let aux = lock_unpoisoned(&self.aux);
        if let Err(error) = aux.record_model_usage(&input) {
            tracing::warn!(session_id = task_id, "record model usage failed: {error}");
        }
    }

    /// Finalizes the active turn, updates the task index, emits terminal/ready
    /// events and wakes stop waiters. Idempotent: only the turn matching
    /// `expected_input_id` is finalized.
    #[allow(clippy::too_many_arguments)]
    fn finalize_active_turn(
        &self,
        target: &TaskTarget,
        expected_input_id: Option<&str>,
        status: &str,
        outcome: &str,
        error: Option<&Json>,
        assistant_text: Option<&str>,
        trace_id: Option<&str>,
    ) {
        let task_key = target.task_key();
        let removed = {
            let mut state = lock_unpoisoned(&self.state);
            let should_remove = state
                .active_turns
                .get(&task_key)
                .map(|active| {
                    expected_input_id
                        .map(|expected| expected == active.input_id)
                        .unwrap_or(true)
                })
                .unwrap_or(false);
            if !should_remove {
                None
            } else {
                let active = state.active_turns.remove(&task_key);
                state.active_prompt_input_ids.remove(&task_key);
                state.pending_permissions.remove(&task_key);
                active.map(|active| (active.input_id, active.trace_id, active.terminal_waiters))
            }
        };
        let Some((input_id, active_trace_id, waiters)) = removed else {
            return;
        };
        let trace_id = trace_id
            .filter(|value| !value.is_empty())
            .map(str::to_string)
            .unwrap_or(active_trace_id);
        let workspace_key = target.workspace_key();
        let updated_meta = {
            let mut tasks = lock_unpoisoned(&self.tasks);
            tasks
                .set_turn_outcome(
                    &workspace_key,
                    &target.task_id,
                    status,
                    error,
                    now_ms(),
                    assistant_text,
                )
                .ok()
                .flatten()
        };
        if let Some(meta) = &updated_meta {
            self.remember_indexed_task_meta(meta);
            crate::methods::emit_task_list_changed(self, meta, "task_status_changed", None);
        }
        let snapshot_reason = if outcome == "succeeded" {
            "assistant_message_saved"
        } else {
            "task_status_changed"
        };
        self.emit_task_snapshot_updated(target, &trace_id, Some(snapshot_reason), None);
        self.emit_terminal_outcome(&target.task_id, Some(&input_id), outcome, error);
        self.emit_ready(
            &target.task_id,
            if outcome == "failed" {
                "prompt_failed"
            } else {
                "prompt_completed"
            },
        );
        if outcome == "failed" {
            let message = error
                .and_then(|value| {
                    value.as_str().map(str::to_string).or_else(|| {
                        value
                            .get("message")
                            .and_then(Json::as_str)
                            .map(str::to_string)
                    })
                })
                .unwrap_or_else(|| "task failed".to_string());
            let code = error
                .and_then(|value| value.get("code").and_then(Json::as_str))
                .unwrap_or("task_error");
            self.emit_error_event(code, &message, Some(&trace_id), Some(&target.task_id));
        }
        let mut waiter_event = Map::new();
        waiter_event.insert("taskId".to_string(), Json::String(target.task_id.clone()));
        waiter_event.insert("inputId".to_string(), Json::String(input_id));
        waiter_event.insert("outcome".to_string(), Json::String(outcome.to_string()));
        if let Some(error) = error {
            let message = error.as_str().map(str::to_string).or_else(|| {
                error
                    .get("message")
                    .and_then(Json::as_str)
                    .map(str::to_string)
            });
            if let Some(message) = message {
                waiter_event.insert("error".to_string(), Json::String(message));
            }
        }
        let waiter_json = Json::Object(waiter_event);
        for waiter in waiters {
            let _ = waiter.send(waiter_json.clone());
        }
    }

    fn finish_turn_result(
        &self,
        target: &TaskTarget,
        pending: &PendingInput,
        result: Result<AgentTurnResult, CoreError>,
    ) {
        let task_key = target.task_key();
        let (still_active, was_stopped) = {
            let state = lock_unpoisoned(&self.state);
            let active = state.active_turns.get(&task_key);
            (
                active.is_some(),
                active.map(|turn| turn.stopped).unwrap_or(false),
            )
        };
        if !still_active {
            return;
        }
        // A cancelled in-flight turn may surface as an error from the
        // provider/runtime; the `was_stopped` arms below treat it as a stopped
        // outcome.
        match result {
            Ok(turn_result) => {
                let (status, outcome, error) = match turn_result.outcome.result_type {
                    witcode_agent::turn::TurnResultType::Success => {
                        ("completed", "succeeded", None)
                    }
                    witcode_agent::turn::TurnResultType::Cancelled => ("stopped", "stopped", None),
                    other => (
                        "error",
                        "failed",
                        Some(json!({
                            "message": format!("Turn ended with {}", other.as_str()),
                            "code": other.as_str(),
                        })),
                    ),
                };
                let assistant_text = if turn_result.outcome.response.is_empty() {
                    None
                } else {
                    Some(turn_result.outcome.response.as_str())
                };
                self.finalize_active_turn(
                    target,
                    Some(&pending.input_id),
                    status,
                    outcome,
                    error.as_ref(),
                    assistant_text,
                    Some(&pending.trace_id),
                );
            }
            Err(_error) if was_stopped => {
                self.finalize_active_turn(
                    target,
                    Some(&pending.input_id),
                    "stopped",
                    "stopped",
                    None,
                    None,
                    Some(&pending.trace_id),
                );
            }
            Err(error) => {
                let mut stream = base_stream_event(
                    "task_error",
                    &target.task_id,
                    &pending.trace_id,
                    &pending.input_id,
                );
                stream.insert("error".to_string(), Json::String(error.message.clone()));
                stream.insert("code".to_string(), Json::String(error.code.clone()));
                if let Some(detail) = &error.cause {
                    stream.insert("detail".to_string(), Json::String(detail.clone()));
                }
                self.emit_stream_event(target, &Json::Object(stream));
                let error_json = json!({
                    "message": error.message,
                    "code": error.code,
                    "type": error.error_type.as_str(),
                    "detail": error.cause,
                });
                self.finalize_active_turn(
                    target,
                    Some(&pending.input_id),
                    "error",
                    "failed",
                    Some(&error_json),
                    None,
                    Some(&pending.trace_id),
                );
            }
        }
    }

    fn remove_runtime_command_after_turn(&self, target: &TaskTarget, pending: &PendingInput) {
        let Some(command_id) = &pending.runtime_command_id else {
            return;
        };
        let key = target.task_key();
        let removed = {
            let mut state = lock_unpoisoned(&self.state);
            match state.runtime_commands.get_mut(&key) {
                Some(commands) => {
                    let before = commands.len();
                    commands.retain(|command| {
                        command.get("commandId").and_then(Json::as_str) != Some(command_id.as_str())
                    });
                    let changed = commands.len() != before;
                    if commands.is_empty() {
                        state.runtime_commands.remove(&key);
                    }
                    changed
                }
                None => false,
            }
        };
        if removed {
            self.emit_runtime_command_snapshot_updated(target, &pending.trace_id);
        }
    }

    fn insert_active_for(&self, target: &TaskTarget, pending: &PendingInput) -> CancelToken {
        let cancel = CancelToken::new();
        let key = target.task_key();
        let active = ActiveTurn {
            task_id: target.task_id.clone(),
            workspace_key: target.workspace_key(),
            trace_id: pending.trace_id.clone(),
            input_id: pending.input_id.clone(),
            cancel: cancel.clone(),
            stopped: false,
            current_assistant_message_id: None,
            tool_names: HashMap::new(),
            source_command_id: pending.runtime_command_id.clone(),
            provider_id: None,
            model_id: None,
            mode: pending.mode.clone(),
            started_at: now_ms(),
            terminal_waiters: Vec::new(),
        };
        let mut state = lock_unpoisoned(&self.state);
        state
            .active_prompt_input_ids
            .insert(key.clone(), pending.input_id.clone());
        state.active_turns.insert(key, active);
        cancel
    }

    /// Starts a turn immediately if the task is idle. Returns `false` when a
    /// turn is already active for the task (caller should queue the input).
    pub(crate) fn spawn_turn_if_idle(
        self: &Arc<Self>,
        target: TaskTarget,
        pending: PendingInput,
    ) -> bool {
        let task_key = target.task_key();
        {
            let state = lock_unpoisoned(&self.state);
            if state.active_turns.contains_key(&task_key) {
                return false;
            }
        }
        let cancel = self.insert_active_for(&target, &pending);
        self.emit_task_snapshot_updated(
            &target,
            &pending.trace_id,
            Some("task_status_changed"),
            None,
        );
        let inner = Arc::clone(self);
        tokio::spawn(async move {
            inner.execute_turn_loop(target, pending, cancel).await;
        });
        true
    }

    /// Drains the next queued input / runtime command for an idle task.
    pub(crate) fn schedule_drain(self: &Arc<Self>, target: TaskTarget) {
        let task_key = target.task_key();
        {
            let state = lock_unpoisoned(&self.state);
            if state.active_turns.contains_key(&task_key) {
                return;
            }
        }
        let Some((pending, runtime_command_id)) = self.take_next_pending(&target) else {
            return;
        };
        if runtime_command_id.is_some() {
            self.emit_runtime_command_snapshot_updated(&target, &pending.trace_id);
        }
        let cancel = self.insert_active_for(&target, &pending);
        self.emit_task_snapshot_updated(
            &target,
            &pending.trace_id,
            Some("task_status_changed"),
            None,
        );
        let inner = Arc::clone(self);
        tokio::spawn(async move {
            inner.execute_turn_loop(target, pending, cancel).await;
        });
    }

    pub(crate) fn queue_pending_input(&self, target: &TaskTarget, pending: PendingInput) {
        let key = target.task_key();
        let mut state = lock_unpoisoned(&self.state);
        state
            .pending_inputs
            .entry(key)
            .or_default()
            .push_back(pending);
    }

    fn take_next_pending(&self, target: &TaskTarget) -> Option<(PendingInput, Option<String>)> {
        let key = target.task_key();
        let mut state = lock_unpoisoned(&self.state);
        if let Some(queue) = state.pending_inputs.get_mut(&key) {
            if let Some(pending) = queue.pop_front() {
                if queue.is_empty() {
                    state.pending_inputs.remove(&key);
                }
                return Some((pending, None));
            }
        }
        let list = state.runtime_commands.get_mut(&key)?;
        let position = list
            .iter()
            .position(|command| command.get("status").and_then(Json::as_str) == Some("accepted"))?;
        let mut command = list[position].clone();
        let now = now_ms();
        if let Some(object) = command.as_object_mut() {
            object.insert("status".to_string(), Json::String("running".to_string()));
            object.insert("updatedAt".to_string(), Json::from(now));
        }
        list[position] = command.clone();
        let pending = pending_input_from_runtime_command(target, &command)?;
        let command_id = command
            .get("commandId")
            .and_then(Json::as_str)
            .map(str::to_string);
        Some((pending, command_id))
    }

    async fn execute_turn_loop(
        self: Arc<Self>,
        target: TaskTarget,
        first_pending: PendingInput,
        first_cancel: CancelToken,
    ) {
        let mut current = Some((first_pending, first_cancel));
        while let Some((pending, cancel)) = current.take() {
            let (request, provider_id, model_id, mode) =
                self.prepare_agent_request(&target, &pending, &cancel).await;
            let task_key = target.task_key();
            {
                let mut state = lock_unpoisoned(&self.state);
                if let Some(active) = state.active_turns.get_mut(&task_key) {
                    active.provider_id = provider_id;
                    active.model_id = model_id;
                    active.mode = mode;
                }
            }
            let result = self.agent.run_turn(request).await;
            self.finish_turn_result(&target, &pending, result);
            self.remove_runtime_command_after_turn(&target, &pending);
            let still_active = lock_unpoisoned(&self.state)
                .active_turns
                .contains_key(&task_key);
            let next = if still_active {
                None
            } else {
                self.take_next_pending(&target)
            };
            if let Some((next_pending, runtime_command_id)) = next {
                if runtime_command_id.is_some() {
                    self.emit_runtime_command_snapshot_updated(&target, &next_pending.trace_id);
                }
                let next_cancel = self.insert_active_for(&target, &next_pending);
                self.emit_task_snapshot_updated(
                    &target,
                    &next_pending.trace_id,
                    Some("task_status_changed"),
                    None,
                );
                current = Some((next_pending, next_cancel));
            }
        }
    }

    async fn prepare_agent_request(
        &self,
        target: &TaskTarget,
        pending: &PendingInput,
        cancel: &CancelToken,
    ) -> (
        AgentTurnRequest,
        Option<String>,
        Option<String>,
        Option<String>,
    ) {
        self.update_title_for_first_prompt(target, pending);
        let snapshot = match self
            .resume_snapshot_for(target, pending.model_selection.as_ref(), None)
            .await
        {
            Ok(snapshot) => Some(snapshot),
            Err(error) => {
                tracing::debug!(
                    task_id = %target.task_id,
                    "resume before agent turn failed: {}",
                    error.message()
                );
                None
            }
        };
        let session_mode = snapshot
            .as_ref()
            .and_then(|snapshot| snapshot.get("session"))
            .and_then(|session| session.get("mode"))
            .and_then(Json::as_str)
            .map(str::to_string);
        let mut selection = pending.model_selection.clone();
        if selection.is_none() {
            selection = snapshot
                .as_ref()
                .and_then(|snapshot| snapshot.get("settings"))
                .and_then(|settings| settings.get("model"))
                .and_then(|model| model.get("current"))
                .filter(|value| !value.is_null())
                .cloned();
        }
        let provider_id = selection
            .as_ref()
            .map(selection_provider_id)
            .filter(|value| !value.trim().is_empty());
        let model_id = selection
            .as_ref()
            .map(selection_model_id)
            .filter(|value| !value.trim().is_empty());
        let mode_string = pending.mode.clone().or(session_mode);
        let mode = collaboration_mode_from_str(mode_string.as_deref());
        let mut request = AgentTurnRequest::new(
            PathBuf::from(&target.workspace_path),
            target.task_id.clone(),
            pending.content.clone(),
        );
        request.workspace_identity = target.workspace_identity.clone();
        request.attachments = turn_attachments_from_json(&pending.attachments);
        request.model = match (provider_id.clone(), model_id.clone()) {
            (Some(provider_id), Some(model_id)) => Some(AgentModelRef {
                provider_id,
                model_id,
            }),
            _ => None,
        };
        request.mode = mode;
        request.cancel = Some(cancel.clone());
        request.source_command_id = pending
            .source_command_id
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(str::to_string);
        request.bot_group_source = pending.bot_group_source.clone();
        (
            request,
            provider_id,
            model_id,
            Some(mode.as_str().to_string()),
        )
    }

    fn update_title_for_first_prompt(&self, target: &TaskTarget, pending: &PendingInput) {
        let workspace_key = target.workspace_key();
        let derived = derive_session_title(&pending.content, &pending.attachments);
        let mut emit_meta: Option<Json> = None;
        {
            let mut tasks = lock_unpoisoned(&self.tasks);
            if let Ok(Some(before)) = tasks.get_task_meta(&workspace_key, &target.task_id) {
                let before_title = before
                    .get("title")
                    .and_then(Json::as_str)
                    .unwrap_or("")
                    .to_string();
                if !derived.trim().is_empty() {
                    if let Ok(Some(updated)) = tasks.update_title_if_default(
                        &workspace_key,
                        &target.task_id,
                        &derived,
                        "first_input",
                    ) {
                        let after_title = updated
                            .get("title")
                            .and_then(Json::as_str)
                            .unwrap_or("")
                            .to_string();
                        if after_title != before_title {
                            self.remember_indexed_task_meta(&updated);
                            emit_meta = Some(updated);
                        }
                    }
                }
                let _ =
                    tasks.append_searchable_text(&workspace_key, &target.task_id, &pending.content);
            }
        }
        if !derived.trim().is_empty() {
            let aux = lock_unpoisoned(&self.aux);
            let _ = aux.update_session_title(&target.task_id, &derived, "first_input");
        }
        if let Some(meta) = emit_meta {
            crate::methods::emit_task_list_changed(self, &meta, "task_title_changed", None);
        }
    }

    /// Cancels the active turn for the target, optionally validating the
    /// foreground execution (input) id, and waits briefly for terminal cleanup.
    pub(crate) async fn stop_active_turn(
        &self,
        target: &TaskTarget,
        expected_input_id: Option<&str>,
    ) -> Result<(), witcode_rpc::Error> {
        let key = target.task_key();
        let mut emit_commands = false;
        let (cancel, receiver) = {
            let mut state = lock_unpoisoned(&self.state);
            if let Some(active) = state.active_turns.get_mut(&key) {
                if let Some(expected) = expected_input_id.filter(|value| !value.is_empty()) {
                    if active.input_id != expected {
                        return Err(witcode_rpc::Error::new(
                            "Stop rejected: expected foreground execution does not match",
                        ));
                    }
                }
                active.stopped = true;
                let cancel = active.cancel.clone();
                let (sender, receiver) = oneshot::channel();
                active.terminal_waiters.push(sender);
                state.pending_inputs.remove(&key);
                if let Some(commands) = state.runtime_commands.get_mut(&key) {
                    let before = commands.len();
                    commands.retain(|command| {
                        command.get("status").and_then(Json::as_str) != Some("accepted")
                    });
                    emit_commands = commands.len() != before;
                }
                (Some(cancel), Some(receiver))
            } else {
                state.pending_inputs.remove(&key);
                if let Some(commands) = state.runtime_commands.get_mut(&key) {
                    let before = commands.len();
                    commands.retain(|command| {
                        command.get("status").and_then(Json::as_str) != Some("accepted")
                    });
                    emit_commands = commands.len() != before;
                }
                (None, None)
            }
        };
        if emit_commands {
            self.emit_runtime_command_snapshot_updated(
                target,
                expected_input_id.unwrap_or(&target.task_id),
            );
        }
        if let (Some(cancel), Some(receiver)) = (cancel, receiver) {
            cancel.cancel();
            let _ = tokio::time::timeout(std::time::Duration::from_secs(5), receiver).await;
        }
        Ok(())
    }
}

fn pending_input_from_runtime_command(
    _target: &TaskTarget,
    command: &Json,
) -> Option<PendingInput> {
    let command_id = command.get("commandId").and_then(Json::as_str)?.to_string();
    let trace_id = command
        .get("traceId")
        .and_then(Json::as_str)
        .filter(|value| !value.is_empty())
        .unwrap_or(&command_id)
        .to_string();
    let content = command
        .get("content")
        .and_then(Json::as_str)
        .unwrap_or("")
        .to_string();
    let attachments = command
        .get("attachments")
        .and_then(Json::as_array)
        .cloned()
        .unwrap_or_default();
    Some(PendingInput {
        content,
        trace_id: trace_id.clone(),
        input_id: trace_id,
        attachments,
        runtime_command_id: Some(command_id.clone()),
        model_selection: None,
        mode: None,
        source_command_id: Some(command_id),
        bot_group_source: None,
    })
}
