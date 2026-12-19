//! Bundled WitCode built-in provider catalog (templates, provider rules and
//! model config rules) loaded from the embedded `witcode-builtin.json` release.

use std::collections::HashMap;
use std::sync::{Arc, OnceLock};

use serde_json::Value;
use sha2::{Digest, Sha256};
use witcode_provider::{BuiltinConfigRelease, BUNDLED_PROVIDER_CONFIG_JSON};
use witcode_storage::hex::encode as hex_encode;

use crate::json_config::JsonMap;
use crate::model_rules::{build_legacy_builtin_rules, compile_builtin_rules, CompiledBuiltinRules};

#[derive(Debug, Clone)]
pub struct BuiltinTemplate {
    pub template_id: String,
    pub template_name_map: JsonMap,
    pub config: JsonMap,
}

impl BuiltinTemplate {
    /// Mirrors upstream `resolveProviderTemplateName`: requested locale ->
    /// en-US -> templateId.
    pub fn display_name(&self, locale: &str) -> String {
        let lookup = |key: &str| -> Option<&str> {
            self.template_name_map
                .get(key)
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|name| !name.is_empty())
        };
        lookup(locale)
            .or_else(|| lookup("en-US"))
            .map(str::to_string)
            .unwrap_or_else(|| self.template_id.clone())
    }
}

/// Lexicographic template logo fallback map:
/// `"{apiType}:{baseUrlWithoutTrailingSlashes}" -> Option<logo>`.
#[derive(Debug, Clone)]
pub struct TemplateLogos {
    entries: HashMap<String, Option<JsonMap>>,
}

impl TemplateLogos {
    pub fn get(&self, key: &str) -> Option<&JsonMap> {
        self.entries.get(key).and_then(|entry| entry.as_ref())
    }
}

#[derive(Debug)]
pub struct BuiltinCatalog {
    pub schema_version: u32,
    pub release_revision: u64,
    pub revision: String,
    pub templates: Vec<BuiltinTemplate>,
    template_index: HashMap<String, usize>,
    pub builtin_providers: Vec<JsonMap>,
    builtin_provider_index: HashMap<String, usize>,
    pub model_rules: CompiledBuiltinRules,
    pub legacy_model_rules: CompiledBuiltinRules,
    pub template_logos: TemplateLogos,
}

impl BuiltinCatalog {
    pub fn bundled() -> Result<Arc<Self>, String> {
        static CACHE: OnceLock<Result<Arc<BuiltinCatalog>, String>> = OnceLock::new();
        CACHE
            .get_or_init(|| Self::load_from_json(BUNDLED_PROVIDER_CONFIG_JSON).map(Arc::new))
            .clone()
    }

    /// Loads a catalog from a built-in provider configuration JSON document
    /// with the same schema as the bundled release.
    ///
    /// **Test-only** (`#[doc(hidden)]`): only host integration tests use it
    /// (`crates/witcode-host/tests/provider_runtime_headers.rs`) to point a
    /// built-in account provider's base URL at a local mock endpoint. Product
    /// code must use [`Self::bundled`], which is the single validated bundled
    /// catalog path; do not call this from production wiring.
    #[doc(hidden)]
    pub fn from_builtin_config_json(raw: &str) -> Result<Arc<Self>, String> {
        Self::load_from_json(raw).map(Arc::new)
    }

    fn load_from_json(raw_json: &str) -> Result<Self, String> {
        let release = BuiltinConfigRelease::parse_json(raw_json)
            .map_err(|error| format!("无法加载内置 Provider 配置: {error}"))?;
        let raw: Value = serde_json::from_str(raw_json)
            .map_err(|error| format!("无法解析内置 Provider 配置 JSON: {error}"))?;
        let provider_config_rules = raw
            .get("config")
            .and_then(|config| config.get("providerConfigRules"))
            .and_then(Value::as_object)
            .ok_or_else(|| "内置 Provider 配置缺少 providerConfigRules".to_string())?;
        let template_rules = provider_config_rules
            .get("templateRules")
            .and_then(Value::as_array)
            .ok_or_else(|| "内置 Provider 配置缺少 templateRules".to_string())?;
        let provider_rules = provider_config_rules
            .get("providerRules")
            .and_then(Value::as_array)
            .ok_or_else(|| "内置 Provider 配置缺少 providerRules".to_string())?;
        let mut templates = Vec::with_capacity(template_rules.len());
        let mut template_index = HashMap::new();
        for rule in template_rules {
            let template_id = rule
                .get("templateId")
                .and_then(Value::as_str)
                .ok_or_else(|| "内置 templateRule 缺少 templateId".to_string())?
                .to_string();
            let template_name_map = rule
                .get("templateNameMap")
                .and_then(Value::as_object)
                .cloned()
                .unwrap_or_default();
            let config = rule
                .get("config")
                .and_then(Value::as_object)
                .cloned()
                .unwrap_or_default();
            template_index.insert(template_id.clone(), templates.len());
            templates.push(BuiltinTemplate {
                template_id,
                template_name_map,
                config,
            });
        }
        let mut builtin_providers = Vec::with_capacity(provider_rules.len());
        let mut builtin_provider_index = HashMap::new();
        for rule in provider_rules {
            let rule_map = rule
                .as_object()
                .cloned()
                .ok_or_else(|| "内置 providerRule 必须是对象".to_string())?;
            let provider_id = rule_map
                .get("providerId")
                .and_then(Value::as_str)
                .ok_or_else(|| "内置 providerRule 缺少 providerId".to_string())?
                .to_string();
            builtin_provider_index.insert(provider_id, builtin_providers.len());
            builtin_providers.push(rule_map);
        }
        let model_rules_value = raw
            .get("config")
            .and_then(|config| config.get("modelConfigRules"))
            .cloned()
            .ok_or_else(|| "内置 Provider 配置缺少 modelConfigRules".to_string())?;
        let model_rules = compile_builtin_rules(&model_rules_value)?;
        let legacy_model_rules = build_legacy_builtin_rules(&model_rules_value)?;
        let template_logos = build_template_logos(&templates);
        let digest = Sha256::digest(raw_json.as_bytes());
        let revision = format!(
            "witcode-builtin:{}:{}",
            release.revision(),
            hex_encode(digest.as_slice())
        );
        Ok(Self {
            schema_version: release.schema_version(),
            release_revision: release.revision(),
            revision,
            templates,
            template_index,
            builtin_providers,
            builtin_provider_index,
            model_rules,
            legacy_model_rules,
            template_logos,
        })
    }

    pub fn template(&self, template_id: &str) -> Option<&BuiltinTemplate> {
        self.template_index
            .get(template_id)
            .map(|index| &self.templates[*index])
    }

    pub fn template_ids(&self) -> Vec<String> {
        self.templates
            .iter()
            .map(|template| template.template_id.clone())
            .collect()
    }

    pub fn builtin_provider_rule(&self, provider_id: &str) -> Option<&JsonMap> {
        self.builtin_provider_index
            .get(provider_id)
            .map(|index| &self.builtin_providers[*index])
    }

    pub fn builtin_provider_ids(&self) -> Vec<String> {
        self.builtin_providers
            .iter()
            .filter_map(|rule| {
                rule.get("providerId")
                    .and_then(Value::as_str)
                    .map(str::to_string)
            })
            .collect()
    }

    pub fn model_rules_ref(&self) -> &CompiledBuiltinRules {
        &self.model_rules
    }

    pub fn resolve_template_name(&self, template_id: &str, locale: &str) -> String {
        self.template(template_id)
            .map(|template| template.display_name(locale))
            .unwrap_or_else(|| template_id.to_string())
    }
}

fn normalize_template_base_url(base_url: &str) -> String {
    // Template logo fallback strips trailing slashes from the raw baseUrl.
    base_url.trim_end_matches('/').to_string()
}

fn build_template_logos(templates: &[BuiltinTemplate]) -> TemplateLogos {
    let mut entries: HashMap<String, Option<JsonMap>> = HashMap::new();
    for template in templates {
        let Some(api) = template.config.get("api").and_then(Value::as_object) else {
            continue;
        };
        let Some(api_type) = api.get("type").and_then(Value::as_str) else {
            continue;
        };
        let Some(base_url) = api.get("baseUrl").and_then(Value::as_str) else {
            continue;
        };
        let Some(logo) = template.config.get("logo").and_then(Value::as_object) else {
            continue;
        };
        let key = format!("{api_type}:{}", normalize_template_base_url(base_url));
        match entries.get(&key) {
            Some(Some(existing))
                if existing.get("key").and_then(Value::as_str)
                    != logo.get("key").and_then(Value::as_str) =>
            {
                entries.insert(key, None);
            }
            Some(_) => {}
            None => {
                entries.insert(key, Some(logo.clone()));
            }
        }
    }
    TemplateLogos { entries }
}
