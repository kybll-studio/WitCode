//! Wire helpers shared by the `witcode-task` channel and service.
//!
//! The upstream `ProxyChannel.fromService` forwards `channel.call(method, args)`
//! to `service[method](...args)`, so the wire argument is normally an array of
//! positional arguments. Results are plain JSON values (or `undefined` for
//! `void`), unknown methods return `Method not found: <command>` and unknown
//! events return `Event not found: <event>`.

use std::time::{SystemTime, UNIX_EPOCH};

use serde_json::{json, Map, Number, Value as Json};
use witcode_rpc::{Error, Value};

/// Returns the positional arguments carried by an RPC `call` argument value.
pub(crate) fn args_from_value(arg: &Value) -> Vec<&Value> {
    match arg {
        Value::Array(items) => items.iter().collect(),
        Value::Undefined | Value::Null => Vec::new(),
        other => vec![other],
    }
}

/// Converts a wire `Value` into a `serde_json::Value`.
pub(crate) fn value_to_json(value: &Value) -> Json {
    match value {
        Value::Undefined | Value::Null => Json::Null,
        Value::Bool(inner) => Json::Bool(*inner),
        Value::Int(inner) => Json::Number(Number::from(*inner)),
        Value::Float(inner) => Number::from_f64(*inner)
            .map(Json::Number)
            .unwrap_or(Json::Null),
        Value::String(inner) => Json::String(inner.clone()),
        Value::Buffer(bytes) | Value::VSBuffer(bytes) => Json::Array(
            bytes
                .iter()
                .map(|byte| Json::Number(Number::from(*byte)))
                .collect(),
        ),
        Value::Array(items) => Json::Array(items.iter().map(value_to_json).collect()),
        Value::Object(entries) => {
            let mut map = Map::new();
            for (key, entry) in entries {
                map.insert(key.clone(), value_to_json(entry));
            }
            Json::Object(map)
        }
    }
}

/// Converts a `serde_json::Value` into a wire `Value`.
pub(crate) fn json_to_value(value: Json) -> Value {
    Value::from(value)
}

/// Upstream `ProxyChannel` error for an unknown method.
pub(crate) fn method_not_found(command: &str) -> Error {
    Error::new(format!("Method not found: {command}"))
}

/// Upstream `ProxyChannel` error for an unknown event.
pub(crate) fn event_not_found(event: &str) -> Error {
    Error::new(format!("Event not found: {event}"))
}

/// Current Unix timestamp in milliseconds.
pub(crate) fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_millis() as i64)
        .unwrap_or(0)
}

pub(crate) fn invalid_params(message: impl Into<String>) -> Error {
    Error::new(format!("InvalidParams: {}", message.into()))
}

pub(crate) fn required_trimmed_string(
    object: &Map<String, Json>,
    key: &str,
) -> Result<String, Error> {
    match object.get(key) {
        Some(Json::String(text)) => {
            let trimmed = text.trim();
            if trimmed.is_empty() {
                Err(invalid_params(format!("{key} must be a non-empty string")))
            } else {
                Ok(trimmed.to_string())
            }
        }
        None | Some(Json::Null) => Err(invalid_params(format!("{key} must be a non-empty string"))),
        Some(_) => Err(invalid_params(format!("{key} must be a string"))),
    }
}

/// Optional trimmed string where `null`/missing/blank returns `None`; non-string is an error.
pub(crate) fn optional_trimmed_string(
    object: &Map<String, Json>,
    key: &str,
) -> Result<Option<String>, Error> {
    match object.get(key) {
        None | Some(Json::Null) => Ok(None),
        Some(Json::String(text)) => {
            let trimmed = text.trim();
            if trimmed.is_empty() {
                Ok(None)
            } else {
                Ok(Some(trimmed.to_string()))
            }
        }
        Some(_) => Err(invalid_params(format!("{key} must be a string"))),
    }
}

/// Optional raw string preserving whitespace; `null`/missing -> `None`.
pub(crate) fn optional_string_value(
    object: &Map<String, Json>,
    key: &str,
) -> Result<Option<String>, Error> {
    match object.get(key) {
        None | Some(Json::Null) => Ok(None),
        Some(Json::String(text)) => Ok(Some(text.clone())),
        Some(_) => Err(invalid_params(format!("{key} must be a string"))),
    }
}

pub(crate) fn optional_bool(object: &Map<String, Json>, key: &str) -> Result<Option<bool>, Error> {
    match object.get(key) {
        None | Some(Json::Null) => Ok(None),
        Some(Json::Bool(value)) => Ok(Some(*value)),
        Some(_) => Err(invalid_params(format!("{key} must be a boolean"))),
    }
}

pub(crate) fn required_bool(object: &Map<String, Json>, key: &str) -> Result<bool, Error> {
    match object.get(key) {
        Some(Json::Bool(value)) => Ok(*value),
        None | Some(Json::Null) => Err(invalid_params(format!("{key} is required"))),
        Some(_) => Err(invalid_params(format!("{key} must be a boolean"))),
    }
}

pub(crate) fn as_i64_lossy(value: &Json) -> Option<i64> {
    match value {
        Json::Number(number) => {
            if let Some(inner) = number.as_i64() {
                return Some(inner);
            }
            number.as_f64().and_then(|value| {
                if value.is_finite() && value.fract() == 0.0 {
                    Some(value as i64)
                } else {
                    None
                }
            })
        }
        Json::String(text) => text.trim().parse::<i64>().ok(),
        _ => None,
    }
}

pub(crate) fn as_u64_lossy(value: &Json) -> Option<u64> {
    as_i64_lossy(value).and_then(|value| u64::try_from(value).ok())
}

pub(crate) fn optional_i64(object: &Map<String, Json>, key: &str) -> Result<Option<i64>, Error> {
    match object.get(key) {
        None | Some(Json::Null) => Ok(None),
        Some(value) => as_i64_lossy(value)
            .map(Some)
            .ok_or_else(|| invalid_params(format!("{key} must be a number"))),
    }
}

pub(crate) fn required_i64(object: &Map<String, Json>, key: &str) -> Result<i64, Error> {
    optional_i64(object, key)?.ok_or_else(|| invalid_params(format!("{key} is required")))
}

pub(crate) fn optional_string_array(
    object: &Map<String, Json>,
    key: &str,
) -> Result<Option<Vec<String>>, Error> {
    match object.get(key) {
        None | Some(Json::Null) => Ok(None),
        Some(Json::Array(items)) => {
            let mut values = Vec::with_capacity(items.len());
            for item in items {
                match item {
                    Json::String(text) => values.push(text.clone()),
                    _ => return Err(invalid_params(format!("{key} must be an array of strings"))),
                }
            }
            Ok(Some(values))
        }
        Some(_) => Err(invalid_params(format!("{key} must be an array"))),
    }
}

/// Normalizes a `ModelSelection` JSON object (`providerId`, `modelId`, optional `options.reasoningLevel`).
pub(crate) fn normalize_model_selection(value: &Json) -> Result<Json, Error> {
    let object = value
        .as_object()
        .ok_or_else(|| invalid_params("modelSelection must be an object"))?;
    for key in object.keys() {
        if !matches!(key.as_str(), "providerId" | "modelId" | "options") {
            return Err(invalid_params(format!(
                "modelSelection has unrecognized key: {key}"
            )));
        }
    }
    let provider_id = match object.get("providerId") {
        Some(Json::String(text)) if !text.trim().is_empty() => text.trim().to_string(),
        _ => {
            return Err(invalid_params(
                "modelSelection.providerId must be a non-empty string",
            ))
        }
    };
    let model_id = match object.get("modelId") {
        Some(Json::String(text)) if !text.trim().is_empty() => text.trim().to_string(),
        _ => {
            return Err(invalid_params(
                "modelSelection.modelId must be a non-empty string",
            ))
        }
    };
    let mut selection = Map::new();
    selection.insert("providerId".to_string(), Json::String(provider_id));
    selection.insert("modelId".to_string(), Json::String(model_id));
    if let Some(options_value) = object.get("options") {
        if !options_value.is_null() {
            let options = options_value
                .as_object()
                .ok_or_else(|| invalid_params("modelSelection.options must be an object"))?;
            for key in options.keys() {
                if key != "reasoningLevel" {
                    return Err(invalid_params(format!(
                        "modelSelection.options has unrecognized key: {key}"
                    )));
                }
            }
            match options.get("reasoningLevel") {
                None | Some(Json::Null) => {}
                Some(Json::String(level)) => {
                    let level = level.trim();
                    if level.is_empty() {
                        return Err(invalid_params(
                            "modelSelection.options.reasoningLevel must be a non-empty string",
                        ));
                    }
                    let mut normalized = Map::new();
                    normalized.insert(
                        "reasoningLevel".to_string(),
                        Json::String(level.to_string()),
                    );
                    selection.insert("options".to_string(), Json::Object(normalized));
                }
                Some(_) => {
                    return Err(invalid_params(
                        "modelSelection.options.reasoningLevel must be a string",
                    ))
                }
            }
        }
    }
    Ok(Json::Object(selection))
}

pub(crate) fn selection_provider_id(selection: &Json) -> String {
    selection
        .get("providerId")
        .and_then(Json::as_str)
        .unwrap_or("")
        .to_string()
}

pub(crate) fn selection_model_id(selection: &Json) -> String {
    selection
        .get("modelId")
        .and_then(Json::as_str)
        .unwrap_or("")
        .to_string()
}

pub(crate) fn selection_reasoning_level(selection: &Json) -> Option<String> {
    selection
        .get("options")
        .and_then(|options| options.get("reasoningLevel"))
        .and_then(Json::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_string)
}

pub(crate) fn format_model_picker_value(selection: Option<&Json>) -> String {
    let Some(selection) = selection else {
        return String::new();
    };
    let provider = selection_provider_id(selection);
    let model = selection_model_id(selection);
    if provider.is_empty() && model.is_empty() {
        return String::new();
    }
    let base = format!("{provider}/{model}");
    match selection_reasoning_level(selection) {
        Some(level) => format!("{base}${level}"),
        None => base,
    }
}

/// Upstream `parseModelPickerValue` (legacy `provider/model[$reasoning]`).
pub(crate) fn parse_model_picker_value(value: &str) -> Result<Json, Error> {
    let normalized = value.trim();
    let provider_separator = normalized.find('/');
    let Some(provider_separator) = provider_separator.filter(|index| *index > 0) else {
        return Err(Error::new(format!("模型选择缺少 Provider: {normalized}")));
    };
    let provider_id = &normalized[..provider_separator];
    let raw_model_id = &normalized[provider_separator + 1..];
    let mut selection = Map::new();
    selection.insert(
        "providerId".to_string(),
        Json::String(provider_id.to_string()),
    );
    let reasoning_separator = raw_model_id.find('$');
    match reasoning_separator {
        Some(index) if index > 0 && index < raw_model_id.len() - 1 => {
            selection.insert(
                "modelId".to_string(),
                Json::String(raw_model_id[..index].to_string()),
            );
            let mut options = Map::new();
            options.insert(
                "reasoningLevel".to_string(),
                Json::String(raw_model_id[index + 1..].to_string()),
            );
            selection.insert("options".to_string(), Json::Object(options));
        }
        _ => {
            selection.insert(
                "modelId".to_string(),
                Json::String(raw_model_id.to_string()),
            );
        }
    }
    normalize_model_selection(&Json::Object(selection))
}

/// Upstream `toWitCodeMode(mode) ?? "build"`.
///
/// Full-access aliases (`full-access` / `agent-full-access` / `bypassPermissions`
/// / `dontAsk` / …) must normalize to `yolo`; falling through to `build` would
/// silently turn "Full access" back into ask-before-changes.
pub(crate) fn to_witcode_session_mode(mode: &str) -> &'static str {
    let normalized = mode.trim().to_ascii_lowercase();
    match normalized.as_str() {
        "plan" | "read-only" | "read_only" => "plan",
        "edit" => "edit",
        "guarded" => "guarded",
        "yolo" | "full-access" | "full_access" | "fullaccess" | "agent-full-access"
        | "agent_full_access" | "agentfullaccess" | "bypasspermissions" | "bypass_permissions"
        | "bypass-permissions" | "dontask" | "dont_ask" | "dont-ask" | "full-auto"
        | "full_auto" | "fullauto" => "yolo",
        "auto" => "auto",
        _ => "build",
    }
}

/// Upstream `fromWitCodeMode`.
pub(crate) fn from_witcode_session_mode(mode: &str) -> String {
    if mode.trim().is_empty() {
        "build".to_string()
    } else {
        mode.trim().to_string()
    }
}

/// Upstream `deriveSessionTitle(content, attachments)`.
pub(crate) fn derive_session_title(content: &str, attachments: &[Json]) -> String {
    if !content.is_empty() {
        let mut chars = content.chars();
        let prefix: String = chars.by_ref().take(50).collect();
        let truncated = chars.next().is_some();
        return if truncated {
            format!("{prefix}...")
        } else {
            prefix
        };
    }
    let Some(first) = attachments.first() else {
        return String::new();
    };
    let filename = first
        .get("filename")
        .and_then(Json::as_str)
        .unwrap_or("attachment");
    let extra = attachments.len().saturating_sub(1);
    if extra > 0 {
        format!("{filename} +{extra}")
    } else {
        filename.to_string()
    }
}

/// Builtin protocol slash commands (mirrors `witcode-session`).
pub(crate) fn builtin_slash_commands() -> Vec<Json> {
    vec![
        json!({
            "name": "goal",
            "description": "Show or set the current session goal.",
            "inputHint": "/goal [pause|resume|clear|replace <objective>|<objective>]",
            "source": "builtin"
        }),
        json!({
            "name": "workflow",
            "description": "Design and launch a dynamic workflow for a task.",
            "inputHint": "/workflow [what the workflow should accomplish]",
            "source": "builtin"
        }),
        json!({
            "name": "compact",
            "description": "Compact the current conversation with optional instructions.",
            "inputHint": "/compact [instructions]",
            "source": "builtin"
        }),
        json!({
            "name": "init",
            "description": "Analyze the codebase and create or update AGENTS.md.",
            "source": "builtin"
        }),
    ]
}

pub(crate) fn default_workspace_config_options() -> Json {
    let default_settings = json!({
        "model": { "available": [] },
        "thoughtLevel": { "enabled": false, "available": [] },
        "mode": { "current": "build" }
    });
    settings_to_config_options(&default_settings)
}

/// Central switch for the visible Autonomous (`guarded`) mode entry. The
/// backend mode parsing and permission policy stay available for a later
/// release; only the user-facing option list hides it while `false`.
pub(crate) const WITCODE_AUTONOMOUS_MODE_ENABLED: bool = false;

/// Upstream `witcodeSessionSettingsToWitCodeConfigOptions`.
pub(crate) fn settings_to_config_options(settings: &Json) -> Json {
    let mut mode_options = json!([
        {
            "value": "build",
            "name": "Ask before changes",
            "description": "Ask before each file changes."
        },
        {
            "value": "guarded",
            "name": "Autonomous mode",
            "description": "Ask when there’s risk"
        },
        {
            "value": "plan",
            "name": "Plan mode",
            "description": "Inspect the code and present a plan before editing."
        },
        {
            "value": "yolo",
            "name": "Full access",
            "description": "Edit and run commands with fewer confirmations."
        }
    ]);
    if !WITCODE_AUTONOMOUS_MODE_ENABLED {
        if let Json::Array(items) = &mut mode_options {
            items.retain(|option| option.get("value").and_then(Json::as_str) != Some("guarded"));
        }
    }
    let model = settings.get("model").cloned().unwrap_or(Json::Null);
    let current_model = model.get("current").filter(|value| !value.is_null());
    let available_models = model
        .get("available")
        .and_then(Json::as_array)
        .cloned()
        .unwrap_or_default();
    let model_option_values: Vec<Json> = available_models
        .iter()
        .map(|option| {
            let reference = option.get("ref").cloned().unwrap_or(Json::Null);
            let levels = option
                .get("reasoning")
                .and_then(|reasoning| reasoning.get("levels"))
                .and_then(Json::as_array)
                .map(|levels| {
                    levels
                        .iter()
                        .filter_map(|level| level.get("value").and_then(Json::as_str))
                        .map(|value| Json::String(value.to_string()))
                        .collect::<Vec<_>>()
                });
            let default_level = option
                .get("reasoning")
                .and_then(|reasoning| reasoning.get("defaultLevel"))
                .and_then(Json::as_str)
                .filter(|default| {
                    levels
                        .as_ref()
                        .map(|values| values.iter().any(|value| value.as_str() == Some(*default)))
                        .unwrap_or(false)
                })
                .map(str::to_string);
            let mut mapped = Map::new();
            mapped.insert(
                "value".to_string(),
                Json::String(format_model_picker_value(Some(&reference))),
            );
            if let Some(label) = option.get("label").and_then(Json::as_str) {
                mapped.insert("name".to_string(), Json::String(label.to_string()));
            } else {
                mapped.insert("name".to_string(), Json::String(String::new()));
            }
            if let Some(description) = option.get("description").and_then(Json::as_str) {
                mapped.insert(
                    "description".to_string(),
                    Json::String(description.to_string()),
                );
            }
            let provider_id = selection_provider_id(&reference);
            mapped.insert(
                "modelProviderId".to_string(),
                Json::String(provider_id.clone()),
            );
            let provider_name = option
                .get("providerLabel")
                .and_then(Json::as_str)
                .unwrap_or(&provider_id);
            mapped.insert(
                "modelProviderName".to_string(),
                Json::String(provider_name.to_string()),
            );
            if let Some(levels) = levels {
                mapped.insert("modelThoughtLevels".to_string(), Json::Array(levels));
            }
            if let Some(default_level) = default_level {
                mapped.insert(
                    "modelDefaultThoughtLevel".to_string(),
                    Json::String(default_level),
                );
            }
            Json::Object(mapped)
        })
        .collect();
    let mut options = vec![
        json!({
            "id": "model",
            "name": "Model",
            "category": "model",
            "type": "select",
            "currentValue": format_model_picker_value(current_model),
            "options": model_option_values
        }),
        json!({
            "id": "mode",
            "name": "Mode",
            "category": "mode",
            "type": "select",
            "currentValue": normalize_available_witcode_mode(
                settings
                    .get("mode")
                    .and_then(|mode| mode.get("current"))
                    .and_then(Json::as_str)
                    .unwrap_or("build")
            ),
            "options": mode_options
        }),
    ];
    let thought = settings.get("thoughtLevel").cloned().unwrap_or(Json::Null);
    if thought.get("enabled").and_then(Json::as_bool) == Some(true) {
        let available = thought
            .get("available")
            .and_then(Json::as_array)
            .cloned()
            .unwrap_or_default();
        let values: Vec<&str> = available
            .iter()
            .filter_map(|level| level.get("value").and_then(Json::as_str))
            .collect();
        let default_level = thought
            .get("defaultLevel")
            .and_then(Json::as_str)
            .filter(|value| values.contains(value));
        let current = thought
            .get("current")
            .and_then(Json::as_str)
            .or(default_level)
            .or_else(|| values.first().copied())
            .unwrap_or("");
        let level_options: Vec<Json> = available
            .iter()
            .map(|level| {
                let mut entry = Map::new();
                if let Some(value) = level.get("value").and_then(Json::as_str) {
                    entry.insert("value".to_string(), Json::String(value.to_string()));
                }
                if let Some(label) = level.get("label").and_then(Json::as_str) {
                    entry.insert("name".to_string(), Json::String(label.to_string()));
                }
                if let Some(description) = level.get("description").and_then(Json::as_str) {
                    entry.insert(
                        "description".to_string(),
                        Json::String(description.to_string()),
                    );
                }
                Json::Object(entry)
            })
            .collect();
        options.push(json!({
            "id": "thought_level",
            "name": "Thought Level",
            "category": "thought_level",
            "type": "select",
            "currentValue": current,
            "options": level_options
        }));
    }
    Json::Array(options)
}

pub(crate) fn normalize_available_witcode_mode(mode: &str) -> String {
    // Historic `guarded` / `edit` values stay intact for restored sessions;
    // full-access aliases normalize to `yolo` instead of degrading to `build`.
    to_witcode_session_mode(mode).to_string()
}

#[cfg(test)]
mod mode_alias_tests {
    use super::*;

    #[test]
    fn session_mode_aliases_normalize_full_access_to_yolo() {
        for alias in [
            "yolo",
            "full-access",
            "full_access",
            "fullAccess",
            "agent-full-access",
            "agent_full_access",
            "bypassPermissions",
            "dontAsk",
            "full-auto",
            " FULL-ACCESS ",
        ] {
            assert_eq!(to_witcode_session_mode(alias), "yolo", "alias {alias}");
            assert_eq!(
                normalize_available_witcode_mode(alias),
                "yolo",
                "normalize {alias}"
            );
        }
        assert_eq!(to_witcode_session_mode("plan"), "plan");
        assert_eq!(to_witcode_session_mode("read-only"), "plan");
        assert_eq!(to_witcode_session_mode("edit"), "edit");
        assert_eq!(to_witcode_session_mode("guarded"), "guarded");
        assert_eq!(to_witcode_session_mode("auto"), "auto");
        for alias in ["build", "default", "acceptEdits", "autoEdit", "", "unknown"] {
            assert_eq!(to_witcode_session_mode(alias), "build", "alias {alias}");
        }
        // Backend mode catalog still accepts the legacy `guarded` value even
        // though the visible menu entry is hidden.
        assert_eq!(normalize_available_witcode_mode("guarded"), "guarded");
        assert_eq!(normalize_available_witcode_mode("edit"), "edit");
    }

    #[test]
    fn settings_config_options_hide_autonomous_mode_but_keep_legacy_value() {
        let settings = json!({
            "mode": { "current": "guarded" },
            "model": { "available": [] }
        });
        let options = settings_to_config_options(&settings);
        let mode = options
            .as_array()
            .and_then(|items| {
                items
                    .iter()
                    .find(|item| item.get("id").and_then(Json::as_str) == Some("mode"))
            })
            .expect("mode option");
        let values: Vec<&str> = mode
            .get("options")
            .and_then(Json::as_array)
            .expect("mode options")
            .iter()
            .filter_map(|option| option.get("value").and_then(Json::as_str))
            .collect();
        assert_eq!(
            values,
            vec!["build", "plan", "yolo"],
            "guarded must not be a visible menu entry by default"
        );
        assert_eq!(
            mode.get("currentValue").and_then(Json::as_str),
            Some("guarded"),
            "historic guarded sessions must keep their value instead of degrading to build"
        );

        let alias_settings = json!({
            "mode": { "current": "full-access" },
            "model": { "available": [] }
        });
        let alias_options = settings_to_config_options(&alias_settings);
        let alias_mode = alias_options
            .as_array()
            .and_then(|items| {
                items
                    .iter()
                    .find(|item| item.get("id").and_then(Json::as_str) == Some("mode"))
            })
            .expect("mode option");
        assert_eq!(
            alias_mode.get("currentValue").and_then(Json::as_str),
            Some("yolo")
        );
    }
}
