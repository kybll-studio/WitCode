//! Model selection helpers mirroring upstream `model-selection.ts` semantics.

use serde_json::{json, Map, Value as Json};

/// Normalizes a `ModelSelection` JSON value (strict camelCase shape).
///
/// Upstream `modelSelectionSchema`: `providerId`/`modelId` are trimmed non-empty
/// strings, `options` is an optional strict object with an optional trimmed
/// non-empty `reasoningLevel`.
pub(crate) fn normalize_model_selection(value: &Json) -> Result<Json, String> {
    let object = value
        .as_object()
        .ok_or_else(|| "must be an object".to_string())?;
    for key in object.keys() {
        if !matches!(key.as_str(), "providerId" | "modelId" | "options") {
            return Err(format!("unrecognized key: {key}"));
        }
    }
    let provider_id = required_trimmed_string(object, "providerId")?;
    let model_id = required_trimmed_string(object, "modelId")?;
    let mut selection = Map::new();
    selection.insert("providerId".to_string(), Json::String(provider_id));
    selection.insert("modelId".to_string(), Json::String(model_id));
    if let Some(options_value) = object.get("options") {
        if !options_value.is_null() {
            let options = options_value
                .as_object()
                .ok_or_else(|| "options must be an object".to_string())?;
            for key in options.keys() {
                if key != "reasoningLevel" {
                    return Err(format!("unrecognized options key: {key}"));
                }
            }
            match options.get("reasoningLevel") {
                None | Some(Json::Null) => {}
                Some(Json::String(level)) => {
                    let level = level.trim();
                    if level.is_empty() {
                        return Err("options.reasoningLevel must be a non-empty string".to_string());
                    }
                    let mut normalized = Map::new();
                    normalized.insert(
                        "reasoningLevel".to_string(),
                        Json::String(level.to_string()),
                    );
                    selection.insert("options".to_string(), Json::Object(normalized));
                }
                Some(_) => return Err("options.reasoningLevel must be a string".to_string()),
            }
        }
    }
    Ok(Json::Object(selection))
}

fn required_trimmed_string(object: &Map<String, Json>, key: &str) -> Result<String, String> {
    match object.get(key) {
        Some(Json::String(text)) => {
            let trimmed = text.trim();
            if trimmed.is_empty() {
                Err(format!("{key} must be a non-empty string"))
            } else {
                Ok(trimmed.to_string())
            }
        }
        Some(_) => Err(format!("{key} must be a string")),
        None => Err(format!("missing required field `{key}`")),
    }
}

/// Returns the normalized selection or `None` when the value is malformed.
pub(crate) fn optional_model_selection(value: &Json) -> Option<Json> {
    normalize_model_selection(value).ok()
}

pub(crate) fn selection_provider_id(selection: &Json) -> &str {
    selection
        .get("providerId")
        .and_then(Json::as_str)
        .unwrap_or_default()
}

pub(crate) fn selection_model_id(selection: &Json) -> &str {
    selection
        .get("modelId")
        .and_then(Json::as_str)
        .unwrap_or_default()
}

pub(crate) fn selection_reasoning_level(selection: &Json) -> Option<&str> {
    selection
        .get("options")
        .and_then(|options| options.get("reasoningLevel"))
        .and_then(Json::as_str)
        .map(str::trim)
        .filter(|level| !level.is_empty())
}

/// Sets or clears `selection.options.reasoningLevel` while preserving strict shape.
pub(crate) fn set_selection_reasoning_level(selection: &mut Json, level: Option<&str>) {
    let Some(object) = selection.as_object_mut() else {
        return;
    };
    match level.map(str::trim).filter(|value| !value.is_empty()) {
        Some(level) => {
            let mut options = Map::new();
            options.insert(
                "reasoningLevel".to_string(),
                Json::String(level.to_string()),
            );
            object.insert("options".to_string(), Json::Object(options));
        }
        None => {
            object.remove("options");
        }
    }
}

/// Builds the legacy storage mirror `user.model` object from a selection.
pub(crate) fn legacy_model_from_selection(selection: &Json) -> Json {
    let mut model = Map::new();
    model.insert(
        "providerID".to_string(),
        Json::String(selection_provider_id(selection).to_string()),
    );
    model.insert(
        "modelID".to_string(),
        Json::String(selection_model_id(selection).to_string()),
    );
    if let Some(level) = selection_reasoning_level(selection) {
        model.insert("variant".to_string(), Json::String(level.to_string()));
    }
    Json::Object(model)
}

/// Parses a legacy `user.model` / `message.model` object into a selection.
pub(crate) fn selection_from_legacy_model(value: &Json) -> Option<Json> {
    let object = value.as_object()?;
    let provider = object
        .get("providerID")
        .or_else(|| object.get("providerId"))
        .and_then(Json::as_str)?;
    let model = object
        .get("modelID")
        .or_else(|| object.get("modelId"))
        .and_then(Json::as_str)?;
    let reasoning = object
        .get("variant")
        .or_else(|| object.get("reasoningLevel"))
        .and_then(Json::as_str);
    let mut selection = json!({ "providerId": provider, "modelId": model });
    if let Some(level) = reasoning {
        set_selection_reasoning_level(&mut selection, Some(level));
    }
    normalize_model_selection(&selection).ok()
}

/// Reads a user-message selection from `modelSelection` or legacy `model`.
pub(crate) fn message_model_selection(info: &Json) -> Option<Json> {
    if let Some(value) = info.get("modelSelection") {
        if let Some(selection) = optional_model_selection(value) {
            return Some(selection);
        }
    }
    info.get("model").and_then(selection_from_legacy_model)
}

/// Compares provider/model identity (the upstream `formatProtocolModelSelection` comparison).
pub(crate) fn model_ref_matches(left: &Json, right: &Json) -> bool {
    selection_provider_id(left) == selection_provider_id(right)
        && selection_model_id(left) == selection_model_id(right)
}

/// Decodes a `runtime/model_selection` session entry data object.
///
/// New rows wrap the selection as `{ "modelSelection": {...} }`; legacy flat
/// rows (`{ providerId, modelId, options? }`) are still accepted.
pub(crate) fn selection_from_session_entry_data(data: &Json) -> Option<Json> {
    if let Some(value) = data.get("modelSelection") {
        if value.is_null() {
            return None;
        }
        return optional_model_selection(value);
    }
    optional_model_selection(data)
}

/// Encodes a selection in the upstream storage shape (`{ modelSelection: ... }`).
pub(crate) fn session_entry_model_selection_data(selection: &Json) -> Json {
    json!({ "modelSelection": selection })
}
