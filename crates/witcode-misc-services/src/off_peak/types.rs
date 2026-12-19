//! Domain and wire types for `off-peak-task` (mirrors `@witcode/shared` off-peak types).

use serde::{Deserialize, Serialize};
use serde_json::Value as Json;

use crate::model_selection::ModelSelection;
use crate::wire::json_integer;

pub const OFF_PEAK_TERMINAL_STATUSES: [&str; 3] = ["completed", "failed", "cancelled"];
pub const OFF_PEAK_TICKET_EXPIRED_MARKER: &str = "off-peak-ticket-expired";
pub const OFF_PEAK_CLAIM_STALE_MS: i64 = 10 * 60_000;
pub const OFF_PEAK_PROVIDER_ID_ZAI: &str = "account:zai-offpeak-idle-plan";
pub const OFF_PEAK_PROVIDER_ID_BIGMODEL: &str = "account:bigmodel-offpeak-idle-plan";
pub const OFF_PEAK_SYNC_MIN_INTERVAL_MS: i64 = 5_000;
pub const OFF_PEAK_SYNC_MAX_INTERVAL_MS: i64 = 5 * 60_000;
pub const OFF_PEAK_SYNC_FAILURE_BASE_MS: i64 = 10_000;

pub const VALID_CREATE_PERMISSION_MODES: [&str; 11] = [
    "default",
    "yolo",
    "guarded",
    "plan",
    "edit",
    "acceptEdits",
    "auto",
    "dontAsk",
    "bypassPermissions",
    "autoEdit",
    "build",
];

pub fn resolve_workspace_key(workspace_path: &str, workspace_identity: Option<&str>) -> String {
    workspace_identity
        .map(str::trim)
        .filter(|identity| !identity.is_empty())
        .unwrap_or(workspace_path)
        .to_owned()
}

pub fn is_valid_create_permission_mode(mode: &str) -> bool {
    VALID_CREATE_PERMISSION_MODES.contains(&mode)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum OffPeakTaskStatus {
    Queued,
    Paused,
    Running,
    Completed,
    Failed,
    Cancelled,
}

impl OffPeakTaskStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Queued => "queued",
            Self::Paused => "paused",
            Self::Running => "running",
            Self::Completed => "completed",
            Self::Failed => "failed",
            Self::Cancelled => "cancelled",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "queued" => Some(Self::Queued),
            "paused" => Some(Self::Paused),
            "running" => Some(Self::Running),
            "completed" => Some(Self::Completed),
            "failed" => Some(Self::Failed),
            "cancelled" => Some(Self::Cancelled),
            _ => None,
        }
    }

    pub fn is_terminal(self) -> bool {
        matches!(self, Self::Completed | Self::Failed | Self::Cancelled)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OffPeakTicketState {
    Queued,
    Ready,
    Active,
    Expired,
    Settled,
    NotFound,
}

impl OffPeakTicketState {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Queued => "queued",
            Self::Ready => "ready",
            Self::Active => "active",
            Self::Expired => "expired",
            Self::Settled => "settled",
            Self::NotFound => "not_found",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "queued" => Some(Self::Queued),
            "ready" => Some(Self::Ready),
            "active" => Some(Self::Active),
            "expired" => Some(Self::Expired),
            "settled" => Some(Self::Settled),
            "not_found" => Some(Self::NotFound),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct OffPeakModelSelectionIssue {
    pub code: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub legacy_model_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub legacy_reasoning_level: Option<String>,
}

impl OffPeakModelSelectionIssue {
    pub fn repair_required() -> Self {
        Self {
            code: "repair-required".to_owned(),
            legacy_model_id: None,
            legacy_reasoning_level: None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct OffPeakTask {
    pub off_peak_task_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub server_ticket_id: Option<String>,
    pub title: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub conversation_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub session_title: Option<String>,
    pub prompt: String,
    pub permission_mode: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub model_selection: Option<ModelSelection>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub model_selection_issue: Option<OffPeakModelSelectionIssue>,
    pub workspace_key: String,
    pub workspace_path: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub workspace_identity: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub project_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub host_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub additional_directories: Option<Vec<String>>,
    pub status: OffPeakTaskStatus,
    pub queued_at: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub started_at: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ended_at: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub failure_reason: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub files_changed: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub settled_at: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub history_deleted_at: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub registered_at: Option<i64>,
    pub schedulable: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub queue_position: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub next_poll_at: Option<i64>,
    pub created_at: i64,
    pub updated_at: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum OffPeakCodingPlanSupport {
    Supported {
        supported: bool,
        kind: String,
        #[serde(rename = "providerFamily")]
        provider_family: String,
        #[serde(rename = "providerId")]
        provider_id: String,
    },
    Unsupported {
        supported: bool,
        reason: String,
    },
}

impl OffPeakCodingPlanSupport {
    pub fn supported(
        kind: impl Into<String>,
        provider_family: impl Into<String>,
        provider_id: impl Into<String>,
    ) -> Self {
        Self::Supported {
            supported: true,
            kind: kind.into(),
            provider_family: provider_family.into(),
            provider_id: provider_id.into(),
        }
    }

    pub fn unsupported(reason: impl Into<String>) -> Self {
        Self::Unsupported {
            supported: false,
            reason: reason.into(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct OffPeakTakeNumberAvailability {
    pub can_take_number: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub next_take_at: Option<i64>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct OffPeakTakeTicketResult {
    pub ticket_id: String,
    pub state: OffPeakTicketState,
    pub position: Option<i64>,
    pub next_poll_after_ms: Option<i64>,
    pub registered_at: i64,
}

#[derive(Debug, Clone, PartialEq)]
pub struct OffPeakTicketStatusEntry {
    pub ticket_id: String,
    pub state: OffPeakTicketState,
    pub position: Option<i64>,
    pub active_deadline: Option<i64>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct OffPeakBatchStatusResult {
    pub next_poll_after_ms: Option<i64>,
    pub tickets: Vec<OffPeakTicketStatusEntry>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OffPeakCreateParams {
    pub project_id: Option<String>,
    pub host_id: Option<String>,
    pub additional_directories: Option<Vec<String>>,
    pub title: String,
    pub prompt: String,
    pub permission_mode: String,
    pub model_selection: ModelSelection,
    pub workspace_path: String,
    pub workspace_identity: Option<String>,
    pub bound_session_id: Option<String>,
}

fn parse_optional_string(
    object: &serde_json::Map<String, Json>,
    key: &str,
) -> Result<Option<String>, String> {
    match object.get(key) {
        None | Some(Json::Null) => Ok(None),
        Some(Json::String(value)) => Ok(Some(value.clone())),
        Some(_) => Err(format!("{key} must be a string")),
    }
}

fn parse_required_string(
    object: &serde_json::Map<String, Json>,
    key: &str,
) -> Result<String, String> {
    match object.get(key) {
        Some(Json::String(value)) => Ok(value.clone()),
        Some(_) => Err(format!("{key} must be a string")),
        None => Err(format!("{key} is required")),
    }
}

impl OffPeakCreateParams {
    pub fn from_json(value: &Json) -> Result<Self, String> {
        let object = value
            .as_object()
            .ok_or_else(|| "params must be an object".to_owned())?;
        let title = parse_required_string(object, "title")?;
        let prompt = parse_required_string(object, "prompt")?;
        let permission_mode = match object.get("permissionMode") {
            Some(Json::String(value)) => value.clone(),
            Some(Json::Null) | None => String::new(),
            Some(_) => return Err("permissionMode must be a string".to_owned()),
        };
        let workspace_path = match object.get("workspacePath") {
            Some(Json::String(value)) => value.clone(),
            Some(Json::Null) | None => String::new(),
            Some(_) => return Err("workspacePath must be a string".to_owned()),
        };
        let model_selection = match object.get("modelSelection") {
            Some(Json::Null) | None => return Err("modelSelection is required".to_owned()),
            Some(selection) => ModelSelection::from_json(selection)?,
        };
        let additional_directories = match object.get("additionalDirectories") {
            None | Some(Json::Null) => None,
            Some(Json::Array(items)) => {
                let mut directories = Vec::with_capacity(items.len());
                for item in items {
                    let directory = item
                        .as_str()
                        .ok_or_else(|| "additionalDirectories must contain strings".to_owned())?;
                    directories.push(directory.to_owned());
                }
                Some(directories)
            }
            Some(_) => return Err("additionalDirectories must be an array".to_owned()),
        };
        Ok(Self {
            project_id: parse_optional_string(object, "projectId")?,
            host_id: parse_optional_string(object, "hostId")?,
            additional_directories,
            title,
            prompt,
            permission_mode,
            model_selection,
            workspace_path,
            workspace_identity: parse_optional_string(object, "workspaceIdentity")?,
            bound_session_id: parse_optional_string(object, "boundSessionId")?,
        })
    }

    pub fn is_valid_for_create(&self) -> bool {
        !self.title.trim().is_empty()
            && !self.prompt.trim().is_empty()
            && (self
                .project_id
                .as_deref()
                .is_some_and(|value| !value.trim().is_empty())
                || !self.workspace_path.trim().is_empty())
            && is_valid_create_permission_mode(&self.permission_mode)
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct OffPeakUpdateParams {
    pub title: Option<String>,
    pub prompt: Option<String>,
    pub permission_mode: Option<String>,
    /// `None` = field absent; `Some(None)` = explicit `null` (rejected);
    /// `Some(Some(selection))` = replacement selection.
    pub model_selection: Option<Option<ModelSelection>>,
    pub model_selection_invalid: bool,
}

impl OffPeakUpdateParams {
    pub fn from_json(value: &Json) -> Result<Self, String> {
        let object = value
            .as_object()
            .ok_or_else(|| "params must be an object".to_owned())?;
        let title = match object.get("title") {
            None | Some(Json::Null) => None,
            Some(Json::String(value)) => Some(value.clone()),
            Some(_) => return Err("title must be a string".to_owned()),
        };
        let prompt = match object.get("prompt") {
            None | Some(Json::Null) => None,
            Some(Json::String(value)) => Some(value.clone()),
            Some(_) => return Err("prompt must be a string".to_owned()),
        };
        let permission_mode = match object.get("permissionMode") {
            None | Some(Json::Null) => None,
            Some(Json::String(value)) => Some(value.clone()),
            Some(_) => return Err("permissionMode must be a string".to_owned()),
        };
        let (model_selection, model_selection_invalid) = match object.get("modelSelection") {
            None => (None, false),
            Some(Json::Null) => (Some(None), false),
            Some(selection) => match ModelSelection::from_json(selection) {
                Ok(selection) => (Some(Some(selection)), false),
                Err(_) => (Some(None), true),
            },
        };
        Ok(Self {
            title,
            prompt,
            permission_mode,
            model_selection,
            model_selection_invalid,
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct OffPeakProjectExecutionSnapshot {
    pub project_id: Option<String>,
    pub host_id: String,
    pub workspace_path: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub workspace_identity: Option<String>,
    pub additional_directories: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct OffPeakTaskCreateSuccess {
    pub ok: bool,
    pub task: OffPeakTask,
    pub ticket_initial_state: OffPeakTicketState,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub queue_position: Option<i64>,
    pub provider_name: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct OffPeakTaskCreateFailure {
    pub ok: bool,
    pub failure_stage: String,
    pub error_category: String,
    pub error_code: String,
    pub provider_name: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(untagged)]
pub enum OffPeakTaskCreateResult {
    Success(Box<OffPeakTaskCreateSuccess>),
    Failure(Box<OffPeakTaskCreateFailure>),
}

impl OffPeakTaskCreateResult {
    pub fn failure(
        stage: &str,
        category: &str,
        error_code: impl Into<String>,
        provider_name: impl Into<String>,
    ) -> Self {
        Self::Failure(Box::new(OffPeakTaskCreateFailure {
            ok: false,
            failure_stage: stage.to_owned(),
            error_category: category.to_owned(),
            error_code: error_code.into(),
            provider_name: provider_name.into(),
        }))
    }
}

/// Parses a ticket availability payload (bare or `{code:0,data}` envelope).
pub fn parse_take_number_availability(raw: &Json) -> Result<OffPeakTakeNumberAvailability, String> {
    let object = raw
        .as_object()
        .ok_or_else(|| "availability response must be an object".to_owned())?;
    let can_take_number = object
        .get("can_take_number")
        .and_then(Json::as_bool)
        .ok_or_else(|| "can_take_number must be a boolean".to_owned())?;
    let next_take_at = match object.get("next_take_at") {
        None | Some(Json::Null) => None,
        Some(value) => {
            let parsed = json_integer(value)
                .filter(|number| *number > 0)
                .ok_or_else(|| "next_take_at must be a positive integer".to_owned())?;
            Some(parsed)
        }
    };
    if !can_take_number && next_take_at.is_none() {
        return Err("off-peak availability missing next_take_at while unavailable".to_owned());
    }
    Ok(OffPeakTakeNumberAvailability {
        can_take_number,
        next_take_at,
    })
}

fn parse_optional_non_negative_int(
    object: &serde_json::Map<String, Json>,
    key: &str,
) -> Result<Option<i64>, String> {
    match object.get(key) {
        None | Some(Json::Null) => Ok(None),
        Some(value) => {
            let parsed = json_integer(value)
                .filter(|number| *number >= 0)
                .ok_or_else(|| format!("{key} must be a non-negative integer"))?;
            Ok(Some(parsed))
        }
    }
}

fn parse_optional_non_negative_number(
    object: &serde_json::Map<String, Json>,
    key: &str,
) -> Result<Option<f64>, String> {
    match object.get(key) {
        None | Some(Json::Null) => Ok(None),
        Some(value) => {
            let parsed = value
                .as_f64()
                .filter(|number| number.is_finite() && *number >= 0.0)
                .ok_or_else(|| format!("{key} must be a non-negative number"))?;
            Ok(Some(parsed))
        }
    }
}

pub fn parse_take_ticket_result(
    raw: &Json,
    registered_at: i64,
) -> Result<OffPeakTakeTicketResult, String> {
    let object = raw
        .as_object()
        .ok_or_else(|| "take ticket response must be an object".to_owned())?;
    let ticket_id = object
        .get("ticket_id")
        .and_then(Json::as_str)
        .filter(|value| !value.is_empty())
        .ok_or_else(|| "ticket_id must be a non-empty string".to_owned())?
        .to_owned();
    let state = object
        .get("state")
        .and_then(Json::as_str)
        .and_then(OffPeakTicketState::parse)
        .ok_or_else(|| "state must be a valid ticket state".to_owned())?;
    let position = parse_optional_non_negative_int(object, "position")?;
    let next_poll_after = parse_optional_non_negative_number(object, "next_poll_after")?;
    Ok(OffPeakTakeTicketResult {
        ticket_id,
        state,
        position,
        next_poll_after_ms: next_poll_after.map(|seconds| (seconds * 1000.0) as i64),
        registered_at,
    })
}

pub fn parse_batch_status_result(raw: &Json) -> Result<OffPeakBatchStatusResult, String> {
    let object = raw
        .as_object()
        .ok_or_else(|| "batch status response must be an object".to_owned())?;
    let next_poll_after = parse_optional_non_negative_number(object, "next_poll_after")?;
    let tickets = match object.get("tickets") {
        None | Some(Json::Null) => Vec::new(),
        Some(Json::Array(items)) => {
            let mut entries = Vec::with_capacity(items.len());
            for item in items {
                let entry = item
                    .as_object()
                    .ok_or_else(|| "ticket entry must be an object".to_owned())?;
                let ticket_id = entry
                    .get("ticket_id")
                    .and_then(Json::as_str)
                    .filter(|value| !value.is_empty())
                    .ok_or_else(|| "ticket_id must be a non-empty string".to_owned())?
                    .to_owned();
                let state = entry
                    .get("state")
                    .and_then(Json::as_str)
                    .and_then(OffPeakTicketState::parse)
                    .ok_or_else(|| "state must be a valid ticket state".to_owned())?;
                let position = parse_optional_non_negative_int(entry, "position")?;
                let active_deadline = match entry.get("active_deadline") {
                    None | Some(Json::Null) => None,
                    Some(value) => Some(
                        value
                            .as_f64()
                            .filter(|number| number.is_finite())
                            .ok_or_else(|| "active_deadline must be a number".to_owned())?,
                    ),
                };
                entries.push(OffPeakTicketStatusEntry {
                    ticket_id,
                    state,
                    position,
                    active_deadline: active_deadline.map(|value| value as i64),
                });
            }
            entries
        }
        Some(_) => return Err("tickets must be an array".to_owned()),
    };
    Ok(OffPeakBatchStatusResult {
        next_poll_after_ms: next_poll_after.map(|seconds| (seconds * 1000.0) as i64),
        tickets,
    })
}

pub fn validate_settle_response(raw: &Json) -> Result<(), String> {
    let object = raw
        .as_object()
        .ok_or_else(|| "settle response must be an object".to_owned())?;
    if let Some(ticket_id) = object.get("ticket_id").filter(|value| !value.is_null()) {
        let ticket_id = ticket_id
            .as_str()
            .filter(|value| !value.is_empty())
            .ok_or_else(|| "ticket_id must be a non-empty string".to_owned())?;
        let _ = ticket_id;
    }
    for key in ["task_id", "state"] {
        if let Some(value) = object.get(key).filter(|value| !value.is_null()) {
            if !value.is_string() {
                return Err(format!("{key} must be a string"));
            }
        }
    }
    if let Some(value) = object.get("settled_at").filter(|value| !value.is_null()) {
        if value.as_f64().filter(|number| number.is_finite()).is_none() {
            return Err("settled_at must be a number".to_owned());
        }
    }
    Ok(())
}
