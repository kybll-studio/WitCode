//! JSON-preserving provider / model configuration semantics ported from the
//! upstream TypeScript `@witcode/provider` and `@witcode/shared/model-config`
//! schemas.
//!
//! Provider and model configuration layers are sparse JSON objects where an
//! absent key means "undefined" (inherit) and an explicit JSON `null` clears a
//! nullable value. Keeping the configuration as `serde_json::Map` preserves the
//! exact upstream overlay / null-clearing semantics.

use std::collections::HashSet;

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use url::Url;
use witcode_provider::option_map::{compile_model_option_map, ModelOptionName};

pub type JsonMap = Map<String, Value>;

pub const PROVIDER_GROUPS: [&str; 3] = ["standard-personal", "zai-family", "bigmodel-family"];
pub const API_TYPES: [&str; 5] = [
    "anthropic-messages",
    "openai-chat-completions",
    "openai-responses",
    "google-interactions",
    "google-generative-ai",
];
pub const ZHIPU_ACCOUNT_TYPES: [&str; 2] = ["zai", "bigmodel"];
pub const ZHIPU_ACCOUNT_MODES: [&str; 5] = [
    "start-plan",
    "individual-coding-plan",
    "team-coding-plan",
    "off-peak",
    "highspeed",
];
pub const PROVIDER_VISIBILITIES: [&str; 2] = ["visible", "hidden"];
pub const API_KEY_ACCESS_TYPES: [&str; 2] = ["api-key", "zhipu-coding-plan-api-key"];

const PROVIDER_CONFIG_KEYS: [&str; 8] = [
    "group",
    "logo",
    "access",
    "api",
    "builtinModelIds",
    "personalModelIds",
    "modelOrder",
    "visibility",
];
const PERSONAL_PROVIDER_CONFIG_KEYS: [&str; 7] = [
    "group",
    "logo",
    "access",
    "api",
    "personalModelIds",
    "modelOrder",
    "visibility",
];
const MODEL_CONFIG_KEYS: [&str; 3] = ["enabled", "properties", "optionSpecs"];
const MODEL_PROPERTIES_KEYS: [&str; 8] = [
    "requiresMfjsToolSchema",
    "contextWindow",
    "inputFormat",
    "outputFormat",
    "supportsToolCall",
    "supportsJsonSchemaOutput",
    "supportsNativeWebSearch",
    "supportsMidConversationSystem",
];
const MODEL_INPUT_FORMAT_KEYS: [&str; 5] = [
    "supportsText",
    "supportsImage",
    "supportsVideo",
    "supportsAudio",
    "supportsPdf",
];
const MANUAL_PROPERTIES_KEYS: [&str; 5] = [
    "contextWindow",
    "supportsJsonSchemaOutput",
    "supportsNativeWebSearch",
    "supportsMidConversationSystem",
    "inputFormat",
];
const MANUAL_INPUT_FORMAT_KEYS: [&str; 3] = ["supportsImage", "supportsVideo", "supportsPdf"];

/// Structured configuration validation issue (upstream `ConfigValidationIssue`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ConfigValidationIssue {
    pub code: String,
    pub path: Vec<String>,
    pub message: String,
}

fn issue(code: &str, path: Vec<String>, message: impl Into<String>) -> ConfigValidationIssue {
    ConfigValidationIssue {
        code: code.to_string(),
        path,
        message: message.into(),
    }
}

fn join_path(base: &[String], rest: &[&str]) -> Vec<String> {
    let mut path = base.to_vec();
    path.extend(rest.iter().map(|part| (*part).to_string()));
    path
}

fn push_missing(issues: &mut Vec<ConfigValidationIssue>, base: &[String], rest: &[&str]) {
    let path = join_path(base, rest);
    issues.push(issue(
        "required-field-missing",
        path.clone(),
        format!("缺少必填配置 {}", path.join(".")),
    ));
}

fn push_invalid(
    issues: &mut Vec<ConfigValidationIssue>,
    base: &[String],
    rest: &[&str],
    detail: impl Into<String>,
    option_spec: bool,
) {
    let path = join_path(base, rest);
    let code = if option_spec {
        "invalid-option-spec"
    } else {
        "invalid-config"
    };
    issues.push(issue(
        code,
        path.clone(),
        format!("配置 {} 无效：{}", path.join("."), detail.into()),
    ));
}

fn push_invalid_url(issues: &mut Vec<ConfigValidationIssue>, base: &[String], rest: &[&str]) {
    let path = join_path(base, rest);
    issues.push(issue(
        "invalid-url",
        path.clone(),
        format!("配置 {} 必须是有效 URL", path.join(".")),
    ));
}

fn check_unknown_keys(
    map: &JsonMap,
    allowed: &[&str],
    base: &[String],
    issues: &mut Vec<ConfigValidationIssue>,
) {
    for key in map.keys() {
        if !allowed.contains(&key.as_str()) {
            push_invalid(
                issues,
                base,
                &[key.as_str()],
                format!("无法识别的字段 {key}"),
                false,
            );
        }
    }
}

// ============================================================================
// Overlay semantics
// ============================================================================

/// Overlay two provider configuration objects (`ProviderConfig.overlay`).
pub fn overlay_provider_config(base: &JsonMap, next: &JsonMap) -> JsonMap {
    let mut out = base.clone();
    for (key, value) in next {
        match key.as_str() {
            "access" => {
                let merged = overlay_provider_access(base.get("access"), value);
                out.insert(key.clone(), merged);
            }
            "api" => {
                let merged = overlay_provider_api(base.get("api"), value);
                out.insert(key.clone(), merged);
            }
            _ => {
                out.insert(key.clone(), value.clone());
            }
        }
    }
    out
}

fn overlay_provider_access(current: Option<&Value>, next: &Value) -> Value {
    if next.is_null() {
        return Value::Null;
    }
    let Some(next_map) = next.as_object() else {
        return next.clone();
    };
    let Some(current_map) = current.and_then(Value::as_object) else {
        return next.clone();
    };
    if current_map.get("type").and_then(Value::as_str)
        != next_map.get("type").and_then(Value::as_str)
    {
        return next.clone();
    }
    let mut out = current_map.clone();
    for (key, value) in next_map {
        out.insert(key.clone(), value.clone());
    }
    Value::Object(out)
}

fn overlay_provider_api(current: Option<&Value>, next: &Value) -> Value {
    if next.is_null() {
        return Value::Null;
    }
    let Some(next_map) = next.as_object() else {
        return next.clone();
    };
    let Some(current_map) = current.and_then(Value::as_object) else {
        return next.clone();
    };
    let mut out = current_map.clone();
    for (key, value) in next_map {
        out.insert(key.clone(), value.clone());
    }
    Value::Object(out)
}

fn overlay_nested_config(
    current: Option<&Value>,
    next: &Value,
    merge: fn(&JsonMap, &JsonMap) -> JsonMap,
) -> Value {
    if next.is_null() {
        return Value::Null;
    }
    let Some(next_map) = next.as_object() else {
        return next.clone();
    };
    match current.and_then(Value::as_object) {
        Some(current_map) => Value::Object(merge(current_map, next_map)),
        None => next.clone(),
    }
}

fn shallow_merge(base: &JsonMap, next: &JsonMap) -> JsonMap {
    let mut out = base.clone();
    for (key, value) in next {
        out.insert(key.clone(), value.clone());
    }
    out
}

fn merge_properties(base: &JsonMap, next: &JsonMap) -> JsonMap {
    let mut out = base.clone();
    for (key, value) in next {
        match key.as_str() {
            "inputFormat" => {
                let merged = overlay_nested_config(base.get("inputFormat"), value, shallow_merge);
                out.insert(key.clone(), merged);
            }
            "outputFormat" => {
                let merged = overlay_nested_config(base.get("outputFormat"), value, shallow_merge);
                out.insert(key.clone(), merged);
            }
            _ => {
                out.insert(key.clone(), value.clone());
            }
        }
    }
    out
}

fn merge_option_specs(base: &JsonMap, next: &JsonMap) -> JsonMap {
    let mut out = base.clone();
    for (key, value) in next {
        match key.as_str() {
            "reasoningLevel" => {
                let merged =
                    overlay_nested_config(base.get("reasoningLevel"), value, shallow_merge);
                out.insert(key.clone(), merged);
            }
            "maxOutputTokens" => {
                let merged =
                    overlay_nested_config(base.get("maxOutputTokens"), value, shallow_merge);
                out.insert(key.clone(), merged);
            }
            _ => {
                out.insert(key.clone(), value.clone());
            }
        }
    }
    out
}

/// Overlay two sparse model configuration objects (`ModelConfig.overlay`).
pub fn overlay_model_config(base: &JsonMap, next: &JsonMap) -> JsonMap {
    let mut out = base.clone();
    for (key, value) in next {
        match key.as_str() {
            "properties" => {
                let merged = overlay_nested_config(base.get("properties"), value, merge_properties);
                out.insert(key.clone(), merged);
            }
            "optionSpecs" => {
                let merged =
                    overlay_nested_config(base.get("optionSpecs"), value, merge_option_specs);
                out.insert(key.clone(), merged);
            }
            _ => {
                out.insert(key.clone(), value.clone());
            }
        }
    }
    out
}

/// Mirrors upstream `clearManualModelConfig`: drops every editable manual leaf
/// from a model config while preserving system leaves and `enabled`.
pub fn clear_manual_model_config(config: &JsonMap) -> JsonMap {
    let mut out = config.clone();
    if let Some(properties) = out.get("properties").cloned() {
        match properties {
            Value::Object(mut props) => {
                for key in [
                    "contextWindow",
                    "supportsJsonSchemaOutput",
                    "supportsNativeWebSearch",
                    "supportsMidConversationSystem",
                ] {
                    props.remove(key);
                }
                if let Some(input_format) = props.get("inputFormat").cloned() {
                    match input_format {
                        Value::Object(mut format) => {
                            for key in MANUAL_INPUT_FORMAT_KEYS {
                                format.remove(key);
                            }
                            if format.is_empty() {
                                props.remove("inputFormat");
                            } else {
                                props.insert("inputFormat".into(), Value::Object(format));
                            }
                        }
                        _ => {
                            props.remove("inputFormat");
                        }
                    }
                }
                if props.is_empty() {
                    out.remove("properties");
                } else {
                    out.insert("properties".into(), Value::Object(props));
                }
            }
            _ => {
                out.remove("properties");
            }
        }
    }
    if let Some(option_specs) = out.get("optionSpecs").cloned() {
        match option_specs {
            Value::Object(mut specs) => {
                specs.remove("reasoningLevel");
                if let Some(max_tokens) = specs.get("maxOutputTokens").cloned() {
                    match max_tokens {
                        Value::Object(mut limit) => {
                            limit.remove("max");
                            if limit.is_empty() {
                                specs.remove("maxOutputTokens");
                            } else {
                                specs.insert("maxOutputTokens".into(), Value::Object(limit));
                            }
                        }
                        _ => {
                            specs.remove("maxOutputTokens");
                        }
                    }
                }
                if specs.is_empty() {
                    out.remove("optionSpecs");
                } else {
                    out.insert("optionSpecs".into(), Value::Object(specs));
                }
            }
            _ => {
                out.remove("optionSpecs");
            }
        }
    }
    out
}

/// Mirrors upstream `isStructurallyEmpty` (used to delete recommended rules
/// whose personal overlay carries no real configuration).
pub fn is_structurally_empty(value: &Value) -> bool {
    match value {
        Value::Null => false,
        Value::Bool(_) | Value::Number(_) | Value::String(_) => false,
        Value::Array(items) => items.iter().all(is_structurally_empty),
        Value::Object(map) => map.values().all(is_structurally_empty),
    }
}

/// Extracts the editable manual fields of a model config (upstream
/// `extractManualModelConfig` / `pickSchemaFields`).
pub fn extract_manual_model_config(input: &Value) -> Result<JsonMap, String> {
    let picked = pick_manual_root(input);
    validate_manual_model_config(&picked)
}

fn pick_manual_root(input: &Value) -> Value {
    let Some(map) = input.as_object() else {
        return input.clone();
    };
    let mut out = Map::new();
    if let Some(value) = map.get("enabled") {
        out.insert("enabled".into(), value.clone());
    }
    if let Some(value) = map.get("properties") {
        out.insert("properties".into(), pick_properties(value));
    }
    if let Some(value) = map.get("optionSpecs") {
        out.insert("optionSpecs".into(), pick_option_specs(value));
    }
    Value::Object(out)
}

fn pick_properties(input: &Value) -> Value {
    let Some(map) = input.as_object() else {
        return input.clone();
    };
    let mut out = Map::new();
    for key in [
        "contextWindow",
        "supportsJsonSchemaOutput",
        "supportsNativeWebSearch",
        "supportsMidConversationSystem",
    ] {
        if let Some(value) = map.get(key) {
            out.insert(key.into(), value.clone());
        }
    }
    if let Some(value) = map.get("inputFormat") {
        out.insert("inputFormat".into(), pick_input_format(value));
    }
    Value::Object(out)
}

fn pick_input_format(input: &Value) -> Value {
    let Some(map) = input.as_object() else {
        return input.clone();
    };
    let mut out = Map::new();
    for key in MANUAL_INPUT_FORMAT_KEYS {
        if let Some(value) = map.get(key) {
            out.insert(key.into(), value.clone());
        }
    }
    Value::Object(out)
}

fn pick_option_specs(input: &Value) -> Value {
    let Some(map) = input.as_object() else {
        return input.clone();
    };
    let mut out = Map::new();
    if let Some(value) = map.get("reasoningLevel") {
        out.insert(
            "reasoningLevel".into(),
            match value.as_object() {
                Some(spec) => {
                    let mut picked = Map::new();
                    for key in ["values", "map"] {
                        if let Some(entry) = spec.get(key) {
                            picked.insert(key.into(), entry.clone());
                        }
                    }
                    Value::Object(picked)
                }
                None => value.clone(),
            },
        );
    }
    if let Some(value) = map.get("maxOutputTokens") {
        out.insert(
            "maxOutputTokens".into(),
            match value.as_object() {
                Some(spec) => {
                    let mut picked = Map::new();
                    if let Some(entry) = spec.get("max") {
                        picked.insert("max".into(), entry.clone());
                    }
                    Value::Object(picked)
                }
                None => value.clone(),
            },
        );
    }
    Value::Object(out)
}

// ============================================================================
// Small validation utilities
// ============================================================================

fn is_blank(value: &str) -> bool {
    value.trim().is_empty()
}

fn is_valid_url(value: &str) -> bool {
    Url::parse(value).is_ok()
}

fn positive_int(value: &Value) -> Option<u64> {
    if let Some(inner) = value.as_u64() {
        return (inner > 0).then_some(inner);
    }
    if let Some(inner) = value.as_i64() {
        return (inner > 0).then_some(inner as u64);
    }
    let float = value.as_f64()?;
    if float.is_finite() && float.fract() == 0.0 && float > 0.0 && float <= 9_007_199_254_740_991.0
    {
        Some(float as u64)
    } else {
        None
    }
}

fn expect_object<'a>(value: &'a Value, ctx: &str) -> Result<&'a JsonMap, String> {
    value.as_object().ok_or_else(|| format!("{ctx} 必须是对象"))
}

fn reject_unknown(map: &JsonMap, allowed: &[&str], ctx: &str) -> Result<(), String> {
    for key in map.keys() {
        if !allowed.contains(&key.as_str()) {
            return Err(format!("{ctx}: 无法识别的字段 {key}"));
        }
    }
    Ok(())
}

fn validate_nullable_bool(value: &Value, ctx: &str) -> Result<(), String> {
    match value {
        Value::Null | Value::Bool(_) => Ok(()),
        _ => Err(format!("{ctx} 必须是 boolean")),
    }
}

fn validate_required_bool(value: &Value, ctx: &str) -> Result<(), String> {
    match value {
        Value::Bool(_) => Ok(()),
        Value::Null => Err(format!("缺少必填配置 {ctx}")),
        _ => Err(format!("{ctx} 必须是 boolean")),
    }
}

fn validate_nullable_enum(value: &Value, allowed: &[&str], ctx: &str) -> Result<(), String> {
    match value {
        Value::Null => Ok(()),
        Value::String(text) if allowed.contains(&text.as_str()) => Ok(()),
        Value::String(text) => Err(format!("{ctx}: 无效的枚举值 {text}")),
        _ => Err(format!("{ctx}: 无效的枚举值")),
    }
}

fn validate_nullable_url(value: &Value, ctx: &str) -> Result<(), String> {
    match value {
        Value::Null => Ok(()),
        Value::String(text) if is_valid_url(text) => Ok(()),
        Value::String(text) => Err(format!("配置 {ctx} 必须是有效 URL（{text}）")),
        _ => Err(format!("配置 {ctx} 必须是有效 URL")),
    }
}

fn validate_nullable_string(value: &Value, ctx: &str) -> Result<(), String> {
    match value {
        Value::Null | Value::String(_) => Ok(()),
        _ => Err(format!("{ctx} 必须是 string")),
    }
}

fn validate_nullable_positive_int(value: &Value, ctx: &str) -> Result<(), String> {
    match value {
        Value::Null => Ok(()),
        _ if positive_int(value).is_some() => Ok(()),
        _ => Err(format!("{ctx} 必须是正整数")),
    }
}

fn validate_positive_int(value: &Value, ctx: &str) -> Result<(), String> {
    match value {
        Value::Null => Err(format!("缺少必填配置 {ctx}")),
        _ if positive_int(value).is_some() => Ok(()),
        _ => Err(format!("{ctx} 必须是正整数")),
    }
}

fn normalize_model_ids(value: &Value, ctx: &str) -> Result<Value, String> {
    let Value::Array(items) = value else {
        return Err(format!("{ctx} 必须是字符串数组"));
    };
    let mut out = Vec::with_capacity(items.len());
    for item in items {
        let Value::String(text) = item else {
            return Err(format!("{ctx} 必须是字符串数组"));
        };
        if text.is_empty() {
            return Err(format!("{ctx}: 模型 ID 不能为空"));
        }
        let trimmed = text.trim();
        if trimmed.is_empty() {
            return Err("Model ID 不能为空".to_string());
        }
        out.push(Value::String(trimmed.to_string()));
    }
    Ok(Value::Array(out))
}

fn validate_nullable_model_ids(value: &Value, ctx: &str) -> Result<Value, String> {
    match value {
        Value::Null => Ok(Value::Null),
        _ => normalize_model_ids(value, ctx),
    }
}

fn validate_headers(value: &Value, ctx: &str) -> Result<(), String> {
    match value {
        Value::Null => Ok(()),
        Value::Object(map) => {
            for (key, entry) in map {
                if !entry.is_string() {
                    return Err(format!("{ctx}: header {key} 必须是字符串"));
                }
            }
            Ok(())
        }
        _ => Err(format!("{ctx} 必须是对象或 null")),
    }
}

fn validate_logo(value: &Value, ctx: &str) -> Result<(), String> {
    match value {
        Value::Null => Ok(()),
        Value::Object(map) => {
            reject_unknown(map, &["type", "key"], ctx)?;
            match map.get("type") {
                Some(Value::String(kind)) if kind == "builtin" => {}
                Some(Value::Null) | None => return Err(format!("缺少必填配置 {ctx}.type")),
                _ => return Err(format!("{ctx}.type 必须是 builtin")),
            }
            match map.get("key") {
                Some(Value::String(key)) if !key.is_empty() => Ok(()),
                Some(Value::Null) | None => Err(format!("缺少必填配置 {ctx}.key")),
                _ => Err(format!("{ctx}.key 必须是非空字符串")),
            }
        }
        _ => Err(format!("{ctx} 必须是对象或 null")),
    }
}

fn validate_option_map(value: &Value, variable: ModelOptionName, ctx: &str) -> Result<(), String> {
    let Some(source) = value.as_str() else {
        return Err(format!("{ctx} 必须是字符串"));
    };
    if source.is_empty() {
        return Err(format!("{ctx} 不能为空"));
    }
    compile_model_option_map(source, variable)
        .map(|_| ())
        .map_err(|error| format!("{ctx} 无法编译: {error}"))
}

/// Whether a JSON `access` object (or any value) declares the built-in
/// `zhipu-account` OAuth account access type.
pub(crate) fn access_is_zhipu_account(value: &Value) -> bool {
    value
        .as_object()
        .and_then(|map| map.get("type"))
        .and_then(Value::as_str)
        == Some("zhipu-account")
}

/// Validates a sparse access object.
///
/// `zhipu-account` access carries OAuth entitlement state and may only be
/// declared by the built-in WitCode catalog, never by user-editable personal
/// configuration (see H1/G15), so it is always rejected here.
fn validate_sparse_access(value: &Value, ctx: &str) -> Result<(), String> {
    match value {
        Value::Null => Ok(()),
        Value::Object(map) => match map.get("type") {
            Some(Value::String(kind)) if API_KEY_ACCESS_TYPES.contains(&kind.as_str()) => {
                reject_unknown(map, &["type", "apiKey", "apiKeyManagementUrl"], ctx)?;
                if let Some(api_key) = map.get("apiKey") {
                    validate_nullable_string(api_key, &format!("{ctx}.apiKey"))?;
                }
                if let Some(url) = map.get("apiKeyManagementUrl") {
                    validate_nullable_url(url, &format!("{ctx}.apiKeyManagementUrl"))?;
                }
                Ok(())
            }
            Some(Value::String(kind)) if kind == "zhipu-account" => Err(format!(
                "{ctx}: zhipu-account Access 只能由 WitCode Built-in Config 声明"
            )),
            Some(Value::Null) | None => Err(format!("缺少必填配置 {ctx}.type")),
            _ => Err(format!("{ctx}.type 无效")),
        },
        _ => Err(format!("{ctx} 必须是对象或 null")),
    }
}

fn validate_sparse_api(value: &Value, ctx: &str, require_url: bool) -> Result<(), String> {
    match value {
        Value::Null => Ok(()),
        Value::Object(map) => {
            reject_unknown(map, &["type", "baseUrl", "headers"], ctx)?;
            if let Some(api_type) = map.get("type") {
                validate_nullable_enum(api_type, &API_TYPES, &format!("{ctx}.type"))?;
            }
            if let Some(base_url) = map.get("baseUrl") {
                if require_url {
                    validate_nullable_url(base_url, &format!("{ctx}.baseUrl"))?;
                } else {
                    validate_nullable_string(base_url, &format!("{ctx}.baseUrl"))?;
                }
            }
            if let Some(headers) = map.get("headers") {
                validate_headers(headers, &format!("{ctx}.headers"))?;
            }
            Ok(())
        }
        _ => Err(format!("{ctx} 必须是对象或 null")),
    }
}

fn validate_personal_provider_config(
    value: &Value,
    provider_id: &str,
    ctx: &str,
) -> Result<JsonMap, String> {
    let map = expect_object(value, ctx)?;
    reject_unknown(map, &PERSONAL_PROVIDER_CONFIG_KEYS, ctx)?;
    let mut out = map.clone();
    if let Some(group) = map.get("group") {
        validate_nullable_enum(group, &["standard-personal"], &format!("{ctx}.group"))?;
    }
    if let Some(logo) = map.get("logo") {
        validate_logo(logo, &format!("{ctx}.logo"))?;
    }
    if provider_id.starts_with("account:") && map.contains_key("access") {
        return Err(
            "固定 Account Provider 的 Access 只能由 WitCode Built-in Config 声明".to_string(),
        );
    }
    if provider_id.starts_with("account:") && map.contains_key("api") {
        return Err(format!(
            "固定 Account Provider 的 API 配置只能由 WitCode Built-in Config 声明: {provider_id}"
        ));
    }
    if let Some(access) = map.get("access") {
        if access_is_zhipu_account(access) {
            return Err(
                "个人 Provider 配置不允许声明 zhipu-account Access：该 Access 只能由 WitCode Built-in Config 声明"
                    .to_string(),
            );
        }
        validate_sparse_access(access, &format!("{ctx}.access"))?;
    }
    if let Some(api) = map.get("api") {
        validate_sparse_api(api, &format!("{ctx}.api"), false)?;
    }
    for key in ["personalModelIds", "modelOrder"] {
        if let Some(ids) = map.get(key) {
            let normalized = validate_nullable_model_ids(ids, &format!("{ctx}.{key}"))?;
            out.insert(key.to_string(), normalized);
        }
    }
    if let Some(visibility) = map.get("visibility") {
        validate_nullable_enum(
            visibility,
            &PROVIDER_VISIBILITIES,
            &format!("{ctx}.visibility"),
        )?;
    }
    Ok(out)
}

/// Validates a personal provider rule (upstream `personalProviderConfigRuleSchema`).
pub fn validate_personal_provider_rule(value: &Value) -> Result<JsonMap, String> {
    let map = expect_object(value, "providerRule")?;
    reject_unknown(
        map,
        &[
            "providerId",
            "templateId",
            "providerName",
            "enabled",
            "config",
        ],
        "providerRule",
    )?;
    let provider_id = match map.get("providerId") {
        Some(Value::String(text)) if !text.is_empty() => text.clone(),
        Some(Value::Null) | None => return Err("缺少必填配置 providerId".to_string()),
        _ => return Err("providerRule.providerId 必须是非空字符串".to_string()),
    };
    for key in ["templateId", "providerName"] {
        if let Some(entry) = map.get(key) {
            match entry {
                Value::Null => {}
                Value::String(text) if !text.is_empty() => {}
                _ => return Err(format!("providerRule.{key} 必须是非空字符串或 null")),
            }
        }
    }
    if let Some(enabled) = map.get("enabled") {
        if !enabled.is_boolean() {
            return Err("providerRule.enabled 必须是 boolean".to_string());
        }
    }
    let config = map
        .get("config")
        .ok_or_else(|| "缺少必填配置 providerRule.config".to_string())?;
    let normalized_config =
        validate_personal_provider_config(config, &provider_id, "providerRule.config")?;
    let mut out = map.clone();
    out.insert("config".into(), Value::Object(normalized_config));
    Ok(out)
}

// ============================================================================
// Sparse model config parsing
// ============================================================================

fn parse_model_input_format_sparse(value: &Value, ctx: &str) -> Result<(), String> {
    match value {
        Value::Null => Ok(()),
        Value::Object(map) => {
            reject_unknown(map, &MODEL_INPUT_FORMAT_KEYS, ctx)?;
            for key in MODEL_INPUT_FORMAT_KEYS {
                if let Some(entry) = map.get(key) {
                    validate_nullable_bool(entry, &format!("{ctx}.{key}"))?;
                }
            }
            Ok(())
        }
        _ => Err(format!("{ctx} 必须是对象或 null")),
    }
}

fn parse_model_output_format_sparse(value: &Value, ctx: &str) -> Result<(), String> {
    match value {
        Value::Null => Ok(()),
        Value::Object(map) => {
            reject_unknown(map, &["supportsText"], ctx)?;
            if let Some(entry) = map.get("supportsText") {
                validate_nullable_bool(entry, &format!("{ctx}.supportsText"))?;
            }
            Ok(())
        }
        _ => Err(format!("{ctx} 必须是对象或 null")),
    }
}

fn parse_model_properties_sparse(value: &Value, ctx: &str) -> Result<(), String> {
    let map = expect_object(value, ctx)?;
    reject_unknown(map, &MODEL_PROPERTIES_KEYS, ctx)?;
    for key in [
        "requiresMfjsToolSchema",
        "supportsToolCall",
        "supportsJsonSchemaOutput",
        "supportsNativeWebSearch",
        "supportsMidConversationSystem",
    ] {
        if let Some(entry) = map.get(key) {
            validate_nullable_bool(entry, &format!("{ctx}.{key}"))?;
        }
    }
    if let Some(entry) = map.get("contextWindow") {
        validate_nullable_positive_int(entry, &format!("{ctx}.contextWindow"))?;
    }
    if let Some(entry) = map.get("inputFormat") {
        parse_model_input_format_sparse(entry, &format!("{ctx}.inputFormat"))?;
    }
    if let Some(entry) = map.get("outputFormat") {
        parse_model_output_format_sparse(entry, &format!("{ctx}.outputFormat"))?;
    }
    Ok(())
}

fn parse_enum_option_spec_sparse(value: &Value, ctx: &str) -> Result<(), String> {
    match value {
        Value::Null => Ok(()),
        Value::Object(map) => {
            reject_unknown(map, &["values", "map"], ctx)?;
            if let Some(values) = map.get("values") {
                match values {
                    Value::Null => {}
                    Value::Array(items) => {
                        if items.is_empty() {
                            return Err(format!("{ctx}.values 不能为空"));
                        }
                        let mut seen = HashSet::new();
                        for item in items {
                            let Value::String(text) = item else {
                                return Err(format!("{ctx}.values 必须是非空字符串数组"));
                            };
                            if is_blank(text) {
                                return Err(format!("{ctx}.values 必须是非空字符串"));
                            }
                            if !seen.insert(text.as_str()) {
                                return Err(format!("{ctx}.values 不能重复"));
                            }
                        }
                    }
                    _ => return Err(format!("{ctx}.values 必须是数组或 null")),
                }
            }
            if let Some(map_value) = map.get("map") {
                if !map_value.is_null() {
                    validate_option_map(
                        map_value,
                        ModelOptionName::ReasoningLevel,
                        &format!("{ctx}.map"),
                    )?;
                }
            }
            Ok(())
        }
        _ => Err(format!("{ctx} 必须是对象或 null")),
    }
}

fn parse_limit_option_spec_sparse(value: &Value, ctx: &str) -> Result<(), String> {
    match value {
        Value::Null => Ok(()),
        Value::Object(map) => {
            reject_unknown(map, &["max", "map"], ctx)?;
            if let Some(max) = map.get("max") {
                validate_nullable_positive_int(max, &format!("{ctx}.max"))?;
            }
            if let Some(map_value) = map.get("map") {
                if !map_value.is_null() {
                    validate_option_map(
                        map_value,
                        ModelOptionName::MaxOutputTokens,
                        &format!("{ctx}.map"),
                    )?;
                }
            }
            Ok(())
        }
        _ => Err(format!("{ctx} 必须是对象或 null")),
    }
}

fn parse_model_option_specs_sparse(value: &Value, ctx: &str) -> Result<(), String> {
    let map = expect_object(value, ctx)?;
    reject_unknown(map, &["reasoningLevel", "maxOutputTokens"], ctx)?;
    if let Some(entry) = map.get("reasoningLevel") {
        parse_enum_option_spec_sparse(entry, &format!("{ctx}.reasoningLevel"))?;
    }
    if let Some(entry) = map.get("maxOutputTokens") {
        parse_limit_option_spec_sparse(entry, &format!("{ctx}.maxOutputTokens"))?;
    }
    Ok(())
}

/// Validates and normalizes a sparse model config (upstream `modelConfigDataSchema`).
pub fn parse_model_config_sparse(value: &Value) -> Result<JsonMap, String> {
    let map = expect_object(value, "ModelConfig")?;
    reject_unknown(map, &MODEL_CONFIG_KEYS, "ModelConfig")?;
    if let Some(enabled) = map.get("enabled") {
        validate_nullable_bool(enabled, "ModelConfig.enabled")?;
    }
    if let Some(properties) = map.get("properties") {
        if !properties.is_null() {
            parse_model_properties_sparse(properties, "ModelConfig.properties")?;
        }
    }
    if let Some(option_specs) = map.get("optionSpecs") {
        if !option_specs.is_null() {
            parse_model_option_specs_sparse(option_specs, "ModelConfig.optionSpecs")?;
        }
    }
    Ok(map.clone())
}

/// Validates a complete editable manual model config (upstream `manualModelConfigSchema`).
pub fn validate_manual_model_config(value: &Value) -> Result<JsonMap, String> {
    let map = expect_object(value, "manualModelConfig")?;
    reject_unknown(map, &MODEL_CONFIG_KEYS, "manualModelConfig")?;
    if let Some(enabled) = map.get("enabled") {
        validate_nullable_bool(enabled, "manualModelConfig.enabled")?;
    }
    let properties = map
        .get("properties")
        .ok_or_else(|| "缺少必填配置 manualModelConfig.properties".to_string())?;
    let props = expect_object(properties, "manualModelConfig.properties")?;
    reject_unknown(
        props,
        &MANUAL_PROPERTIES_KEYS,
        "manualModelConfig.properties",
    )?;
    validate_positive_int(
        props
            .get("contextWindow")
            .ok_or_else(|| "缺少必填配置 manualModelConfig.properties.contextWindow".to_string())?,
        "manualModelConfig.properties.contextWindow",
    )?;
    for key in [
        "supportsJsonSchemaOutput",
        "supportsNativeWebSearch",
        "supportsMidConversationSystem",
    ] {
        validate_required_bool(
            props
                .get(key)
                .ok_or_else(|| format!("缺少必填配置 manualModelConfig.properties.{key}"))?,
            &format!("manualModelConfig.properties.{key}"),
        )?;
    }
    let input_format = props
        .get("inputFormat")
        .ok_or_else(|| "缺少必填配置 manualModelConfig.properties.inputFormat".to_string())?;
    let format = expect_object(input_format, "manualModelConfig.properties.inputFormat")?;
    reject_unknown(
        format,
        &MANUAL_INPUT_FORMAT_KEYS,
        "manualModelConfig.properties.inputFormat",
    )?;
    for key in MANUAL_INPUT_FORMAT_KEYS {
        validate_required_bool(
            format.get(key).ok_or_else(|| {
                format!("缺少必填配置 manualModelConfig.properties.inputFormat.{key}")
            })?,
            &format!("manualModelConfig.properties.inputFormat.{key}"),
        )?;
    }
    let option_specs = map
        .get("optionSpecs")
        .ok_or_else(|| "缺少必填配置 manualModelConfig.optionSpecs".to_string())?;
    let specs = expect_object(option_specs, "manualModelConfig.optionSpecs")?;
    reject_unknown(
        specs,
        &["reasoningLevel", "maxOutputTokens"],
        "manualModelConfig.optionSpecs",
    )?;
    let reasoning = specs
        .get("reasoningLevel")
        .ok_or_else(|| "缺少必填配置 manualModelConfig.optionSpecs.reasoningLevel".to_string())?;
    let reasoning_map = expect_object(reasoning, "manualModelConfig.optionSpecs.reasoningLevel")?;
    reject_unknown(
        reasoning_map,
        &["values", "map"],
        "manualModelConfig.optionSpecs.reasoningLevel",
    )?;
    let values = reasoning_map.get("values").ok_or_else(|| {
        "缺少必填配置 manualModelConfig.optionSpecs.reasoningLevel.values".to_string()
    })?;
    validate_enum_values_required(
        values,
        "manualModelConfig.optionSpecs.reasoningLevel.values",
    )?;
    let map_value = reasoning_map.get("map").ok_or_else(|| {
        "缺少必填配置 manualModelConfig.optionSpecs.reasoningLevel.map".to_string()
    })?;
    validate_required_option_map(
        map_value,
        ModelOptionName::ReasoningLevel,
        "manualModelConfig.optionSpecs.reasoningLevel.map",
    )?;
    let max_tokens = specs
        .get("maxOutputTokens")
        .ok_or_else(|| "缺少必填配置 manualModelConfig.optionSpecs.maxOutputTokens".to_string())?;
    let max_map = expect_object(max_tokens, "manualModelConfig.optionSpecs.maxOutputTokens")?;
    reject_unknown(
        max_map,
        &["max"],
        "manualModelConfig.optionSpecs.maxOutputTokens",
    )?;
    validate_positive_int(
        max_map.get("max").ok_or_else(|| {
            "缺少必填配置 manualModelConfig.optionSpecs.maxOutputTokens.max".to_string()
        })?,
        "manualModelConfig.optionSpecs.maxOutputTokens.max",
    )?;
    Ok(map.clone())
}

fn validate_enum_values_required(value: &Value, ctx: &str) -> Result<(), String> {
    match value {
        Value::Null => Err(format!("缺少必填配置 {ctx}")),
        Value::Array(items) => {
            if items.is_empty() {
                return Err(format!("{ctx} 不能为空"));
            }
            let mut seen = HashSet::new();
            for item in items {
                let Value::String(text) = item else {
                    return Err(format!("{ctx} 必须是非空字符串数组"));
                };
                if is_blank(text) {
                    return Err(format!("{ctx} 必须是非空字符串"));
                }
                if !seen.insert(text.as_str()) {
                    return Err(format!("{ctx} 不能重复"));
                }
            }
            Ok(())
        }
        _ => Err(format!("{ctx} 必须是数组")),
    }
}

fn validate_required_option_map(
    value: &Value,
    variable: ModelOptionName,
    ctx: &str,
) -> Result<(), String> {
    match value {
        Value::Null => Err(format!("缺少必填配置 {ctx}")),
        _ => validate_option_map(value, variable, ctx),
    }
}

/// Validates a smart personal model rule (`providerModelConfigRuleSchema`).
pub fn validate_personal_model_rule_smart(value: &Value) -> Result<JsonMap, String> {
    let map = expect_object(value, "providerModelRule")?;
    reject_unknown(
        map,
        &["providerId", "modelId", "config"],
        "providerModelRule",
    )?;
    match map.get("providerId") {
        Some(Value::String(text)) if !text.is_empty() => {}
        Some(Value::Null) | None => return Err("缺少必填配置 providerId".to_string()),
        _ => return Err("providerModelRule.providerId 必须是非空字符串".to_string()),
    }
    match map.get("modelId") {
        Some(Value::String(text)) if !text.is_empty() => {}
        Some(Value::Null) | None => return Err("缺少必填配置 modelId".to_string()),
        _ => return Err("providerModelRule.modelId 必须是非空字符串".to_string()),
    }
    let config = map
        .get("config")
        .ok_or_else(|| "缺少必填配置 providerModelRule.config".to_string())?;
    parse_model_config_sparse(config)?;
    Ok(map.clone())
}

/// Validates a manual personal model rule (`manualProviderModelConfigRuleSchema`).
pub fn validate_personal_model_rule_manual(value: &Value) -> Result<JsonMap, String> {
    let map = expect_object(value, "manualProviderModelRule")?;
    reject_unknown(
        map,
        &["providerId", "modelId", "config"],
        "manualProviderModelRule",
    )?;
    match map.get("providerId") {
        Some(Value::String(text)) if !text.is_empty() => {}
        Some(Value::Null) | None => return Err("缺少必填配置 providerId".to_string()),
        _ => return Err("manualProviderModelRule.providerId 必须是非空字符串".to_string()),
    }
    match map.get("modelId") {
        Some(Value::String(text)) if !text.is_empty() => {}
        Some(Value::Null) | None => return Err("缺少必填配置 modelId".to_string()),
        _ => return Err("manualProviderModelRule.modelId 必须是非空字符串".to_string()),
    }
    let config = map
        .get("config")
        .ok_or_else(|| "缺少必填配置 manualProviderModelRule.config".to_string())?;
    validate_manual_model_config(config)?;
    Ok(map.clone())
}

/// Validates a personal model rules document and checks smart/manual overlap
/// (upstream `personalModelConfigRulesSchema`).
pub fn validate_personal_model_rules_document(value: &Value) -> Result<(), String> {
    let map = expect_object(value, "modelConfigRules")?;
    reject_unknown(
        map,
        &["providerModelRules", "manualProviderModelRules"],
        "modelConfigRules",
    )?;
    let smart = map
        .get("providerModelRules")
        .ok_or_else(|| "缺少必填配置 modelConfigRules.providerModelRules".to_string())?;
    let Value::Array(smart_items) = smart else {
        return Err("modelConfigRules.providerModelRules 必须是数组".to_string());
    };
    let manual = map
        .get("manualProviderModelRules")
        .ok_or_else(|| "缺少必填配置 modelConfigRules.manualProviderModelRules".to_string())?;
    let Value::Array(manual_items) = manual else {
        return Err("modelConfigRules.manualProviderModelRules 必须是数组".to_string());
    };
    let mut smart_ids: HashSet<(String, String)> = HashSet::new();
    for item in smart_items {
        let rule = validate_personal_model_rule_smart(item)?;
        let id = (
            rule.get("providerId")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string(),
            rule.get("modelId")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string(),
        );
        smart_ids.insert(id);
    }
    for item in manual_items {
        let rule = validate_personal_model_rule_manual(item)?;
        let id = (
            rule.get("providerId")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string(),
            rule.get("modelId")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string(),
        );
        if smart_ids.contains(&id) {
            return Err("同一 Provider/Model 不能同时声明智能和手动配置".to_string());
        }
    }
    Ok(())
}

/// Validates a whole personal provider config rules document
/// (upstream `personalProviderConfigRulesSchema`).
pub fn validate_personal_provider_rules_document(value: &Value) -> Result<(), String> {
    let map = expect_object(value, "providerConfigRules")?;
    reject_unknown(map, &["providerRules"], "providerConfigRules")?;
    let rules = map
        .get("providerRules")
        .ok_or_else(|| "缺少必填配置 providerConfigRules.providerRules".to_string())?;
    let Value::Array(items) = rules else {
        return Err("providerConfigRules.providerRules 必须是数组".to_string());
    };
    let mut seen = HashSet::new();
    for item in items {
        let rule = validate_personal_provider_rule(item)?;
        let id = rule
            .get("providerId")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        if !seen.insert(id.clone()) {
            return Err(format!("重复 providerId: {id}"));
        }
    }
    Ok(())
}

// ============================================================================
// Facade input parsing (sparse provider config)
// ============================================================================

/// Validates and normalizes a sparse provider config input
/// (upstream `parseProviderConfig` / `providerConfigDataSchema`).
pub fn parse_provider_config_sparse(value: &Value) -> Result<JsonMap, String> {
    let map = expect_object(value, "ProviderConfig")?;
    reject_unknown(map, &PROVIDER_CONFIG_KEYS, "ProviderConfig")?;
    let mut out = map.clone();
    if let Some(group) = map.get("group") {
        validate_nullable_enum(group, &PROVIDER_GROUPS, "ProviderConfig.group")?;
    }
    if let Some(logo) = map.get("logo") {
        validate_logo(logo, "ProviderConfig.logo")?;
    }
    if let Some(access) = map.get("access") {
        validate_sparse_access(access, "ProviderConfig.access")?;
    }
    if let Some(api) = map.get("api") {
        validate_sparse_api(api, "ProviderConfig.api", true)?;
    }
    for key in ["builtinModelIds", "personalModelIds", "modelOrder"] {
        if let Some(ids) = map.get(key) {
            let normalized = validate_nullable_model_ids(ids, &format!("ProviderConfig.{key}"))?;
            out.insert(key.to_string(), normalized);
        }
    }
    if let Some(visibility) = map.get("visibility") {
        validate_nullable_enum(
            visibility,
            &PROVIDER_VISIBILITIES,
            "ProviderConfig.visibility",
        )?;
    }
    Ok(out)
}

// ============================================================================
// Complete config validation (ConfigValidationIssue lists)
// ============================================================================

/// Validates a complete provider configuration
/// (upstream `completeProviderConfigDataSchema`).
pub fn validate_provider_config_complete(
    value: &Value,
    base: &[String],
) -> Vec<ConfigValidationIssue> {
    let mut issues = Vec::new();
    let Some(map) = value.as_object() else {
        push_invalid(&mut issues, base, &[], "Provider 配置必须是对象", false);
        return issues;
    };
    check_unknown_keys(map, &PROVIDER_CONFIG_KEYS, base, &mut issues);
    match map.get("group") {
        Some(Value::String(group)) if PROVIDER_GROUPS.contains(&group.as_str()) => {}
        None | Some(Value::Null) => push_missing(&mut issues, base, &["group"]),
        Some(_) => push_invalid(&mut issues, base, &["group"], "group 无效", false),
    }
    if let Some(logo) = map.get("logo") {
        if let Err(error) = validate_logo(logo, "logo") {
            if error.starts_with("缺少必填配置") {
                push_missing(&mut issues, base, &["logo"]);
            } else {
                push_invalid(&mut issues, base, &["logo"], error, false);
            }
        }
    }
    match map.get("access") {
        Some(Value::Object(access)) => validate_access_complete(access, base, &mut issues),
        None | Some(Value::Null) => {
            push_missing(&mut issues, base, &["access"]);
        }
        Some(_) => push_invalid(&mut issues, base, &["access"], "access 必须是对象", false),
    }
    match map.get("api") {
        Some(Value::Object(api)) => validate_api_complete(api, base, &mut issues),
        None | Some(Value::Null) => push_missing(&mut issues, base, &["api"]),
        Some(_) => push_invalid(&mut issues, base, &["api"], "api 必须是对象", false),
    }
    for key in ["builtinModelIds", "personalModelIds", "modelOrder"] {
        if let Some(ids) = map.get(key) {
            if ids.is_null() {
                continue;
            }
            let valid = ids.as_array().is_some_and(|items| {
                items
                    .iter()
                    .all(|item| item.as_str().is_some_and(|text| !text.is_empty()))
            });
            if !valid {
                push_invalid(
                    &mut issues,
                    base,
                    &[key],
                    "必须是非空字符串数组或 null",
                    false,
                );
            }
        }
    }
    if let Some(visibility) = map.get("visibility") {
        if let Err(detail) =
            validate_nullable_enum(visibility, &PROVIDER_VISIBILITIES, "visibility")
        {
            push_invalid(&mut issues, base, &["visibility"], detail, false);
        }
    }
    issues
}

fn validate_access_complete(
    access: &JsonMap,
    base: &[String],
    issues: &mut Vec<ConfigValidationIssue>,
) {
    let access_path = || join_path(base, &["access"]);
    match access.get("type") {
        Some(Value::String(kind)) if API_KEY_ACCESS_TYPES.contains(&kind.as_str()) => {
            for key in access.keys() {
                if !["type", "apiKey", "apiKeyManagementUrl"].contains(&key.as_str()) {
                    push_invalid(
                        issues,
                        &access_path(),
                        &[key.as_str()],
                        "无法识别的字段",
                        false,
                    );
                }
            }
            match access.get("apiKey") {
                Some(Value::String(api_key)) if !is_blank(api_key) => {}
                None | Some(Value::Null) => push_missing(issues, base, &["access", "apiKey"]),
                Some(_) => push_invalid(issues, base, &["access", "apiKey"], "必须是字符串", false),
            }
            if let Some(url) = access.get("apiKeyManagementUrl") {
                match url {
                    Value::Null => {}
                    Value::String(text) if is_valid_url(text) => {}
                    Value::String(_) => {
                        push_invalid_url(issues, base, &["access", "apiKeyManagementUrl"])
                    }
                    _ => push_invalid_url(issues, base, &["access", "apiKeyManagementUrl"]),
                }
            }
        }
        Some(Value::String(kind)) if kind == "zhipu-account" => {
            for key in access.keys() {
                if !["type", "accountType", "mode", "entitled"].contains(&key.as_str()) {
                    push_invalid(
                        issues,
                        &access_path(),
                        &[key.as_str()],
                        "无法识别的字段",
                        false,
                    );
                }
            }
            match access.get("accountType") {
                Some(Value::String(text)) if ZHIPU_ACCOUNT_TYPES.contains(&text.as_str()) => {}
                None | Some(Value::Null) => push_missing(issues, base, &["access", "accountType"]),
                Some(_) => push_invalid(
                    issues,
                    base,
                    &["access", "accountType"],
                    "accountType 无效",
                    false,
                ),
            }
            match access.get("mode") {
                Some(Value::String(text)) if ZHIPU_ACCOUNT_MODES.contains(&text.as_str()) => {}
                None | Some(Value::Null) => push_missing(issues, base, &["access", "mode"]),
                Some(_) => push_invalid(issues, base, &["access", "mode"], "mode 无效", false),
            }
            match access.get("entitled") {
                Some(Value::Bool(_)) => {}
                None | Some(Value::Null) => push_missing(issues, base, &["access", "entitled"]),
                Some(_) => push_invalid(
                    issues,
                    base,
                    &["access", "entitled"],
                    "entitled 必须是 boolean",
                    false,
                ),
            }
        }
        Some(Value::String(_)) => {
            push_invalid(issues, base, &["access", "type"], "access.type 无效", false)
        }
        None | Some(Value::Null) => push_missing(issues, base, &["access", "type"]),
        Some(_) => push_invalid(issues, base, &["access", "type"], "access.type 无效", false),
    }
}

fn validate_api_complete(api: &JsonMap, base: &[String], issues: &mut Vec<ConfigValidationIssue>) {
    for key in api.keys() {
        if !["type", "baseUrl", "headers"].contains(&key.as_str()) {
            push_invalid(
                issues,
                base,
                &["api", key.as_str()],
                "无法识别的字段",
                false,
            );
        }
    }
    match api.get("type") {
        Some(Value::String(kind)) if API_TYPES.contains(&kind.as_str()) => {}
        None | Some(Value::Null) => push_missing(issues, base, &["api", "type"]),
        Some(_) => push_invalid(issues, base, &["api", "type"], "api.type 无效", false),
    }
    match api.get("baseUrl") {
        Some(Value::String(text)) if !is_blank(text) && is_valid_url(text) => {}
        Some(Value::String(text)) if !is_blank(text) => {
            push_invalid_url(issues, base, &["api", "baseUrl"]);
        }
        None | Some(Value::Null) => push_missing(issues, base, &["api", "baseUrl"]),
        Some(_) => push_invalid(
            issues,
            base,
            &["api", "baseUrl"],
            "baseUrl 必须是字符串",
            false,
        ),
    }
    if let Some(headers) = api.get("headers") {
        if let Err(detail) = validate_headers(headers, "headers") {
            push_invalid(issues, base, &["api", "headers"], detail, false);
        }
    }
}

fn option_missing(issues: &mut Vec<ConfigValidationIssue>, base: &[String], rest: &[&str]) {
    push_missing(issues, base, rest);
}

fn option_invalid(
    issues: &mut Vec<ConfigValidationIssue>,
    base: &[String],
    rest: &[&str],
    detail: impl Into<String>,
) {
    push_invalid(issues, base, rest, detail, true);
}

fn validate_complete_input_format(
    value: &Value,
    base: &[String],
    issues: &mut Vec<ConfigValidationIssue>,
    option_spec: bool,
) {
    let Some(map) = value.as_object() else {
        if value.is_null() {
            push_missing(issues, base, &[]);
        } else {
            push_invalid(issues, base, &[], "inputFormat 必须是对象", option_spec);
        }
        return;
    };
    for key in map.keys() {
        if !MODEL_INPUT_FORMAT_KEYS.contains(&key.as_str()) {
            push_invalid(issues, base, &[key.as_str()], "无法识别的字段", option_spec);
        }
    }
    for key in MODEL_INPUT_FORMAT_KEYS {
        match map.get(key) {
            Some(Value::Bool(_)) => {}
            None | Some(Value::Null) => push_missing(issues, base, &[key]),
            Some(_) => push_invalid(issues, base, &[key], "必须是 boolean", option_spec),
        }
    }
}

fn validate_complete_properties(
    value: &Value,
    base: &[String],
    issues: &mut Vec<ConfigValidationIssue>,
    option_spec: bool,
) {
    let Some(map) = value.as_object() else {
        if value.is_null() {
            push_missing(issues, base, &[]);
        } else {
            push_invalid(issues, base, &[], "properties 必须是对象", option_spec);
        }
        return;
    };
    for key in map.keys() {
        if !MODEL_PROPERTIES_KEYS.contains(&key.as_str()) {
            push_invalid(issues, base, &[key.as_str()], "无法识别的字段", option_spec);
        }
    }
    for key in [
        "requiresMfjsToolSchema",
        "supportsToolCall",
        "supportsJsonSchemaOutput",
        "supportsNativeWebSearch",
        "supportsMidConversationSystem",
    ] {
        match map.get(key) {
            Some(Value::Bool(_)) => {}
            None | Some(Value::Null) => push_missing(issues, base, &[key]),
            Some(_) => push_invalid(issues, base, &[key], "必须是 boolean", option_spec),
        }
    }
    match map.get("contextWindow") {
        Some(Value::Null) | None => push_missing(issues, base, &["contextWindow"]),
        Some(other) if positive_int(other).is_some() => {}
        Some(_) => push_invalid(
            issues,
            base,
            &["contextWindow"],
            "必须是正整数",
            option_spec,
        ),
    }
    match map.get("inputFormat") {
        Some(value) => validate_complete_input_format(
            value,
            &join_path(base, &["inputFormat"]),
            issues,
            option_spec,
        ),
        None => push_missing(issues, base, &["inputFormat"]),
    }
    match map.get("outputFormat") {
        Some(Value::Object(output)) => {
            for key in output.keys() {
                if key != "supportsText" {
                    push_invalid(
                        issues,
                        &join_path(base, &["outputFormat"]),
                        &[key.as_str()],
                        "无法识别的字段",
                        option_spec,
                    );
                }
            }
            match output.get("supportsText") {
                Some(Value::Bool(_)) => {}
                None | Some(Value::Null) => {
                    push_missing(issues, base, &["outputFormat", "supportsText"]);
                }
                Some(_) => push_invalid(
                    issues,
                    base,
                    &["outputFormat", "supportsText"],
                    "必须是 boolean",
                    option_spec,
                ),
            }
        }
        None | Some(Value::Null) => push_missing(issues, base, &["outputFormat"]),
        Some(_) => push_invalid(
            issues,
            base,
            &["outputFormat"],
            "outputFormat 必须是对象",
            option_spec,
        ),
    }
}

fn validate_complete_option_specs(
    value: &Value,
    base: &[String],
    issues: &mut Vec<ConfigValidationIssue>,
) {
    let Some(map) = value.as_object() else {
        if value.is_null() {
            push_missing(issues, base, &[]);
        } else {
            option_invalid(issues, base, &[], "optionSpecs 必须是对象");
        }
        return;
    };
    for key in map.keys() {
        if !["reasoningLevel", "maxOutputTokens"].contains(&key.as_str()) {
            option_invalid(issues, base, &[key.as_str()], "无法识别的字段");
        }
    }
    match map.get("reasoningLevel") {
        Some(Value::Object(reasoning)) => {
            let reasoning_base = join_path(base, &["reasoningLevel"]);
            for key in reasoning.keys() {
                if !["values", "map"].contains(&key.as_str()) {
                    option_invalid(issues, &reasoning_base, &[key.as_str()], "无法识别的字段");
                }
            }
            match reasoning.get("values") {
                Some(Value::Null) | None => option_missing(issues, &reasoning_base, &["values"]),
                Some(values) => {
                    if let Err(detail) = validate_enum_values_required(values, "values") {
                        if detail.starts_with("缺少必填配置") {
                            option_missing(issues, &reasoning_base, &["values"]);
                        } else {
                            option_invalid(issues, &reasoning_base, &["values"], detail);
                        }
                    }
                }
            }
            match reasoning.get("map") {
                Some(Value::Null) | None => option_missing(issues, &reasoning_base, &["map"]),
                Some(map_value) => {
                    if let Err(detail) = validate_required_option_map(
                        map_value,
                        ModelOptionName::ReasoningLevel,
                        "reasoningLevel.map",
                    ) {
                        if detail.starts_with("缺少必填配置") {
                            option_missing(issues, &reasoning_base, &["map"]);
                        } else {
                            option_invalid(issues, &reasoning_base, &["map"], detail);
                        }
                    }
                }
            }
        }
        None | Some(Value::Null) => option_missing(issues, base, &["reasoningLevel"]),
        Some(_) => option_invalid(
            issues,
            base,
            &["reasoningLevel"],
            "reasoningLevel 必须是对象",
        ),
    }
    match map.get("maxOutputTokens") {
        Some(Value::Object(limit)) => {
            let limit_base = join_path(base, &["maxOutputTokens"]);
            for key in limit.keys() {
                if !["max", "map"].contains(&key.as_str()) {
                    option_invalid(issues, &limit_base, &[key.as_str()], "无法识别的字段");
                }
            }
            match limit.get("max") {
                Some(Value::Null) | None => option_missing(issues, &limit_base, &["max"]),
                Some(other) if positive_int(other).is_some() => {}
                Some(_) => option_invalid(issues, &limit_base, &["max"], "必须是正整数"),
            }
            match limit.get("map") {
                Some(Value::Null) | None => option_missing(issues, &limit_base, &["map"]),
                Some(map_value) => {
                    if let Err(detail) = validate_required_option_map(
                        map_value,
                        ModelOptionName::MaxOutputTokens,
                        "maxOutputTokens.map",
                    ) {
                        if detail.starts_with("缺少必填配置") {
                            option_missing(issues, &limit_base, &["map"]);
                        } else {
                            option_invalid(issues, &limit_base, &["map"], detail);
                        }
                    }
                }
            }
        }
        None | Some(Value::Null) => option_missing(issues, base, &["maxOutputTokens"]),
        Some(_) => option_invalid(
            issues,
            base,
            &["maxOutputTokens"],
            "maxOutputTokens 必须是对象",
        ),
    }
}

/// Validates a complete model configuration (upstream `completeModelConfigDataSchema`).
pub fn validate_model_config_complete(
    value: &Value,
    base: &[String],
) -> Vec<ConfigValidationIssue> {
    let mut issues = Vec::new();
    let Some(map) = value.as_object() else {
        push_invalid(&mut issues, base, &[], "Model 配置必须是对象", false);
        return issues;
    };
    check_unknown_keys(map, &MODEL_CONFIG_KEYS, base, &mut issues);
    match map.get("enabled") {
        Some(Value::Bool(_)) => {}
        None | Some(Value::Null) => push_missing(&mut issues, base, &["enabled"]),
        Some(_) => push_invalid(&mut issues, base, &["enabled"], "必须是 boolean", false),
    }
    match map.get("properties") {
        Some(value) => validate_complete_properties(
            value,
            &join_path(base, &["properties"]),
            &mut issues,
            false,
        ),
        None => push_missing(&mut issues, base, &["properties"]),
    }
    match map.get("optionSpecs") {
        Some(value) => {
            validate_complete_option_specs(value, &join_path(base, &["optionSpecs"]), &mut issues)
        }
        None => push_missing(&mut issues, base, &["optionSpecs"]),
    }
    issues
}

// ============================================================================
// Legacy manual rule normalization
// ============================================================================

fn complete_properties_valid(props: &JsonMap) -> bool {
    if reject_unknown(props, &MODEL_PROPERTIES_KEYS, "properties").is_err() {
        return false;
    }
    for key in [
        "requiresMfjsToolSchema",
        "supportsToolCall",
        "supportsJsonSchemaOutput",
        "supportsNativeWebSearch",
        "supportsMidConversationSystem",
    ] {
        if !matches!(props.get(key), Some(Value::Bool(_))) {
            return false;
        }
    }
    if !props
        .get("contextWindow")
        .is_some_and(|value| positive_int(value).is_some())
    {
        return false;
    }
    let Some(Value::Object(input_format)) = props.get("inputFormat") else {
        return false;
    };
    if reject_unknown(input_format, &MODEL_INPUT_FORMAT_KEYS, "inputFormat").is_err() {
        return false;
    }
    if !MODEL_INPUT_FORMAT_KEYS
        .iter()
        .all(|key| matches!(input_format.get(*key), Some(Value::Bool(_))))
    {
        return false;
    }
    let Some(Value::Object(output_format)) = props.get("outputFormat") else {
        return false;
    };
    if reject_unknown(output_format, &["supportsText"], "outputFormat").is_err() {
        return false;
    }
    matches!(output_format.get("supportsText"), Some(Value::Bool(_)))
}

fn complete_option_specs_valid(specs: &JsonMap) -> bool {
    if reject_unknown(specs, &["reasoningLevel", "maxOutputTokens"], "optionSpecs").is_err() {
        return false;
    }
    let Some(Value::Object(reasoning)) = specs.get("reasoningLevel") else {
        return false;
    };
    if reject_unknown(reasoning, &["values", "map"], "reasoningLevel").is_err() {
        return false;
    }
    if validate_enum_values_required(reasoning.get("values").unwrap_or(&Value::Null), "values")
        .is_err()
    {
        return false;
    }
    if validate_required_option_map(
        reasoning.get("map").unwrap_or(&Value::Null),
        ModelOptionName::ReasoningLevel,
        "reasoningLevel.map",
    )
    .is_err()
    {
        return false;
    }
    let Some(Value::Object(limit)) = specs.get("maxOutputTokens") else {
        return false;
    };
    if reject_unknown(limit, &["max", "map"], "maxOutputTokens").is_err() {
        return false;
    }
    if !limit
        .get("max")
        .is_some_and(|value| positive_int(value).is_some())
    {
        return false;
    }
    validate_required_option_map(
        limit.get("map").unwrap_or(&Value::Null),
        ModelOptionName::MaxOutputTokens,
        "maxOutputTokens.map",
    )
    .is_ok()
}

fn legacy_editable_manual_valid(value: &Value) -> bool {
    let Some(map) = value.as_object() else {
        return false;
    };
    if reject_unknown(map, &MODEL_CONFIG_KEYS, "legacy").is_err() {
        return false;
    }
    if let Some(enabled) = map.get("enabled") {
        if !enabled.is_null() && !enabled.is_boolean() {
            return false;
        }
    }
    let Some(Value::Object(props)) = map.get("properties") else {
        return false;
    };
    if reject_unknown(
        props,
        &[
            "contextWindow",
            "supportsJsonSchemaOutput",
            "supportsNativeWebSearch",
            "supportsMidConversationSystem",
            "inputFormat",
            "requiresMfjsToolSchema",
        ],
        "properties",
    )
    .is_err()
    {
        return false;
    }
    if let Some(requires) = props.get("requiresMfjsToolSchema") {
        if !requires.is_null() && !requires.is_boolean() {
            return false;
        }
    }
    let manual_props_without_requires = {
        let mut clone = props.clone();
        clone.remove("requiresMfjsToolSchema");
        Value::Object(clone)
    };
    let mut manual_ok = true;
    if !manual_props_valid_for_legacy(&manual_props_without_requires) {
        manual_ok = false;
    }
    let Some(Value::Object(specs)) = map.get("optionSpecs") else {
        return false;
    };
    if reject_unknown(specs, &["reasoningLevel", "maxOutputTokens"], "optionSpecs").is_err() {
        return false;
    }
    let reasoning_ok = match specs.get("reasoningLevel") {
        Some(Value::Object(reasoning)) => {
            reject_unknown(reasoning, &["values", "map"], "reasoningLevel").is_ok()
                && validate_enum_values_required(
                    reasoning.get("values").unwrap_or(&Value::Null),
                    "values",
                )
                .is_ok()
                && validate_required_option_map(
                    reasoning.get("map").unwrap_or(&Value::Null),
                    ModelOptionName::ReasoningLevel,
                    "reasoningLevel.map",
                )
                .is_ok()
        }
        _ => false,
    };
    let max_ok = match specs.get("maxOutputTokens") {
        Some(Value::Object(limit)) => {
            reject_unknown(limit, &["max"], "maxOutputTokens").is_ok()
                && limit
                    .get("max")
                    .is_some_and(|value| positive_int(value).is_some())
        }
        _ => false,
    };
    manual_ok && reasoning_ok && max_ok
}

fn manual_props_valid_for_legacy(value: &Value) -> bool {
    let Some(props) = value.as_object() else {
        return false;
    };
    if reject_unknown(props, &MANUAL_PROPERTIES_KEYS, "properties").is_err() {
        return false;
    }
    if !props
        .get("contextWindow")
        .is_some_and(|value| positive_int(value).is_some())
    {
        return false;
    }
    for key in [
        "supportsJsonSchemaOutput",
        "supportsNativeWebSearch",
        "supportsMidConversationSystem",
    ] {
        if !matches!(props.get(key), Some(Value::Bool(_))) {
            return false;
        }
    }
    let Some(Value::Object(input_format)) = props.get("inputFormat") else {
        return false;
    };
    if reject_unknown(input_format, &MANUAL_INPUT_FORMAT_KEYS, "inputFormat").is_err() {
        return false;
    }
    MANUAL_INPUT_FORMAT_KEYS
        .iter()
        .all(|key| matches!(input_format.get(*key), Some(Value::Bool(_))))
}

/// Normalizes a legacy manual rule config (old editor wrote complete shapes
/// including hidden MFJS/system leaves); returns `Some(extracted)` when the
/// legacy shape is recognized.
pub fn normalize_legacy_manual_config(config: &Value) -> Option<JsonMap> {
    let is_complete = config
        .as_object()
        .is_some_and(complete_model_config_legacy_shape);
    let is_editable = !is_complete && legacy_editable_manual_valid(config);
    if is_complete || is_editable {
        extract_manual_model_config(config).ok()
    } else {
        None
    }
}

fn complete_model_config_legacy_shape(map: &JsonMap) -> bool {
    if reject_unknown(map, &MODEL_CONFIG_KEYS, "legacy").is_err() {
        return false;
    }
    if let Some(enabled) = map.get("enabled") {
        if !enabled.is_null() && !enabled.is_boolean() {
            return false;
        }
    }
    let Some(Value::Object(props)) = map.get("properties") else {
        return false;
    };
    if !complete_properties_valid(props) {
        return false;
    }
    let Some(Value::Object(specs)) = map.get("optionSpecs") else {
        return false;
    };
    complete_option_specs_valid(specs)
}
