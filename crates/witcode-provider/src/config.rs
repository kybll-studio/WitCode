//! Provider and model configuration structures with upstream-compatible
//! sparse/overlay semantics.
//!
//! Config objects are sparse: fields may be absent (`None`). Overlaying a
//! later config inherits absent fields and replaces present values. Nullable
//! fields in `ModelConfigPatch` use `Patch<T>` so an explicit JSON `null`
//! (clear) is distinguishable from an absent field (inherit), matching
//! `ConfigOverlay.overlayValue` / `overlayConfig`.

use std::collections::BTreeMap;

use serde::de::DeserializeOwned;
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use serde_json::Value;

use crate::types::{ApiType, ProviderGroup, ProviderLogo, ProviderVisibility, ZhipuAccountMode};

/// Tri-state patch field: `None` = absent (inherit), `Some(None)` = JSON null
/// (clear), `Some(Some(value))` = explicit value.
pub type Patch<T> = Option<Option<T>>;

pub fn deserialize_patch<'de, D, T>(deserializer: D) -> Result<Patch<T>, D::Error>
where
    D: Deserializer<'de>,
    T: DeserializeOwned,
{
    Ok(Some(Option::<T>::deserialize(deserializer)?))
}

pub fn serialize_patch<S, T>(value: &Patch<T>, serializer: S) -> Result<S::Ok, S::Error>
where
    S: Serializer,
    T: Serialize,
{
    match value {
        Some(Some(inner)) => inner.serialize(serializer),
        _ => serializer.serialize_none(),
    }
}

fn overlay_patch<T: Clone>(base: &Patch<T>, next: &Patch<T>) -> Patch<T> {
    match next {
        None => base.clone(),
        Some(None) => Some(None),
        Some(Some(_)) => next.clone(),
    }
}

fn overlay_config_patch<T: Clone + Overlay>(base: &Patch<T>, next: &Patch<T>) -> Patch<T> {
    match next {
        None => base.clone(),
        Some(None) => Some(None),
        Some(Some(next_value)) => match base {
            Some(Some(base_value)) => Some(Some(base_value.overlay(next_value))),
            _ => Some(Some(next_value.clone())),
        },
    }
}

/// Trait implemented by nested config objects with an overlay operation.
pub trait Overlay {
    fn overlay(&self, next: &Self) -> Self;
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ZhipuAccountType {
    Zai,
    Bigmodel,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type")]
pub enum ProviderAccessConfig {
    #[serde(rename = "api-key")]
    ApiKey {
        #[serde(rename = "apiKey", skip_serializing_if = "Option::is_none")]
        api_key: Option<String>,
        #[serde(
            rename = "apiKeyManagementUrl",
            skip_serializing_if = "Option::is_none"
        )]
        api_key_management_url: Option<String>,
    },
    #[serde(rename = "zhipu-coding-plan-api-key")]
    ZhipuCodingPlanApiKey {
        #[serde(rename = "apiKey", skip_serializing_if = "Option::is_none")]
        api_key: Option<String>,
        #[serde(
            rename = "apiKeyManagementUrl",
            skip_serializing_if = "Option::is_none"
        )]
        api_key_management_url: Option<String>,
    },
    #[serde(rename = "zhipu-account")]
    ZhipuAccount {
        #[serde(rename = "accountType", skip_serializing_if = "Option::is_none")]
        account_type: Option<ZhipuAccountType>,
        #[serde(skip_serializing_if = "Option::is_none")]
        mode: Option<ZhipuAccountMode>,
        #[serde(skip_serializing_if = "Option::is_none")]
        entitled: Option<bool>,
    },
}

impl ProviderAccessConfig {
    pub fn kind(&self) -> &'static str {
        match self {
            ProviderAccessConfig::ApiKey { .. } => "api-key",
            ProviderAccessConfig::ZhipuCodingPlanApiKey { .. } => "zhipu-coding-plan-api-key",
            ProviderAccessConfig::ZhipuAccount { .. } => "zhipu-account",
        }
    }

    pub fn is_api_key(&self) -> bool {
        matches!(
            self,
            ProviderAccessConfig::ApiKey { .. }
                | ProviderAccessConfig::ZhipuCodingPlanApiKey { .. }
        )
    }

    pub fn api_key(&self) -> Option<&str> {
        match self {
            ProviderAccessConfig::ApiKey { api_key, .. }
            | ProviderAccessConfig::ZhipuCodingPlanApiKey { api_key, .. } => api_key.as_deref(),
            ProviderAccessConfig::ZhipuAccount { .. } => None,
        }
    }

    pub fn api_key_management_url(&self) -> Option<&str> {
        match self {
            ProviderAccessConfig::ApiKey {
                api_key_management_url,
                ..
            }
            | ProviderAccessConfig::ZhipuCodingPlanApiKey {
                api_key_management_url,
                ..
            } => api_key_management_url.as_deref(),
            ProviderAccessConfig::ZhipuAccount { .. } => None,
        }
    }

    pub fn is_entitled(&self) -> Option<bool> {
        match self {
            ProviderAccessConfig::ZhipuAccount { entitled, .. } => *entitled,
            _ => None,
        }
    }

    pub fn mode(&self) -> Option<ZhipuAccountMode> {
        match self {
            ProviderAccessConfig::ZhipuAccount { mode, .. } => *mode,
            _ => None,
        }
    }
}

impl Overlay for ProviderAccessConfig {
    fn overlay(&self, next: &Self) -> Self {
        match (self, next) {
            (
                ProviderAccessConfig::ApiKey {
                    api_key,
                    api_key_management_url,
                },
                ProviderAccessConfig::ApiKey {
                    api_key: next_api_key,
                    api_key_management_url: next_url,
                },
            ) => ProviderAccessConfig::ApiKey {
                api_key: next_api_key.clone().or_else(|| api_key.clone()),
                api_key_management_url: next_url.clone().or_else(|| api_key_management_url.clone()),
            },
            (
                ProviderAccessConfig::ZhipuCodingPlanApiKey {
                    api_key,
                    api_key_management_url,
                },
                ProviderAccessConfig::ZhipuCodingPlanApiKey {
                    api_key: next_api_key,
                    api_key_management_url: next_url,
                },
            ) => ProviderAccessConfig::ZhipuCodingPlanApiKey {
                api_key: next_api_key.clone().or_else(|| api_key.clone()),
                api_key_management_url: next_url.clone().or_else(|| api_key_management_url.clone()),
            },
            (
                ProviderAccessConfig::ZhipuAccount {
                    account_type,
                    mode,
                    entitled,
                },
                ProviderAccessConfig::ZhipuAccount {
                    account_type: next_account_type,
                    mode: next_mode,
                    entitled: next_entitled,
                },
            ) => ProviderAccessConfig::ZhipuAccount {
                account_type: next_account_type.or(*account_type),
                mode: next_mode.or(*mode),
                entitled: next_entitled.or(*entitled),
            },
            (_, next) => next.clone(),
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProviderApiConfig {
    #[serde(rename = "type", skip_serializing_if = "Option::is_none")]
    pub api_type: Option<ApiType>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub base_url: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub headers: Option<BTreeMap<String, String>>,
}

impl ProviderApiConfig {
    pub fn new(api_type: ApiType, base_url: impl Into<String>) -> Self {
        Self {
            api_type: Some(api_type),
            base_url: Some(base_url.into()),
            headers: None,
        }
    }
}

impl Overlay for ProviderApiConfig {
    fn overlay(&self, next: &Self) -> Self {
        ProviderApiConfig {
            api_type: next.api_type.or(self.api_type),
            base_url: next.base_url.clone().or_else(|| self.base_url.clone()),
            headers: next.headers.clone().or_else(|| self.headers.clone()),
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProviderConfig {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub group: Option<ProviderGroup>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub logo: Option<ProviderLogo>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub access: Option<ProviderAccessConfig>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub api: Option<ProviderApiConfig>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub builtin_model_ids: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub personal_model_ids: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub model_order: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub visibility: Option<ProviderVisibility>,
}

impl ProviderConfig {
    pub fn without_group(&self) -> Self {
        Self {
            group: None,
            ..self.clone()
        }
    }

    pub fn with_builtin_model_ids(&self, ids: Vec<String>) -> Self {
        self.overlay(&ProviderConfig {
            builtin_model_ids: Some(ids),
            ..ProviderConfig::default()
        })
    }

    pub fn with_visibility(&self, visibility: ProviderVisibility) -> Self {
        self.overlay(&ProviderConfig {
            visibility: Some(visibility),
            ..ProviderConfig::default()
        })
    }

    /// Resolve a provider base URL + API type if both are present.
    pub fn api_type(&self) -> Option<ApiType> {
        self.api.as_ref().and_then(|api| api.api_type)
    }

    pub fn base_url(&self) -> Option<&str> {
        self.api.as_ref().and_then(|api| api.base_url.as_deref())
    }
}

impl Overlay for ProviderConfig {
    fn overlay(&self, next: &Self) -> Self {
        ProviderConfig {
            group: next.group.or(self.group),
            logo: next.logo.clone().or_else(|| self.logo.clone()),
            access: match (&self.access, &next.access) {
                (_, None) => self.access.clone(),
                (Some(current), Some(next_access)) => Some(current.overlay(next_access)),
                (None, Some(next_access)) => Some(next_access.clone()),
            },
            api: match (&self.api, &next.api) {
                (_, None) => self.api.clone(),
                (Some(current), Some(next_api)) => Some(current.overlay(next_api)),
                (None, Some(next_api)) => Some(next_api.clone()),
            },
            builtin_model_ids: next
                .builtin_model_ids
                .clone()
                .or_else(|| self.builtin_model_ids.clone()),
            personal_model_ids: next
                .personal_model_ids
                .clone()
                .or_else(|| self.personal_model_ids.clone()),
            model_order: next
                .model_order
                .clone()
                .or_else(|| self.model_order.clone()),
            visibility: next.visibility.or(self.visibility),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProviderTemplate {
    pub template_id: String,
    #[serde(default)]
    pub template_name_map: BTreeMap<String, String>,
    #[serde(default)]
    pub config: ProviderConfig,
}

impl ProviderTemplate {
    /// Locale fallback mirrors upstream `resolveProviderTemplateName`:
    /// requested locale -> en-US -> templateId.
    pub fn display_name(&self, locale: &str) -> String {
        let requested = self
            .template_name_map
            .get(locale)
            .map(|name| name.trim())
            .filter(|name| !name.is_empty());
        let fallback = self
            .template_name_map
            .get("en-US")
            .map(|name| name.trim())
            .filter(|name| !name.is_empty());
        requested
            .or(fallback)
            .map(str::to_string)
            .unwrap_or_else(|| self.template_id.clone())
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProviderConfigRule {
    pub provider_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub template_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub provider_name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub enabled: Option<bool>,
    #[serde(default)]
    pub config: ProviderConfig,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct ProviderTemplateMap {
    values: BTreeMap<String, ProviderTemplate>,
}

impl ProviderTemplateMap {
    pub fn new(entries: impl IntoIterator<Item = (String, ProviderTemplate)>) -> Self {
        let mut values = BTreeMap::new();
        for (key, value) in entries {
            values.insert(key, value);
        }
        Self { values }
    }

    pub fn empty() -> Self {
        Self::default()
    }

    pub fn overlay(&self, next: &Self) -> Self {
        let mut values = self.values.clone();
        for (key, value) in &next.values {
            values.insert(key.clone(), value.clone());
        }
        Self { values }
    }

    pub fn get(&self, template_id: &str) -> Option<&ProviderTemplate> {
        self.values.get(template_id)
    }

    pub fn has(&self, template_id: &str) -> bool {
        self.values.contains_key(template_id)
    }

    pub fn keys(&self) -> Vec<String> {
        self.values.keys().cloned().collect()
    }

    pub fn len(&self) -> usize {
        self.values.len()
    }

    pub fn is_empty(&self) -> bool {
        self.values.is_empty()
    }

    pub fn entries(&self) -> Vec<(&String, &ProviderTemplate)> {
        self.values.iter().collect()
    }

    pub fn to_json(&self) -> Vec<ProviderTemplate> {
        self.values.values().cloned().collect()
    }
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct ProviderConfigMap {
    values: BTreeMap<String, ProviderConfigRule>,
}

impl ProviderConfigMap {
    pub fn new(entries: impl IntoIterator<Item = ProviderConfigRule>) -> Self {
        let mut values = BTreeMap::new();
        for rule in entries {
            values.insert(rule.provider_id.clone(), rule);
        }
        Self { values }
    }

    pub fn from_pairs(entries: impl IntoIterator<Item = (String, ProviderConfig)>) -> Self {
        let mut values = BTreeMap::new();
        for (provider_id, config) in entries {
            values.insert(
                provider_id.clone(),
                ProviderConfigRule {
                    provider_id,
                    template_id: None,
                    provider_name: None,
                    enabled: None,
                    config,
                },
            );
        }
        Self { values }
    }

    pub fn empty() -> Self {
        Self::default()
    }

    pub fn overlay(&self, next: &Self) -> Self {
        let mut values = self.values.clone();
        for (provider_id, next_rule) in &next.values {
            let merged = match values.get(provider_id) {
                Some(current) => ProviderConfigRule {
                    provider_id: provider_id.clone(),
                    template_id: next_rule
                        .template_id
                        .clone()
                        .or_else(|| current.template_id.clone()),
                    provider_name: next_rule
                        .provider_name
                        .clone()
                        .or_else(|| current.provider_name.clone()),
                    enabled: next_rule.enabled.or(current.enabled),
                    config: current.config.overlay(&next_rule.config),
                },
                None => next_rule.clone(),
            };
            values.insert(provider_id.clone(), merged);
        }
        Self { values }
    }

    pub fn map_configs<F>(&self, mut transform: F) -> Self
    where
        F: FnMut(&ProviderConfig, &str, &ProviderConfigRule) -> ProviderConfig,
    {
        Self {
            values: self
                .values
                .iter()
                .map(|(provider_id, rule)| {
                    let config = transform(&rule.config, provider_id, rule);
                    (
                        provider_id.clone(),
                        ProviderConfigRule {
                            config,
                            ..rule.clone()
                        },
                    )
                })
                .collect(),
        }
    }

    pub fn reorder(&self, provider_ids: &[String]) -> Self {
        let mut ordered = BTreeMap::new();
        for provider_id in provider_ids {
            if let Some(rule) = self.values.get(provider_id) {
                ordered.insert(provider_id.clone(), rule.clone());
            }
        }
        for (provider_id, rule) in &self.values {
            ordered
                .entry(provider_id.clone())
                .or_insert_with(|| rule.clone());
        }
        Self { values: ordered }
    }

    pub fn set(&self, provider_id: &str, config: ProviderConfig) -> Self {
        let mut values = self.values.clone();
        let rule = values
            .get(provider_id)
            .cloned()
            .unwrap_or_else(|| ProviderConfigRule {
                provider_id: provider_id.to_string(),
                template_id: None,
                provider_name: None,
                enabled: None,
                config: ProviderConfig::default(),
            });
        values.insert(
            provider_id.to_string(),
            ProviderConfigRule { config, ..rule },
        );
        Self { values }
    }

    pub fn set_rule(&self, rule: ProviderConfigRule) -> Self {
        let mut values = self.values.clone();
        values.insert(rule.provider_id.clone(), rule);
        Self { values }
    }

    pub fn delete(&self, provider_id: &str) -> Self {
        let mut values = self.values.clone();
        values.remove(provider_id);
        Self { values }
    }

    pub fn get(&self, provider_id: &str) -> Option<&ProviderConfig> {
        self.values.get(provider_id).map(|rule| &rule.config)
    }

    pub fn get_rule(&self, provider_id: &str) -> Option<&ProviderConfigRule> {
        self.values.get(provider_id)
    }

    pub fn has(&self, provider_id: &str) -> bool {
        self.values.contains_key(provider_id)
    }

    pub fn keys(&self) -> Vec<String> {
        self.values.keys().cloned().collect()
    }

    pub fn len(&self) -> usize {
        self.values.len()
    }

    pub fn is_empty(&self) -> bool {
        self.values.is_empty()
    }

    pub fn rules(&self) -> Vec<ProviderConfigRule> {
        self.values.values().cloned().collect()
    }

    pub fn entries(&self) -> Vec<(String, ProviderConfig)> {
        self.values
            .iter()
            .map(|(provider_id, rule)| (provider_id.clone(), rule.config.clone()))
            .collect()
    }
}

// ============================================================
// Model configuration patches and resolved views
// ============================================================

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ModelInputFormatPatch {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub supports_text: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub supports_image: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub supports_video: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub supports_audio: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub supports_pdf: Option<bool>,
}

impl ModelInputFormatPatch {
    fn is_empty(&self) -> bool {
        self.supports_text.is_none()
            && self.supports_image.is_none()
            && self.supports_video.is_none()
            && self.supports_audio.is_none()
            && self.supports_pdf.is_none()
    }
}

impl Overlay for ModelInputFormatPatch {
    fn overlay(&self, next: &Self) -> Self {
        ModelInputFormatPatch {
            supports_text: next.supports_text.or(self.supports_text),
            supports_image: next.supports_image.or(self.supports_image),
            supports_video: next.supports_video.or(self.supports_video),
            supports_audio: next.supports_audio.or(self.supports_audio),
            supports_pdf: next.supports_pdf.or(self.supports_pdf),
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ModelOutputFormatPatch {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub supports_text: Option<bool>,
}

impl Overlay for ModelOutputFormatPatch {
    fn overlay(&self, next: &Self) -> Self {
        ModelOutputFormatPatch {
            supports_text: next.supports_text.or(self.supports_text),
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ModelPropertiesPatch {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub requires_mfjs_tool_schema: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub context_window: Option<u64>,
    #[serde(
        default,
        deserialize_with = "deserialize_patch",
        skip_serializing_if = "Option::is_none"
    )]
    pub input_format: Patch<ModelInputFormatPatch>,
    #[serde(
        default,
        deserialize_with = "deserialize_patch",
        skip_serializing_if = "Option::is_none"
    )]
    pub output_format: Patch<ModelOutputFormatPatch>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub supports_tool_call: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub supports_json_schema_output: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub supports_native_web_search: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub supports_mid_conversation_system: Option<bool>,
}

impl ModelPropertiesPatch {
    fn is_empty(&self) -> bool {
        self.requires_mfjs_tool_schema.is_none()
            && self.context_window.is_none()
            && self.input_format.is_none()
            && self.output_format.is_none()
            && self.supports_tool_call.is_none()
            && self.supports_json_schema_output.is_none()
            && self.supports_native_web_search.is_none()
            && self.supports_mid_conversation_system.is_none()
    }
}

impl Overlay for ModelPropertiesPatch {
    fn overlay(&self, next: &Self) -> Self {
        ModelPropertiesPatch {
            requires_mfjs_tool_schema: next
                .requires_mfjs_tool_schema
                .or(self.requires_mfjs_tool_schema),
            context_window: next.context_window.or(self.context_window),
            input_format: overlay_config_patch(&self.input_format, &next.input_format),
            output_format: overlay_config_patch(&self.output_format, &next.output_format),
            supports_tool_call: next.supports_tool_call.or(self.supports_tool_call),
            supports_json_schema_output: next
                .supports_json_schema_output
                .or(self.supports_json_schema_output),
            supports_native_web_search: next
                .supports_native_web_search
                .or(self.supports_native_web_search),
            supports_mid_conversation_system: next
                .supports_mid_conversation_system
                .or(self.supports_mid_conversation_system),
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct EnumOptionSpecPatch {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub values: Patch<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub map: Option<String>,
}

impl Overlay for EnumOptionSpecPatch {
    fn overlay(&self, next: &Self) -> Self {
        EnumOptionSpecPatch {
            values: overlay_patch(&self.values, &next.values),
            map: next.map.clone().or_else(|| self.map.clone()),
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LimitOptionSpecPatch {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub map: Option<String>,
}

impl Overlay for LimitOptionSpecPatch {
    fn overlay(&self, next: &Self) -> Self {
        LimitOptionSpecPatch {
            max: next.max.or(self.max),
            map: next.map.clone().or_else(|| self.map.clone()),
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ModelOptionSpecsPatch {
    #[serde(
        default,
        deserialize_with = "deserialize_patch",
        skip_serializing_if = "Option::is_none"
    )]
    pub reasoning_level: Patch<EnumOptionSpecPatch>,
    #[serde(
        default,
        deserialize_with = "deserialize_patch",
        skip_serializing_if = "Option::is_none"
    )]
    pub max_output_tokens: Patch<LimitOptionSpecPatch>,
}

impl ModelOptionSpecsPatch {
    fn is_empty(&self) -> bool {
        self.reasoning_level.is_none() && self.max_output_tokens.is_none()
    }
}

impl Overlay for ModelOptionSpecsPatch {
    fn overlay(&self, next: &Self) -> Self {
        ModelOptionSpecsPatch {
            reasoning_level: overlay_config_patch(&self.reasoning_level, &next.reasoning_level),
            max_output_tokens: overlay_config_patch(
                &self.max_output_tokens,
                &next.max_output_tokens,
            ),
        }
    }
}

/// Sparse model configuration stored in rules, mirrored from upstream
/// `modelConfigDataSchema`. Use `to_config()` to obtain the flattened view.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ModelConfigPatch {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub enabled: Option<bool>,
    #[serde(
        default,
        deserialize_with = "deserialize_patch",
        skip_serializing_if = "Option::is_none"
    )]
    pub properties: Patch<ModelPropertiesPatch>,
    #[serde(
        default,
        deserialize_with = "deserialize_patch",
        skip_serializing_if = "Option::is_none"
    )]
    pub option_specs: Patch<ModelOptionSpecsPatch>,
}

impl ModelConfigPatch {
    pub fn empty() -> Self {
        Self::default()
    }

    pub fn with_enabled(enabled: bool) -> Self {
        Self {
            enabled: Some(enabled),
            ..Self::default()
        }
    }

    pub fn to_config(&self) -> ModelConfig {
        fn flatten_patch<T: Clone>(value: &Patch<T>) -> Option<T> {
            match value {
                Some(Some(inner)) => Some(inner.clone()),
                _ => None,
            }
        }
        let properties = flatten_patch(&self.properties).map(|patch| ModelProperties {
            requires_mfjs_tool_schema: patch.requires_mfjs_tool_schema,
            context_window: patch.context_window,
            input_format: flatten_patch(&patch.input_format).map(|format| ModelInputFormat {
                supports_text: format.supports_text,
                supports_image: format.supports_image,
                supports_video: format.supports_video,
                supports_audio: format.supports_audio,
                supports_pdf: format.supports_pdf,
            }),
            output_format: flatten_patch(&patch.output_format).map(|format| ModelOutputFormat {
                supports_text: format.supports_text,
            }),
            supports_tool_call: patch.supports_tool_call,
            supports_json_schema_output: patch.supports_json_schema_output,
            supports_native_web_search: patch.supports_native_web_search,
            supports_mid_conversation_system: patch.supports_mid_conversation_system,
        });
        let option_specs = flatten_patch(&self.option_specs).map(|patch| ModelOptionSpecs {
            reasoning_level: flatten_patch(&patch.reasoning_level).map(|spec| EnumOptionSpec {
                values: flatten_patch(&spec.values),
                map: spec.map,
            }),
            max_output_tokens: flatten_patch(&patch.max_output_tokens).map(|spec| {
                LimitOptionSpec {
                    max: spec.max,
                    map: spec.map,
                }
            }),
        });
        ModelConfig {
            enabled: self.enabled,
            properties,
            option_specs,
        }
    }
}

impl Overlay for ModelConfigPatch {
    fn overlay(&self, next: &Self) -> Self {
        ModelConfigPatch {
            enabled: next.enabled.or(self.enabled),
            properties: overlay_config_patch(&self.properties, &next.properties),
            option_specs: overlay_config_patch(&self.option_specs, &next.option_specs),
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ModelInputFormat {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub supports_text: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub supports_image: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub supports_video: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub supports_audio: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub supports_pdf: Option<bool>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ModelOutputFormat {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub supports_text: Option<bool>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ModelProperties {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub requires_mfjs_tool_schema: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub context_window: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub input_format: Option<ModelInputFormat>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub output_format: Option<ModelOutputFormat>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub supports_tool_call: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub supports_json_schema_output: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub supports_native_web_search: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub supports_mid_conversation_system: Option<bool>,
}

impl ModelProperties {
    pub fn supports_tool_call(&self) -> bool {
        self.supports_tool_call.unwrap_or(false)
    }
    pub fn supports_json_schema_output(&self) -> bool {
        self.supports_json_schema_output.unwrap_or(false)
    }
    pub fn supports_native_web_search(&self) -> bool {
        self.supports_native_web_search.unwrap_or(false)
    }
    pub fn supports_mid_conversation_system(&self) -> bool {
        self.supports_mid_conversation_system.unwrap_or(false)
    }
    pub fn requires_mfjs_tool_schema(&self) -> bool {
        self.requires_mfjs_tool_schema.unwrap_or(false)
    }
    pub fn supports_image(&self) -> bool {
        self.input_format
            .as_ref()
            .and_then(|format| format.supports_image)
            .unwrap_or(false)
    }
    pub fn supports_video(&self) -> bool {
        self.input_format
            .as_ref()
            .and_then(|format| format.supports_video)
            .unwrap_or(false)
    }
    pub fn supports_pdf(&self) -> bool {
        self.input_format
            .as_ref()
            .and_then(|format| format.supports_pdf)
            .unwrap_or(false)
    }
    pub fn supports_audio(&self) -> bool {
        self.input_format
            .as_ref()
            .and_then(|format| format.supports_audio)
            .unwrap_or(false)
    }
    pub fn context_window(&self) -> Option<u64> {
        self.context_window
    }
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct EnumOptionSpec {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub values: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub map: Option<String>,
}

impl EnumOptionSpec {
    pub fn values_slice(&self) -> &[String] {
        self.values.as_deref().unwrap_or(&[])
    }

    pub fn initial_value(&self) -> Option<&str> {
        self.values
            .as_ref()
            .and_then(|values| values.last())
            .map(String::as_str)
    }
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LimitOptionSpec {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub map: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ModelOptionSpecs {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reasoning_level: Option<EnumOptionSpec>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_output_tokens: Option<LimitOptionSpec>,
}

impl ModelOptionSpecs {
    pub fn reasoning_values(&self) -> &[String] {
        self.reasoning_level
            .as_ref()
            .map(EnumOptionSpec::values_slice)
            .unwrap_or(&[])
    }

    pub fn supports_reasoning_level(&self, value: &str) -> bool {
        self.reasoning_values().iter().any(|level| level == value)
    }

    pub fn max_output_tokens_limit(&self) -> Option<u64> {
        self.max_output_tokens.as_ref().and_then(|spec| spec.max)
    }
}

/// Flattened model config view exposed to callers. Mirrors upstream sparse
/// `ModelConfig` JSON shape, with optional properties/option specs.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ModelConfig {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub enabled: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub properties: Option<ModelProperties>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub option_specs: Option<ModelOptionSpecs>,
}

impl ModelConfig {
    pub fn empty() -> Self {
        Self::default()
    }

    pub fn from_data(data: &Value) -> Result<Self, serde_json::Error> {
        serde_json::from_value(data.clone())
    }

    pub fn from_patch(patch: &ModelConfigPatch) -> Self {
        patch.to_config()
    }

    pub fn to_patch(&self) -> ModelConfigPatch {
        let properties = self
            .properties
            .as_ref()
            .map(|properties| ModelPropertiesPatch {
                requires_mfjs_tool_schema: properties.requires_mfjs_tool_schema,
                context_window: properties.context_window,
                input_format: properties.input_format.as_ref().map(|format| {
                    Some(ModelInputFormatPatch {
                        supports_text: format.supports_text,
                        supports_image: format.supports_image,
                        supports_video: format.supports_video,
                        supports_audio: format.supports_audio,
                        supports_pdf: format.supports_pdf,
                    })
                }),
                output_format: properties.output_format.as_ref().map(|format| {
                    Some(ModelOutputFormatPatch {
                        supports_text: format.supports_text,
                    })
                }),
                supports_tool_call: properties.supports_tool_call,
                supports_json_schema_output: properties.supports_json_schema_output,
                supports_native_web_search: properties.supports_native_web_search,
                supports_mid_conversation_system: properties.supports_mid_conversation_system,
            });
        let option_specs = self
            .option_specs
            .as_ref()
            .map(|specs| ModelOptionSpecsPatch {
                reasoning_level: specs.reasoning_level.as_ref().map(|spec| {
                    Some(EnumOptionSpecPatch {
                        values: spec.values.as_ref().map(|values| Some(values.clone())),
                        map: spec.map.clone(),
                    })
                }),
                max_output_tokens: specs.max_output_tokens.as_ref().map(|spec| {
                    Some(LimitOptionSpecPatch {
                        max: spec.max,
                        map: spec.map.clone(),
                    })
                }),
            });
        ModelConfigPatch {
            enabled: self.enabled,
            properties: properties.map(Some),
            option_specs: option_specs.map(Some),
        }
    }

    pub fn overlay(&self, next: &Self) -> Self {
        let mut patch = self.to_patch().overlay(&next.to_patch());
        // Fields not represented in the flattened view (e.g. explicit nulls)
        // degrade to absent; this matches the flattened JSON semantics.
        if next.enabled.is_none() {
            patch.enabled = self.enabled;
        }
        patch.to_config()
    }

    pub fn is_enabled(&self) -> bool {
        self.enabled == Some(true)
    }

    pub fn properties(&self) -> Option<&ModelProperties> {
        self.properties.as_ref()
    }

    pub fn option_specs(&self) -> Option<&ModelOptionSpecs> {
        self.option_specs.as_ref()
    }
}

/// Upstream `clearManualModelConfig`: when overlaying a manual rule, clear
/// every editable leaf that belongs to personal manual configuration before
/// applying the manual rule, preserving system leaves and `enabled`.
pub fn clear_manual_model_config(config: &ModelConfigPatch) -> ModelConfigPatch {
    let mut result = config.clone();
    let mut keep_properties_outer = true;
    if let Some(Some(properties)) = result.properties.as_mut() {
        properties.context_window = None;
        properties.supports_json_schema_output = None;
        properties.supports_native_web_search = None;
        properties.supports_mid_conversation_system = None;
        let mut keep_input_format = true;
        if let Some(Some(input_format)) = properties.input_format.as_mut() {
            input_format.supports_image = None;
            input_format.supports_video = None;
            input_format.supports_pdf = None;
            if input_format.is_empty() {
                keep_input_format = false;
            }
        } else {
            keep_input_format = false;
        }
        if !keep_input_format {
            properties.input_format = None;
        }
        if properties.is_empty() {
            keep_properties_outer = false;
        }
    } else {
        keep_properties_outer = false;
    }
    if !keep_properties_outer {
        result.properties = None;
    }

    let mut keep_option_specs_outer = true;
    if let Some(Some(option_specs)) = result.option_specs.as_mut() {
        option_specs.reasoning_level = None;
        let mut keep_max = true;
        if let Some(Some(limit)) = option_specs.max_output_tokens.as_mut() {
            limit.max = None;
            if limit.map.is_none() {
                keep_max = false;
            }
        } else {
            keep_max = false;
        }
        if !keep_max {
            option_specs.max_output_tokens = None;
        }
        if option_specs.is_empty() {
            keep_option_specs_outer = false;
        }
    } else {
        keep_option_specs_outer = false;
    }
    if !keep_option_specs_outer {
        result.option_specs = None;
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn model_patch_overlay_distinguishes_null_from_missing() {
        let base: ModelConfigPatch = serde_json::from_value(serde_json::json!({
            "enabled": true,
            "properties": {"contextWindow": 100, "inputFormat": {"supportsText": true, "supportsImage": true}},
            "optionSpecs": {
                "reasoningLevel": {"values": ["disabled", "enabled"], "map": "{}"},
                "maxOutputTokens": {"max": 4000, "map": "{\"max_tokens\": maxOutputTokens}"}
            }
        }))
        .unwrap();
        let inherit: ModelConfigPatch = serde_json::from_value(serde_json::json!({})).unwrap();
        let merged = base.overlay(&inherit);
        assert_eq!(merged.to_config(), base.to_config());

        let cleared: ModelConfigPatch = serde_json::from_value(serde_json::json!({
            "properties": null
        }))
        .unwrap();
        let merged = base.overlay(&cleared);
        let config = merged.to_config();
        assert!(config.properties.is_none());
        assert!(config.option_specs.is_some());
        assert_eq!(config.enabled, Some(true));

        let nested: ModelConfigPatch = serde_json::from_value(serde_json::json!({
            "properties": {"inputFormat": {"supportsImage": false}},
            "optionSpecs": {"maxOutputTokens": {"max": 8000}}
        }))
        .unwrap();
        let config = base.overlay(&nested).to_config();
        let properties = config.properties.unwrap();
        assert_eq!(properties.context_window, Some(100));
        let input_format = properties.input_format.unwrap();
        assert_eq!(input_format.supports_text, Some(true));
        assert_eq!(input_format.supports_image, Some(false));
        let specs = config.option_specs.unwrap();
        assert_eq!(
            specs.reasoning_level.unwrap().values.unwrap(),
            vec!["disabled", "enabled"]
        );
        assert_eq!(specs.max_output_tokens.unwrap().max, Some(8000));
    }

    #[test]
    fn manual_clear_removes_editable_leaves_but_keeps_system_fields() {
        let base: ModelConfigPatch = serde_json::from_value(serde_json::json!({
            "enabled": true,
            "properties": {
                "requiresMfjsToolSchema": false,
                "contextWindow": 100,
                "inputFormat": {"supportsText": true, "supportsImage": true, "supportsVideo": true, "supportsPdf": true},
                "outputFormat": {"supportsText": true},
                "supportsToolCall": true,
                "supportsJsonSchemaOutput": false,
                "supportsNativeWebSearch": false,
                "supportsMidConversationSystem": false
            },
            "optionSpecs": {
                "reasoningLevel": {"values": ["disabled", "enabled"], "map": "{"},
                "maxOutputTokens": {"max": 4000, "map": "{\"max_tokens\": maxOutputTokens}"}
            }
        }))
        .unwrap();
        let cleared = clear_manual_model_config(&base);
        let config = cleared.to_config();
        let properties = config.properties.unwrap();
        assert_eq!(properties.context_window, None);
        assert_eq!(properties.supports_json_schema_output, None);
        assert_eq!(properties.supports_native_web_search, None);
        assert_eq!(properties.supports_mid_conversation_system, None);
        assert_eq!(properties.requires_mfjs_tool_schema, Some(false));
        assert_eq!(properties.supports_tool_call, Some(true));
        assert_eq!(properties.input_format.unwrap().supports_text, Some(true));
        let specs = config.option_specs.unwrap();
        assert!(specs.reasoning_level.is_none());
        let limit = specs.max_output_tokens.expect("max tokens spec kept");
        assert_eq!(limit.max, None);
        assert!(limit.map.is_some());
    }

    #[test]
    fn provider_overlay_inherits_and_replaces() {
        let base = ProviderConfig {
            group: Some(ProviderGroup::ZaiFamily),
            access: Some(ProviderAccessConfig::ApiKey {
                api_key: Some("a".into()),
                api_key_management_url: Some("https://a".into()),
            }),
            api: Some(ProviderApiConfig::new(
                ApiType::AnthropicMessages,
                "https://api.example.com",
            )),
            visibility: Some(ProviderVisibility::Hidden),
            ..ProviderConfig::default()
        };
        let next = ProviderConfig {
            access: Some(ProviderAccessConfig::ApiKey {
                api_key: None,
                api_key_management_url: Some("https://b".into()),
            }),
            visibility: Some(ProviderVisibility::Visible),
            ..ProviderConfig::default()
        };
        let merged = base.overlay(&next);
        assert_eq!(merged.group, Some(ProviderGroup::ZaiFamily));
        assert_eq!(merged.visibility, Some(ProviderVisibility::Visible));
        assert_eq!(merged.access.as_ref().unwrap().api_key(), Some("a"));
        assert_eq!(
            merged.access.as_ref().unwrap().api_key_management_url(),
            Some("https://b")
        );
        assert_eq!(
            merged.api.unwrap().base_url.as_deref(),
            Some("https://api.example.com")
        );
    }

    #[test]
    fn provider_access_variant_change_replaces() {
        let base = ProviderAccessConfig::ApiKey {
            api_key: Some("a".into()),
            api_key_management_url: None,
        };
        let next = ProviderAccessConfig::ZhipuAccount {
            account_type: Some(ZhipuAccountType::Zai),
            mode: Some(ZhipuAccountMode::StartPlan),
            entitled: Some(true),
        };
        assert_eq!(base.overlay(&next), next);
    }
}
