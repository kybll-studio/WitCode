//! Provider config resolution ported from upstream
//! `packages/provider/src/resolver.ts`.
//!
//! Resolves built-in + account (fail-closed) + personal provider layers into
//! the settings projection (`resolved_providers`) and the executable registry
//! (`registry_providers`), preserving file/insertion order for providers and
//! the shared owned-order semantics for models.

use std::collections::HashSet;

use serde_json::{json, Map, Value};

use crate::catalog::BuiltinCatalog;
use crate::entitlement::AccountEntitlementSnapshot;
use crate::json_config::{
    access_is_zhipu_account, overlay_model_config, overlay_provider_config,
    validate_model_config_complete, validate_provider_config_complete, ConfigValidationIssue,
    JsonMap,
};
use crate::model_rules::{resolve_effective_config, ModelRuleIdentity};
use crate::personal_config::{
    rule_config, rule_enabled, rule_provider_id, rule_provider_name, rule_template_id,
    PersonalSnapshot,
};

const FAMILY_GROUPS: [&str; 2] = ["zai-family", "bigmodel-family"];

/// Ordered map of provider rules (`ProviderId -> rule JSON`) preserving order.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct OrderedProviderRuleMap {
    entries: Vec<(String, JsonMap)>,
}

impl OrderedProviderRuleMap {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn from_rules(rules: impl IntoIterator<Item = JsonMap>) -> Self {
        let mut map = Self::default();
        for rule in rules {
            if let Some(provider_id) = rule_provider_id(&rule).map(str::to_string) {
                map.set_rule_value(&provider_id, rule);
            }
        }
        map
    }

    fn position(&self, provider_id: &str) -> Option<usize> {
        self.entries.iter().position(|(id, _)| id == provider_id)
    }

    pub fn has(&self, provider_id: &str) -> bool {
        self.position(provider_id).is_some()
    }

    pub fn get_rule(&self, provider_id: &str) -> Option<&JsonMap> {
        self.position(provider_id)
            .map(|index| &self.entries[index].1)
    }

    pub fn get_config(&self, provider_id: &str) -> Option<JsonMap> {
        self.get_rule(provider_id).map(rule_config)
    }

    pub fn keys(&self) -> Vec<String> {
        self.entries.iter().map(|(id, _)| id.clone()).collect()
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    pub fn rules(&self) -> Vec<&JsonMap> {
        self.entries.iter().map(|(_, rule)| rule).collect()
    }

    /// Iterates `(providerId, rule)` pairs in file/insertion order.
    pub fn iter(&self) -> impl Iterator<Item = (&str, &JsonMap)> {
        self.entries
            .iter()
            .map(|(provider_id, rule)| (provider_id.as_str(), rule))
    }

    fn set_rule_value(&mut self, provider_id: &str, rule: JsonMap) {
        match self.position(provider_id) {
            Some(index) => self.entries[index].1 = rule,
            None => self.entries.push((provider_id.to_string(), rule)),
        }
    }

    pub fn set_rule(&mut self, rule: JsonMap) {
        if let Some(provider_id) = rule_provider_id(&rule).map(str::to_string) {
            self.set_rule_value(&provider_id, rule);
        }
    }

    /// Upstream `ProviderConfigMap.set`: updates the existing rule config in
    /// place or creates a minimal `{providerId, config}` rule.
    pub fn set_config(&mut self, provider_id: &str, config: JsonMap) {
        match self.position(provider_id) {
            Some(index) => {
                self.entries[index]
                    .1
                    .insert("config".into(), Value::Object(config));
            }
            None => {
                self.entries.push((
                    provider_id.to_string(),
                    json!({ "providerId": provider_id, "config": Value::Object(config) })
                        .as_object()
                        .cloned()
                        .unwrap_or_default(),
                ));
            }
        }
    }

    /// Upstream `ProviderConfigMap.overlay`: merges rule metadata and configs.
    pub fn overlay(&self, next: &Self) -> Self {
        let mut result = self.clone();
        for (provider_id, next_rule) in &next.entries {
            match result.position(provider_id) {
                Some(index) => {
                    let current = &result.entries[index].1;
                    let mut merged = current.clone();
                    for key in ["templateId", "providerName", "enabled", "providerId"] {
                        if let Some(value) = next_rule.get(key) {
                            merged.insert(key.to_string(), value.clone());
                        }
                    }
                    let current_config = rule_config(current);
                    let next_config = rule_config(next_rule);
                    merged.insert(
                        "config".into(),
                        Value::Object(overlay_provider_config(&current_config, &next_config)),
                    );
                    result.entries[index].1 = merged;
                }
                None => result
                    .entries
                    .push((provider_id.clone(), next_rule.clone())),
            }
        }
        result
    }

    pub fn map_configs<F>(&self, mut transform: F) -> Self
    where
        F: FnMut(&JsonMap, &str, &JsonMap) -> JsonMap,
    {
        let entries = self
            .entries
            .iter()
            .map(|(provider_id, rule)| {
                let config = rule_config(rule);
                let next_config = transform(&config, provider_id, rule);
                let mut next_rule = rule.clone();
                next_rule.insert("config".into(), Value::Object(next_config));
                (provider_id.clone(), next_rule)
            })
            .collect();
        Self { entries }
    }
}

fn without_group(config: &JsonMap) -> JsonMap {
    let mut out = config.clone();
    out.remove("group");
    out
}

fn unique_in_order(values: &[String]) -> Vec<String> {
    let mut seen = HashSet::new();
    let mut result = Vec::new();
    for value in values {
        if seen.insert(value.clone()) {
            result.push(value.clone());
        }
    }
    result
}

/// Upstream `resolveOwnedOrder`: unstored built-in members stay before the
/// user's order and unstored personal members stay after it.
pub fn resolve_owned_order(
    builtin_ids: &[String],
    personal_ids: &[String],
    requested: &[String],
) -> Vec<String> {
    let builtin = unique_in_order(builtin_ids);
    let builtin_set: HashSet<&String> = builtin.iter().collect();
    let personal: Vec<String> = unique_in_order(personal_ids)
        .into_iter()
        .filter(|id| !builtin_set.contains(id))
        .collect();
    let members: HashSet<&String> = builtin.iter().chain(personal.iter()).collect();
    let ordered: Vec<String> = unique_in_order(requested)
        .into_iter()
        .filter(|id| members.contains(id))
        .collect();
    let ordered_set: HashSet<String> = ordered.iter().cloned().collect();
    let mut result = Vec::new();
    for id in &builtin {
        if !ordered_set.contains(id) {
            result.push(id.clone());
        }
    }
    result.extend(ordered);
    for id in &personal {
        if !ordered_set.contains(id) {
            result.push(id.clone());
        }
    }
    result
}

#[derive(Debug, Clone)]
pub struct ResolvedProviderModel {
    pub model_id: String,
    pub builtin: bool,
    pub config: JsonMap,
    pub effective_builtin_config: JsonMap,
    pub issues: Vec<ConfigValidationIssue>,
    pub enabled: bool,
    pub executable: bool,
    pub selectable: bool,
}

#[derive(Debug, Clone)]
pub struct ResolvedProvider {
    pub provider_id: String,
    pub provider_name: Option<String>,
    pub template_id: Option<String>,
    pub enabled: bool,
    pub config: JsonMap,
    pub template_config: Option<JsonMap>,
    pub effective_builtin_config: Option<JsonMap>,
    pub provider_issues: Vec<ConfigValidationIssue>,
    pub models: Vec<ResolvedProviderModel>,
}

#[derive(Debug, Clone)]
pub struct RegistryModel {
    pub model_id: String,
    pub config: JsonMap,
}

#[derive(Debug, Clone)]
pub struct RegistryProvider {
    pub provider_id: String,
    pub provider_name: Option<String>,
    pub template_id: Option<String>,
    pub config: JsonMap,
    pub models: Vec<RegistryModel>,
}

#[derive(Debug, Clone)]
pub struct ProviderResolution {
    pub effective_builtin_providers: OrderedProviderRuleMap,
    pub effective_providers: OrderedProviderRuleMap,
    pub resolved_providers: Vec<ResolvedProvider>,
    pub registry_providers: Vec<RegistryProvider>,
}

fn json_string_array(value: Option<&Value>) -> Vec<String> {
    value
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(Value::as_str)
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default()
}

/// Returns the built-in catalog rule config when `provider_id` is a built-in
/// `zhipu-account` account provider (the only providers whose OAuth
/// entitlement / outbound endpoint may be trusted).
fn builtin_account_provider_config(catalog: &BuiltinCatalog, provider_id: &str) -> Option<JsonMap> {
    let rule = catalog.builtin_provider_rule(provider_id)?;
    let config = rule_config(rule);
    if config.get("access").is_some_and(access_is_zhipu_account) {
        Some(config)
    } else {
        None
    }
}

fn account_provider_overlays(
    catalog: &BuiltinCatalog,
    entitlements: Option<&AccountEntitlementSnapshot>,
) -> OrderedProviderRuleMap {
    let rules = catalog.builtin_providers.iter().filter_map(|rule| {
        let config = rule_config(rule);
        if !config.get("access").is_some_and(access_is_zhipu_account) {
            return None;
        }
        let provider_id = rule_provider_id(rule)?.to_string();
        let entitlement = entitlements.and_then(|snapshot| snapshot.get(&provider_id));
        let entitled = entitlement.is_some_and(|state| state.entitled);
        let mut account_config = json!({
            "access": { "type": "zhipu-account", "entitled": entitled }
        })
        .as_object()
        .cloned()
        .unwrap_or_default();
        if let Some(models) = entitlement.and_then(|state| state.models.as_ref()) {
            account_config.insert(
                "builtinModelIds".into(),
                Value::Array(models.iter().cloned().map(Value::String).collect()),
            );
        }
        let rule_json = json!({
            "providerId": provider_id,
            "config": Value::Object(account_config),
        });
        rule_json.as_object().cloned()
    });
    OrderedProviderRuleMap::from_rules(rules)
}

/// Runs the provider resolver over the built-in catalog and personal snapshot.
///
/// Built-in account providers are fail-closed (`entitled: false`) unless an
/// explicit entitlement snapshot marks them entitled.
pub fn resolve_provider_config(
    catalog: &BuiltinCatalog,
    personal: &PersonalSnapshot,
) -> ProviderResolution {
    resolve_provider_config_with_entitlements(catalog, personal, None)
}

/// Runs the provider resolver with an explicit account provider entitlement
/// snapshot (third config overlay layer). Missing entries fail closed.
pub fn resolve_provider_config_with_entitlements(
    catalog: &BuiltinCatalog,
    personal: &PersonalSnapshot,
    entitlements: Option<&AccountEntitlementSnapshot>,
) -> ProviderResolution {
    let builtin_providers = OrderedProviderRuleMap::from_rules(catalog.builtin_providers.clone());
    let account_providers = account_provider_overlays(catalog, entitlements)
        .map_configs(|config, _, _| without_group(config));
    let concrete_builtin = builtin_providers.overlay(&account_providers);
    let effective_builtin_providers = concrete_builtin.map_configs(|concrete, _, rule| {
        let template = rule_template_id(rule).and_then(|id| catalog.template(id));
        match template {
            Some(template) => overlay_provider_config(&template.config, concrete),
            None => concrete.clone(),
        }
    });

    let personal_providers = OrderedProviderRuleMap::from_rules(personal.providers.clone());
    let normalized_personal = personal_providers.map_configs(|config, provider_id, _| {
        if effective_builtin_providers.has(provider_id) {
            without_group(config)
        } else {
            config.clone()
        }
    });
    let template_personal =
        normalized_personal.map_configs(|personal_config, provider_id, rule| {
            // Defense in depth (H1/G15): built-in account providers keep the
            // catalog-declared `access` (entitlement comes only from the
            // account entitlement snapshot) and outbound `api` endpoint.
            // Personal layers may not redirect OAuth credentials elsewhere.
            let mut personal_config = personal_config.clone();
            if builtin_account_provider_config(catalog, provider_id).is_some() {
                personal_config.remove("access");
                personal_config.remove("api");
            }
            if effective_builtin_providers.has(provider_id) {
                return personal_config;
            }
            match rule_template_id(rule).and_then(|id| catalog.template(id)) {
                Some(template) => overlay_provider_config(&template.config, &personal_config),
                None => personal_config,
            }
        });

    let effective_providers = effective_builtin_providers
        .overlay(&template_personal)
        .map_configs(|config, _, _| {
            if config.contains_key("logo") {
                return config.clone();
            }
            let api = config.get("api").and_then(Value::as_object);
            let api_type = api.and_then(|api| api.get("type")).and_then(Value::as_str);
            let base_url = api
                .and_then(|api| api.get("baseUrl"))
                .and_then(Value::as_str);
            let (Some(api_type), Some(base_url)) = (api_type, base_url) else {
                return config.clone();
            };
            if api_type.is_empty() || base_url.is_empty() {
                return config.clone();
            }
            let key = format!("{api_type}:{}", base_url.trim_end_matches('/'));
            match catalog.template_logos.get(&key) {
                Some(logo) => overlay_provider_config(
                    config,
                    &json!({ "logo": Value::Object(logo.clone()) })
                        .as_object()
                        .cloned()
                        .unwrap_or_default(),
                ),
                None => config.clone(),
            }
        });

    let provider_order = resolve_provider_order(catalog, personal, &effective_providers);
    let mut resolved_providers = Vec::new();
    let mut registry_providers = Vec::new();

    for provider_id in provider_order {
        let Some(rule) = effective_providers.get_rule(&provider_id).cloned() else {
            continue;
        };
        let mut config = rule_config(&rule);
        let provider_name = rule_provider_name(&rule).map(str::to_string);
        let template_id = rule_template_id(&rule).map(str::to_string);
        let is_builtin_account = builtin_account_provider_config(catalog, &provider_id).is_some();
        let claims_account = config.get("access").is_some_and(access_is_zhipu_account);
        let provider_path = vec!["providers".to_string(), provider_id.clone()];
        let mut provider_issues =
            validate_provider_config_complete(&Value::Object(config.clone()), &provider_path);
        if claims_account && !is_builtin_account {
            // Personal / non-builtin providers can never self-declare
            // `zhipu-account`: fail closed and project `entitled: false` so the
            // provider stays non-executable and out of the registry.
            if let Some(access) = config.get_mut("access").and_then(Value::as_object_mut) {
                access.insert("entitled".to_string(), Value::Bool(false));
            }
            provider_issues.push(ConfigValidationIssue {
                code: "invalid-config".to_string(),
                path: provider_path
                    .iter()
                    .cloned()
                    .chain(std::iter::once("access".to_string()))
                    .chain(std::iter::once("type".to_string()))
                    .collect(),
                message: "个人/非内置 Provider 不允许声明 zhipu-account Access".to_string(),
            });
        }
        let account_access = config
            .get("access")
            .and_then(Value::as_object)
            .filter(|access| access.get("type").and_then(Value::as_str) == Some("zhipu-account"));
        let enabled = account_access.is_some() || rule_enabled(&rule).unwrap_or(true);
        let template_config = template_id
            .as_deref()
            .and_then(|template_id| catalog.template(template_id))
            .map(|template| template.config.clone());
        if let Some(template_id) = &template_id {
            if template_config.is_none() {
                provider_issues.push(ConfigValidationIssue {
                    code: "missing-template".to_string(),
                    path: provider_path
                        .iter()
                        .cloned()
                        .chain(std::iter::once("templateId".to_string()))
                        .collect(),
                    message: format!("Provider Template 不存在: {template_id}"),
                });
            }
        }
        let effective_builtin_config = effective_builtin_providers.get_config(&provider_id);
        let builtin_model_ids = json_string_array(config.get("builtinModelIds"));
        let personal_model_ids = json_string_array(config.get("personalModelIds"));
        let builtin_ids_in_order = unique_in_order(&builtin_model_ids);
        let builtin_model_set: HashSet<String> = builtin_ids_in_order.iter().cloned().collect();
        let personal_ids_in_order: Vec<String> = unique_in_order(&personal_model_ids)
            .into_iter()
            .filter(|id| !builtin_model_set.contains(id))
            .collect();
        let model_order = json_string_array(config.get("modelOrder"));
        let ordered_model_ids =
            resolve_owned_order(&builtin_ids_in_order, &personal_ids_in_order, &model_order);
        // Entitlement is trusted only from the account entitlement snapshot and
        // only for built-in catalog account providers. Missing snapshot entries
        // fail closed; non-builtin providers claiming `zhipu-account` are never
        // entitled or executable.
        let (access_entitled, account_current) = if is_builtin_account {
            match entitlements.and_then(|snapshot| snapshot.get(&provider_id)) {
                Some(state) => (state.entitled, state.current != Some(false)),
                None => (false, false),
            }
        } else if account_access.is_some() {
            (false, false)
        } else {
            (true, true)
        };
        let provider_executable =
            enabled && access_entitled && account_current && provider_issues.is_empty();
        let api = config.get("api").and_then(Value::as_object);
        let api_type = api.and_then(|api| api.get("type")).and_then(Value::as_str);
        let base_url = api
            .and_then(|api| api.get("baseUrl"))
            .and_then(Value::as_str);
        let visibility = config.get("visibility").and_then(Value::as_str);

        let mut models = Vec::with_capacity(ordered_model_ids.len());
        for model_id in ordered_model_ids {
            let identity = ModelRuleIdentity {
                provider_id: &provider_id,
                template_id: template_id.as_deref(),
                model_id: &model_id,
                api_type,
                base_url,
            };
            let model_config =
                resolve_effective_config(catalog.model_rules_ref(), &personal.models, &identity);
            let effective_builtin_model_config = catalog.model_rules.resolve(&identity);
            let model_path = vec![
                "providers".to_string(),
                provider_id.clone(),
                "models".to_string(),
                model_id.clone(),
            ];
            let model_issues =
                validate_model_config_complete(&Value::Object(model_config.clone()), &model_path);
            let is_builtin = builtin_model_set.contains(&model_id);
            let model_enabled = model_config.get("enabled").and_then(Value::as_bool) == Some(true);
            let executable = provider_executable && model_enabled && model_issues.is_empty();
            let selectable = executable && visibility != Some("hidden");
            models.push(ResolvedProviderModel {
                model_id,
                builtin: is_builtin,
                config: model_config,
                effective_builtin_config: effective_builtin_model_config,
                issues: model_issues,
                enabled: model_enabled,
                executable,
                selectable,
            });
        }

        let valid_models: Vec<RegistryModel> = models
            .iter()
            .filter(|model| model.executable)
            .map(|model| RegistryModel {
                model_id: model.model_id.clone(),
                config: model.config.clone(),
            })
            .collect();
        let provider_publishable = provider_issues.is_empty();
        resolved_providers.push(ResolvedProvider {
            provider_id: provider_id.clone(),
            provider_name: provider_name.clone(),
            template_id: template_id.clone(),
            enabled,
            config: config.clone(),
            template_config,
            effective_builtin_config,
            provider_issues,
            models,
        });
        if provider_publishable && !valid_models.is_empty() {
            registry_providers.push(RegistryProvider {
                provider_id,
                provider_name,
                template_id,
                config,
                models: valid_models,
            });
        }
    }

    ProviderResolution {
        effective_builtin_providers,
        effective_providers,
        resolved_providers,
        registry_providers,
    }
}

fn resolve_provider_order(
    catalog: &BuiltinCatalog,
    personal: &PersonalSnapshot,
    effective_providers: &OrderedProviderRuleMap,
) -> Vec<String> {
    let source_ids = effective_providers.keys();
    let family_ids: Vec<String> = source_ids
        .iter()
        .filter(|provider_id| {
            effective_providers
                .get_config(provider_id)
                .and_then(|config| {
                    config
                        .get("group")
                        .and_then(Value::as_str)
                        .map(str::to_string)
                })
                .is_some_and(|group| FAMILY_GROUPS.contains(&group.as_str()))
        })
        .cloned()
        .collect();
    let family_set: HashSet<&String> = family_ids.iter().collect();
    let builtin_ids: Vec<String> = catalog
        .builtin_provider_ids()
        .into_iter()
        .filter(|provider_id| !family_set.contains(provider_id))
        .collect();
    let builtin_set: HashSet<&String> = builtin_ids.iter().collect();
    let personal_ids: Vec<String> = personal
        .provider_ids()
        .into_iter()
        .filter(|provider_id| {
            !builtin_set.contains(provider_id) && !family_set.contains(provider_id)
        })
        .collect();
    let requested = personal.provider_order.clone().unwrap_or_default();
    let mut result = family_ids;
    result.extend(resolve_owned_order(&builtin_ids, &personal_ids, &requested));
    result
}

// ============================================================================
// Registry serialization (selection views)
// ============================================================================

fn pick(value: Option<&Value>) -> Value {
    value.cloned().unwrap_or(Value::Null)
}

fn pick_obj<'a>(map: Option<&'a Value>, key: &str) -> Option<&'a JsonMap> {
    map.and_then(Value::as_object)
        .and_then(|obj| obj.get(key))
        .and_then(Value::as_object)
}

/// Mirrors upstream `serializeRegistryProviderConfig`.
pub fn serialize_registry_provider_config(config: &JsonMap) -> JsonMap {
    let mut out = Map::new();
    if let Some(group) = config.get("group") {
        out.insert("group".into(), group.clone());
    }
    if let Some(logo) = config.get("logo") {
        out.insert("logo".into(), logo.clone());
    }
    if let Some(Value::Object(access)) = config.get("access") {
        let kind = access.get("type").and_then(Value::as_str);
        if kind == Some("zhipu-account") {
            let mut account = Map::new();
            account.insert("type".into(), pick(access.get("type")));
            account.insert("accountType".into(), pick(access.get("accountType")));
            account.insert("mode".into(), pick(access.get("mode")));
            account.insert("entitled".into(), pick(access.get("entitled")));
            out.insert("access".into(), Value::Object(account));
        } else {
            let mut key_access = Map::new();
            key_access.insert("type".into(), pick(access.get("type")));
            key_access.insert("apiKey".into(), pick(access.get("apiKey")));
            if let Some(url) = access.get("apiKeyManagementUrl") {
                key_access.insert("apiKeyManagementUrl".into(), url.clone());
            }
            out.insert("access".into(), Value::Object(key_access));
        }
    }
    if let Some(Value::Object(api)) = config.get("api") {
        let mut out_api = Map::new();
        out_api.insert("type".into(), pick(api.get("type")));
        out_api.insert("baseUrl".into(), pick(api.get("baseUrl")));
        if let Some(headers) = api.get("headers") {
            if !headers.is_null() {
                out_api.insert("headers".into(), headers.clone());
            }
        }
        out.insert("api".into(), Value::Object(out_api));
    }
    for key in ["builtinModelIds", "personalModelIds", "modelOrder"] {
        if let Some(value) = config.get(key) {
            if !value.is_null() {
                out.insert(key.into(), value.clone());
            }
        }
    }
    if let Some(visibility) = config.get("visibility") {
        out.insert("visibility".into(), visibility.clone());
    }
    out
}

/// Mirrors upstream `serializeRegistryModelConfig`.
pub fn serialize_registry_model_config(config: &JsonMap) -> JsonMap {
    let mut out = Map::new();
    out.insert("enabled".into(), pick(config.get("enabled")));
    let properties = config.get("properties");
    let input_format = pick_obj(properties, "inputFormat");
    let output_format = pick_obj(properties, "outputFormat");
    let input_format_value = json!({
        "supportsText": pick(input_format.and_then(|obj| obj.get("supportsText"))),
        "supportsImage": pick(input_format.and_then(|obj| obj.get("supportsImage"))),
        "supportsVideo": pick(input_format.and_then(|obj| obj.get("supportsVideo"))),
        "supportsAudio": pick(input_format.and_then(|obj| obj.get("supportsAudio"))),
        "supportsPdf": pick(input_format.and_then(|obj| obj.get("supportsPdf"))),
    });
    let output_format_value = json!({
        "supportsText": pick(output_format.and_then(|obj| obj.get("supportsText"))),
    });
    out.insert(
        "properties".into(),
        json!({
            "requiresMfjsToolSchema": pick(properties.and_then(|obj| obj.as_object()).and_then(|obj| obj.get("requiresMfjsToolSchema"))),
            "contextWindow": pick(properties.and_then(|obj| obj.as_object()).and_then(|obj| obj.get("contextWindow"))),
            "inputFormat": input_format_value,
            "outputFormat": output_format_value,
            "supportsToolCall": pick(properties.and_then(|obj| obj.as_object()).and_then(|obj| obj.get("supportsToolCall"))),
            "supportsJsonSchemaOutput": pick(properties.and_then(|obj| obj.as_object()).and_then(|obj| obj.get("supportsJsonSchemaOutput"))),
            "supportsNativeWebSearch": pick(properties.and_then(|obj| obj.as_object()).and_then(|obj| obj.get("supportsNativeWebSearch"))),
            "supportsMidConversationSystem": pick(properties.and_then(|obj| obj.as_object()).and_then(|obj| obj.get("supportsMidConversationSystem"))),
        }),
    );
    let option_specs = config.get("optionSpecs");
    let reasoning = pick_obj(option_specs, "reasoningLevel");
    let max_tokens = pick_obj(option_specs, "maxOutputTokens");
    out.insert(
        "optionSpecs".into(),
        json!({
            "reasoningLevel": {
                "values": pick(reasoning.and_then(|obj| obj.get("values"))),
                "map": pick(reasoning.and_then(|obj| obj.get("map"))),
            },
            "maxOutputTokens": {
                "max": pick(max_tokens.and_then(|obj| obj.get("max"))),
                "map": pick(max_tokens.and_then(|obj| obj.get("map"))),
            },
        }),
    );
    out
}

/// Re-exported for callers that need the model overlay helper.
pub fn overlay_model_json(base: &JsonMap, next: &JsonMap) -> JsonMap {
    overlay_model_config(base, next)
}
