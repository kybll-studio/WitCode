//! Bundled WitCode provider configuration release loader.
//!
//! `assets/witcode-builtin.json` is copied byte-for-byte from the upstream
//! `witcode-builtin.json` (schemaVersion 1, revision 53) and is
//! embedded at compile time. Parsing exposes provider templates (37), built-in
//! account provider rules (10), and all model config rule groups, with real
//! regex/overlay rule resolution (not a mere JSON wrapper).

use std::path::Path;

use serde::{Deserialize, Serialize};

use crate::config::{ProviderConfigMap, ProviderConfigRule, ProviderTemplate, ProviderTemplateMap};
use crate::rules::{
    BuiltinModelConfigRulesData, CompiledModelConfigRules, RuleCompileError, RuleResolutionInput,
};
use crate::types::ApiType;

/// Verbatim upstream `witcode-builtin.json`.
pub const BUNDLED_PROVIDER_CONFIG_JSON: &str = include_str!("../assets/witcode-builtin.json");

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProviderConfigRulesData {
    #[serde(default)]
    pub template_rules: Vec<ProviderTemplate>,
    #[serde(default)]
    pub provider_rules: Vec<ProviderConfigRule>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BuiltinConfigData {
    #[serde(default)]
    pub provider_config_rules: ProviderConfigRulesData,
    #[serde(default)]
    pub model_config_rules: BuiltinModelConfigRulesData,
}

/// Top-level bundled release JSON shape:
/// `{ "schemaVersion": 1, "revision": 53, "config": {...} }`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BuiltinConfigRelease {
    pub schema_version: u32,
    pub revision: u64,
    #[serde(default)]
    pub config: BuiltinConfigData,
}

#[derive(Debug, thiserror::Error)]
pub enum BuiltinConfigError {
    #[error("failed to parse built-in provider config JSON: {0}")]
    Parse(#[from] serde_json::Error),
    #[error("invalid built-in model config rules: {0}")]
    InvalidRules(#[from] RuleCompileError),
    #[error("invalid built-in provider config: {0}")]
    Invalid(String),
    #[error("failed to read built-in provider config `{path}`: {source}")]
    Io {
        path: String,
        #[source]
        source: std::io::Error,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BuiltinRuleCounts {
    pub templates: usize,
    pub providers: usize,
    pub model_rules: usize,
    pub model_api_rules: usize,
    pub provider_site_rules: usize,
    pub template_model_rules: usize,
    pub builtin_provider_model_rules: usize,
}

impl BuiltinConfigRelease {
    /// Parse the embedded release and validate rule patterns.
    pub fn from_bundled() -> Result<Self, BuiltinConfigError> {
        Self::parse_json(BUNDLED_PROVIDER_CONFIG_JSON)
    }

    pub fn parse_json(json: &str) -> Result<Self, BuiltinConfigError> {
        let release: BuiltinConfigRelease = serde_json::from_str(json)?;
        release.validate()?;
        Ok(release)
    }

    pub fn from_file(path: impl AsRef<Path>) -> Result<Self, BuiltinConfigError> {
        let path = path.as_ref();
        let text = std::fs::read_to_string(path).map_err(|source| BuiltinConfigError::Io {
            path: path.display().to_string(),
            source,
        })?;
        Self::parse_json(&text)
    }

    /// Parse without compiling regexes (useful for inspecting raw data).
    pub fn parse_json_unchecked(json: &str) -> Result<Self, BuiltinConfigError> {
        Ok(serde_json::from_str(json)?)
    }

    pub fn validate(&self) -> Result<(), BuiltinConfigError> {
        if self.schema_version != 1 {
            return Err(BuiltinConfigError::Invalid(format!(
                "unsupported built-in config schemaVersion {}",
                self.schema_version
            )));
        }
        let mut template_ids = std::collections::HashSet::new();
        for template in &self.config.provider_config_rules.template_rules {
            if !template_ids.insert(template.template_id.as_str()) {
                return Err(BuiltinConfigError::Invalid(format!(
                    "duplicate templateId: {}",
                    template.template_id
                )));
            }
        }
        let mut provider_ids = std::collections::HashSet::new();
        for rule in &self.config.provider_config_rules.provider_rules {
            if !provider_ids.insert(rule.provider_id.as_str()) {
                return Err(BuiltinConfigError::Invalid(format!(
                    "duplicate providerId: {}",
                    rule.provider_id
                )));
            }
            if rule.provider_id == "builtin:zapi" {
                return Err(BuiltinConfigError::Invalid(
                    "retired built-in provider `builtin:zapi` is not allowed".to_string(),
                ));
            }
        }
        // Validate every model rule pattern and option map expression.
        let _ = CompiledModelConfigRules::from_builtin(&self.config.model_config_rules)?;
        Ok(())
    }

    pub fn schema_version(&self) -> u32 {
        self.schema_version
    }

    pub fn revision(&self) -> u64 {
        self.revision
    }

    pub fn provider_config_rules(&self) -> &ProviderConfigRulesData {
        &self.config.provider_config_rules
    }

    pub fn model_config_rules(&self) -> &BuiltinModelConfigRulesData {
        &self.config.model_config_rules
    }

    pub fn template_rules(&self) -> &[ProviderTemplate] {
        &self.config.provider_config_rules.template_rules
    }

    pub fn provider_rules(&self) -> &[ProviderConfigRule] {
        &self.config.provider_config_rules.provider_rules
    }

    pub fn templates(&self) -> ProviderTemplateMap {
        ProviderTemplateMap::new(
            self.template_rules()
                .iter()
                .cloned()
                .map(|template| (template.template_id.clone(), template)),
        )
    }

    pub fn template(&self, template_id: &str) -> Option<&ProviderTemplate> {
        self.template_rules()
            .iter()
            .find(|template| template.template_id == template_id)
    }

    pub fn template_ids(&self) -> Vec<String> {
        self.template_rules()
            .iter()
            .map(|template| template.template_id.clone())
            .collect()
    }

    /// Built-in provider rules keyed by providerId (includes zhipu account
    /// providers and hidden Off-Peak/Highspeed rules).
    pub fn providers(&self) -> ProviderConfigMap {
        ProviderConfigMap::new(self.provider_rules().iter().cloned())
    }

    pub fn provider_rule(&self, provider_id: &str) -> Option<&ProviderConfigRule> {
        self.provider_rules()
            .iter()
            .find(|rule| rule.provider_id == provider_id)
    }

    pub fn provider_ids(&self) -> Vec<String> {
        self.provider_rules()
            .iter()
            .map(|rule| rule.provider_id.clone())
            .collect()
    }

    pub fn template_count(&self) -> usize {
        self.template_rules().len()
    }

    pub fn provider_count(&self) -> usize {
        self.provider_rules().len()
    }

    pub fn rule_counts(&self) -> BuiltinRuleCounts {
        let rules = &self.config.model_config_rules;
        BuiltinRuleCounts {
            templates: self.template_rules().len(),
            providers: self.provider_rules().len(),
            model_rules: rules.model_rules.len(),
            model_api_rules: rules.model_api_rules.len(),
            provider_site_rules: rules.provider_site_rules.len(),
            template_model_rules: rules.template_model_rules.len(),
            builtin_provider_model_rules: rules.builtin_provider_model_rules.len(),
        }
    }

    /// Compile the built-in model config rule groups in upstream order.
    pub fn compiled_model_rules(&self) -> Result<CompiledModelConfigRules, RuleCompileError> {
        CompiledModelConfigRules::from_builtin(&self.config.model_config_rules)
    }

    /// Resolve a model config using the compiled built-in model rules.
    pub fn resolve_model_config(
        &self,
        input: &RuleResolutionInput<'_>,
    ) -> Result<crate::config::ModelConfig, RuleCompileError> {
        Ok(self.compiled_model_rules()?.resolve(input))
    }

    /// Template API-type histogram, useful for validating the bundled data.
    pub fn template_counts_by_api_type(&self) -> std::collections::BTreeMap<ApiType, usize> {
        let mut counts = std::collections::BTreeMap::new();
        for template in self.template_rules() {
            if let Some(api_type) = template.config.api_type() {
                *counts.entry(api_type).or_insert(0) += 1;
            }
        }
        counts
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::ProviderAccessConfig;
    use crate::config::ZhipuAccountType;
    use crate::types::{ProviderGroup, ProviderVisibility, ZhipuAccountMode};

    #[test]
    fn bundled_release_loads_all_templates_providers_and_rule_groups() {
        let release = BuiltinConfigRelease::from_bundled().expect("bundled config parses");
        assert_eq!(release.schema_version(), 1);
        assert_eq!(release.revision(), 53);

        let counts = release.rule_counts();
        assert_eq!(counts.templates, 37);
        assert_eq!(counts.providers, 10);
        assert_eq!(counts.model_rules, 88);
        assert_eq!(counts.model_api_rules, 78);
        assert_eq!(counts.provider_site_rules, 59);
        assert_eq!(counts.template_model_rules, 351);
        assert_eq!(counts.builtin_provider_model_rules, 36);

        let compiled = release.compiled_model_rules().unwrap();
        assert_eq!(compiled.rules_len(), 88 + 78 + 59 + 351 + 36);

        let api_counts = release.template_counts_by_api_type();
        assert_eq!(api_counts.get(&ApiType::AnthropicMessages), Some(&18));
        assert_eq!(api_counts.get(&ApiType::OpenAiChatCompletions), Some(&12));
        assert_eq!(api_counts.get(&ApiType::OpenAiResponses), Some(&4));
        assert_eq!(api_counts.get(&ApiType::GoogleGenerativeAi), Some(&2));
        assert_eq!(api_counts.get(&ApiType::GoogleInteractions), Some(&1));
        assert_eq!(api_counts.values().sum::<usize>(), 37);

        // Every template exposes complete core fields and can be queried by id.
        let templates = release.templates();
        assert_eq!(templates.len(), 37);
        for template in release.template_rules() {
            assert_eq!(templates.get(&template.template_id), Some(template));
            let config = &template.config;
            assert!(config.api_type().is_some(), "{}", template.template_id);
            assert!(config.base_url().is_some(), "{}", template.template_id);
            assert!(config.access.is_some(), "{}", template.template_id);
            assert!(config.logo.is_some(), "{}", template.template_id);
            assert!(!config
                .builtin_model_ids
                .as_deref()
                .unwrap_or(&[])
                .is_empty());
            assert!(!template.display_name("zh-CN").trim().is_empty());
            assert!(!template.display_name("en-US").trim().is_empty());
        }

        let providers = release.providers();
        assert_eq!(providers.len(), 10);
        for rule in release.provider_rules() {
            assert_eq!(providers.get_rule(&rule.provider_id), Some(rule));
            assert!(!rule
                .provider_name
                .as_deref()
                .unwrap_or("")
                .trim()
                .is_empty());
            let config = &rule.config;
            assert!(config.group.is_some());
            assert!(config.access.is_some());
            assert!(config.api.is_some());
            assert!(!config
                .builtin_model_ids
                .as_deref()
                .unwrap_or(&[])
                .is_empty());
        }
        assert_eq!(
            release
                .providers()
                .rules()
                .iter()
                .filter(|rule| rule.config.group == Some(ProviderGroup::ZaiFamily))
                .count(),
            5
        );
    }

    #[test]
    fn template_and_provider_queries_match_upstream_fields() {
        let release = BuiltinConfigRelease::from_bundled().unwrap();

        let zai = release.template("zai-api").unwrap();
        assert_eq!(zai.display_name("zh-CN"), "Z.ai Coding Plan");
        assert_eq!(zai.display_name("en-US"), "Z.ai Coding Plan");
        assert_eq!(zai.config.api_type(), Some(ApiType::AnthropicMessages));
        assert_eq!(
            zai.config.base_url(),
            Some("https://api.z.ai/api/anthropic")
        );
        assert_eq!(
            zai.config.access.as_ref().unwrap().kind(),
            "zhipu-coding-plan-api-key"
        );
        assert!(zai
            .config
            .builtin_model_ids
            .as_ref()
            .unwrap()
            .contains(&"GLM-5.4".to_string()));
        // Unknown locale falls back to en-US.
        assert_eq!(zai.display_name("fr-FR"), "Z.ai Coding Plan");
        // Missing template returns None.
        assert!(release.template("does-not-exist").is_none());
        assert_eq!(release.template_ids().len(), 37);

        let google = release.template("google").unwrap();
        assert_eq!(google.config.api_type(), Some(ApiType::GoogleInteractions));
        let openai = release.template("openai").unwrap();
        assert_eq!(openai.config.api_type(), Some(ApiType::OpenAiResponses));

        let individual = release
            .provider_rule("account:zai-individual-coding-plan")
            .unwrap();
        assert_eq!(
            individual.provider_name.as_deref(),
            Some("Z.AI Individual Coding Plan")
        );
        assert_eq!(individual.config.group, Some(ProviderGroup::ZaiFamily));
        match individual.config.access.as_ref().unwrap() {
            ProviderAccessConfig::ZhipuAccount {
                account_type, mode, ..
            } => {
                assert_eq!(*account_type, Some(ZhipuAccountType::Zai));
                assert_eq!(*mode, Some(ZhipuAccountMode::IndividualCodingPlan));
            }
            other => panic!("unexpected access: {other:?}"),
        }
        assert_eq!(
            individual.config.base_url(),
            Some("https://api.z.ai/api/anthropic")
        );

        let hidden = release
            .provider_rule("account:bigmodel-offpeak-idle-plan")
            .unwrap();
        assert_eq!(hidden.config.visibility, Some(ProviderVisibility::Hidden));
        assert_eq!(hidden.config.group, Some(ProviderGroup::BigmodelFamily));
        assert!(release.provider_rule("missing").is_none());
    }

    #[test]
    fn builtin_rules_resolve_real_models_to_complete_configs() {
        let release = BuiltinConfigRelease::from_bundled().unwrap();
        let config = release
            .resolve_model_config(
                &RuleResolutionInput::new("account:zai-individual-coding-plan", "GLM-5.4")
                    .with_template_id(Some("zai-api"))
                    .with_api_type(Some("anthropic-messages"))
                    .with_base_url(Some("https://api.z.ai/api/anthropic")),
            )
            .unwrap();
        assert_eq!(config.enabled, Some(true));
        let properties = config.properties.as_ref().unwrap();
        assert!(properties.context_window.unwrap_or(0) > 0);
        assert_eq!(properties.supports_tool_call, Some(true));
        assert_eq!(
            properties.input_format.as_ref().unwrap().supports_text,
            Some(true)
        );
        assert!(properties.output_format.as_ref().unwrap().supports_text == Some(true));
        let specs = config.option_specs.as_ref().unwrap();
        let reasoning = specs.reasoning_level.as_ref().unwrap();
        assert!(!reasoning.values_slice().is_empty());
        assert!(!reasoning.map.as_deref().unwrap_or("").trim().is_empty());
        let max = specs.max_output_tokens.as_ref().unwrap();
        assert!(max.max.unwrap_or(0) > 0);
        assert!(max.map.as_deref().unwrap_or("").contains("maxOutputTokens"));

        let google = release
            .resolve_model_config(
                &RuleResolutionInput::new("google", "gemini-4-argon")
                    .with_api_type(Some("google-generative-ai"))
                    .with_base_url(Some("https://generativelanguage.googleapis.com/v1beta")),
            )
            .unwrap();
        let specs = google.option_specs.as_ref().unwrap();
        assert_eq!(
            specs
                .reasoning_level
                .as_ref()
                .unwrap()
                .map
                .as_deref(),
            Some("{\n  \"generationConfig\": {\n    \"thinkingConfig\": {\n      \"thinkingLevel\": reasoningLevel\n    }\n  }\n}")
        );

        let openai = release
            .resolve_model_config(
                &RuleResolutionInput::new("openai", "gpt-6-astra")
                    .with_api_type(Some("openai-responses"))
                    .with_base_url(Some("https://api.openai.com/v1")),
            )
            .unwrap();
        assert_eq!(openai.enabled, Some(true));
        assert!(openai
            .option_specs
            .as_ref()
            .unwrap()
            .reasoning_level
            .as_ref()
            .unwrap()
            .map
            .as_deref()
            .unwrap_or("")
            .contains("reasoning"));
    }

    #[test]
    fn invalid_configs_fail_closed() {
        assert!(BuiltinConfigRelease::parse_json("{not json").is_err());
        let duplicate = serde_json::json!({
            "schemaVersion": 1,
            "revision": 1,
            "config": {
                "providerConfigRules": {
                    "templateRules": [
                        {"templateId": "t", "templateNameMap": {}, "config": {}},
                        {"templateId": "t", "templateNameMap": {}, "config": {}}
                    ],
                    "providerRules": []
                },
                "modelConfigRules": {
                    "modelRules": [], "modelApiRules": [], "providerSiteRules": [],
                    "templateModelRules": [], "builtinProviderModelRules": []
                }
            }
        });
        assert!(BuiltinConfigRelease::parse_json(&duplicate.to_string()).is_err());

        let bad_pattern = serde_json::json!({
            "schemaVersion": 1,
            "revision": 1,
            "config": {
                "providerConfigRules": {"templateRules": [], "providerRules": [{"providerId": "builtin:zapi", "config": {}}]},
                "modelConfigRules": {
                    "modelRules": [], "modelApiRules": [], "providerSiteRules": [],
                    "templateModelRules": [], "builtinProviderModelRules": []
                }
            }
        });
        assert!(BuiltinConfigRelease::parse_json(&bad_pattern.to_string()).is_err());
    }
}
