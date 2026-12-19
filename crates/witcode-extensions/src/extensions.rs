//! `extensions` service: 6 methods plus `onDynamicContributions`, `onDynamicHostStatus` and
//! `onDynamicLogs`.

use std::sync::Arc;

use serde_json::{json, Map, Value as Json};
use witcode_rpc::{Error, EventListener, Subscription, Value};
use witcode_storage::paths::WitcodePaths;

use crate::extension_host::{
    host_error_to_rpc, validate_env, validate_mention_items, validate_resolved_scope,
    validate_workbench_report, ExtensionHostState, MentionToolRequest, MentionToolResponse,
};
use crate::extension_runtime::{ExtFailure, ExtensionOptions, ExtensionRuntime};
use crate::wire::{
    event_not_found, input_object, json_result, method_not_found, plain_error, void_result,
};

pub const CONTRIBUTIONS_EVENT: &str = "onDynamicContributions";
pub const HOST_STATUS_EVENT: &str = "onDynamicHostStatus";
pub const LOGS_EVENT: &str = "onDynamicLogs";

pub struct ExtensionsService {
    runtime: Arc<ExtensionRuntime>,
}

fn reject_unknown(map: &Map<String, Json>, allowed: &[&str], what: &str) -> Result<(), String> {
    if let Some(field) = map
        .keys()
        .find(|candidate| !allowed.contains(&candidate.as_str()))
    {
        return Err(format!("{what}: unknown field: {field}"));
    }
    Ok(())
}

fn mention_error(seq: u64, code: &str) -> Json {
    json!({ "seq": seq, "status": "error", "code": code })
}

fn tool_error_code(error: &crate::extension_host::ExtensionHostError) -> String {
    match error.code.as_deref() {
        Some(code) if code.starts_with("plugin_mention_") => code.to_owned(),
        Some(
            "session-unavailable" | "runtime-unavailable" | "witcode_agent_runtime_unavailable",
        ) => "session-unavailable".to_owned(),
        _ => "internal".to_owned(),
    }
}

impl ExtensionsService {
    pub fn new(paths: WitcodePaths) -> Self {
        Self::with_options(ExtensionOptions::new(paths))
    }

    pub fn with_options(options: ExtensionOptions) -> Self {
        Self {
            runtime: ExtensionRuntime::new(options),
        }
    }

    pub fn from_runtime(runtime: Arc<ExtensionRuntime>) -> Self {
        Self { runtime }
    }

    pub fn runtime(&self) -> Arc<ExtensionRuntime> {
        Arc::clone(&self.runtime)
    }

    pub fn listen(
        &self,
        event: &str,
        _arg: &Value,
        listener: EventListener,
    ) -> Result<Subscription, Error> {
        match event {
            CONTRIBUTIONS_EVENT => Ok(self.runtime.subscribe_contributions(listener)),
            HOST_STATUS_EVENT => Ok(self.runtime.subscribe_host_status(listener)),
            LOGS_EVENT => Ok(self.runtime.subscribe_logs(listener)),
            other => Err(event_not_found(other)),
        }
    }

    pub async fn dispatch(&self, command: &str, arg: &Value) -> Result<Value, Error> {
        let params = input_object(arg, command)?;
        match command {
            "executeCommand" => self.execute_command(&params).map(|()| void_result()),
            "provideMentionItems" => self.provide_mention_items(&params),
            "reload" => self.reload().map(|()| void_result()),
            "reportWorkbench" => self.report_workbench(&params).map(|()| void_result()),
            "reportEnv" => self.report_env(&params).map(|()| void_result()),
            "getLogs" => self.get_logs(&params).map(json_result),
            other => Err(method_not_found(other)),
        }
    }

    pub fn execute_command(&self, params: &Map<String, Json>) -> Result<(), Error> {
        let what = "executeCommand";
        reject_unknown(params, &["commandId", "scope"], what).map_err(plain_error)?;
        let command_id = match params.get("commandId") {
            Some(Json::String(text)) if !text.is_empty() => text.clone(),
            _ => {
                return Err(plain_error(
                    "executeCommand.commandId must be a non-empty string",
                ))
            }
        };
        let scope_json = params
            .get("scope")
            .ok_or_else(|| plain_error("executeCommand.scope is required"))?;
        let scope =
            validate_resolved_scope(scope_json, "executeCommand.scope").map_err(plain_error)?;
        let status = self.runtime.backend().status();
        if status.state != ExtensionHostState::Running {
            return Err(plain_error("extension host is not connected"));
        }
        // Fail closed for untrusted or unknown commands: only commands contributed by a plugin
        // that is currently enabled (and therefore trust-approved) may reach the extension host.
        if !self.runtime.command_declared(&command_id) {
            return Err(host_error_to_rpc(
                crate::extension_host::ExtensionHostError::with_code(
                    "not-declared",
                    format!("command is not declared by an enabled plugin: {command_id}"),
                ),
                "not-declared",
            ));
        }
        let invocation = json!({ "commandId": command_id, "scope": scope });
        self.runtime
            .backend()
            .execute_command(&invocation)
            .map(|_| ())
            .map_err(|error| plain_error(error.message))
    }

    pub fn provide_mention_items(&self, params: &Map<String, Json>) -> Result<Value, Error> {
        let what = "provideMentionItems";
        reject_unknown(params, &["entry", "query", "scope", "seq"], what).map_err(plain_error)?;
        let entry = match params.get("entry") {
            Some(Json::String(text)) if !text.is_empty() => text.clone(),
            _ => {
                return Err(plain_error(
                    "provideMentionItems.entry must be a non-empty string",
                ))
            }
        };
        let query = match params.get("query") {
            Some(Json::String(text)) if text.chars().count() <= 1000 => text.clone(),
            _ => {
                return Err(plain_error(
                    "provideMentionItems.query must be a string of at most 1000 characters",
                ))
            }
        };
        let scope_json = params
            .get("scope")
            .ok_or_else(|| plain_error("provideMentionItems.scope is required"))?;
        let scope = validate_resolved_scope(scope_json, "provideMentionItems.scope")
            .map_err(plain_error)?;
        let seq = match params.get("seq") {
            Some(Json::Number(number)) => number.as_u64().ok_or_else(|| {
                plain_error("provideMentionItems.seq must be a non-negative integer")
            })?,
            _ => {
                return Err(plain_error(
                    "provideMentionItems.seq must be a non-negative integer",
                ))
            }
        };
        let result = self.compute_mention_items(&entry, &query, &scope, seq);
        Ok(json_result(result))
    }

    fn compute_mention_items(&self, entry: &str, query: &str, scope: &Json, seq: u64) -> Json {
        let Some(item) = self.runtime.static_slot_item(entry) else {
            return mention_error(seq, "not-declared");
        };
        if item.slot != "composer.mention" {
            return mention_error(seq, "not-declared");
        }
        match item.target.kind.as_str() {
            "command" => {
                let status = self.runtime.backend().status();
                if status.state != ExtensionHostState::Running {
                    return mention_error(seq, "host-unavailable");
                }
                let invocation = json!({
                    "commandId": item.target.id,
                    "scope": scope,
                    "args": { "query": query },
                });
                match self.runtime.backend().execute_command(&invocation) {
                    Err(_) => mention_error(seq, "command-failed"),
                    Ok(result) => match validate_mention_items(&result) {
                        Ok(items) => json!({ "seq": seq, "status": "ok", "items": items }),
                        Err(_) => mention_error(seq, "invalid-result"),
                    },
                }
            }
            "tool" => {
                if scope.get("kind").and_then(Json::as_str) != Some("session") {
                    return mention_error(seq, "no-session");
                }
                let Some(tool_backend) = self.runtime.mention_tools() else {
                    return json!({ "seq": seq, "status": "unsupported" });
                };
                let workspace = scope.get("workspace").cloned().unwrap_or(Json::Null);
                let workspace_path = workspace
                    .get("workspacePath")
                    .and_then(Json::as_str)
                    .unwrap_or("")
                    .to_owned();
                let workspace_identity = workspace
                    .get("workspaceIdentity")
                    .and_then(Json::as_str)
                    .map(ToOwned::to_owned);
                let session_id = scope
                    .get("sessionId")
                    .and_then(Json::as_str)
                    .unwrap_or("")
                    .to_owned();
                let request = MentionToolRequest {
                    plugin_id: item.plugin_id.clone(),
                    tool_id: item.target.id.clone(),
                    query: query.to_owned(),
                    session_id,
                    workspace_path,
                    workspace_identity,
                };
                match tool_backend.call_mention_tool(&request) {
                    Err(error) => mention_error(seq, &tool_error_code(&error)),
                    Ok(MentionToolResponse {
                        supported: false, ..
                    }) => {
                        json!({ "seq": seq, "status": "unsupported" })
                    }
                    Ok(MentionToolResponse {
                        supported: true,
                        items,
                    }) => match validate_mention_items(&items) {
                        Ok(items) => json!({ "seq": seq, "status": "ok", "items": items }),
                        Err(_) => mention_error(seq, "invalid-result"),
                    },
                }
            }
            _ => mention_error(seq, "not-declared"),
        }
    }

    pub fn reload(&self) -> Result<(), Error> {
        self.runtime.reload().map_err(ExtFailure::into_rpc)
    }

    pub fn report_workbench(&self, params: &Map<String, Json>) -> Result<(), Error> {
        let value = Json::Object(params.clone());
        let report = validate_workbench_report(&value).map_err(plain_error)?;
        self.runtime.set_workbench(report);
        Ok(())
    }

    pub fn report_env(&self, params: &Map<String, Json>) -> Result<(), Error> {
        let value = Json::Object(params.clone());
        let env = validate_env(&value).map_err(plain_error)?;
        self.runtime.set_env(env);
        Ok(())
    }

    pub fn get_logs(&self, params: &Map<String, Json>) -> Result<Json, Error> {
        reject_unknown(params, &["sinceSeq"], "getLogs").map_err(plain_error)?;
        let since_seq =
            match params.get("sinceSeq") {
                None | Some(Json::Null) => None,
                Some(Json::Number(number)) => Some(number.as_u64().ok_or_else(|| {
                    plain_error("getLogs.sinceSeq must be a non-negative integer")
                })?),
                Some(_) => {
                    return Err(plain_error(
                        "getLogs.sinceSeq must be a non-negative integer",
                    ))
                }
            };
        let raw = self
            .runtime
            .backend()
            .get_logs(since_seq)
            .map_err(|error| host_error_to_rpc(error, "internal"))?;
        let entries = raw
            .get("entries")
            .and_then(Json::as_array)
            .cloned()
            .unwrap_or_default();
        let mut last_seq = raw.get("lastSeq").and_then(Json::as_u64).unwrap_or(0);
        let mut filtered = Vec::new();
        for entry in entries {
            if let Some(seq) = entry.get("seq").and_then(Json::as_u64) {
                if seq > last_seq {
                    last_seq = seq;
                }
                if let Some(since) = since_seq {
                    if seq <= since {
                        continue;
                    }
                }
            }
            filtered.push(entry);
        }
        Ok(json!({ "entries": filtered, "lastSeq": last_seq }))
    }
}
