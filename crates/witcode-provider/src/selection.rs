//! Model selection validation and resolution mirroring `@witcode/shared`
//! `model-selection.ts`, `effective-model-selection.ts`,
//! `model-selection-config.ts` and `registry.ts`.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::config::ModelConfig;
use crate::types::ProviderVisibility;

/// User selection of a provider/model (+ optional reasoning level).
/// Serialized shape matches upstream `modelSelectionSchema` (strict).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ModelSelection {
    pub provider_id: String,
    pub model_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub options: Option<ModelSelectionOptions>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ModelSelectionOptions {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reasoning_level: Option<String>,
}

impl ModelSelection {
    pub fn new(provider_id: impl Into<String>, model_id: impl Into<String>) -> Self {
        Self {
            provider_id: provider_id.into().trim().to_string(),
            model_id: model_id.into().trim().to_string(),
            options: None,
        }
    }

    pub fn with_reasoning_level(mut self, level: impl Into<String>) -> Self {
        let level = level.into().trim().to_string();
        self.options = if level.is_empty() {
            None
        } else {
            Some(ModelSelectionOptions {
                reasoning_level: Some(level),
            })
        };
        self
    }

    pub fn reasoning_level(&self) -> Option<&str> {
        self.options
            .as_ref()
            .and_then(|options| options.reasoning_level.as_deref())
            .map(str::trim)
            .filter(|level| !level.is_empty())
    }

    /// Parse and normalize a raw JSON selection with strict upstream rules:
    /// unknown keys and blank ids/levels are rejected; ids and reasoning level
    /// are trimmed.
    pub fn parse_json(value: &Value) -> Result<Self, String> {
        let object = value
            .as_object()
            .ok_or_else(|| "model selection must be an object".to_string())?;
        for key in object.keys() {
            if !matches!(key.as_str(), "providerId" | "modelId" | "options") {
                return Err(format!("unexpected model selection field `{key}`"));
            }
        }
        let provider_id = object
            .get("providerId")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|id| !id.is_empty())
            .ok_or_else(|| "model selection providerId is required".to_string())?
            .to_string();
        let model_id = object
            .get("modelId")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|id| !id.is_empty())
            .ok_or_else(|| "model selection modelId is required".to_string())?
            .to_string();
        let mut options = None;
        if let Some(options_value) = object.get("options") {
            let options_object = options_value
                .as_object()
                .ok_or_else(|| "model selection options must be an object".to_string())?;
            for key in options_object.keys() {
                if key != "reasoningLevel" {
                    return Err(format!("unexpected model selection option `{key}`"));
                }
            }
            if let Some(level_value) = options_object.get("reasoningLevel") {
                let level = level_value
                    .as_str()
                    .map(str::trim)
                    .filter(|level| !level.is_empty())
                    .ok_or_else(|| {
                        "model selection reasoningLevel must be a non-empty string".to_string()
                    })?;
                options = Some(ModelSelectionOptions {
                    reasoning_level: Some(level.to_string()),
                });
            } else {
                options = Some(ModelSelectionOptions::default());
            }
        }
        Ok(Self {
            provider_id,
            model_id,
            options,
        })
    }

    /// Normalize a possibly hand-constructed selection the same way parsing
    /// would: trim strings and drop blanks.
    pub fn normalized(&self) -> Self {
        Self {
            provider_id: self.provider_id.trim().to_string(),
            model_id: self.model_id.trim().to_string(),
            options: self.options.as_ref().and_then(|options| {
                options
                    .reasoning_level
                    .as_deref()
                    .map(str::trim)
                    .filter(|level| !level.is_empty())
                    .map(|level| ModelSelectionOptions {
                        reasoning_level: Some(level.to_string()),
                    })
            }),
        }
    }

    /// Legacy picker display format:
    /// `providerId/modelId[$reasoningLevel]`.
    pub fn format_picker_value(&self) -> String {
        let base = format!("{}/{}", self.provider_id, self.model_id);
        match self.reasoning_level() {
            Some(level) => format!("{base}${level}"),
            None => base,
        }
    }

    /// Parse the legacy picker format (`providerId/modelId[$reasoningLevel]`).
    pub fn parse_picker_value(value: &str) -> Result<Self, String> {
        let normalized = value.trim();
        let Some(separator) = normalized.find('/') else {
            return Err(format!("模型选择缺少 Provider: {normalized}"));
        };
        if separator == 0 {
            return Err(format!("模型选择缺少 Provider: {normalized}"));
        }
        let provider_id = normalized[..separator].trim();
        let raw_model_id = &normalized[separator + 1..];
        let (model_id, reasoning_level) = match raw_model_id.find('$') {
            Some(index) if index > 0 && index < raw_model_id.len() - 1 => {
                (&raw_model_id[..index], Some(&raw_model_id[index + 1..]))
            }
            _ => (raw_model_id, None),
        };
        if provider_id.is_empty()
            || model_id.trim().is_empty()
            || reasoning_level
                .map(|level| level.trim().is_empty())
                .unwrap_or(false)
        {
            return Err("model selection is incomplete".to_string());
        }
        let mut selection = ModelSelection::new(provider_id, model_id);
        if let Some(level) = reasoning_level {
            selection = selection.with_reasoning_level(level);
        }
        Ok(selection)
    }
}

/// Upstream registry selection validation codes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ModelSelectionIssue {
    SelectionMissing,
    AccountConnectionUnavailable,
    ProviderNotFound,
    ModelNotFound,
    ReasoningLevelMissing,
    ReasoningLevelNotSupported,
}

impl ModelSelectionIssue {
    pub fn as_str(self) -> &'static str {
        match self {
            ModelSelectionIssue::SelectionMissing => "selection-missing",
            ModelSelectionIssue::AccountConnectionUnavailable => "account-connection-unavailable",
            ModelSelectionIssue::ProviderNotFound => "provider-not-found",
            ModelSelectionIssue::ModelNotFound => "model-not-found",
            ModelSelectionIssue::ReasoningLevelMissing => "reasoning-level-missing",
            ModelSelectionIssue::ReasoningLevelNotSupported => "reasoning-level-not-supported",
        }
    }
}

/// Upstream `ModelSelectionValidation` union flattened into an enum.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "code", rename_all = "kebab-case")]
pub enum ModelSelectionValidation {
    Ok,
    ProviderNotFound {
        provider_id: String,
    },
    ModelNotFound {
        provider_id: String,
        model_id: String,
    },
    ReasoningLevelMissing {
        provider_id: String,
        model_id: String,
    },
    ReasoningLevelNotSupported {
        provider_id: String,
        model_id: String,
        reasoning_level: String,
        supported_levels: Vec<String>,
    },
}

impl ModelSelectionValidation {
    pub fn is_ok(&self) -> bool {
        matches!(self, ModelSelectionValidation::Ok)
    }

    pub fn issue(&self) -> Option<ModelSelectionIssue> {
        match self {
            ModelSelectionValidation::Ok => None,
            ModelSelectionValidation::ProviderNotFound { .. } => {
                Some(ModelSelectionIssue::ProviderNotFound)
            }
            ModelSelectionValidation::ModelNotFound { .. } => {
                Some(ModelSelectionIssue::ModelNotFound)
            }
            ModelSelectionValidation::ReasoningLevelMissing { .. } => {
                Some(ModelSelectionIssue::ReasoningLevelMissing)
            }
            ModelSelectionValidation::ReasoningLevelNotSupported { .. } => {
                Some(ModelSelectionIssue::ReasoningLevelNotSupported)
            }
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum AccountAvailability {
    Available,
    Pending,
    Unavailable,
    Unknown,
}

/// Upstream `AccountProviderState` runtime fact (not persisted settings).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AccountProviderState {
    pub availability: AccountAvailability,
    pub entitled: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub unavailable_reason: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub current: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub connection_key: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub effective_at: Option<i64>,
}

/// Minimal registry view needed by selection validation (matches upstream
/// `ProviderRegistryView` shape used by selection helpers).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SelectionRegistryView {
    #[serde(default)]
    pub revision: u64,
    #[serde(default)]
    pub providers: Vec<SelectionProviderView>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SelectionProviderView {
    pub provider_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub visibility: Option<ProviderVisibility>,
    #[serde(default)]
    pub models: Vec<SelectionModelView>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SelectionModelView {
    pub model_id: String,
    pub config: ModelConfig,
}

impl SelectionRegistryView {
    pub fn find_provider(&self, provider_id: &str) -> Option<&SelectionProviderView> {
        self.providers
            .iter()
            .find(|provider| provider.provider_id == provider_id)
    }

    pub fn find_model(&self, provider_id: &str, model_id: &str) -> Option<&SelectionModelView> {
        self.find_provider(provider_id)?
            .models
            .iter()
            .find(|model| model.model_id == model_id)
    }
}

/// Validate selection options against a registry model.
/// Same outcomes and codes as upstream `validateModelSelectionOptions`.
pub fn validate_model_selection_options(
    model: &SelectionModelView,
    selection: &ModelSelection,
) -> ModelSelectionValidation {
    let provider_id = selection.provider_id.trim().to_string();
    let model_id = selection.model_id.trim().to_string();
    let values: &[String] = model
        .config
        .option_specs
        .as_ref()
        .and_then(|specs| specs.reasoning_level.as_ref())
        .map(|spec| spec.values_slice())
        .unwrap_or(&[]);
    let Some(reasoning_level) = selection.reasoning_level() else {
        return ModelSelectionValidation::ReasoningLevelMissing {
            provider_id,
            model_id,
        };
    };
    if !values.iter().any(|value| value == reasoning_level) {
        return ModelSelectionValidation::ReasoningLevelNotSupported {
            provider_id,
            model_id,
            reasoning_level: reasoning_level.to_string(),
            supported_levels: values.to_vec(),
        };
    }
    ModelSelectionValidation::Ok
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ModelSelectionProviderKind {
    Ordinary,
    AccountPlan,
    AccountOffpeak,
}

/// Default provider classifier aligned with WitCode account provider IDs.
/// Hosts can pass their own classifier to `resolve_effective_model_selection`.
pub fn default_classify_provider(provider_id: &str) -> ModelSelectionProviderKind {
    if provider_id.starts_with("account:") {
        if provider_id.contains("offpeak") {
            ModelSelectionProviderKind::AccountOffpeak
        } else {
            ModelSelectionProviderKind::AccountPlan
        }
    } else {
        ModelSelectionProviderKind::Ordinary
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct EffectiveModelSelectionResult {
    pub effective_selection: Option<ModelSelection>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub selection_issue: Option<ModelSelectionIssue>,
}

/// Legacy reasoning-level migrator callback shape used by resolution.
pub type LegacyReasoningLevelResolver<'a> = &'a dyn Fn(&ModelSelection) -> Option<String>;

/// Resolution input matching upstream `resolveEffectiveModelSelection`.
pub struct EffectiveModelSelectionInput<'a> {
    pub selection: Option<&'a ModelSelection>,
    pub registry: &'a SelectionRegistryView,
    pub account_states: Option<&'a BTreeMap<String, AccountProviderState>>,
    pub classify_provider: &'a dyn Fn(&str) -> ModelSelectionProviderKind,
    pub resolve_legacy_reasoning_level: Option<LegacyReasoningLevelResolver<'a>>,
}

impl<'a> EffectiveModelSelectionInput<'a> {
    pub fn new(selection: Option<&'a ModelSelection>, registry: &'a SelectionRegistryView) -> Self {
        Self {
            selection,
            registry,
            account_states: None,
            classify_provider: &default_classify_provider,
            resolve_legacy_reasoning_level: None,
        }
    }
}

/// Resolve an existing selection into the executable selection without
/// changing persisted state. Mirrors upstream
/// `resolveEffectiveModelSelection`:
/// * `none` -> `selection-missing`;
/// * account-plan providers map to the unique connected account-plan
///   provider (`current === true`); ambiguity -> `account-connection-unavailable`;
/// * hidden providers rejected except for `account-offpeak`;
/// * missing/unsupported reasoning level keeps the identity without options,
///   reporting `reasoning-level-missing` / `reasoning-level-not-supported`,
///   with optional legacy-level migration retry.
pub fn resolve_effective_model_selection(
    input: &EffectiveModelSelectionInput<'_>,
) -> EffectiveModelSelectionResult {
    let Some(original) = input.selection else {
        return EffectiveModelSelectionResult {
            effective_selection: None,
            selection_issue: Some(ModelSelectionIssue::SelectionMissing),
        };
    };
    let original = original.normalized();
    let kind = (input.classify_provider)(&original.provider_id);
    let mut provider_id = original.provider_id.clone();
    if kind == ModelSelectionProviderKind::AccountPlan {
        let current: Vec<&String> = input
            .account_states
            .into_iter()
            .flat_map(|states| states.iter())
            .filter(|(id, state)| {
                state.current == Some(true)
                    && (input.classify_provider)(id) == ModelSelectionProviderKind::AccountPlan
            })
            .map(|(id, _)| id)
            .collect();
        if current.len() != 1 {
            return EffectiveModelSelectionResult {
                effective_selection: None,
                selection_issue: Some(ModelSelectionIssue::AccountConnectionUnavailable),
            };
        }
        provider_id = current[0].clone();
    }
    let provider = input
        .registry
        .find_provider(&provider_id)
        .filter(|provider| {
            !(provider.visibility == Some(ProviderVisibility::Hidden)
                && kind != ModelSelectionProviderKind::AccountOffpeak)
        });
    let Some(provider) = provider else {
        return EffectiveModelSelectionResult {
            effective_selection: None,
            selection_issue: Some(ModelSelectionIssue::ProviderNotFound),
        };
    };
    let Some(model) = provider
        .models
        .iter()
        .find(|model| model.model_id == original.model_id)
    else {
        return EffectiveModelSelectionResult {
            effective_selection: None,
            selection_issue: Some(ModelSelectionIssue::ModelNotFound),
        };
    };

    let mut normalized = ModelSelection {
        provider_id: provider_id.clone(),
        model_id: original.model_id.clone(),
        options: original.options.clone(),
    };
    let mut validation = validate_model_selection_options(model, &normalized);
    if !validation.is_ok()
        && matches!(
            validation,
            ModelSelectionValidation::ReasoningLevelNotSupported { .. }
        )
    {
        if let Some(resolve_legacy) = input.resolve_legacy_reasoning_level {
            if let Some(legacy_level) = resolve_legacy(&normalized) {
                let trimmed = legacy_level.trim();
                if !trimmed.is_empty() {
                    let candidate = ModelSelection {
                        provider_id: provider_id.clone(),
                        model_id: original.model_id.clone(),
                        options: Some(ModelSelectionOptions {
                            reasoning_level: Some(trimmed.to_string()),
                        }),
                    };
                    let checked = validate_model_selection_options(model, &candidate);
                    if checked.is_ok() {
                        normalized = candidate;
                        validation = checked;
                    }
                }
            }
        }
    }
    let include_options = validation.is_ok() && normalized.options.is_some();
    let effective_selection = ModelSelection {
        provider_id: provider_id.clone(),
        model_id: original.model_id.clone(),
        options: if include_options {
            normalized.options
        } else {
            None
        },
    };
    let selection_issue = if !validation.is_ok()
        && matches!(
            validation,
            ModelSelectionValidation::ReasoningLevelMissing { .. }
                | ModelSelectionValidation::ReasoningLevelNotSupported { .. }
        ) {
        validation.issue()
    } else {
        None
    };
    EffectiveModelSelectionResult {
        effective_selection: Some(effective_selection),
        selection_issue,
    }
}

/// Normalize a pending selection for submission: invalid/missing reasoning
/// level drops the option but keeps the model identity; unknown provider/model
/// returns `None`. Mirrors upstream `normalizeModelSelection`.
pub fn normalize_model_selection(
    registry: &SelectionRegistryView,
    selection: &ModelSelection,
) -> Option<ModelSelection> {
    let normalized = selection.normalized();
    let model = registry.find_model(&normalized.provider_id, &normalized.model_id)?;
    if normalized.reasoning_level().is_some()
        && validate_model_selection_options(model, &normalized).is_ok()
    {
        return Some(normalized);
    }
    Some(ModelSelection {
        provider_id: normalized.provider_id,
        model_id: normalized.model_id,
        options: None,
    })
}

const WITCODE_MODEL_REASONING_SEPARATOR: char = '$';
pub const _MODEL_REASONING_SEPARATOR: char = WITCODE_MODEL_REASONING_SEPARATOR;

/// Build the initial selection for a brand-new session: the highest
/// reasoning level supported by the model (last `values` entry).
pub fn complete_new_model_selection(
    registry: &SelectionRegistryView,
    provider_id: &str,
    model_id: &str,
) -> Option<ModelSelection> {
    let model = registry.find_model(provider_id.trim(), model_id.trim())?;
    let values = model
        .config
        .option_specs
        .as_ref()
        .and_then(|specs| specs.reasoning_level.as_ref())
        .and_then(|spec| spec.values.as_ref())?;
    let reasoning_level = values.last()?.trim();
    if reasoning_level.is_empty() {
        return None;
    }
    Some(ModelSelection::new(provider_id, model_id).with_reasoning_level(reasoning_level))
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "source", rename_all = "kebab-case")]
pub enum InitialModelSelectionResolution {
    ConfiguredDefault { selection: ModelSelection },
    RegistryFallback { selection: ModelSelection },
    None,
}

impl InitialModelSelectionResolution {
    pub fn selection(&self) -> Option<&ModelSelection> {
        match self {
            InitialModelSelectionResolution::ConfiguredDefault { selection }
            | InitialModelSelectionResolution::RegistryFallback { selection } => Some(selection),
            InitialModelSelectionResolution::None => None,
        }
    }
}

fn is_selectable(registry: &SelectionRegistryView, selection: &ModelSelection) -> bool {
    let normalized = selection.normalized();
    let Some(provider) = registry.find_provider(&normalized.provider_id) else {
        return false;
    };
    if provider.visibility == Some(ProviderVisibility::Hidden) {
        return false;
    }
    let Some(model) = provider
        .models
        .iter()
        .find(|model| model.model_id == normalized.model_id)
    else {
        return false;
    };
    validate_model_selection_options(model, &normalized).is_ok()
}

/// Initial selection for a new draft session. A valid configured default is
/// preserved; otherwise the first visible registry model (in registry order)
/// is chosen with its highest reasoning level.
pub fn resolve_initial_model_selection(
    configured_default: Option<&ModelSelection>,
    registry: &SelectionRegistryView,
) -> InitialModelSelectionResolution {
    if let Some(configured_default) = configured_default {
        let normalized = configured_default.normalized();
        if is_selectable(registry, &normalized) {
            return InitialModelSelectionResolution::ConfiguredDefault {
                selection: normalized,
            };
        }
    }
    for provider in &registry.providers {
        if provider.visibility == Some(ProviderVisibility::Hidden) {
            continue;
        }
        for model in &provider.models {
            if let Some(selection) =
                complete_new_model_selection(registry, &provider.provider_id, &model.model_id)
            {
                return InitialModelSelectionResolution::RegistryFallback { selection };
            }
        }
    }
    InitialModelSelectionResolution::None
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{EnumOptionSpec, LimitOptionSpec, ModelOptionSpecs};
    use serde_json::json;

    fn model(model_id: &str, levels: &[&str]) -> SelectionModelView {
        SelectionModelView {
            model_id: model_id.to_string(),
            config: ModelConfig {
                enabled: Some(true),
                properties: None,
                option_specs: Some(ModelOptionSpecs {
                    reasoning_level: Some(EnumOptionSpec {
                        values: Some(levels.iter().map(|level| level.to_string()).collect()),
                        map: Some("{}".into()),
                    }),
                    max_output_tokens: Some(LimitOptionSpec {
                        max: Some(4096),
                        map: None,
                    }),
                }),
            },
        }
    }

    fn registry() -> SelectionRegistryView {
        SelectionRegistryView {
            revision: 1,
            providers: vec![
                SelectionProviderView {
                    provider_id: "hidden-plan".into(),
                    visibility: Some(ProviderVisibility::Hidden),
                    models: vec![model("hidden-model", &["low"])],
                },
                SelectionProviderView {
                    provider_id: "public".into(),
                    visibility: None,
                    models: vec![
                        model("m1", &["disabled", "low", "high"]),
                        model("m2", &["low"]),
                    ],
                },
                SelectionProviderView {
                    provider_id: "public-hidden-model".into(),
                    visibility: Some(ProviderVisibility::Hidden),
                    models: vec![model("m3", &["low", "high"])],
                },
            ],
        }
    }

    #[test]
    fn parses_and_formats_strict_selection() {
        let selection = ModelSelection::parse_json(&json!({
            "providerId": "  p  ",
            "modelId": " m ",
            "options": {"reasoningLevel": " high "}
        }))
        .unwrap();
        assert_eq!(selection.provider_id, "p");
        assert_eq!(selection.model_id, "m");
        assert_eq!(selection.reasoning_level(), Some("high"));
        assert_eq!(selection.format_picker_value(), "p/m$high");
        assert_eq!(
            ModelSelection::parse_picker_value("p/m$high").unwrap(),
            selection
        );
        assert_eq!(
            ModelSelection::parse_picker_value("p/m").unwrap(),
            ModelSelection::new("p", "m")
        );
        assert!(ModelSelection::parse_json(
            &json!({"providerId": "p", "modelId": "m", "extra": 1})
        )
        .is_err());
        assert!(ModelSelection::parse_json(
            &json!({"providerId": "p", "modelId": "m", "options": {"reasoningLevel": " "}})
        )
        .is_err());
        assert!(ModelSelection::parse_json(&json!({"providerId": "p", "modelId": ""})).is_err());
    }

    #[test]
    fn validates_reasoning_level_against_model_specs() {
        let model = model("m", &["disabled", "low", "high"]);
        assert_eq!(
            validate_model_selection_options(&model, &ModelSelection::new("p", "m")),
            ModelSelectionValidation::ReasoningLevelMissing {
                provider_id: "p".into(),
                model_id: "m".into(),
            }
        );
        assert_eq!(
            validate_model_selection_options(
                &model,
                &ModelSelection::new("p", "m").with_reasoning_level("max")
            ),
            ModelSelectionValidation::ReasoningLevelNotSupported {
                provider_id: "p".into(),
                model_id: "m".into(),
                reasoning_level: "max".into(),
                supported_levels: vec!["disabled".into(), "low".into(), "high".into()],
            }
        );
        assert!(validate_model_selection_options(
            &model,
            &ModelSelection::new("p", "m").with_reasoning_level("high")
        )
        .is_ok());
    }

    #[test]
    fn effective_selection_rejects_missing_hidden_and_remaps_account_plan() {
        let registry = registry();
        let result =
            resolve_effective_model_selection(&EffectiveModelSelectionInput::new(None, &registry));
        assert_eq!(
            result.selection_issue,
            Some(ModelSelectionIssue::SelectionMissing)
        );

        let hidden = ModelSelection::new("hidden-plan", "hidden-model").with_reasoning_level("low");
        let result = resolve_effective_model_selection(&EffectiveModelSelectionInput::new(
            Some(&hidden),
            &registry,
        ));
        assert_eq!(result.effective_selection, None);
        assert_eq!(
            result.selection_issue,
            Some(ModelSelectionIssue::ProviderNotFound)
        );

        let invalid_level = ModelSelection::new("public", "m1");
        let result = resolve_effective_model_selection(&EffectiveModelSelectionInput::new(
            Some(&invalid_level),
            &registry,
        ));
        assert_eq!(
            result.effective_selection,
            Some(ModelSelection::new("public", "m1"))
        );
        assert_eq!(
            result.selection_issue,
            Some(ModelSelectionIssue::ReasoningLevelMissing)
        );

        let unsupported = ModelSelection::new("public", "m2").with_reasoning_level("high");
        let result = resolve_effective_model_selection(&EffectiveModelSelectionInput::new(
            Some(&unsupported),
            &registry,
        ));
        assert_eq!(
            result.effective_selection,
            Some(ModelSelection::new("public", "m2"))
        );
        assert_eq!(
            result.selection_issue,
            Some(ModelSelectionIssue::ReasoningLevelNotSupported)
        );

        let mut account_registry = registry.clone();
        account_registry.providers.push(SelectionProviderView {
            provider_id: "account:zai-individual-coding-plan".into(),
            visibility: None,
            models: vec![model("GLM-5.4", &["disabled", "high"])],
        });
        let mut states = BTreeMap::new();
        states.insert(
            "account:zai-individual-coding-plan".to_string(),
            AccountProviderState {
                availability: AccountAvailability::Available,
                entitled: true,
                unavailable_reason: None,
                current: Some(true),
                connection_key: Some("c1".into()),
                effective_at: None,
            },
        );
        let selection = ModelSelection::new("account:zai-individual-coding-plan", "GLM-5.4")
            .with_reasoning_level("high");
        {
            let mut input = EffectiveModelSelectionInput::new(Some(&selection), &account_registry);
            input.account_states = Some(&states);
            let result = resolve_effective_model_selection(&input);
            assert_eq!(result.selection_issue, None);
            assert_eq!(
                result.effective_selection.unwrap().provider_id,
                "account:zai-individual-coding-plan"
            );
        }

        // Ambiguous account-plan connections fail closed.
        states.insert(
            "account:bigmodel-team-coding-plan".to_string(),
            AccountProviderState {
                availability: AccountAvailability::Available,
                entitled: true,
                unavailable_reason: None,
                current: Some(true),
                connection_key: None,
                effective_at: None,
            },
        );
        let mut input = EffectiveModelSelectionInput::new(Some(&selection), &account_registry);
        input.account_states = Some(&states);
        let result = resolve_effective_model_selection(&input);
        assert_eq!(result.effective_selection, None);
        assert_eq!(
            result.selection_issue,
            Some(ModelSelectionIssue::AccountConnectionUnavailable)
        );
    }

    #[test]
    fn hidden_provider_allowed_only_for_account_offpeak_and_legacy_level_migrates() {
        let mut registry = registry();
        registry.providers.push(SelectionProviderView {
            provider_id: "account:zai-offpeak-idle-plan".into(),
            visibility: Some(ProviderVisibility::Hidden),
            models: vec![model("m", &["low", "high"])],
        });
        let mut selection = ModelSelection::new("account:zai-offpeak-idle-plan", "m")
            .with_reasoning_level("enabled");
        let mut input = EffectiveModelSelectionInput::new(Some(&selection), &registry);
        let legacy = |selection: &ModelSelection| -> Option<String> {
            if selection.reasoning_level() == Some("enabled") {
                Some("high".into())
            } else {
                None
            }
        };
        input.resolve_legacy_reasoning_level = Some(&legacy);
        let result = resolve_effective_model_selection(&input);
        assert_eq!(result.selection_issue, None);
        let effective = result.effective_selection.unwrap();
        assert_eq!(effective.reasoning_level(), Some("high"));
        assert_eq!(effective.provider_id, "account:zai-offpeak-idle-plan");
        selection.options = None;
        assert!(normalize_model_selection(&registry, &selection).is_some());
        assert!(
            normalize_model_selection(&registry, &ModelSelection::new("public", "missing"))
                .is_none()
        );
    }

    #[test]
    fn initial_selection_prefers_valid_default_then_first_visible_model() {
        let mut registry = registry();
        // Put hidden provider first; it must be skipped.
        let default = ModelSelection::new("public", "m1").with_reasoning_level("high");
        match resolve_initial_model_selection(Some(&default), &registry) {
            InitialModelSelectionResolution::ConfiguredDefault { selection } => {
                assert_eq!(selection, default)
            }
            other => panic!("unexpected {other:?}"),
        }
        let invalid_default = ModelSelection::new("public", "m1").with_reasoning_level("max");
        match resolve_initial_model_selection(Some(&invalid_default), &registry) {
            InitialModelSelectionResolution::RegistryFallback { selection } => {
                assert_eq!(selection.provider_id, "public");
                assert_eq!(selection.model_id, "m1");
                assert_eq!(selection.reasoning_level(), Some("high"));
            }
            other => panic!("unexpected {other:?}"),
        }
        registry.providers.clear();
        assert_eq!(
            resolve_initial_model_selection(None, &registry),
            InitialModelSelectionResolution::None
        );
    }
}
