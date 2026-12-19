//! Model configuration rule loading and ordered resolution.
//!
//! Mirrors `ModelConfigRules.resolve` from
//! `packages/provider/src/config/model-config.ts`:
//! built-in rule groups are evaluated in the order
//! `modelRules -> modelApiRules -> providerSiteRules -> templateModelRules ->
//! builtinProviderModelRules`, followed by personal exact rules in their stored
//! order. Exact rules match on provider/model and replace/inherit only the
//! fields they define; manual exact rules first clear editable leaves.

use regex::{Regex, RegexBuilder};
use serde::{Deserialize, Serialize};
use url::Url;

use crate::config::{clear_manual_model_config, ModelConfig, ModelConfigPatch, Overlay};

/// `modelMatch` regex treated as a case-insensitive full-string match.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ModelRuleData {
    pub model_match: String,
    #[serde(default)]
    pub config: ModelConfigPatch,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ModelApiRuleData {
    pub model_match: String,
    pub api_type_match: String,
    #[serde(default)]
    pub config: ModelConfigPatch,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProviderSiteRuleData {
    pub model_match: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub api_type_match: Option<String>,
    pub base_url_match: String,
    #[serde(default)]
    pub config: ModelConfigPatch,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TemplateModelRuleData {
    pub template_id: String,
    pub model_id: String,
    #[serde(default)]
    pub config: ModelConfigPatch,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProviderModelRuleData {
    pub provider_id: String,
    pub model_id: String,
    #[serde(default)]
    pub config: ModelConfigPatch,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BuiltinModelConfigRulesData {
    #[serde(default)]
    pub model_rules: Vec<ModelRuleData>,
    #[serde(default)]
    pub model_api_rules: Vec<ModelApiRuleData>,
    #[serde(default)]
    pub provider_site_rules: Vec<ProviderSiteRuleData>,
    #[serde(default)]
    pub template_model_rules: Vec<TemplateModelRuleData>,
    #[serde(default)]
    pub builtin_provider_model_rules: Vec<ProviderModelRuleData>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PersonalModelConfigRulesData {
    #[serde(default)]
    pub provider_model_rules: Vec<ProviderModelRuleData>,
    #[serde(default)]
    pub manual_provider_model_rules: Vec<ProviderModelRuleData>,
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum RuleCompileError {
    #[error("invalid model pattern `{pattern}`: {message}")]
    InvalidPattern { pattern: String, message: String },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ExactKind {
    ProviderModel,
    ManualProviderModel,
}

#[derive(Debug, Clone)]
enum CompiledRule {
    Model {
        model_regex: Regex,
        config: ModelConfigPatch,
    },
    ModelApi {
        model_regex: Regex,
        api_type_regex: Regex,
        config: ModelConfigPatch,
    },
    ProviderSite {
        model_regex: Regex,
        api_type_regex: Option<Regex>,
        base_url_regex: Regex,
        config: ModelConfigPatch,
    },
    TemplateModel {
        template_id: String,
        model_id: String,
        config: ModelConfigPatch,
    },
    Exact {
        kind: ExactKind,
        provider_id: String,
        model_id: String,
        config: ModelConfigPatch,
    },
}

impl CompiledRule {
    fn is_exact(&self) -> bool {
        matches!(self, CompiledRule::Exact { .. })
    }
}

/// Ordered compiled model config rules.
#[derive(Debug, Clone, Default)]
pub struct CompiledModelConfigRules {
    rules: Vec<CompiledRule>,
}

/// Resolution input matching upstream `ModelConfigRuleResolutionInput`.
#[derive(Debug, Clone, Copy)]
pub struct RuleResolutionInput<'a> {
    pub provider_id: &'a str,
    pub template_id: Option<&'a str>,
    pub model_id: &'a str,
    pub api_type: Option<&'a str>,
    pub base_url: Option<&'a str>,
}

impl<'a> RuleResolutionInput<'a> {
    pub fn new(provider_id: &'a str, model_id: &'a str) -> Self {
        Self {
            provider_id,
            template_id: None,
            model_id,
            api_type: None,
            base_url: None,
        }
    }

    pub fn with_template_id(mut self, template_id: Option<&'a str>) -> Self {
        self.template_id = template_id;
        self
    }

    pub fn with_api_type(mut self, api_type: Option<&'a str>) -> Self {
        self.api_type = api_type;
        self
    }

    pub fn with_base_url(mut self, base_url: Option<&'a str>) -> Self {
        self.base_url = base_url;
        self
    }
}

impl CompiledModelConfigRules {
    pub fn empty() -> Self {
        Self::default()
    }

    pub fn rules_len(&self) -> usize {
        self.rules.len()
    }

    pub fn is_empty(&self) -> bool {
        self.rules.is_empty()
    }

    /// Compile built-in rules in upstream group order:
    /// modelRules, modelApiRules, providerSiteRules, templateModelRules,
    /// builtinProviderModelRules.
    pub fn from_builtin(data: &BuiltinModelConfigRulesData) -> Result<Self, RuleCompileError> {
        let mut rules = Vec::new();
        for rule in &data.model_rules {
            rules.push(CompiledRule::Model {
                model_regex: compile_model_regex(&rule.model_match)?,
                config: rule.config.clone(),
            });
        }
        for rule in &data.model_api_rules {
            rules.push(CompiledRule::ModelApi {
                model_regex: compile_model_regex(&rule.model_match)?,
                api_type_regex: compile_js_regex(&rule.api_type_match, false)?,
                config: rule.config.clone(),
            });
        }
        for rule in &data.provider_site_rules {
            rules.push(CompiledRule::ProviderSite {
                model_regex: compile_model_regex(&rule.model_match)?,
                api_type_regex: match &rule.api_type_match {
                    Some(pattern) => Some(compile_js_regex(pattern, false)?),
                    None => None,
                },
                base_url_regex: compile_js_regex(&rule.base_url_match, false)?,
                config: rule.config.clone(),
            });
        }
        for rule in &data.template_model_rules {
            rules.push(CompiledRule::TemplateModel {
                template_id: rule.template_id.clone(),
                model_id: rule.model_id.clone(),
                config: rule.config.clone(),
            });
        }
        for rule in &data.builtin_provider_model_rules {
            rules.push(CompiledRule::Exact {
                kind: ExactKind::ProviderModel,
                provider_id: rule.provider_id.clone(),
                model_id: rule.model_id.clone(),
                config: rule.config.clone(),
            });
        }
        Ok(Self { rules })
    }

    /// Compile personal rules in upstream order: providerModelRules then
    /// manualProviderModelRules (both are exact rules).
    pub fn from_personal(data: &PersonalModelConfigRulesData) -> Result<Self, RuleCompileError> {
        let mut rules = Vec::new();
        for rule in &data.provider_model_rules {
            rules.push(CompiledRule::Exact {
                kind: ExactKind::ProviderModel,
                provider_id: rule.provider_id.clone(),
                model_id: rule.model_id.clone(),
                config: rule.config.clone(),
            });
        }
        for rule in &data.manual_provider_model_rules {
            rules.push(CompiledRule::Exact {
                kind: ExactKind::ManualProviderModel,
                provider_id: rule.provider_id.clone(),
                model_id: rule.model_id.clone(),
                config: rule.config.clone(),
            });
        }
        Ok(Self { rules })
    }

    /// Built-in layers followed by personal exact rules only, matching
    /// upstream `ModelConfigRules.composeEffective`.
    pub fn compose_effective(builtin: &Self, personal: &Self) -> Self {
        let mut rules = builtin.rules.clone();
        rules.extend(
            personal
                .rules
                .iter()
                .filter(|rule| rule.is_exact())
                .cloned(),
        );
        Self { rules }
    }

    /// Resolve effective model config by applying every matching layer in
    /// order. Returns the flattened `ModelConfig` view.
    pub fn resolve(&self, input: &RuleResolutionInput<'_>) -> ModelConfig {
        self.resolve_patch(input).to_config()
    }

    /// Resolve effective sparse model config before flattening.
    pub fn resolve_patch(&self, input: &RuleResolutionInput<'_>) -> ModelConfigPatch {
        let mut result = ModelConfigPatch::default();
        let normalized_base_url = input.base_url.and_then(normalize_base_url_for_rule_match);
        for rule in &self.rules {
            match rule {
                CompiledRule::Exact {
                    kind,
                    provider_id,
                    model_id,
                    config,
                } => {
                    if provider_id != input.provider_id || model_id != input.model_id {
                        continue;
                    }
                    if *kind == ExactKind::ManualProviderModel {
                        result = clear_manual_model_config(&result);
                    }
                    result = result.overlay(config);
                }
                CompiledRule::TemplateModel {
                    template_id,
                    model_id,
                    config,
                } => {
                    if Some(template_id.as_str()) == input.template_id && model_id == input.model_id
                    {
                        result = result.overlay(config);
                    }
                }
                CompiledRule::Model {
                    model_regex,
                    config,
                } => {
                    if !model_regex.is_match(input.model_id) {
                        continue;
                    }
                    result = result.overlay(config);
                }
                CompiledRule::ModelApi {
                    model_regex,
                    api_type_regex,
                    config,
                } => {
                    if !model_regex.is_match(input.model_id) {
                        continue;
                    }
                    match input.api_type {
                        Some(api_type) if api_type_regex.is_match(api_type) => {}
                        _ => continue,
                    }
                    result = result.overlay(config);
                }
                CompiledRule::ProviderSite {
                    model_regex,
                    api_type_regex,
                    base_url_regex,
                    config,
                } => {
                    if !model_regex.is_match(input.model_id) {
                        continue;
                    }
                    if let Some(api_type_regex) = api_type_regex {
                        match input.api_type {
                            Some(api_type) if api_type_regex.is_match(api_type) => {}
                            _ => continue,
                        }
                    }
                    match normalized_base_url.as_deref() {
                        Some(base_url) if base_url_regex.is_match(base_url) => {}
                        _ => continue,
                    }
                    result = result.overlay(config);
                }
            }
        }
        result
    }
}

/// Compile a JavaScript-style regex pattern as a full-string `^(?:pattern)$`
/// match. `ignore_case` mirrors `matchesRule(pattern, value, true)`.
pub fn compile_js_regex(pattern: &str, ignore_case: bool) -> Result<Regex, RuleCompileError> {
    let anchored = format!("^(?:{pattern})$");
    match RegexBuilder::new(&anchored)
        .case_insensitive(ignore_case)
        .build()
    {
        Ok(regex) => Ok(regex),
        Err(initial_error) => {
            // The bundled rules use one JS negative lookahead:
            // `.*glm-4\.6(?!v).*`. Rust's regex crate has no lookaround;
            // translate negative lookahead of a single literal character when
            // it is followed by `.*` or the end of the pattern, where
            // `(?!c)` is equivalent to `(?:[^c]|$)` without reordering any
            // subsequent consuming tokens.
            match translate_js_negative_lookahead(pattern) {
                Some(translated) => {
                    let anchored = format!("^(?:{translated})$");
                    RegexBuilder::new(&anchored)
                        .case_insensitive(ignore_case)
                        .build()
                        .map_err(|error| RuleCompileError::InvalidPattern {
                            pattern: pattern.to_string(),
                            message: error.to_string(),
                        })
                }
                None => Err(RuleCompileError::InvalidPattern {
                    pattern: pattern.to_string(),
                    message: initial_error.to_string(),
                }),
            }
        }
    }
}

fn compile_model_regex(pattern: &str) -> Result<Regex, RuleCompileError> {
    compile_js_regex(pattern, true)
}

/// Translate simple single-character JS negative lookaheads `(?!c)` into
/// Rust-regex-compatible syntax when safe (followed by `.*` or end-of-pattern).
fn translate_js_negative_lookahead(pattern: &str) -> Option<String> {
    let bytes = pattern.as_bytes();
    let mut result = String::new();
    let mut index = 0usize;
    let mut in_class = false;
    let mut found = false;
    while index < bytes.len() {
        let ch = pattern[index..].chars().next()?;
        let width = ch.len_utf8();
        if ch == '\\' {
            // Copy escape sequence verbatim.
            let next = pattern[index + width..].chars().next()?;
            result.push(ch);
            result.push(next);
            index += width + next.len_utf8();
            continue;
        }
        if in_class {
            if ch == ']' {
                in_class = false;
            }
            result.push(ch);
            index += width;
            continue;
        }
        if ch == '[' {
            in_class = true;
            result.push(ch);
            index += width;
            continue;
        }
        if pattern[index..].starts_with("(?<")
            || pattern[index..].starts_with("(?=")
            || pattern[index..].starts_with("(?<=")
            || pattern[index..].starts_with("(?!")
        {
            if !pattern[index..].starts_with("(?!") {
                return None;
            }
            let rest = &pattern[index + 3..];
            let mut chars = rest.chars();
            let literal = chars.next()?;
            if chars.next()? != ')' {
                return None;
            }
            if !(literal.is_ascii_alphanumeric() || literal == '_') {
                return None;
            }
            let after = &rest[literal.len_utf8() + 1..];
            if !after.is_empty() && !after.starts_with(".*") {
                return None;
            }
            result.push_str(&format!("(?:[^{literal}]|$)"));
            index += 3 + literal.len_utf8() + 1;
            found = true;
            continue;
        }
        result.push(ch);
        index += width;
    }
    if found {
        Some(result)
    } else {
        None
    }
}

/// URL normalization applied before `providerSiteRules.baseUrlMatch`:
/// lowercase host, default port removal and trailing-slash stripping without
/// altering path/query/hash case.
pub fn normalize_base_url_for_rule_match(value: &str) -> Option<String> {
    let url = Url::parse(value).ok()?;
    let full = url.as_str().to_string();
    let mut base = url.clone();
    base.set_query(None);
    base.set_fragment(None);
    let base_string = base.as_str().to_string();
    let suffix = full.strip_prefix(&base_string).unwrap_or("");
    let endpoint = base_string.trim_end_matches('/');
    Some(format!("{endpoint}{suffix}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn negative_lookahead_rule_matches_like_javascript() {
        let regex = compile_js_regex(r".*glm-4\.6(?!v).*", true).unwrap();
        assert!(regex.is_match("GLM-4.6"));
        assert!(regex.is_match("glm-4.6-flash"));
        assert!(regex.is_match("zai/glm-4.6"));
        assert!(!regex.is_match("glm-4.6v"));
        assert!(!regex.is_match("GLM-4.6v-flash"));
        assert!(regex.is_match("glm-4.6pro"));
        // Unsupported lookahead positions fail closed instead of matching loosely.
        assert!(compile_js_regex(r"a(?!b)c", false).is_err());
        assert!(compile_js_regex(r"(?=abc)", false).is_err());
    }

    #[test]
    fn url_normalization_matches_upstream_rules() {
        assert_eq!(
            normalize_base_url_for_rule_match("HTTPS://OpenCode.AI:443/zen/go/v1/?a=B#Frag")
                .as_deref(),
            Some("https://opencode.ai/zen/go/v1?a=B#Frag")
        );
        assert_eq!(
            normalize_base_url_for_rule_match("https://api.example.com/").as_deref(),
            Some("https://api.example.com")
        );
        assert_eq!(normalize_base_url_for_rule_match("not a url"), None);
    }

    #[test]
    fn resolves_rules_in_group_order_and_applies_exact_rules() {
        let data: BuiltinModelConfigRulesData = serde_json::from_value(serde_json::json!({
            "modelRules": [
                {"modelMatch": ".*", "config": {"properties": {"contextWindow": 1000, "supportsToolCall": false}, "optionSpecs": {"reasoningLevel": {"values": ["disabled", "enabled"], "map": "{\"thinking\":{\"type\": reasoningLevel == \"enabled\" ? \"enabled\" : \"disabled\"}}"}, "maxOutputTokens": {"max": 100, "map": "{\"max_tokens\": maxOutputTokens}"}}}}
            ],
            "modelApiRules": [
                {"modelMatch": "claude-.*", "apiTypeMatch": "anthropic-messages", "config": {"properties": {"supportsToolCall": true}}}
            ],
            "providerSiteRules": [
                {"modelMatch": ".*", "apiTypeMatch": "openai-responses", "baseUrlMatch": "https://gateway\\.example/v1", "config": {"optionSpecs": {"maxOutputTokens": {"max": 200}}}}
            ],
            "templateModelRules": [
                {"templateId": "tpl", "modelId": "special", "config": {"enabled": true, "properties": {"supportsJsonSchemaOutput": true}}}
            ],
            "builtinProviderModelRules": [
                {"providerId": "p1", "modelId": "m1", "config": {"enabled": false}}
            ]
        }))
        .unwrap();
        let rules = CompiledModelConfigRules::from_builtin(&data).unwrap();
        assert_eq!(rules.rules_len(), 5);

        let resolved = rules.resolve(
            &RuleResolutionInput::new("p1", "claude-x")
                .with_template_id(Some("tpl"))
                .with_api_type(Some("anthropic-messages"))
                .with_base_url(Some("https://gateway.example/v1/")),
        );
        let properties = resolved.properties.as_ref().unwrap();
        assert_eq!(properties.context_window, Some(1000));
        assert_eq!(properties.supports_tool_call, Some(true));
        assert_eq!(resolved.enabled, None);
        let max = resolved
            .option_specs
            .as_ref()
            .unwrap()
            .max_output_tokens
            .as_ref()
            .unwrap();
        assert_eq!(max.max, Some(100));

        let resolved = rules.resolve(
            &RuleResolutionInput::new("p1", "special")
                .with_template_id(Some("tpl"))
                .with_api_type(Some("openai-responses"))
                .with_base_url(Some("https://gateway.example/v1")),
        );
        assert_eq!(resolved.enabled, Some(true));
        assert_eq!(
            resolved.properties.unwrap().supports_json_schema_output,
            Some(true)
        );
        assert_eq!(
            resolved
                .option_specs
                .unwrap()
                .max_output_tokens
                .unwrap()
                .max,
            Some(200)
        );

        let resolved = rules.resolve(
            &RuleResolutionInput::new("p1", "m1").with_api_type(Some("openai-chat-completions")),
        );
        assert_eq!(resolved.enabled, Some(false));
    }

    #[test]
    fn exact_personal_rules_append_after_builtin_and_manual_clears_editable_leaves() {
        let builtin: BuiltinModelConfigRulesData = serde_json::from_value(serde_json::json!({
            "modelRules": [{
                "modelMatch": ".*",
                "config": {
                    "properties": {
                        "contextWindow": 1000,
                        "inputFormat": {"supportsText": true, "supportsImage": true},
                        "supportsToolCall": true
                    },
                    "optionSpecs": {
                        "reasoningLevel": {"values": ["disabled", "enabled"], "map": "{}"},
                        "maxOutputTokens": {"max": 100, "map": "{\"max_tokens\": maxOutputTokens}"}
                    }
                }
            }],
            "modelApiRules": [], "providerSiteRules": [], "templateModelRules": [],
            "builtinProviderModelRules": []
        }))
        .unwrap();
        let personal: PersonalModelConfigRulesData = serde_json::from_value(serde_json::json!({
            "providerModelRules": [],
            "manualProviderModelRules": [{
                "providerId": "p",
                "modelId": "m",
                "config": {
                    "enabled": true,
                    "properties": {
                        "contextWindow": 5000,
                        "inputFormat": {"supportsImage": false}
                    },
                    "optionSpecs": {
                        "reasoningLevel": {"values": ["low"], "map": "{\"reasoning_effort\": reasoningLevel}"},
                        "maxOutputTokens": {"max": 200, "map": "{\"max_tokens\": maxOutputTokens}"}
                    }
                }
            }]
        }))
        .unwrap();
        let builtin_rules = CompiledModelConfigRules::from_builtin(&builtin).unwrap();
        let personal_rules = CompiledModelConfigRules::from_personal(&personal).unwrap();
        let effective =
            CompiledModelConfigRules::compose_effective(&builtin_rules, &personal_rules);
        let resolved = effective.resolve(&RuleResolutionInput::new("p", "m"));
        let properties = resolved.properties.unwrap();
        assert_eq!(properties.context_window, Some(5000));
        // System-owned leaf: manual model config never clears it.
        assert_eq!(properties.supports_tool_call, Some(true));
        let input = properties.input_format.unwrap();
        assert_eq!(input.supports_text, Some(true));
        assert_eq!(input.supports_image, Some(false));
        let specs = resolved.option_specs.unwrap();
        assert_eq!(specs.reasoning_level.unwrap().values.unwrap(), vec!["low"]);
        assert_eq!(specs.max_output_tokens.unwrap().max, Some(200));
        assert_eq!(resolved.enabled, Some(true));
    }
}
