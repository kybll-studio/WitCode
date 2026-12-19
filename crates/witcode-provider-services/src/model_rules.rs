//! Personal exact model rules and compiled built-in model config rules.
//!
//! Ports upstream `ModelConfigRules` (including the mutable exact-rule API
//! that `witcode-provider` does not expose) and the legacy reasoning-level
//! migration from `@witcode/provider-node`.

use regex::Regex;
use serde_json::Value;
use witcode_provider::rules::{compile_js_regex, normalize_base_url_for_rule_match};
use witcode_provider::ModelSelection;

use crate::json_config::{
    clear_manual_model_config, overlay_model_config, validate_personal_model_rule_manual,
    validate_personal_model_rule_smart, validate_personal_model_rules_document, JsonMap,
};

// ============================================================================
// Personal exact rules
// ============================================================================

#[derive(Debug, Clone, PartialEq)]
pub struct PersonalExactRule {
    pub manual: bool,
    pub provider_id: String,
    pub model_id: String,
    pub config: JsonMap,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct ExactModelRules {
    rules: Vec<PersonalExactRule>,
}

impl ExactModelRules {
    pub fn empty() -> Self {
        Self::default()
    }

    pub fn rules(&self) -> &[PersonalExactRule] {
        &self.rules
    }

    pub fn is_empty(&self) -> bool {
        self.rules.is_empty()
    }

    pub fn len(&self) -> usize {
        self.rules.len()
    }

    pub fn rules_for(&self, provider_id: &str, model_id: &str) -> Vec<&PersonalExactRule> {
        self.rules
            .iter()
            .filter(|rule| rule.provider_id == provider_id && rule.model_id == model_id)
            .collect()
    }

    pub fn get_exact(&self, provider_id: &str, model_id: &str) -> Option<JsonMap> {
        let mut result: Option<JsonMap> = None;
        for rule in &self.rules {
            if rule.provider_id != provider_id || rule.model_id != model_id {
                continue;
            }
            result = Some(match result {
                Some(current) => overlay_model_config(&current, &rule.config),
                None => rule.config.clone(),
            });
        }
        result
    }

    pub fn get_exact_rule(&self, provider_id: &str, model_id: &str) -> Option<&PersonalExactRule> {
        self.rules
            .iter()
            .rev()
            .find(|rule| rule.provider_id == provider_id && rule.model_id == model_id)
    }

    /// Replaces (or appends) the exact rule for `provider_id/model_id`.
    /// Mirrors upstream `ModelConfigRules.setExact`.
    pub fn set_exact(
        &self,
        provider_id: &str,
        model_id: &str,
        config: JsonMap,
        use_recommended_config: Option<bool>,
    ) -> Result<Self, String> {
        let previous = self.get_exact_rule(provider_id, model_id);
        let manual = match use_recommended_config {
            None => previous.is_some_and(|rule| rule.manual),
            Some(true) => false,
            Some(false) => true,
        };
        let rule_value = serde_json::json!({
            "providerId": provider_id,
            "modelId": model_id,
            "config": Value::Object(config.clone()),
        });
        if manual {
            validate_personal_model_rule_manual(&rule_value)?;
        } else {
            validate_personal_model_rule_smart(&rule_value)?;
        }
        let replacement = PersonalExactRule {
            manual,
            provider_id: provider_id.to_string(),
            model_id: model_id.to_string(),
            config,
        };
        let mut result = Vec::with_capacity(self.rules.len() + 1);
        let mut replaced = false;
        for rule in &self.rules {
            if rule.provider_id == provider_id && rule.model_id == model_id {
                if !replaced {
                    result.push(replacement.clone());
                    replaced = true;
                }
            } else {
                result.push(rule.clone());
            }
        }
        if !replaced {
            result.push(replacement);
        }
        Ok(Self { rules: result })
    }

    pub fn delete_exact(&self, provider_id: &str, model_id: &str) -> Self {
        Self {
            rules: self
                .rules
                .iter()
                .filter(|rule| rule.provider_id != provider_id || rule.model_id != model_id)
                .cloned()
                .collect(),
        }
    }

    pub fn rename_exact_model(&self, provider_id: &str, current: &str, next: &str) -> Self {
        if current == next {
            return self.clone();
        }
        Self {
            rules: self
                .rules
                .iter()
                .map(|rule| {
                    if rule.provider_id == provider_id && rule.model_id == current {
                        PersonalExactRule {
                            model_id: next.to_string(),
                            ..rule.clone()
                        }
                    } else {
                        rule.clone()
                    }
                })
                .collect(),
        }
    }

    pub fn delete_exact_for_provider(&self, provider_id: &str) -> Self {
        Self {
            rules: self
                .rules
                .iter()
                .filter(|rule| rule.provider_id != provider_id)
                .cloned()
                .collect(),
        }
    }

    pub fn to_personal_json_value(&self) -> Value {
        let collect = |manual: bool| -> Value {
            Value::Array(
                self.rules
                    .iter()
                    .filter(|rule| rule.manual == manual)
                    .map(|rule| {
                        serde_json::json!({
                            "providerId": rule.provider_id,
                            "modelId": rule.model_id,
                            "config": Value::Object(rule.config.clone()),
                        })
                    })
                    .collect(),
            )
        };
        serde_json::json!({
            "providerModelRules": collect(false),
            "manualProviderModelRules": collect(true),
        })
    }

    /// Parses (and validates) the upstream `personalModelConfigRules` JSON shape.
    pub fn from_personal_rules_value(value: &Value) -> Result<Self, String> {
        validate_personal_model_rules_document(value)?;
        let Some(map) = value.as_object() else {
            return Err("modelConfigRules 必须是对象".to_string());
        };
        let mut rules = Vec::new();
        let smart_items = map
            .get("providerModelRules")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        let manual_items = map
            .get("manualProviderModelRules")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        for item in smart_items {
            let rule_map = validate_personal_model_rule_smart(&item)?;
            let config = rule_map
                .get("config")
                .and_then(Value::as_object)
                .cloned()
                .ok_or_else(|| "providerModelRules config 必须是对象".to_string())?;
            rules.push(PersonalExactRule {
                manual: false,
                provider_id: rule_map
                    .get("providerId")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_string(),
                model_id: rule_map
                    .get("modelId")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_string(),
                config,
            });
        }
        for item in manual_items {
            let rule_map = validate_personal_model_rule_manual(&item)?;
            let config = rule_map
                .get("config")
                .and_then(Value::as_object)
                .cloned()
                .ok_or_else(|| "manualProviderModelRules config 必须是对象".to_string())?;
            rules.push(PersonalExactRule {
                manual: true,
                provider_id: rule_map
                    .get("providerId")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_string(),
                model_id: rule_map
                    .get("modelId")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_string(),
                config,
            });
        }
        Ok(Self { rules })
    }
}

// ============================================================================
// Built-in compiled model rules
// ============================================================================

#[derive(Debug, Clone)]
struct ModelMatchRule {
    model_regex: Regex,
    config: JsonMap,
}

#[derive(Debug, Clone)]
struct ModelApiRule {
    model_regex: Regex,
    api_type_regex: Regex,
    config: JsonMap,
}

#[derive(Debug, Clone)]
struct ProviderSiteRule {
    model_regex: Regex,
    api_type_regex: Option<Regex>,
    base_url_regex: Regex,
    config: JsonMap,
}

#[derive(Debug, Clone)]
struct ExactBuiltinRule {
    provider_id: String,
    model_id: String,
    config: JsonMap,
}

#[derive(Debug, Clone)]
struct TemplateModelRule {
    template_id: String,
    model_id: String,
    config: JsonMap,
}

/// Compiled built-in model rule groups in upstream evaluation order.
#[derive(Debug, Clone, Default)]
pub struct CompiledBuiltinRules {
    model_rules: Vec<ModelMatchRule>,
    model_api_rules: Vec<ModelApiRule>,
    provider_site_rules: Vec<ProviderSiteRule>,
    template_model_rules: Vec<TemplateModelRule>,
    builtin_provider_model_rules: Vec<ExactBuiltinRule>,
}

/// Resolution identity for a model rule lookup.
#[derive(Debug, Clone, Copy)]
pub struct ModelRuleIdentity<'a> {
    pub provider_id: &'a str,
    pub template_id: Option<&'a str>,
    pub model_id: &'a str,
    pub api_type: Option<&'a str>,
    pub base_url: Option<&'a str>,
}

fn config_object(rule: &Value) -> JsonMap {
    rule.get("config")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default()
}

fn required_str<'a>(value: &'a Value, key: &str, ctx: &str) -> Result<&'a str, String> {
    value
        .get(key)
        .and_then(Value::as_str)
        .ok_or_else(|| format!("{ctx}.{key} 必须是字符串"))
}

fn compile_builtin_rules_from_groups(groups: &JsonMap) -> Result<CompiledBuiltinRules, String> {
    let array = |key: &str| -> Result<&[Value], String> {
        groups
            .get(key)
            .and_then(Value::as_array)
            .map(Vec::as_slice)
            .ok_or_else(|| format!("modelConfigRules.{key} 必须是数组"))
    };
    let mut compiled = CompiledBuiltinRules::default();
    for rule in array("modelRules")? {
        let pattern = required_str(rule, "modelMatch", "modelRule")?;
        let model_regex = compile_js_regex(pattern, true)
            .map_err(|error| format!("invalid modelMatch `{pattern}`: {error}"))?;
        compiled.model_rules.push(ModelMatchRule {
            model_regex,
            config: config_object(rule),
        });
    }
    for rule in array("modelApiRules")? {
        let pattern = required_str(rule, "modelMatch", "modelApiRule")?;
        let api_pattern = required_str(rule, "apiTypeMatch", "modelApiRule")?;
        let model_regex = compile_js_regex(pattern, true)
            .map_err(|error| format!("invalid modelMatch `{pattern}`: {error}"))?;
        let api_type_regex = compile_js_regex(api_pattern, false)
            .map_err(|error| format!("invalid apiTypeMatch `{api_pattern}`: {error}"))?;
        compiled.model_api_rules.push(ModelApiRule {
            model_regex,
            api_type_regex,
            config: config_object(rule),
        });
    }
    for rule in array("providerSiteRules")? {
        let pattern = required_str(rule, "modelMatch", "providerSiteRule")?;
        let base_pattern = required_str(rule, "baseUrlMatch", "providerSiteRule")?;
        let model_regex = compile_js_regex(pattern, true)
            .map_err(|error| format!("invalid modelMatch `{pattern}`: {error}"))?;
        let api_type_regex = match rule.get("apiTypeMatch") {
            None | Some(Value::Null) => None,
            Some(Value::String(api_pattern)) => Some(
                compile_js_regex(api_pattern, false)
                    .map_err(|error| format!("invalid apiTypeMatch `{api_pattern}`: {error}"))?,
            ),
            Some(_) => return Err("providerSiteRule.apiTypeMatch 必须是字符串".to_string()),
        };
        let base_url_regex = compile_js_regex(base_pattern, false)
            .map_err(|error| format!("invalid baseUrlMatch `{base_pattern}`: {error}"))?;
        compiled.provider_site_rules.push(ProviderSiteRule {
            model_regex,
            api_type_regex,
            base_url_regex,
            config: config_object(rule),
        });
    }
    for rule in array("templateModelRules")? {
        compiled.template_model_rules.push(TemplateModelRule {
            template_id: required_str(rule, "templateId", "templateModelRule")?.to_string(),
            model_id: required_str(rule, "modelId", "templateModelRule")?.to_string(),
            config: config_object(rule),
        });
    }
    for rule in array("builtinProviderModelRules")? {
        compiled
            .builtin_provider_model_rules
            .push(ExactBuiltinRule {
                provider_id: required_str(rule, "providerId", "builtinProviderModelRule")?
                    .to_string(),
                model_id: required_str(rule, "modelId", "builtinProviderModelRule")?.to_string(),
                config: config_object(rule),
            });
    }
    Ok(compiled)
}

/// Compiles the raw built-in `modelConfigRules` JSON object.
pub fn compile_builtin_rules(groups: &Value) -> Result<CompiledBuiltinRules, String> {
    let map = groups
        .as_object()
        .ok_or_else(|| "modelConfigRules 必须是对象".to_string())?;
    compile_builtin_rules_from_groups(map)
}

impl CompiledBuiltinRules {
    pub fn resolve(&self, identity: &ModelRuleIdentity<'_>) -> JsonMap {
        let mut result = JsonMap::new();
        let base_url = identity
            .base_url
            .and_then(normalize_base_url_for_rule_match);
        for rule in &self.model_rules {
            if rule.model_regex.is_match(identity.model_id) {
                result = overlay_model_config(&result, &rule.config);
            }
        }
        for rule in &self.model_api_rules {
            if !rule.model_regex.is_match(identity.model_id) {
                continue;
            }
            let Some(api_type) = identity.api_type else {
                continue;
            };
            if !rule.api_type_regex.is_match(api_type) {
                continue;
            }
            result = overlay_model_config(&result, &rule.config);
        }
        for rule in &self.provider_site_rules {
            if !rule.model_regex.is_match(identity.model_id) {
                continue;
            }
            if let Some(api_type_regex) = &rule.api_type_regex {
                let Some(api_type) = identity.api_type else {
                    continue;
                };
                if !api_type_regex.is_match(api_type) {
                    continue;
                }
            }
            let Some(base_url) = base_url.as_deref() else {
                continue;
            };
            if !rule.base_url_regex.is_match(base_url) {
                continue;
            }
            result = overlay_model_config(&result, &rule.config);
        }
        for rule in &self.template_model_rules {
            if identity.template_id == Some(rule.template_id.as_str())
                && identity.model_id == rule.model_id
            {
                result = overlay_model_config(&result, &rule.config);
            }
        }
        for rule in &self.builtin_provider_model_rules {
            if identity.provider_id == rule.provider_id && identity.model_id == rule.model_id {
                result = overlay_model_config(&result, &rule.config);
            }
        }
        result
    }
}

/// Resolves the effective model config for an identity using compiled built-in
/// rules followed by personal exact rules (manual rules clear editable leaves
/// before applying their config).
pub fn resolve_effective_config(
    builtin: &CompiledBuiltinRules,
    personal: &ExactModelRules,
    identity: &ModelRuleIdentity<'_>,
) -> JsonMap {
    let mut result = builtin.resolve(identity);
    for rule in personal.rules_for(identity.provider_id, identity.model_id) {
        if rule.manual {
            result = clear_manual_model_config(&result);
        }
        result = overlay_model_config(&result, &rule.config);
    }
    result
}

// ============================================================================
// Legacy reasoning level migration
// ============================================================================

const LEGACY_REASONING_LEVEL_RENAMES: [(&str, &str, &str); 25] = [
    (r".*glm-5(?:[.\-:/\[].*)?", r".*glm-5.*", "off"),
    (r".*GLM-5\.2(?:[.\-:/\[].*)?", r".*GLM-5\.2.*", "nothink"),
    (r".*GLM-5-Turbo(?:[.\-:/\[].*)?", r".*GLM-5-Turbo.*", "off"),
    (r".*glm-5\.1(?:[.\-:/\[].*)?", r".*glm-5\.1.*", "off"),
    (
        r".*glm-5\.1-highspeed(?:[.\-:/\[].*)?",
        r".*glm-5\.1-highspeed.*",
        "off",
    ),
    (
        r".*glm-5v-turbo(?:[.\-:/\[].*)?",
        r".*glm-5v-turbo.*",
        "off",
    ),
    (r".*glm-4\.7(?:[.\-:/\[].*)?", r".*glm-4\.7.*", "off"),
    (
        r".*glm-4\.7-flashx(?:[.\-:/\[].*)?",
        r".*glm-4\.7-flashx.*",
        "off",
    ),
    (
        r".*glm-4\.7-flash(?:[.\-:/\[].*)?",
        r".*glm-4\.7-flash.*",
        "off",
    ),
    (r".*glm-4\.6(?:[.\-:/\[].*)?", r".*glm-4\.6.*", "off"),
    (r".*glm-4\.5(?:[.\-:/\[].*)?", r".*glm-4\.5.*", "off"),
    (
        r".*glm-4\.5-air(?:[.\-:/\[].*)?",
        r".*glm-4\.5-air.*",
        "off",
    ),
    (
        r".*kimi-k2\.7-code(?:[.\-:/\[].*)?",
        r".*kimi-k2\.7-code.*",
        "off",
    ),
    (r".*kimi-k2\.6(?:[.\-:/\[].*)?", r".*kimi-k2\.6.*", "off"),
    (r".*kimi-k2\.5(?:[.\-:/\[].*)?", r".*kimi-k2\.5.*", "off"),
    (
        r".*deepseek-v4-flash(?:[.\-:/\[].*)?",
        r".*deepseek-v4-flash.*",
        "off",
    ),
    (
        r".*deepseek-v4-pro(?:[.\-:/\[].*)?",
        r".*deepseek-v4-pro.*",
        "off",
    ),
    (
        r".*qwen3\.5-plus(?:[.\-:/\[].*)?",
        r".*qwen3\.5-plus.*",
        "off",
    ),
    (
        r".*qwen3\.5-flash(?:[.\-:/\[].*)?",
        r".*qwen3\.5-flash.*",
        "off",
    ),
    (r".*qwen-plus(?:[.\-:/\[].*)?", r".*qwen-plus.*", "off"),
    (r".*qwen-flash(?:[.\-:/\[].*)?", r".*qwen-flash.*", "off"),
    (
        r".*qwen3-vl-plus(?:[.\-:/\[].*)?",
        r".*qwen3-vl-plus.*",
        "off",
    ),
    (r".*mimo-v2\.5(?:[.\-:/\[].*)?", r".*mimo-v2\.5.*", "off"),
    (
        r".*mimo-v2\.5-pro(?:[.\-:/\[].*)?",
        r".*mimo-v2\.5-pro.*",
        "off",
    ),
    (
        r".*mimo-v2-flash(?:[.\-:/\[].*)?",
        r".*mimo-v2-flash.*",
        "off",
    ),
];

/// Builds the historical built-in rule set used only to recognize old
/// `off` / `nothink` reasoning levels. Mirrors upstream
/// `resolveLegacyReasoningLevel` rule rewriting.
pub fn build_legacy_builtin_rules(groups: &Value) -> Result<CompiledBuiltinRules, String> {
    let mut clone = groups.clone();
    let Some(map) = clone.as_object_mut() else {
        return Err("modelConfigRules 必须是对象".to_string());
    };
    if let Some(Value::Array(model_rules)) = map.get_mut("modelRules") {
        for rule in model_rules {
            let Some(rule_map) = rule.as_object_mut() else {
                continue;
            };
            let Some(pattern) = rule_map
                .get("modelMatch")
                .and_then(Value::as_str)
                .map(str::to_string)
            else {
                continue;
            };
            let Some((old_match, _, old_level)) =
                LEGACY_REASONING_LEVEL_RENAMES
                    .iter()
                    .find(|(model_match, simplified, _)| {
                        *model_match == pattern || *simplified == pattern
                    })
            else {
                continue;
            };
            let Some(config) = rule_map.get_mut("config").and_then(Value::as_object_mut) else {
                continue;
            };
            let Some(option_specs) = config.get_mut("optionSpecs").and_then(Value::as_object_mut)
            else {
                continue;
            };
            let Some(reasoning) = option_specs
                .get_mut("reasoningLevel")
                .and_then(Value::as_object_mut)
            else {
                continue;
            };
            let Some(Value::Array(values)) = reasoning.get_mut("values") else {
                continue;
            };
            let has_disabled = values
                .iter()
                .any(|value| value.as_str() == Some("disabled"));
            if !has_disabled {
                continue;
            }
            for value in values.iter_mut() {
                if value.as_str() == Some("disabled") {
                    *value = Value::String((*old_level).to_string());
                }
            }
            rule_map.insert(
                "modelMatch".to_string(),
                Value::String((*old_match).to_string()),
            );
        }
    }
    compile_builtin_rules(&clone)
}

/// Resolves a legacy reasoning level (`off` / `nothink`) to `disabled` when
/// the historical built-in rule set supported it for this selection.
pub fn resolve_legacy_reasoning_level(
    legacy_rules: &CompiledBuiltinRules,
    personal: &ExactModelRules,
    provider_config: &JsonMap,
    template_id: Option<&str>,
    selection: &ModelSelection,
) -> Option<String> {
    let old_level = selection.reasoning_level()?;
    if old_level != "off" && old_level != "nothink" {
        return None;
    }
    if let Some(rule) = personal.get_exact_rule(&selection.provider_id, &selection.model_id) {
        if rule.manual {
            return None;
        }
        if let Some(reasoning) = rule
            .config
            .get("optionSpecs")
            .and_then(Value::as_object)
            .and_then(|specs| specs.get("reasoningLevel"))
            .and_then(Value::as_object)
        {
            if reasoning.contains_key("values") || reasoning.contains_key("map") {
                return None;
            }
        }
    }
    let api = provider_config.get("api").and_then(Value::as_object);
    let api_type = api.and_then(|api| api.get("type")).and_then(Value::as_str);
    let base_url = api
        .and_then(|api| api.get("baseUrl"))
        .and_then(Value::as_str);
    let resolved = legacy_rules.resolve(&ModelRuleIdentity {
        provider_id: &selection.provider_id,
        template_id,
        model_id: &selection.model_id,
        api_type,
        base_url,
    });
    let values = resolved
        .get("optionSpecs")
        .and_then(Value::as_object)
        .and_then(|specs| specs.get("reasoningLevel"))
        .and_then(Value::as_object)
        .and_then(|reasoning| reasoning.get("values"))
        .and_then(Value::as_array);
    let supported =
        values.is_some_and(|values| values.iter().any(|value| value.as_str() == Some(old_level)));
    if supported {
        Some("disabled".to_string())
    } else {
        None
    }
}
