//! Personal provider configuration file codec and repository.
//!
//! Mirrors upstream `provider-config-file-codec.ts` and
//! `personal-provider-config-repository.ts`: schemaVersion 1 JSON document,
//! strict validation at encode/decode boundaries, content-hash revision,
//! file-locked read-modify-write with atomic private writes, and in-memory
//! degraded reads that never overwrite an invalid file.

use std::fs;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};

use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};
use witcode_provider::ModelSelection;
use witcode_storage::atomic_file::{atomic_write_private_text_file, with_file_lock};
use witcode_storage::hex::encode as hex_encode;

use crate::json_config::{
    normalize_legacy_manual_config, validate_personal_model_rule_manual,
    validate_personal_model_rules_document, validate_personal_provider_rule, JsonMap,
};
use crate::model_rules::ExactModelRules;

pub const PERSONAL_CONFIG_SCHEMA_VERSION: u32 = 1;

/// Mutable personal configuration layer (upstream `ProviderConfigLayerUpdate`).
#[derive(Debug, Clone, PartialEq)]
pub struct PersonalUpdate {
    pub providers: Vec<JsonMap>,
    pub models: ExactModelRules,
    pub provider_order: Option<Vec<String>>,
    pub default_model_selection: Option<ModelSelection>,
}

impl PersonalUpdate {
    /// The upstream `emptyUpdate()`: no providers/models and an explicit empty
    /// `providerOrder` array.
    pub fn empty() -> Self {
        Self {
            providers: Vec::new(),
            models: ExactModelRules::empty(),
            provider_order: Some(Vec::new()),
            default_model_selection: None,
        }
    }

    pub fn provider_rule(&self, provider_id: &str) -> Option<&JsonMap> {
        self.providers
            .iter()
            .find(|rule| rule_provider_id(rule) == Some(provider_id))
    }

    pub fn provider_config(&self, provider_id: &str) -> Option<&JsonMap> {
        self.provider_rule(provider_id)
            .and_then(|rule| rule.get("config"))
            .and_then(Value::as_object)
    }
}

/// Immutable snapshot of the personal configuration layer.
#[derive(Debug, Clone, PartialEq)]
pub struct PersonalSnapshot {
    pub revision: String,
    pub providers: Vec<JsonMap>,
    pub models: ExactModelRules,
    pub provider_order: Option<Vec<String>>,
    pub default_model_selection: Option<ModelSelection>,
}

impl PersonalSnapshot {
    pub fn to_update(&self) -> PersonalUpdate {
        PersonalUpdate {
            providers: self.providers.clone(),
            models: self.models.clone(),
            provider_order: self.provider_order.clone(),
            default_model_selection: self.default_model_selection.clone(),
        }
    }

    pub fn provider_rule(&self, provider_id: &str) -> Option<&JsonMap> {
        self.providers
            .iter()
            .find(|rule| rule_provider_id(rule) == Some(provider_id))
    }

    pub fn provider_config(&self, provider_id: &str) -> Option<&JsonMap> {
        self.provider_rule(provider_id)
            .and_then(|rule| rule.get("config"))
            .and_then(Value::as_object)
    }

    pub fn provider_ids(&self) -> Vec<String> {
        self.providers
            .iter()
            .filter_map(|rule| rule_provider_id(rule).map(str::to_string))
            .collect()
    }

    pub fn has_provider(&self, provider_id: &str) -> bool {
        self.provider_rule(provider_id).is_some()
    }

    /// Mirrors upstream `readProvisionablePersonalConfig` emptiness check.
    pub fn is_provisionably_empty(&self) -> bool {
        self.providers.is_empty()
            && self.models.is_empty()
            && self
                .provider_order
                .as_ref()
                .is_none_or(|order| order.is_empty())
            && self.default_model_selection.is_none()
    }
}

// ============================================================================
// Provider rule JSON helpers
// ============================================================================

pub fn rule_provider_id(rule: &JsonMap) -> Option<&str> {
    rule.get("providerId").and_then(Value::as_str)
}

pub fn rule_template_id(rule: &JsonMap) -> Option<&str> {
    rule.get("templateId").and_then(Value::as_str)
}

pub fn rule_provider_name(rule: &JsonMap) -> Option<&str> {
    rule.get("providerName").and_then(Value::as_str)
}

pub fn rule_enabled(rule: &JsonMap) -> Option<bool> {
    rule.get("enabled").and_then(Value::as_bool)
}

pub fn rule_config(rule: &JsonMap) -> JsonMap {
    rule.get("config")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default()
}

/// Builds a rule map from identity fields and a config object. Absent values
/// omit the key; `None` in a nullable slot means "omit" unless set explicitly.
pub fn make_provider_rule(
    provider_id: &str,
    template_id: Option<Option<String>>,
    provider_name: Option<Option<String>>,
    enabled: Option<bool>,
    config: JsonMap,
) -> JsonMap {
    let mut rule = Map::new();
    rule.insert("providerId".into(), Value::String(provider_id.to_string()));
    if let Some(template_id) = template_id {
        rule.insert(
            "templateId".into(),
            template_id.map(Value::String).unwrap_or(Value::Null),
        );
    }
    if let Some(provider_name) = provider_name {
        rule.insert(
            "providerName".into(),
            provider_name.map(Value::String).unwrap_or(Value::Null),
        );
    }
    if let Some(enabled) = enabled {
        rule.insert("enabled".into(), Value::Bool(enabled));
    }
    rule.insert("config".into(), Value::Object(config));
    rule
}

// ============================================================================
// File codec
// ============================================================================

fn read_schema_version(input: &Value) -> Result<u32, String> {
    let Some(map) = input.as_object() else {
        return Err("Provider Config 缺少 schemaVersion".to_string());
    };
    let Some(raw) = map.get("schemaVersion") else {
        return Err("Provider Config 缺少 schemaVersion".to_string());
    };
    let version = if let Some(value) = raw.as_u64() {
        value
    } else if let Some(value) = raw.as_i64() {
        if value < 0 {
            return Err("Provider Config schemaVersion 必须是非负整数".to_string());
        }
        value as u64
    } else if let Some(value) = raw.as_f64() {
        if !value.is_finite() || value.fract() != 0.0 || value < 0.0 {
            return Err("Provider Config schemaVersion 必须是非负整数".to_string());
        }
        value as u64
    } else {
        return Err("Provider Config schemaVersion 必须是非负整数".to_string());
    };
    if version > PERSONAL_CONFIG_SCHEMA_VERSION as u64 {
        return Err(format!(
            "Provider Config schemaVersion {version} 高于当前支持的 {PERSONAL_CONFIG_SCHEMA_VERSION}"
        ));
    }
    if version < PERSONAL_CONFIG_SCHEMA_VERSION as u64 {
        return Err(format!(
            "缺少 Provider Config schemaVersion {version} 到 {} 的迁移器",
            version + 1
        ));
    }
    Ok(version as u32)
}

fn normalize_legacy_manual_rules(input: &Value) -> Value {
    let Some(map) = input.as_object() else {
        return input.clone();
    };
    let Some(manual) = map
        .get("manualProviderModelRules")
        .and_then(Value::as_array)
    else {
        return input.clone();
    };
    let normalized: Vec<Value> = manual
        .iter()
        .map(|rule| {
            let Some(rule_map) = rule.as_object() else {
                return rule.clone();
            };
            let Some(config) = rule_map.get("config") else {
                return rule.clone();
            };
            let shape_probe = json!({
                "providerId": rule_map.get("providerId").cloned().unwrap_or(Value::Null),
                "modelId": rule_map.get("modelId").cloned().unwrap_or(Value::Null),
                "config": config,
            });
            if validate_personal_model_rule_manual(&shape_probe).is_ok() {
                return rule.clone();
            }
            let Some(extracted) = normalize_legacy_manual_config(config) else {
                return rule.clone();
            };
            let mut next = rule_map.clone();
            next.insert("config".into(), Value::Object(extracted));
            Value::Object(next)
        })
        .collect();
    let mut out = map.clone();
    out.insert("manualProviderModelRules".into(), Value::Array(normalized));
    Value::Object(out)
}

/// Decodes a stored personal provider configuration document
/// (upstream `decodeProviderConfigFile`).
pub fn decode_provider_config_file(input: &Value) -> Result<PersonalUpdate, String> {
    read_schema_version(input)?;
    let map = input
        .as_object()
        .ok_or_else(|| "Provider Config 必须是对象".to_string())?;
    for key in map.keys() {
        if key != "schemaVersion" && key != "config" {
            return Err(format!("Provider Config: 无法识别的字段 {key}"));
        }
    }
    let config = map
        .get("config")
        .and_then(Value::as_object)
        .ok_or_else(|| "缺少必填配置 config".to_string())?;
    for key in config.keys() {
        if ![
            "providerOrder",
            "providerConfigRules",
            "modelConfigRules",
            "defaultModelSelection",
        ]
        .contains(&key.as_str())
        {
            return Err(format!("Provider Config config: 无法识别的字段 {key}"));
        }
    }

    let provider_order = match config.get("providerOrder") {
        None => None,
        Some(Value::Array(items)) => {
            let mut order = Vec::with_capacity(items.len());
            for item in items {
                match item {
                    Value::String(text) if !text.is_empty() => order.push(text.clone()),
                    _ => {
                        return Err("Provider Config providerOrder 必须是非空字符串数组".to_string())
                    }
                }
            }
            Some(order)
        }
        Some(_) => return Err("Provider Config providerOrder 必须是数组".to_string()),
    };

    let provider_rules_value = config
        .get("providerConfigRules")
        .ok_or_else(|| "缺少必填配置 providerConfigRules".to_string())?;
    let provider_rules_map = provider_rules_value
        .as_object()
        .ok_or_else(|| "providerConfigRules 必须是对象".to_string())?;
    for key in provider_rules_map.keys() {
        if key != "providerRules" {
            return Err(format!("providerConfigRules: 无法识别的字段 {key}"));
        }
    }
    let provider_rules_array = provider_rules_map
        .get("providerRules")
        .and_then(Value::as_array)
        .ok_or_else(|| "缺少必填配置 providerConfigRules.providerRules".to_string())?;
    let mut providers = Vec::with_capacity(provider_rules_array.len());
    let mut seen_ids = std::collections::HashSet::new();
    for item in provider_rules_array {
        let rule = validate_personal_provider_rule(item)?;
        let provider_id = rule_provider_id(&rule)
            .ok_or_else(|| "providerRules.providerId 必须是非空字符串".to_string())?
            .to_string();
        if !seen_ids.insert(provider_id.clone()) {
            return Err(format!("重复 providerId: {provider_id}"));
        }
        providers.push(rule);
    }

    let model_rules_value = config
        .get("modelConfigRules")
        .ok_or_else(|| "缺少必填配置 modelConfigRules".to_string())?;
    let normalized_models = normalize_legacy_manual_rules(model_rules_value);
    validate_personal_model_rules_document(&normalized_models)?;
    let models = ExactModelRules::from_personal_rules_value(&normalized_models)?;

    let default_model_selection = match config.get("defaultModelSelection") {
        None => None,
        Some(value) => Some(ModelSelection::parse_json(value)?),
    };

    Ok(PersonalUpdate {
        providers,
        models,
        provider_order,
        default_model_selection,
    })
}

/// Encodes a personal layer update into the stored file document
/// (upstream `encodeProviderConfigFile`).
pub fn encode_provider_config_file(update: &PersonalUpdate) -> Value {
    let mut config = Map::new();
    if let Some(order) = &update.provider_order {
        config.insert(
            "providerOrder".into(),
            Value::Array(order.iter().cloned().map(Value::String).collect()),
        );
    }
    let provider_rules: Vec<Value> = update
        .providers
        .iter()
        .cloned()
        .map(Value::Object)
        .collect();
    config.insert(
        "providerConfigRules".into(),
        json!({ "providerRules": provider_rules }),
    );
    config.insert(
        "modelConfigRules".into(),
        update.models.to_personal_json_value(),
    );
    if let Some(selection) = &update.default_model_selection {
        if let Ok(value) = serde_json::to_value(selection) {
            config.insert("defaultModelSelection".into(), value);
        }
    }
    json!({
        "schemaVersion": PERSONAL_CONFIG_SCHEMA_VERSION,
        "config": Value::Object(config),
    })
}

/// Re-decodes an encoded document to obtain the canonical update form.
pub fn canonicalize_personal_update(update: &PersonalUpdate) -> Result<PersonalUpdate, String> {
    decode_provider_config_file(&encode_provider_config_file(update))
}

pub fn personal_update_json_string(update: &PersonalUpdate) -> Result<String, String> {
    serde_json::to_string(&encode_provider_config_file(update))
        .map_err(|error| format!("Unable to encode Personal Provider Config: {error}"))
}

pub fn same_personal_config(left: &PersonalUpdate, right: &PersonalUpdate) -> bool {
    encode_provider_config_file(left) == encode_provider_config_file(right)
}

fn content_revision(encoded: &Value) -> String {
    let text = serde_json::to_string(encoded).unwrap_or_default();
    let digest = Sha256::digest(text.as_bytes());
    hex_encode(digest.as_slice())
}

pub fn snapshot_from_update(update: PersonalUpdate) -> PersonalSnapshot {
    let revision = content_revision(&encode_provider_config_file(&update));
    PersonalSnapshot {
        revision,
        providers: update.providers,
        models: update.models,
        provider_order: update.provider_order,
        default_model_selection: update.default_model_selection,
    }
}

// ============================================================================
// Repository
// ============================================================================

#[derive(Debug, Clone)]
pub struct PersonalReadOutcome {
    pub snapshot: PersonalSnapshot,
    pub degraded: bool,
}

fn storage_error_message(error: witcode_storage::error::StorageError) -> String {
    error.to_string()
}

fn read_file_if_exists(path: &Path) -> Result<Option<String>, std::io::Error> {
    match fs::read_to_string(path) {
        Ok(text) => Ok(Some(text)),
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

fn decode_file_text(text: &str) -> Result<(Value, PersonalUpdate), String> {
    let parsed: Value = serde_json::from_str(text)
        .map_err(|error| format!("Provider Config 不是有效 JSON: {error}"))?;
    let update = decode_provider_config_file(&parsed)?;
    Ok((parsed, update))
}

/// Reads and canonicalizes the file while the caller already holds the file lock.
fn read_locked_snapshot(path: &Path) -> Result<PersonalSnapshot, String> {
    let text = read_file_if_exists(path)
        .map_err(|error| format!("无法读取 Personal Provider Config: {error}"))?;
    let Some(text) = text else {
        return Ok(snapshot_from_update(PersonalUpdate::empty()));
    };
    let (parsed, update) = decode_file_text(&text)?;
    let canonical = canonicalize_personal_update(&update)?;
    let encoded = encode_provider_config_file(&canonical);
    if parsed != encoded {
        let pretty = serde_json::to_string_pretty(&encoded)
            .map_err(|error| format!("无法编码 Personal Provider Config: {error}"))?;
        atomic_write_private_text_file(path, &pretty).map_err(storage_error_message)?;
    }
    Ok(snapshot_from_update(canonical))
}

fn empty_degraded_snapshot() -> PersonalSnapshot {
    snapshot_from_update(PersonalUpdate::empty())
}

fn lock_and_read(path: &Path) -> Result<PersonalSnapshot, String> {
    let outer: Result<Result<PersonalSnapshot, String>, witcode_storage::error::StorageError> =
        with_file_lock(path, || Ok(read_locked_snapshot(path)));
    match outer {
        Ok(inner) => inner,
        Err(error) => Err(storage_error_message(error)),
    }
}

/// File-backed personal provider config repository.
pub struct PersonalConfigStore {
    file_path: PathBuf,
    update_lock: tokio::sync::Mutex<()>,
}

impl PersonalConfigStore {
    pub fn new(file_path: impl Into<PathBuf>) -> Self {
        Self {
            file_path: file_path.into(),
            update_lock: tokio::sync::Mutex::new(()),
        }
    }

    pub fn file_path(&self) -> &Path {
        &self.file_path
    }

    /// Synchronous read used by the runtime refresh path. Invalid files are
    /// preserved on disk; the caller receives the degraded empty layer.
    pub fn read_now(&self) -> Result<PersonalReadOutcome, String> {
        let text = match read_file_if_exists(&self.file_path) {
            Ok(Some(text)) => text,
            Ok(None) => {
                return Ok(PersonalReadOutcome {
                    snapshot: snapshot_from_update(PersonalUpdate::empty()),
                    degraded: false,
                });
            }
            Err(error) => {
                tracing::warn!(
                    path = %self.file_path.display(),
                    error = %error,
                    "Personal Provider Config 读取失败，使用内存空 Overlay 降级"
                );
                return Ok(PersonalReadOutcome {
                    snapshot: empty_degraded_snapshot(),
                    degraded: true,
                });
            }
        };
        match decode_file_text(&text) {
            Ok((parsed, update)) => match canonicalize_personal_update(&update) {
                Ok(canonical) => {
                    let encoded = encode_provider_config_file(&canonical);
                    if parsed == encoded {
                        Ok(PersonalReadOutcome {
                            snapshot: snapshot_from_update(canonical),
                            degraded: false,
                        })
                    } else {
                        match lock_and_read(&self.file_path) {
                            Ok(snapshot) => Ok(PersonalReadOutcome {
                                snapshot,
                                degraded: false,
                            }),
                            Err(error) => {
                                tracing::warn!(
                                    path = %self.file_path.display(),
                                    error = %error,
                                    "Personal Provider Config 规范化失败，使用内存空 Overlay 降级"
                                );
                                Ok(PersonalReadOutcome {
                                    snapshot: empty_degraded_snapshot(),
                                    degraded: true,
                                })
                            }
                        }
                    }
                }
                Err(error) => {
                    tracing::warn!(
                        path = %self.file_path.display(),
                        error = %error,
                        "Personal Provider Config 无效，使用内存空 Overlay 降级"
                    );
                    Ok(PersonalReadOutcome {
                        snapshot: empty_degraded_snapshot(),
                        degraded: true,
                    })
                }
            },
            Err(error) => {
                tracing::warn!(
                    path = %self.file_path.display(),
                    error = %error,
                    "Personal Provider Config 无效，使用内存空 Overlay 降级"
                );
                Ok(PersonalReadOutcome {
                    snapshot: empty_degraded_snapshot(),
                    degraded: true,
                })
            }
        }
    }

    /// Runs a locked read-modify-write transaction. The transform returns
    /// `(None, value)` to skip writing (mirrors upstream no-op reads such as
    /// renaming a model to its current id).
    pub async fn update<T, F>(&self, transform: F) -> Result<(PersonalSnapshot, T, bool), String>
    where
        T: Send,
        F: FnOnce(&PersonalSnapshot) -> Result<(Option<PersonalUpdate>, T), String> + Send,
    {
        let _guard = self.update_lock.lock().await;
        let path = self.file_path.clone();
        let lock_path = path.clone();
        let mut transform = Some(transform);
        let outer: Result<
            Result<(PersonalSnapshot, T, bool), String>,
            witcode_storage::error::StorageError,
        > = with_file_lock(&lock_path, move || {
            let current = match read_locked_snapshot(&path) {
                Ok(snapshot) => snapshot,
                Err(error) => return Ok(Err(error)),
            };
            let transform = match transform.take() {
                Some(transform) => transform,
                None => return Ok(Err("Personal Provider Config 更新事务已执行".to_string())),
            };
            let (update, value) = match transform(&current) {
                Ok(result) => result,
                Err(error) => return Ok(Err(error)),
            };
            let Some(update) = update else {
                return Ok(Ok((current, value, false)));
            };
            let canonical = match canonicalize_personal_update(&update) {
                Ok(canonical) => canonical,
                Err(error) => return Ok(Err(error)),
            };
            let encoded = encode_provider_config_file(&canonical);
            let pretty = match serde_json::to_string_pretty(&encoded) {
                Ok(pretty) => pretty,
                Err(error) => {
                    return Ok(Err(format!("无法编码 Personal Provider Config: {error}")));
                }
            };
            if let Err(error) = atomic_write_private_text_file(&path, &pretty) {
                return Ok(Err(format!(
                    "无法写入 Personal Provider Config: {}",
                    storage_error_message(error)
                )));
            }
            Ok(Ok((snapshot_from_update(canonical), value, true)))
        });
        match outer {
            Ok(inner) => inner,
            Err(error) => Err(storage_error_message(error)),
        }
    }
}

impl std::fmt::Debug for PersonalConfigStore {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("PersonalConfigStore")
            .field("file_path", &self.file_path)
            .finish()
    }
}
