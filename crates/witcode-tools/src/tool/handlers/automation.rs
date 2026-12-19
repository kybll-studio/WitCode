//! Cron automation tools (CronCreate / CronUpdate / CronDelete / CronList /
//! CronPauseSelf) and idle-time OffPeak tools (OffPeakCreate / OffPeakList).

use std::sync::Arc;

use async_trait::async_trait;
use serde_json::{json, Value};

use crate::error::{ToolError, ToolHandlerFailure};
use crate::tool::context::ToolContext;
use crate::tool::spec::{ToolHandler, ToolSpec};
use crate::types::{RiskLevel, SideEffectScope, ToolMetadata, ToolPermissionPatternSource};

use super::support::{
    check_allowed_fields, configuration_error, execution_error, handler_failure, permission_denied,
    with_timeout, PermBuilder,
};

pub const CRON_CREATE_TOOL_NAME: &str = "CronCreate";
pub const CRON_UPDATE_TOOL_NAME: &str = "CronUpdate";
pub const CRON_DELETE_TOOL_NAME: &str = "CronDelete";
pub const CRON_LIST_TOOL_NAME: &str = "CronList";
pub const CRON_PAUSE_SELF_TOOL_NAME: &str = "CronPauseSelf";
pub const OFF_PEAK_CREATE_TOOL_NAME: &str = "OffPeakCreate";
pub const OFF_PEAK_LIST_TOOL_NAME: &str = "OffPeakList";

const CRON_MAX_MODEL_BYTES: usize = 32_000;

fn require_trimmed_string(
    object: &serde_json::Map<String, Value>,
    key: &str,
) -> Result<String, String> {
    let Some(value) = object.get(key) else {
        return Err(format!("`{key}` is required"));
    };
    let Some(text) = value.as_str() else {
        return Err(format!("`{key}` must be a string"));
    };
    if text.trim().is_empty() {
        return Err(format!("`{key}` must contain at least 1 character"));
    }
    Ok(text.trim().to_string())
}

fn optional_trimmed_string(
    object: &serde_json::Map<String, Value>,
    key: &str,
) -> Result<Option<String>, String> {
    match object.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(text)) => {
            if text.trim().is_empty() {
                return Err(format!("`{key}` must contain at least 1 character"));
            }
            Ok(Some(text.trim().to_string()))
        }
        Some(_) => Err(format!("`{key}` must be a string")),
    }
}

fn optional_bool(
    object: &serde_json::Map<String, Value>,
    key: &str,
) -> Result<Option<bool>, String> {
    match object.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Bool(value)) => Ok(Some(*value)),
        Some(_) => Err(format!("`{key}` must be a boolean")),
    }
}

fn has_relative_delay(object: &serde_json::Map<String, Value>) -> bool {
    matches!(object.get("delayMinutes"), Some(Value::Number(_)))
}

fn validate_interval_unit(object: &serde_json::Map<String, Value>) -> Result<(), String> {
    if let Some(value) = object.get("intervalUnit") {
        if !value.is_null() {
            let Some(unit) = value.as_str() else {
                return Err("`intervalUnit` must be a string".to_string());
            };
            if !matches!(
                unit,
                "minute" | "hourly" | "daily" | "weekly" | "monthly" | "yearly"
            ) {
                return Err(
                    "`intervalUnit` must be one of minute, hourly, daily, weekly, monthly, yearly"
                        .to_string(),
                );
            }
        }
    }
    if let Some(value) = object.get("interval") {
        if !value.is_null() {
            let Some(interval) = value.as_i64() else {
                return Err("`interval` must be an integer".to_string());
            };
            if !(1..=200).contains(&interval) {
                return Err("`interval` must be between 1 and 200".to_string());
            }
        }
    }
    Ok(())
}

fn validate_cron_create(input: &Value) -> Result<(), String> {
    check_allowed_fields(
        input,
        &[
            "cron",
            "delayMinutes",
            "prompt",
            "title",
            "recurring",
            "maxRuns",
            "intervalUnit",
            "interval",
        ],
    )?;
    let object = input.as_object().expect("checked object");
    let _ = require_trimmed_string(object, "prompt")?;
    let _ = require_trimmed_string(object, "title")?;
    let cron = optional_trimmed_string(object, "cron")?;
    if let Some(value) = object.get("delayMinutes") {
        if !value.is_null() {
            let Some(number) = value.as_i64() else {
                return Err("`delayMinutes` must be an integer".to_string());
            };
            if number <= 0 || number > 525_600 {
                return Err("`delayMinutes` must be a positive integer up to 525600".to_string());
            }
        }
    }
    if let Some(value) = object.get("maxRuns") {
        if !value.is_null() {
            let Some(number) = value.as_i64() else {
                return Err("`maxRuns` must be an integer".to_string());
            };
            if number <= 0 {
                return Err("`maxRuns` must be a positive integer".to_string());
            }
        }
    }
    let recurring = optional_bool(object, "recurring")?;
    validate_interval_unit(object)?;
    let interval_unit = object
        .get("intervalUnit")
        .filter(|value| !value.is_null())
        .and_then(Value::as_str);
    let interval = object.get("interval").filter(|value| !value.is_null());
    let has_delay = has_relative_delay(object);
    if !has_delay && cron.is_none() {
        return Err("cron is required when delayMinutes is not set".to_string());
    }
    if has_delay && cron.is_some() {
        return Err(
            "a relative delay must omit cron; the host computes the schedule from its real clock"
                .to_string(),
        );
    }
    if has_delay && recurring == Some(true) {
        return Err(
            "a relative delay creates a one-shot automation and cannot use recurring=true"
                .to_string(),
        );
    }
    if has_delay && object.get("maxRuns").is_some_and(|value| !value.is_null()) {
        return Err("a relative delay runs once and cannot use maxRuns".to_string());
    }
    if interval_unit.is_some() && has_delay {
        return Err(
            "intervalUnit is a recurring carrier and cannot combine with a relative delayMinutes"
                .to_string(),
        );
    }
    if interval_unit.is_some() != interval.is_some() {
        return Err("intervalUnit and interval must be set together".to_string());
    }
    if interval_unit.is_some() && recurring == Some(false) {
        return Err("intervalUnit is a recurring carrier and requires recurring=true".to_string());
    }
    if interval_unit.is_some() && object.get("maxRuns").is_some_and(|value| !value.is_null()) {
        return Err(
            "intervalUnit is a recurring carrier and cannot combine with maxRuns".to_string(),
        );
    }
    Ok(())
}

fn validate_cron_update(input: &Value) -> Result<(), String> {
    check_allowed_fields(
        input,
        &[
            "id",
            "cron",
            "prompt",
            "title",
            "recurring",
            "maxRuns",
            "intervalUnit",
            "interval",
        ],
    )?;
    let object = input.as_object().expect("checked object");
    let _ = require_trimmed_string(object, "id")?;
    let _ = require_trimmed_string(object, "title")?;
    let _ = optional_trimmed_string(object, "cron")?;
    let _ = optional_trimmed_string(object, "prompt")?;
    let recurring = optional_bool(object, "recurring")?;
    if let Some(value) = object.get("maxRuns") {
        if !value.is_null() {
            let Some(number) = value.as_i64() else {
                return Err("`maxRuns` must be an integer or null".to_string());
            };
            if number <= 0 {
                return Err("`maxRuns` must be a positive integer".to_string());
            }
        }
    }
    validate_interval_unit(object)?;
    let interval_unit = object
        .get("intervalUnit")
        .filter(|value| !value.is_null())
        .and_then(Value::as_str);
    let interval = object.get("interval").filter(|value| !value.is_null());
    let max_runs_is_null = matches!(object.get("maxRuns"), Some(Value::Null));
    let max_runs_is_number = matches!(object.get("maxRuns"), Some(Value::Number(_)));
    if !(object.get("cron").is_some()
        || object.get("prompt").is_some()
        || object.get("title").is_some()
        || object.get("recurring").is_some()
        || object.get("maxRuns").is_some()
        || object.get("intervalUnit").is_some()
        || object.get("interval").is_some())
    {
        return Err("CronUpdate requires at least one field to update".to_string());
    }
    if max_runs_is_null && recurring != Some(true) {
        return Err("Clearing maxRuns requires recurring=true in the same update".to_string());
    }
    if recurring == Some(true) && max_runs_is_number {
        return Err("recurring=true cannot be combined with a numeric maxRuns".to_string());
    }
    if interval_unit.is_some() != interval.is_some() {
        return Err("intervalUnit and interval must be set together".to_string());
    }
    if interval_unit.is_some() && recurring == Some(false) {
        return Err(
            "intervalUnit is a recurring carrier and cannot combine with recurring=false"
                .to_string(),
        );
    }
    if interval_unit.is_some()
        && object.get("maxRuns").is_some()
        && !(max_runs_is_null && recurring == Some(true))
    {
        return Err(
            "intervalUnit is a recurring carrier and only allows maxRuns=null with recurring=true"
                .to_string(),
        );
    }
    Ok(())
}

fn validate_id_only(input: &Value) -> Result<(), String> {
    check_allowed_fields(input, &["id"])?;
    let object = input.as_object().expect("checked object");
    let _ = require_trimmed_string(object, "id")?;
    Ok(())
}

fn validate_empty_object(input: &Value) -> Result<(), String> {
    check_allowed_fields(input, &[])?;
    Ok(())
}

fn validate_off_peak_create(input: &Value) -> Result<(), String> {
    check_allowed_fields(
        input,
        &["title", "prompt", "permissionMode", "model", "thoughtLevel"],
    )?;
    let object = input.as_object().expect("checked object");
    let _ = require_trimmed_string(object, "title")?;
    let _ = require_trimmed_string(object, "prompt")?;
    if let Some(value) = object.get("permissionMode") {
        if !value.is_null() {
            let Some(mode) = value.as_str() else {
                return Err("`permissionMode` must be a string".to_string());
            };
            if !matches!(mode, "build" | "edit" | "plan" | "yolo" | "guarded") {
                return Err(
                    "`permissionMode` must be one of build, edit, plan, yolo, guarded".to_string(),
                );
            }
        }
    }
    let _ = optional_trimmed_string(object, "model")?;
    let _ = optional_trimmed_string(object, "thoughtLevel")?;
    Ok(())
}

fn validate_tool_input(tool: &'static str, input: &Value) -> Result<(), ToolHandlerFailure> {
    let outcome = match tool {
        CRON_CREATE_TOOL_NAME => validate_cron_create(input),
        CRON_UPDATE_TOOL_NAME => validate_cron_update(input),
        CRON_DELETE_TOOL_NAME => validate_id_only(input),
        CRON_LIST_TOOL_NAME | CRON_PAUSE_SELF_TOOL_NAME | OFF_PEAK_LIST_TOOL_NAME => {
            validate_empty_object(input)
        }
        OFF_PEAK_CREATE_TOOL_NAME => validate_off_peak_create(input),
        _ => Ok(()),
    };
    outcome.map_err(|message| ToolHandlerFailure::new(1, message))
}

fn assert_not_automation_turn(context: &ToolContext, tool_name: &str) -> Result<(), ToolError> {
    if context.automation_turn {
        return Err(permission_denied(format!(
            "{tool_name} is not allowed while running a scheduled automation."
        )));
    }
    Ok(())
}

fn assert_not_off_peak_turn(context: &ToolContext, tool_name: &str) -> Result<(), ToolError> {
    if context.off_peak_turn {
        return Err(permission_denied(format!(
            "{tool_name} is not allowed while running an idle-time task."
        )));
    }
    Ok(())
}

fn project_automation(automation: &Value) -> Result<Value, ToolError> {
    let Some(object) = automation.as_object() else {
        return Err(execution_error(
            "automation_invalid_response",
            "AutomationPort returned a non-object automation",
        ));
    };
    let automation_id = object
        .get("automationId")
        .and_then(Value::as_str)
        .filter(|value| !value.trim().is_empty());
    if automation_id.is_none() {
        return Err(execution_error(
            "automation_invalid_response",
            "AutomationPort returned an automation without automationId",
        ));
    }
    const KEYS: [&str; 14] = [
        "automationId",
        "title",
        "cronExpr",
        "prompt",
        "enabled",
        "lifecycleStatus",
        "nextRunAt",
        "lastRunAt",
        "runCount",
        "recurring",
        "maxRuns",
        "modelSelection",
        "mode",
        "scheduleRule",
    ];
    let mut projected = serde_json::Map::new();
    for key in KEYS {
        if let Some(value) = object.get(key) {
            projected.insert(key.to_string(), value.clone());
        }
    }
    // Contract-required fields with deterministic defaults if a host omits them.
    projected.entry("title").or_insert_with(|| json!(""));
    projected
        .entry("cronExpr")
        .or_insert_with(|| json!("* * * * *"));
    projected.entry("prompt").or_insert_with(|| json!(""));
    projected.entry("enabled").or_insert_with(|| json!(true));
    projected
        .entry("lifecycleStatus")
        .or_insert_with(|| json!("active"));
    projected.entry("runCount").or_insert_with(|| json!(0));
    projected.entry("recurring").or_insert_with(|| json!(true));
    Ok(Value::Object(projected))
}

fn validate_or_error<F>(input: &Value, validate: F) -> Result<(), ToolError>
where
    F: FnOnce(&Value) -> Result<(), String>,
{
    validate(input).map_err(|message| handler_failure(1, message))
}

pub struct CronCreateHandler;

#[async_trait]
impl ToolHandler for CronCreateHandler {
    async fn handle(&self, input: Value, context: &ToolContext) -> Result<Value, ToolError> {
        assert_not_automation_turn(context, CRON_CREATE_TOOL_NAME)?;
        validate_or_error(&input, validate_cron_create)?;
        let Some(port) = context.ports.automation.clone() else {
            return Err(configuration_error(format!(
                "AutomationPort is not configured for {CRON_CREATE_TOOL_NAME}"
            )));
        };
        let automation = port.create(&input, context).await?;
        let projected = project_automation(&automation)?;
        let automation_id = projected["automationId"].as_str().unwrap_or("");
        Ok(json!({
            "automation": projected,
            "message": format!("Created automation {automation_id}."),
        }))
    }
}

pub struct CronUpdateHandler;

#[async_trait]
impl ToolHandler for CronUpdateHandler {
    async fn handle(&self, input: Value, context: &ToolContext) -> Result<Value, ToolError> {
        assert_not_automation_turn(context, CRON_UPDATE_TOOL_NAME)?;
        validate_or_error(&input, validate_cron_update)?;
        let Some(port) = context.ports.automation.clone() else {
            return Err(configuration_error(format!(
                "AutomationPort is not configured for {CRON_UPDATE_TOOL_NAME}"
            )));
        };
        let automation = port.update(&input, context).await?;
        let projected = project_automation(&automation)?;
        let automation_id = projected["automationId"].as_str().unwrap_or("");
        Ok(json!({
            "automation": projected,
            "message": format!("Updated automation {automation_id}."),
        }))
    }
}

pub struct CronDeleteHandler;

#[async_trait]
impl ToolHandler for CronDeleteHandler {
    async fn handle(&self, input: Value, context: &ToolContext) -> Result<Value, ToolError> {
        assert_not_automation_turn(context, CRON_DELETE_TOOL_NAME)?;
        validate_or_error(&input, validate_id_only)?;
        let id = input["id"].as_str().unwrap_or("").trim().to_string();
        let Some(port) = context.ports.automation.clone() else {
            return Err(configuration_error(format!(
                "AutomationPort is not configured for {CRON_DELETE_TOOL_NAME}"
            )));
        };
        let deleted = port.delete(&id, context).await?;
        let message = if deleted {
            format!("Deleted automation {id}.")
        } else {
            format!("Automation {id} was not found in the current workspace.")
        };
        Ok(json!({"deleted": deleted, "id": id, "message": message}))
    }
}

pub struct CronListHandler;

#[async_trait]
impl ToolHandler for CronListHandler {
    async fn handle(&self, input: Value, context: &ToolContext) -> Result<Value, ToolError> {
        validate_or_error(&input, validate_empty_object)?;
        let Some(port) = context.ports.automation.clone() else {
            return Err(configuration_error(format!(
                "AutomationPort is not configured for {CRON_LIST_TOOL_NAME}"
            )));
        };
        let automations = port.list(context).await?;
        let projected = automations
            .iter()
            .map(project_automation)
            .collect::<Result<Vec<_>, _>>()?;
        Ok(json!({ "automations": projected }))
    }
}

pub struct CronPauseSelfHandler;

#[async_trait]
impl ToolHandler for CronPauseSelfHandler {
    async fn handle(&self, input: Value, context: &ToolContext) -> Result<Value, ToolError> {
        let automation_id = context
            .automation_id
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(|value| value.to_string());
        let Some(automation_id) = automation_id else {
            return Err(permission_denied(
                "CronPauseSelf is only available while running a scheduled automation.",
            ));
        };
        validate_or_error(&input, validate_empty_object)?;
        let Some(port) = context.ports.automation.clone() else {
            return Err(configuration_error(format!(
                "AutomationPort is not configured for {CRON_PAUSE_SELF_TOOL_NAME}"
            )));
        };
        let paused = port.pause_self(&automation_id, context).await?.is_some();
        let message = if paused {
            format!(
                "Paused automation {automation_id}. It will not run on schedule until the user resumes it."
            )
        } else {
            format!(
                "Automation {automation_id} is not active (already paused, completed, failed, or deleted), so nothing changed."
            )
        };
        Ok(json!({"paused": paused, "id": automation_id, "message": message}))
    }
}

pub struct OffPeakCreateHandler;

#[async_trait]
impl ToolHandler for OffPeakCreateHandler {
    async fn handle(&self, input: Value, context: &ToolContext) -> Result<Value, ToolError> {
        assert_not_off_peak_turn(context, OFF_PEAK_CREATE_TOOL_NAME)?;
        validate_or_error(&input, validate_off_peak_create)?;
        let Some(port) = context.ports.off_peak.clone() else {
            return Err(configuration_error(format!(
                "OffPeakPort is not configured for {OFF_PEAK_CREATE_TOOL_NAME}"
            )));
        };
        let task = port.create(&input, context).await?;
        let Some(task_object) = task.as_object() else {
            return Err(execution_error(
                "offpeak_invalid_response",
                "OffPeakPort returned a non-object task",
            ));
        };
        let task_id = task_object
            .get("offPeakTaskId")
            .and_then(Value::as_str)
            .filter(|value| !value.trim().is_empty())
            .ok_or_else(|| {
                execution_error(
                    "offpeak_invalid_response",
                    "OffPeakPort returned a task without offPeakTaskId",
                )
            })?;
        let message = match task_object.get("queuePosition").and_then(Value::as_i64) {
            Some(position) => {
                format!("Created idle-time task {task_id} (#{position} in queue).")
            }
            None => format!("Created idle-time task {task_id}."),
        };
        Ok(json!({"task": task, "message": message}))
    }
}

pub struct OffPeakListHandler;

#[async_trait]
impl ToolHandler for OffPeakListHandler {
    async fn handle(&self, input: Value, context: &ToolContext) -> Result<Value, ToolError> {
        validate_or_error(&input, validate_empty_object)?;
        let Some(port) = context.ports.off_peak.clone() else {
            return Err(configuration_error(format!(
                "OffPeakPort is not configured for {OFF_PEAK_LIST_TOOL_NAME}"
            )));
        };
        let tasks = port.list(context).await?;
        Ok(json!({ "tasks": tasks }))
    }
}

fn cron_title_schema() -> Value {
    json!({"type": "string", "minLength": 1})
}

fn interval_unit_schema() -> Value {
    json!({"type": "string", "enum": ["minute", "hourly", "daily", "weekly", "monthly", "yearly"]})
}

pub fn create_cron_create_tool_spec() -> ToolSpec {
    let metadata = ToolMetadata::new(
        CRON_CREATE_TOOL_NAME,
        false,
        false,
        false,
        SideEffectScope::Workspace,
        RiskLevel::Medium,
        true,
    )
    .description(
        "Create a persistent scheduled automation in the current workspace. It uses the host's real current clock for relative delayMinutes schedules, or a standard 5-field cron expression in the user's local timezone for absolute/recurring schedules, and survives app restarts. The prompt must describe the final scheduled work directly and must never ask the run to create, schedule, or configure another automation or call CronCreate.",
    )
    .should_defer(true)
    .timeout_ms(30_000)
    .max_output_bytes(CRON_MAX_MODEL_BYTES);
    let mut metadata = metadata;
    metadata.search_hint = Some("schedule a recurring or one-shot prompt".to_string());
    let permission = PermBuilder::new(
        "automation.create",
        "CronCreate creates a scheduled background automation for this workspace",
    )
    .risk(RiskLevel::Medium)
    .scope(SideEffectScope::Workspace)
    .needs_approval(true)
    .patterns(&[
        ToolPermissionPatternSource::ToolName,
        ToolPermissionPatternSource::Input,
    ])
    .build();
    let schema = json!({
        "type": "object",
        "properties": {
            "cron": {"type": "string", "minLength": 1},
            "delayMinutes": {
                "anyOf": [
                    {"type": "integer", "minimum": 1, "maximum": 525600},
                    {"type": "null"}
                ]
            },
            "prompt": {"type": "string", "minLength": 1},
            "title": cron_title_schema(),
            "recurring": {"type": "boolean"},
            "maxRuns": {"type": "integer", "minimum": 1},
            "intervalUnit": interval_unit_schema(),
            "interval": {"type": "integer", "minimum": 1, "maximum": 200}
        },
        "required": ["prompt", "title"],
        "additionalProperties": false
    });
    let mut spec = with_timeout(
        ToolSpec::new(
            metadata,
            "Create a scheduled automation for the current workspace",
            permission,
            Arc::new(CronCreateHandler),
            schema,
        ),
        30_000,
        Some(30_000),
    );
    spec.validate_input = Some(Arc::new(|input, _ctx| {
        validate_tool_input(CRON_CREATE_TOOL_NAME, input)
    }));
    spec
}

pub fn create_cron_update_tool_spec() -> ToolSpec {
    let metadata = ToolMetadata::new(
        CRON_UPDATE_TOOL_NAME,
        false,
        false,
        false,
        SideEffectScope::Workspace,
        RiskLevel::Medium,
        true,
    )
    .description(
        "Update selected definition fields of an existing scheduled automation in the current workspace while preserving its id and run history.",
    )
    .should_defer(true)
    .timeout_ms(30_000)
    .max_output_bytes(CRON_MAX_MODEL_BYTES);
    let permission = PermBuilder::new(
        "automation.update",
        "CronUpdate changes a scheduled background automation in this workspace",
    )
    .risk(RiskLevel::Medium)
    .scope(SideEffectScope::Workspace)
    .needs_approval(true)
    .patterns(&[
        ToolPermissionPatternSource::ToolName,
        ToolPermissionPatternSource::Input,
    ])
    .build();
    let schema = json!({
        "type": "object",
        "properties": {
            "id": {"type": "string", "minLength": 1},
            "cron": {"type": "string", "minLength": 1},
            "prompt": {"type": "string", "minLength": 1},
            "title": cron_title_schema(),
            "recurring": {"type": "boolean"},
            "maxRuns": {
                "anyOf": [
                    {"type": "integer", "minimum": 1},
                    {"type": "null"}
                ]
            },
            "intervalUnit": interval_unit_schema(),
            "interval": {"type": "integer", "minimum": 1, "maximum": 200}
        },
        "required": ["id", "title"],
        "additionalProperties": false
    });
    let mut spec = with_timeout(
        ToolSpec::new(
            metadata,
            "Update an existing scheduled automation for the current workspace",
            permission,
            Arc::new(CronUpdateHandler),
            schema,
        ),
        30_000,
        Some(30_000),
    );
    spec.validate_input = Some(Arc::new(|input, _ctx| {
        validate_tool_input(CRON_UPDATE_TOOL_NAME, input)
    }));
    spec
}

pub fn create_cron_delete_tool_spec() -> ToolSpec {
    let metadata = ToolMetadata::new(
        CRON_DELETE_TOOL_NAME,
        false,
        true,
        false,
        SideEffectScope::Workspace,
        RiskLevel::Medium,
        true,
    )
    .description("Delete a scheduled automation from the current workspace by automation id.")
    .should_defer(true)
    .search_hint("cancel a scheduled cron job")
    .timeout_ms(30_000)
    .max_output_bytes(CRON_MAX_MODEL_BYTES);
    let permission = PermBuilder::new(
        "automation.delete",
        "CronDelete removes a scheduled background automation from this workspace",
    )
    .risk(RiskLevel::Medium)
    .scope(SideEffectScope::Workspace)
    .needs_approval(true)
    .patterns(&[
        ToolPermissionPatternSource::ToolName,
        ToolPermissionPatternSource::Input,
    ])
    .build();
    let schema = json!({
        "type": "object",
        "properties": {
            "id": {"type": "string", "minLength": 1}
        },
        "required": ["id"],
        "additionalProperties": false
    });
    let mut spec = with_timeout(
        ToolSpec::new(
            metadata,
            "Delete a scheduled automation from the current workspace",
            permission,
            Arc::new(CronDeleteHandler),
            schema,
        ),
        30_000,
        Some(30_000),
    );
    spec.validate_input = Some(Arc::new(|input, _ctx| {
        validate_tool_input(CRON_DELETE_TOOL_NAME, input)
    }));
    spec
}

pub fn create_cron_list_tool_spec() -> ToolSpec {
    let metadata = ToolMetadata::new(
        CRON_LIST_TOOL_NAME,
        true,
        false,
        true,
        SideEffectScope::None,
        RiskLevel::Low,
        false,
    )
    .description("List scheduled automations in the current workspace.")
    .should_defer(true)
    .search_hint("list active cron jobs")
    .timeout_ms(30_000)
    .max_output_bytes(CRON_MAX_MODEL_BYTES);
    let permission = PermBuilder::new(
        "automation.read",
        "CronList only reads scheduled automations for this workspace",
    )
    .risk(RiskLevel::Low)
    .scope(SideEffectScope::None)
    .needs_approval(false)
    .patterns(&[ToolPermissionPatternSource::ToolName])
    .allow_patterns(&[ToolPermissionPatternSource::ToolName])
    .build();
    let schema = json!({
        "type": "object",
        "properties": {},
        "additionalProperties": false
    });
    let mut spec = with_timeout(
        ToolSpec::new(
            metadata,
            "List scheduled automations in the current workspace",
            permission,
            Arc::new(CronListHandler),
            schema,
        ),
        30_000,
        Some(30_000),
    );
    spec.validate_input = Some(Arc::new(|input, _ctx| {
        validate_tool_input(CRON_LIST_TOOL_NAME, input)
    }));
    spec
}

pub fn create_cron_pause_self_tool_spec() -> ToolSpec {
    let metadata = ToolMetadata::new(
        CRON_PAUSE_SELF_TOOL_NAME,
        false,
        false,
        false,
        SideEffectScope::Workspace,
        RiskLevel::Low,
        false,
    )
    .description(
        "Pause the scheduled automation that triggered the current run so it stops running on schedule until the user resumes it. It only targets the automation of this run, takes no input, and cannot change the automation definition.",
    )
    .should_defer(true)
    .search_hint("pause the automation that triggered this run")
    .timeout_ms(30_000)
    .max_output_bytes(CRON_MAX_MODEL_BYTES);
    let permission = PermBuilder::new(
        "automation.pause",
        "CronPauseSelf only pauses the automation that triggered the current run",
    )
    .risk(RiskLevel::Low)
    .scope(SideEffectScope::Workspace)
    .needs_approval(false)
    .patterns(&[ToolPermissionPatternSource::ToolName])
    .allow_patterns(&[ToolPermissionPatternSource::ToolName])
    .build();
    let schema = json!({
        "type": "object",
        "properties": {},
        "additionalProperties": false
    });
    let mut spec = with_timeout(
        ToolSpec::new(
            metadata,
            "Pause the automation that triggered the current run",
            permission,
            Arc::new(CronPauseSelfHandler),
            schema,
        ),
        30_000,
        Some(30_000),
    );
    spec.validate_input = Some(Arc::new(|input, _ctx| {
        validate_tool_input(CRON_PAUSE_SELF_TOOL_NAME, input)
    }));
    spec
}

pub fn create_off_peak_create_tool_spec() -> ToolSpec {
    let metadata = ToolMetadata::new(
        OFF_PEAK_CREATE_TOOL_NAME,
        false,
        false,
        false,
        SideEffectScope::Workspace,
        RiskLevel::Medium,
        true,
    )
    .description(
        "Create a one-off idle-time task in the current workspace: it takes a queue ticket immediately and later runs unattended in THIS session (with the full conversation history) when the server grants off-peak compute, at no plan-quota cost. There is no guaranteed start time. Unlike CronCreate (recurring or clock-scheduled work), use this for deferrable work the user wants done cheaply 'when compute is idle'. The prompt must describe the final work directly and must never ask the run to create, schedule, or configure another idle-time task or automation.",
    )
    .should_defer(true)
    .timeout_ms(30_000)
    .max_output_bytes(CRON_MAX_MODEL_BYTES);
    let permission = PermBuilder::new(
        "offpeak.create",
        "OffPeakCreate queues an unattended idle-time task and consumes a free take-number quota",
    )
    .risk(RiskLevel::Medium)
    .scope(SideEffectScope::Workspace)
    .needs_approval(true)
    .patterns(&[
        ToolPermissionPatternSource::ToolName,
        ToolPermissionPatternSource::Input,
    ])
    .build();
    let schema = json!({
        "type": "object",
        "properties": {
            "title": {"type": "string", "minLength": 1},
            "prompt": {"type": "string", "minLength": 1},
            "permissionMode": {
                "type": "string",
                "enum": ["build", "edit", "plan", "yolo", "guarded"]
            },
            "model": {"type": "string", "minLength": 1},
            "thoughtLevel": {"type": "string", "minLength": 1}
        },
        "required": ["title", "prompt"],
        "additionalProperties": false
    });
    let mut spec = with_timeout(
        ToolSpec::new(
            metadata,
            "Create an idle-time task queued for free off-peak execution",
            permission,
            Arc::new(OffPeakCreateHandler),
            schema,
        ),
        30_000,
        Some(30_000),
    );
    spec.validate_input = Some(Arc::new(|input, _ctx| {
        validate_tool_input(OFF_PEAK_CREATE_TOOL_NAME, input)
    }));
    spec
}

pub fn create_off_peak_list_tool_spec() -> ToolSpec {
    let metadata = ToolMetadata::new(
        OFF_PEAK_LIST_TOOL_NAME,
        true,
        false,
        true,
        SideEffectScope::None,
        RiskLevel::Low,
        false,
    )
    .description(
        "List idle-time tasks in the current workspace with status and queue position. Read-only.",
    )
    .should_defer(true)
    .timeout_ms(30_000)
    .max_output_bytes(CRON_MAX_MODEL_BYTES);
    let permission = PermBuilder::new(
        "offpeak.read",
        "OffPeakList only reads idle-time tasks for this workspace",
    )
    .risk(RiskLevel::Low)
    .scope(SideEffectScope::None)
    .needs_approval(false)
    .patterns(&[ToolPermissionPatternSource::ToolName])
    .allow_patterns(&[ToolPermissionPatternSource::ToolName])
    .build();
    let schema = json!({
        "type": "object",
        "properties": {},
        "additionalProperties": false
    });
    let mut spec = with_timeout(
        ToolSpec::new(
            metadata,
            "List idle-time tasks for the current workspace",
            permission,
            Arc::new(OffPeakListHandler),
            schema,
        ),
        30_000,
        Some(30_000),
    );
    spec.validate_input = Some(Arc::new(|input, _ctx| {
        validate_tool_input(OFF_PEAK_LIST_TOOL_NAME, input)
    }));
    spec
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::error::{CoreError, CoreErrorType};
    use crate::tool::ports::{AutomationPort, OffPeakPort, ToolPorts};

    fn sample_automation(id: &str) -> Value {
        json!({
            "automationId": id,
            "title": "drink water",
            "cronExpr": "*/20 * * * *",
            "prompt": "drink water",
            "enabled": true,
            "lifecycleStatus": "active",
            "runCount": 0,
            "recurring": true
        })
    }

    struct FakeAutomationPort;

    #[async_trait]
    impl AutomationPort for FakeAutomationPort {
        async fn create(&self, input: &Value, _context: &ToolContext) -> Result<Value, CoreError> {
            assert_eq!(input["prompt"], "drink water");
            Ok(sample_automation("auto_1"))
        }

        async fn update(&self, input: &Value, _context: &ToolContext) -> Result<Value, CoreError> {
            let mut automation = sample_automation(input["id"].as_str().unwrap());
            automation["title"] = input["title"].clone();
            Ok(automation)
        }

        async fn delete(&self, id: &str, _context: &ToolContext) -> Result<bool, CoreError> {
            Ok(id == "auto_1")
        }

        async fn list(&self, _context: &ToolContext) -> Result<Vec<Value>, CoreError> {
            Ok(vec![sample_automation("auto_1")])
        }

        async fn pause_self(
            &self,
            id: &str,
            _context: &ToolContext,
        ) -> Result<Option<Value>, CoreError> {
            Ok((id == "auto_1").then(|| sample_automation(id)))
        }
    }

    fn cron_ctx(dir: &std::path::Path) -> ToolContext {
        ToolContext::new(dir, dir, "session-cron").with_ports(ToolPorts {
            automation: Some(Arc::new(FakeAutomationPort)),
            ..Default::default()
        })
    }

    #[tokio::test]
    async fn cron_create_update_list_delete_roundtrip() {
        let dir = tempfile::tempdir().unwrap();
        let ctx = cron_ctx(dir.path());
        let created = CronCreateHandler
            .handle(
                json!({"cron": "*/20 * * * *", "prompt": "drink water", "title": "每20分钟喝水提醒"}),
                &ctx,
            )
            .await
            .unwrap();
        assert_eq!(created["automation"]["automationId"], "auto_1");
        assert_eq!(created["message"], "Created automation auto_1.");
        let updated = CronUpdateHandler
            .handle(
                json!({"id": "auto_1", "title": "每5分钟喝水提醒", "cron": "*/5 * * * *"}),
                &ctx,
            )
            .await
            .unwrap();
        assert_eq!(updated["automation"]["title"], "每5分钟喝水提醒");
        assert_eq!(updated["message"], "Updated automation auto_1.");
        let listed = CronListHandler.handle(json!({}), &ctx).await.unwrap();
        assert_eq!(listed["automations"].as_array().unwrap().len(), 1);
        let deleted = CronDeleteHandler
            .handle(json!({"id": "auto_1"}), &ctx)
            .await
            .unwrap();
        assert_eq!(deleted["deleted"], true);
        assert_eq!(deleted["message"], "Deleted automation auto_1.");
        let missing = CronDeleteHandler
            .handle(json!({"id": "auto_2"}), &ctx)
            .await
            .unwrap();
        assert_eq!(missing["deleted"], false);
        assert!(missing["message"]
            .as_str()
            .unwrap()
            .contains("was not found"));
    }

    #[tokio::test]
    async fn cron_pause_self_uses_runtime_identity_only() {
        let dir = tempfile::tempdir().unwrap();
        let ctx = cron_ctx(dir.path());
        let error = CronPauseSelfHandler
            .handle(json!({}), &ctx)
            .await
            .unwrap_err();
        match error {
            ToolError::Core(core) => {
                assert_eq!(core.error_type, CoreErrorType::PermissionDenied);
                assert!(core
                    .message
                    .contains("only available while running a scheduled automation"));
            }
            other => panic!("unexpected {other:?}"),
        }
        let automation_ctx = ctx.with_automation_id("auto_1");
        let paused = CronPauseSelfHandler
            .handle(json!({}), &automation_ctx)
            .await
            .unwrap();
        assert_eq!(paused["paused"], true);
        assert_eq!(paused["id"], "auto_1");
        let not_active = CronPauseSelfHandler
            .handle(json!({}), &cron_ctx(dir.path()).with_automation_id("other"))
            .await
            .unwrap();
        assert_eq!(not_active["paused"], false);
        assert!(not_active["message"]
            .as_str()
            .unwrap()
            .contains("not active"));
    }

    #[tokio::test]
    async fn cron_mutation_tools_reject_automation_turn_before_port() {
        let dir = tempfile::tempdir().unwrap();
        let ctx = cron_ctx(dir.path()).with_automation_id("auto_1");
        let error = CronCreateHandler
            .handle(
                json!({"cron": "* * * * *", "prompt": "p", "title": "t"}),
                &ctx,
            )
            .await
            .unwrap_err();
        match error {
            ToolError::Core(core) => {
                assert_eq!(core.error_type, CoreErrorType::PermissionDenied);
                assert!(core
                    .message
                    .contains("CronCreate is not allowed while running a scheduled automation."));
            }
            other => panic!("unexpected {other:?}"),
        }
        let error = CronUpdateHandler
            .handle(json!({"id": "auto_1", "title": "t"}), &ctx)
            .await
            .unwrap_err();
        match error {
            ToolError::Core(core) => {
                assert_eq!(core.error_type, CoreErrorType::PermissionDenied);
                assert!(core
                    .message
                    .contains("CronUpdate is not allowed while running a scheduled automation."));
            }
            other => panic!("unexpected {other:?}"),
        }
        let error = CronDeleteHandler
            .handle(json!({"id": "auto_1"}), &ctx)
            .await
            .unwrap_err();
        assert!(matches!(error, ToolError::Core(_)));
    }

    #[test]
    fn cron_validation_rules_match_contract_messages() {
        assert_eq!(
            validate_cron_create(&json!({"prompt": "p", "title": "t"})).unwrap_err(),
            "cron is required when delayMinutes is not set"
        );
        assert!(validate_cron_create(
            &json!({"delayMinutes": 8, "cron": "* * * * *", "prompt": "p", "title": "t"})
        )
        .unwrap_err()
        .contains("relative delay must omit cron"));
        assert!(validate_cron_create(
            &json!({"delayMinutes": 8, "recurring": true, "prompt": "p", "title": "t"})
        )
        .unwrap_err()
        .contains("cannot use recurring=true"));
        assert!(
            validate_cron_create(&json!({"delayMinutes": 8, "prompt": "p", "title": "t"})).is_ok()
        );
        assert_eq!(
            validate_cron_create(
                &json!({"cron": "* * * * *", "prompt": "p", "title": "t", "intervalUnit": "minute"})
            )
            .unwrap_err(),
            "intervalUnit and interval must be set together"
        );
        assert!(validate_cron_create(
            &json!({"cron": "* * * * *", "prompt": "p", "title": "t", "intervalUnit": "minute", "interval": 20, "recurring": false})
        )
        .unwrap_err()
        .contains("requires recurring=true"));
        assert!(validate_cron_update(
            &json!({"id": "a", "title": "t", "recurring": true, "maxRuns": 3})
        )
        .unwrap_err()
        .contains("recurring=true cannot be combined with a numeric maxRuns"));
        assert!(
            validate_cron_update(&json!({"id": "a", "title": "t", "maxRuns": null}))
                .unwrap_err()
                .contains("Clearing maxRuns requires recurring=true")
        );
        assert!(validate_cron_update(
            &json!({"id": "a", "title": "t", "recurring": true, "maxRuns": null})
        )
        .is_ok());
    }

    struct FakeOffPeakPort;

    #[async_trait]
    impl OffPeakPort for FakeOffPeakPort {
        async fn create(&self, input: &Value, _context: &ToolContext) -> Result<Value, CoreError> {
            assert_eq!(input["title"], "refactor");
            Ok(json!({
                "offPeakTaskId": "op_1",
                "title": "refactor",
                "status": "queued",
                "queuePosition": 2,
                "createdAt": 100
            }))
        }

        async fn list(&self, _context: &ToolContext) -> Result<Vec<Value>, CoreError> {
            Ok(vec![json!({
                "offPeakTaskId": "op_1",
                "title": "refactor",
                "status": "queued",
                "queuePosition": 2,
                "createdAt": 100
            })])
        }
    }

    #[tokio::test]
    async fn off_peak_create_and_list_and_turn_guard() {
        let dir = tempfile::tempdir().unwrap();
        let ctx =
            ToolContext::new(dir.path(), dir.path(), "session-offpeak").with_ports(ToolPorts {
                off_peak: Some(Arc::new(FakeOffPeakPort)),
                ..Default::default()
            });
        let created = OffPeakCreateHandler
            .handle(json!({"title": "refactor", "prompt": "do refactor"}), &ctx)
            .await
            .unwrap();
        assert_eq!(created["task"]["offPeakTaskId"], "op_1");
        assert_eq!(
            created["message"],
            "Created idle-time task op_1 (#2 in queue)."
        );
        let listed = OffPeakListHandler.handle(json!({}), &ctx).await.unwrap();
        assert_eq!(listed["tasks"].as_array().unwrap().len(), 1);
        let missing_port = ToolContext::new(dir.path(), dir.path(), "session-offpeak");
        let error = OffPeakListHandler
            .handle(json!({}), &missing_port)
            .await
            .unwrap_err();
        assert!(matches!(error, ToolError::Core(_)));

        let mut off_peak_ctx =
            ctx.clone_for_call("call_op", crate::tool::cancel::CancelToken::new());
        off_peak_ctx.off_peak_turn = true;
        let error = OffPeakCreateHandler
            .handle(json!({"title": "refactor", "prompt": "p"}), &off_peak_ctx)
            .await
            .unwrap_err();
        match error {
            ToolError::Core(core) => {
                assert_eq!(core.error_type, CoreErrorType::PermissionDenied);
                assert!(core
                    .message
                    .contains("not allowed while running an idle-time task"));
            }
            other => panic!("unexpected {other:?}"),
        }
        assert!(validate_off_peak_create(&json!({"title": " ", "prompt": "p"})).is_err());
        assert!(validate_off_peak_create(
            &json!({"title": "t", "prompt": "p", "permissionMode": "bogus"})
        )
        .is_err());
    }

    #[test]
    fn cron_and_off_peak_specs_match_contract_flags() {
        let create = create_cron_create_tool_spec();
        assert_eq!(create.metadata.name, "CronCreate");
        assert_eq!(create.metadata.should_defer, Some(true));
        assert!(create.metadata.needs_approval);
        let delete = create_cron_delete_tool_spec();
        assert!(delete.metadata.destructive);
        let pause = create_cron_pause_self_tool_spec();
        assert!(!pause.metadata.needs_approval);
        assert_eq!(
            pause.permission.as_ref().unwrap().permission,
            "automation.pause"
        );
        let list = create_cron_list_tool_spec();
        assert!(list.metadata.read_only);
        assert_eq!(
            create_off_peak_list_tool_spec()
                .permission
                .as_ref()
                .unwrap()
                .permission,
            "offpeak.read"
        );
    }
}
