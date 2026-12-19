//! Host [`OffPeakPort`] backed by the real `OffPeakTaskService` (G12 Tier 1).
//!
//! The `OffPeakCreate` tool input is `{ title, prompt, permissionMode?,
//! model?, thoughtLevel? }` (aligned with the tool schema), while
//! `OffPeakTaskService::create_task_from_json` expects
//! `modelSelection { providerId, modelId, options.reasoningLevel }` plus
//! `workspacePath` / `workspaceIdentity` / `boundSessionId`. This port maps
//! between the two shapes:
//!
//! - `permissionMode` defaults to `"yolo"` (unattended idle-time execution);
//! - `model` defaults to `"GLM-5.3"` (built-in off-peak plan model);
//! - `thoughtLevel` defaults to `"high"`;
//! - `providerId` is the built-in off-peak idle-plan provider placeholder; the
//!   host's `OffPeakModelSelectionResolver` replaces it with the account-family
//!   provider (`account:zai-offpeak-idle-plan` / `account:bigmodel-offpeak-idle-plan`);
//! - `workspacePath`/`workspaceIdentity` come from the per-turn port and
//!   `boundSessionId` is the current session (the task later runs in this
//!   session with its history).

use std::sync::Arc;

use async_trait::async_trait;
use serde_json::{json, Value};
use witcode_misc_services::off_peak::{
    resolve_workspace_key, OffPeakCreateParams, OffPeakTaskCreateFailure, OffPeakTaskCreateResult,
    OffPeakTaskService, OFF_PEAK_PROVIDER_ID_ZAI,
};
use witcode_tools::{CoreError, CoreErrorType, OffPeakPort, ToolContext};

pub const DEFAULT_OFF_PEAK_PERMISSION_MODE: &str = "yolo";
pub const DEFAULT_OFF_PEAK_MODEL: &str = "GLM-5.3";
pub const DEFAULT_OFF_PEAK_THOUGHT_LEVEL: &str = "high";

pub struct HostOffPeakPort {
    service: Arc<OffPeakTaskService>,
    workspace_path: String,
    workspace_identity: Option<String>,
}

impl HostOffPeakPort {
    pub fn new(
        service: Arc<OffPeakTaskService>,
        workspace_path: impl Into<String>,
        workspace_identity: Option<String>,
    ) -> Self {
        Self {
            service,
            workspace_path: workspace_path.into().trim().to_string(),
            workspace_identity: workspace_identity
                .map(|value| value.trim().to_string())
                .filter(|value| !value.is_empty()),
        }
    }

    pub fn workspace_key(&self) -> String {
        resolve_workspace_key(&self.workspace_path, self.workspace_identity.as_deref())
    }
}

fn map_off_peak_error(error: witcode_misc_services::ServiceError) -> CoreError {
    CoreError::new(CoreErrorType::ToolExecutionFailed, error.message)
}

/// Builds the `OffPeakTaskService::create_task_from_json` payload from the
/// `OffPeakCreate` tool input + per-turn context.
pub fn build_off_peak_create_payload(
    input: &Value,
    workspace_path: &str,
    workspace_identity: Option<&str>,
    session_id: &str,
) -> Result<Value, CoreError> {
    let object = input.as_object().ok_or_else(|| {
        CoreError::new(
            CoreErrorType::InvalidInput,
            "OffPeakCreate input must be an object",
        )
    })?;
    let required = |key: &str| -> Result<String, CoreError> {
        object
            .get(key)
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(str::to_string)
            .ok_or_else(|| {
                CoreError::new(
                    CoreErrorType::InvalidInput,
                    format!("`{key}` must be a non-empty string"),
                )
            })
    };
    let optional = |key: &str| -> Result<Option<String>, CoreError> {
        match object.get(key) {
            None | Some(Value::Null) => Ok(None),
            Some(Value::String(value)) => {
                let trimmed = value.trim();
                if trimmed.is_empty() {
                    Ok(None)
                } else {
                    Ok(Some(trimmed.to_string()))
                }
            }
            Some(_) => Err(CoreError::new(
                CoreErrorType::InvalidInput,
                format!("`{key}` must be a string"),
            )),
        }
    };
    let title = required("title")?;
    let prompt = required("prompt")?;
    let permission_mode =
        optional("permissionMode")?.unwrap_or_else(|| DEFAULT_OFF_PEAK_PERMISSION_MODE.to_string());
    let model = optional("model")?.unwrap_or_else(|| DEFAULT_OFF_PEAK_MODEL.to_string());
    let thought_level =
        optional("thoughtLevel")?.unwrap_or_else(|| DEFAULT_OFF_PEAK_THOUGHT_LEVEL.to_string());

    let mut payload = json!({
        "title": title,
        "prompt": prompt,
        "permissionMode": permission_mode,
        "modelSelection": {
            "providerId": OFF_PEAK_PROVIDER_ID_ZAI,
            "modelId": model,
            "options": { "reasoningLevel": thought_level },
        },
        "workspacePath": workspace_path,
        "boundSessionId": session_id,
    });
    if let Some(identity) = workspace_identity
        .map(str::trim)
        .filter(|value| !value.is_empty())
    {
        payload["workspaceIdentity"] = Value::String(identity.to_string());
    }
    Ok(payload)
}

/// Maps a failed `OffPeakTaskCreateResult::Failure` to an explicit tool error.
pub fn format_off_peak_create_failure(failure: &OffPeakTaskCreateFailure) -> String {
    match failure.error_category.as_str() {
        "quota_3103" => {
            "Idle-time task was not created: the free off-peak take-number quota is exhausted right now."
                .to_string()
        }
        "eligibility_3101" => {
            "Idle-time task was not created: this account is not eligible for off-peak idle-time compute."
                .to_string()
        }
        "client_validation" => match failure.error_code.as_str() {
            "session_bound" => {
                "Idle-time task was not created: this session already has an active idle-time task."
                    .to_string()
            }
            _ => "Idle-time task request was rejected by the host (client_validation).".to_string(),
        },
        "network" | "ticket_request" | "invalid_response" => format!(
            "Idle-time task was not created: the off-peak ticket service was unavailable ({} / {}).",
            failure.failure_stage, failure.error_category
        ),
        _ => format!(
            "Idle-time task was not created (stage={}, category={}, code={}).",
            failure.failure_stage, failure.error_category, failure.error_code
        ),
    }
}

#[async_trait]
impl OffPeakPort for HostOffPeakPort {
    async fn create(&self, input: &Value, context: &ToolContext) -> Result<Value, CoreError> {
        let payload = build_off_peak_create_payload(
            input,
            &self.workspace_path,
            self.workspace_identity.as_deref(),
            &context.session_id,
        )?;
        // Validate the payload through the service's own parser (same shape
        // check as `create_task_from_json`, without a ticket call).
        if OffPeakCreateParams::from_json(&payload).is_err() {
            return Err(CoreError::new(
                CoreErrorType::InvalidInput,
                "OffPeakCreate request is invalid",
            ));
        }
        let result = self
            .service
            .create_task_from_json(&payload)
            .await
            .map_err(map_off_peak_error)?;
        match result {
            OffPeakTaskCreateResult::Success(success) => {
                let mut task = serde_json::to_value(&success.task).map_err(|error| {
                    CoreError::new(
                        CoreErrorType::ToolExecutionFailed,
                        format!("Failed to serialize idle-time task: {error}"),
                    )
                })?;
                if let Some(object) = task.as_object_mut() {
                    if !object.contains_key("queuePosition") {
                        if let Some(position) = success.queue_position {
                            object.insert("queuePosition".to_string(), json!(position));
                        }
                    }
                }
                Ok(task)
            }
            OffPeakTaskCreateResult::Failure(failure) => Err(CoreError::new(
                CoreErrorType::ToolExecutionFailed,
                format_off_peak_create_failure(&failure),
            )),
        }
    }

    async fn list(&self, _context: &ToolContext) -> Result<Vec<Value>, CoreError> {
        let tasks = self.service.list().await.map_err(map_off_peak_error)?;
        let workspace_key = self.workspace_key();
        let mut results = Vec::new();
        for task in tasks {
            if task.workspace_key != workspace_key {
                continue;
            }
            let value = serde_json::to_value(&task).map_err(|error| {
                CoreError::new(
                    CoreErrorType::ToolExecutionFailed,
                    format!("Failed to serialize idle-time task: {error}"),
                )
            })?;
            results.push(value);
        }
        Ok(results)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn payload_maps_tool_input_to_service_shape_with_defaults() {
        let payload = build_off_peak_create_payload(
            &json!({ "title": "Nightly", "prompt": "Summarize" }),
            "/workspace",
            Some(" ws-identity "),
            "ses-1",
        )
        .unwrap();
        assert_eq!(payload["title"], "Nightly");
        assert_eq!(payload["prompt"], "Summarize");
        assert_eq!(payload["permissionMode"], "yolo");
        assert_eq!(
            payload["modelSelection"]["providerId"],
            OFF_PEAK_PROVIDER_ID_ZAI
        );
        assert_eq!(payload["modelSelection"]["modelId"], "GLM-5.3");
        assert_eq!(
            payload["modelSelection"]["options"]["reasoningLevel"],
            "high"
        );
        assert_eq!(payload["workspacePath"], "/workspace");
        assert_eq!(payload["workspaceIdentity"], "ws-identity");
        assert_eq!(payload["boundSessionId"], "ses-1");
        assert!(OffPeakCreateParams::from_json(&payload).is_ok());

        let payload = build_off_peak_create_payload(
            &json!({
                "title": "T",
                "prompt": "P",
                "permissionMode": "plan",
                "model": "GLM-5.3-Flash",
                "thoughtLevel": "low"
            }),
            "/workspace",
            None,
            "ses-2",
        )
        .unwrap();
        assert_eq!(payload["permissionMode"], "plan");
        assert_eq!(payload["modelSelection"]["modelId"], "GLM-5.3-Flash");
        assert_eq!(
            payload["modelSelection"]["options"]["reasoningLevel"],
            "low"
        );
        assert!(payload.get("workspaceIdentity").is_none());
        assert!(OffPeakCreateParams::from_json(&payload).is_ok());
    }

    #[test]
    fn payload_rejects_missing_title_or_prompt() {
        let err = build_off_peak_create_payload(
            &json!({ "title": " " , "prompt": "P" }),
            "/w",
            None,
            "s",
        )
        .unwrap_err();
        assert_eq!(err.error_type, CoreErrorType::InvalidInput);
        let err =
            build_off_peak_create_payload(&json!({ "title": "T" }), "/w", None, "s").unwrap_err();
        assert_eq!(err.error_type, CoreErrorType::InvalidInput);
    }
}
