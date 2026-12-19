//! `ModelSelection` wire type shared by highspeed and off-peak services.

use serde::{Deserialize, Serialize};
use serde_json::{json, Value as Json};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ModelSelectionOptions {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reasoning_level: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ModelSelection {
    pub provider_id: String,
    pub model_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub options: Option<ModelSelectionOptions>,
}

impl ModelSelection {
    /// Parses `modelSelectionSchema` (strict object, trimmed non-empty ids).
    pub fn from_json(value: &Json) -> Result<Self, String> {
        let object = value
            .as_object()
            .ok_or_else(|| "modelSelection must be an object".to_owned())?;
        if let Some(key) = object
            .keys()
            .find(|key| !matches!(key.as_str(), "providerId" | "modelId" | "options"))
        {
            return Err(format!("Unrecognized key in modelSelection: {key}"));
        }
        let provider_id = object
            .get("providerId")
            .and_then(Json::as_str)
            .map(str::trim)
            .filter(|text| !text.is_empty())
            .ok_or_else(|| "providerId must be a non-empty string".to_owned())?
            .to_owned();
        let model_id = object
            .get("modelId")
            .and_then(Json::as_str)
            .map(str::trim)
            .filter(|text| !text.is_empty())
            .ok_or_else(|| "modelId must be a non-empty string".to_owned())?
            .to_owned();
        let options = match object.get("options") {
            None => None,
            Some(options_value) => {
                let options_object = options_value
                    .as_object()
                    .ok_or_else(|| "options must be an object".to_owned())?;
                if let Some(key) = options_object
                    .keys()
                    .find(|key| key.as_str() != "reasoningLevel")
                {
                    return Err(format!("Unrecognized key in options: {key}"));
                }
                let reasoning_level = match options_object.get("reasoningLevel") {
                    None => None,
                    Some(level) => Some(
                        level
                            .as_str()
                            .map(str::trim)
                            .filter(|text| !text.is_empty())
                            .ok_or_else(|| "reasoningLevel must be a non-empty string".to_owned())?
                            .to_owned(),
                    ),
                };
                Some(ModelSelectionOptions { reasoning_level })
            }
        };
        Ok(Self {
            provider_id,
            model_id,
            options,
        })
    }

    pub fn with_reasoning(
        provider_id: impl Into<String>,
        model_id: impl Into<String>,
        reasoning_level: Option<String>,
    ) -> Self {
        let options = reasoning_level
            .filter(|level| !level.is_empty())
            .map(|level| ModelSelectionOptions {
                reasoning_level: Some(level),
            });
        Self {
            provider_id: provider_id.into(),
            model_id: model_id.into(),
            options,
        }
    }

    pub fn reasoning_level(&self) -> Option<&str> {
        self.options
            .as_ref()
            .and_then(|options| options.reasoning_level.as_deref())
    }

    pub fn to_json(&self) -> Json {
        let mut object = serde_json::Map::new();
        object.insert(
            "providerId".to_owned(),
            Json::String(self.provider_id.clone()),
        );
        object.insert("modelId".to_owned(), Json::String(self.model_id.clone()));
        if let Some(level) = self.reasoning_level() {
            object.insert("options".to_owned(), json!({ "reasoningLevel": level }));
        }
        Json::Object(object)
    }
}
