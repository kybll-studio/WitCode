//! `provider-provisioning-target`: applies provisioning envelopes to the
//! target environment stores (settings, OAuth credentials, personal provider
//! config) with CAS checks and best-effort whole-group rollback.
//!
//! Ported from upstream `providerProvisioningTarget.ts` and
//! `shared/src/provider-provisioning.ts`.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};
use uuid::Uuid;
use witcode_provider::ModelSelection;
use witcode_settings::SettingService;
use witcode_storage::atomic_file::{
    acquire_file_lock, atomic_write_private_text_file, FileLockOptions,
};
use witcode_storage::credentials::{CredentialStore, OAUTH_SESSION_REVISION_KEY};
use witcode_storage::hex::encode as hex_encode;
use witcode_storage::paths::WitcodePaths;

use crate::json_config::JsonMap;
use crate::personal_config::{
    decode_provider_config_file, encode_provider_config_file, same_personal_config,
    PersonalSnapshot, PersonalUpdate, PERSONAL_CONFIG_SCHEMA_VERSION,
};
use crate::runtime::ProviderRuntime;

const PROVISIONING_SCHEMA_VERSION: u64 = 1;
const STATE_RECORD_SCHEMA_VERSION: u64 = 1;
const MAX_PROVISIONING_CREDENTIALS: usize = 256;
const LEGACY_OAUTH_CREDENTIAL_KEYS: [&str; 8] = [
    "oauth:active_provider",
    "oauth:zai:access_token",
    "oauth:zai:refresh_token",
    "oauth:zai:user_info",
    "oauth:bigmodel:access_token",
    "oauth:bigmodel:refresh_token",
    "oauth:bigmodel:user_info",
    "witcodejwt",
];
const PROVIDER_PROVISIONING_OAUTH_CREDENTIAL_KEYS: [&str; 13] = [
    "oauth:active_provider",
    "oauth:zai:access_token",
    "oauth:zai:refresh_token",
    "oauth:zai:user_info",
    "oauth:bigmodel:access_token",
    "oauth:bigmodel:refresh_token",
    "oauth:bigmodel:user_info",
    "witcodejwt",
    "oauth:session_revision",
    "oauth:linked_bigmodel",
    "oauth:zai_cn:access_token",
    "oauth:zai_cn:refresh_token",
    "oauth:zai_cn:user_info",
];

const PROVISIONING_ERROR_CODES: [&str; 9] = [
    "source-read-failed",
    "target-call-failed",
    "target-write-failed",
    "target-refresh-failed",
    "target-commit-failed",
    "target-apply-failed",
    "capability-unavailable",
    "session-unavailable",
    "host-execution-failed",
];

const PROVISIONING_RESULT_STATUSES: [&str; 5] = [
    "applied",
    "already-applied",
    "unsupported",
    "failed",
    "rollback_failed",
];

/// Future returned by an injected account-provider refresh hook.
pub type AccountRefreshFuture = Pin<Box<dyn Future<Output = Result<(), String>> + Send>>;
/// Account provider refresh hook (`accountProviderSource.refresh`).
pub type AccountRefreshFn = Arc<dyn Fn(&str) -> AccountRefreshFuture + Send + Sync>;

// ============================================================================
// Envelope parsing / validation
// ============================================================================

#[derive(Debug, Clone)]
struct ParsedCredential {
    scope: String,
    key: String,
    value: String,
}

#[derive(Debug, Clone, PartialEq)]
struct ParsedAccountSettings {
    provider_family_domain: Option<String>,
    provider_family_connection_selections: JsonMap,
}

#[derive(Debug, Clone)]
struct ParsedEnvelope {
    schema_version: u8,
    sync_id: String,
    personal_config: JsonMap,
    account_settings: ParsedAccountSettings,
    credentials: Vec<ParsedCredential>,
}

fn ensure_object<'a>(value: &'a Value, ctx: &str) -> Result<&'a Map<String, Value>, String> {
    value.as_object().ok_or_else(|| format!("{ctx} 必须是对象"))
}

fn require_field<'a>(
    object: &'a Map<String, Value>,
    key: &str,
    ctx: &str,
) -> Result<&'a Value, String> {
    object
        .get(key)
        .ok_or_else(|| format!("{ctx} 缺少必填字段 {key}"))
}

fn reject_unknown_keys(
    object: &Map<String, Value>,
    allowed: &[&str],
    ctx: &str,
) -> Result<(), String> {
    for key in object.keys() {
        if !allowed.contains(&key.as_str()) {
            return Err(format!("{ctx} 包含无法识别的字段 {key}"));
        }
    }
    Ok(())
}

fn non_empty_trimmed(value: &Value, ctx: &str) -> Result<String, String> {
    match value {
        Value::String(text) => {
            let trimmed = text.trim();
            if trimmed.is_empty() {
                Err(format!("{ctx} 不能为空"))
            } else {
                Ok(trimmed.to_string())
            }
        }
        _ => Err(format!("{ctx} 必须是字符串")),
    }
}

fn parse_personal_config_envelope(value: &Value) -> Result<JsonMap, String> {
    let ctx = "personalConfig";
    let object = ensure_object(value, ctx)?;
    reject_unknown_keys(
        object,
        &[
            "providerConfigRules",
            "modelConfigRules",
            "providerOrder",
            "defaultModelSelection",
        ],
        ctx,
    )?;
    let provider_config_rules = ensure_object(
        require_field(object, "providerConfigRules", ctx)?,
        "personalConfig.providerConfigRules",
    )?;
    reject_unknown_keys(
        provider_config_rules,
        &["providerRules"],
        "personalConfig.providerConfigRules",
    )?;
    let provider_rules = require_field(
        provider_config_rules,
        "providerRules",
        "personalConfig.providerConfigRules",
    )?;
    if !provider_rules.is_array() {
        return Err("personalConfig.providerConfigRules.providerRules 必须是数组".to_string());
    }
    let model_config_rules = ensure_object(
        require_field(object, "modelConfigRules", ctx)?,
        "personalConfig.modelConfigRules",
    )?;
    reject_unknown_keys(
        model_config_rules,
        &["providerModelRules", "manualProviderModelRules"],
        "personalConfig.modelConfigRules",
    )?;
    let provider_model_rules = require_field(
        model_config_rules,
        "providerModelRules",
        "personalConfig.modelConfigRules",
    )?;
    if !provider_model_rules.is_array() {
        return Err("personalConfig.modelConfigRules.providerModelRules 必须是数组".to_string());
    }
    let manual_provider_model_rules = require_field(
        model_config_rules,
        "manualProviderModelRules",
        "personalConfig.modelConfigRules",
    )?;
    if !manual_provider_model_rules.is_array() {
        return Err(
            "personalConfig.modelConfigRules.manualProviderModelRules 必须是数组".to_string(),
        );
    }
    let mut out = Map::new();
    out.insert(
        "providerConfigRules".into(),
        json!({ "providerRules": provider_rules.clone() }),
    );
    out.insert(
        "modelConfigRules".into(),
        json!({
            "providerModelRules": provider_model_rules.clone(),
            "manualProviderModelRules": manual_provider_model_rules.clone(),
        }),
    );
    if let Some(provider_order) = object.get("providerOrder") {
        let items = provider_order
            .as_array()
            .ok_or_else(|| "personalConfig.providerOrder 必须是数组".to_string())?;
        let mut normalized = Vec::with_capacity(items.len());
        for item in items {
            normalized.push(Value::String(non_empty_trimmed(
                item,
                "personalConfig.providerOrder[]",
            )?));
        }
        out.insert("providerOrder".into(), Value::Array(normalized));
    }
    if let Some(default_selection) = object.get("defaultModelSelection") {
        let parsed = ModelSelection::parse_json(default_selection)
            .map_err(|error| format!("personalConfig.defaultModelSelection 无效: {error}"))?;
        let value = serde_json::to_value(parsed)
            .map_err(|error| format!("personalConfig.defaultModelSelection 编码失败: {error}"))?;
        out.insert("defaultModelSelection".into(), value);
    }
    Ok(out)
}

fn parse_connection_selection(value: &Value, ctx: &str) -> Result<Value, String> {
    let object = ensure_object(value, ctx)?;
    let kind = require_field(object, "kind", ctx)?
        .as_str()
        .ok_or_else(|| format!("{ctx}.kind 必须是字符串"))?;
    match kind {
        "start-plan" | "individual-coding-plan" => {
            reject_unknown_keys(object, &["kind"], ctx)?;
            Ok(json!({ "kind": kind }))
        }
        "team-coding-plan" => {
            reject_unknown_keys(
                object,
                &["kind", "productId", "organizationId", "projectId"],
                ctx,
            )?;
            let product_id = non_empty_trimmed(
                require_field(object, "productId", ctx)?,
                &format!("{ctx}.productId"),
            )?;
            let organization_id = non_empty_trimmed(
                require_field(object, "organizationId", ctx)?,
                &format!("{ctx}.organizationId"),
            )?;
            let project_id = non_empty_trimmed(
                require_field(object, "projectId", ctx)?,
                &format!("{ctx}.projectId"),
            )?;
            Ok(json!({
                "kind": "team-coding-plan",
                "productId": product_id,
                "organizationId": organization_id,
                "projectId": project_id,
            }))
        }
        other => Err(format!("{ctx}.kind 无效: {other}")),
    }
}

fn parse_account_settings(value: &Value) -> Result<ParsedAccountSettings, String> {
    let ctx = "accountSettings";
    let object = ensure_object(value, ctx)?;
    reject_unknown_keys(
        object,
        &["providerFamilyDomain", "providerFamilyConnectionSelections"],
        ctx,
    )?;
    let provider_family_domain = match require_field(object, "providerFamilyDomain", ctx)? {
        Value::Null => None,
        Value::String(domain) if domain == "zai" || domain == "bigmodel" => Some(domain.clone()),
        _ => {
            return Err(
                "accountSettings.providerFamilyDomain 必须是 zai、bigmodel 或 null".to_string(),
            )
        }
    };
    let selections_value = require_field(object, "providerFamilyConnectionSelections", ctx)?;
    let selections_object = ensure_object(
        selections_value,
        "accountSettings.providerFamilyConnectionSelections",
    )?;
    let mut selections = Map::new();
    for family in ["zai", "bigmodel"] {
        if let Some(selection) = selections_object.get(family) {
            selections.insert(
                family.to_string(),
                parse_connection_selection(
                    selection,
                    &format!("accountSettings.providerFamilyConnectionSelections.{family}"),
                )?,
            );
        }
    }
    Ok(ParsedAccountSettings {
        provider_family_domain,
        provider_family_connection_selections: selections,
    })
}

fn parse_credentials(value: &Value) -> Result<Vec<ParsedCredential>, String> {
    let items = value
        .as_array()
        .ok_or_else(|| "credentials 必须是数组".to_string())?;
    if items.len() > MAX_PROVISIONING_CREDENTIALS {
        return Err(format!(
            "credentials 最多允许 {MAX_PROVISIONING_CREDENTIALS} 项"
        ));
    }
    let mut credentials = Vec::with_capacity(items.len());
    for (index, item) in items.iter().enumerate() {
        let ctx = format!("credentials[{index}]");
        let object = ensure_object(item, &ctx)?;
        reject_unknown_keys(object, &["scope", "key", "value"], &ctx)?;
        let scope = match require_field(object, "scope", &ctx)? {
            Value::String(scope) if scope == "oauth-session" || scope == "account-provider" => {
                scope.clone()
            }
            _ => {
                return Err(format!(
                    "{ctx}.scope 必须是 oauth-session 或 account-provider"
                ))
            }
        };
        let key = non_empty_trimmed(require_field(object, "key", &ctx)?, &format!("{ctx}.key"))?;
        let value = match require_field(object, "value", &ctx)? {
            Value::String(text) => text.clone(),
            _ => return Err(format!("{ctx}.value 必须是字符串")),
        };
        credentials.push(ParsedCredential { scope, key, value });
    }
    Ok(credentials)
}

fn parse_envelope(input: &Value) -> Result<ParsedEnvelope, String> {
    let object = ensure_object(input, "Provisioning envelope")?;
    reject_unknown_keys(
        object,
        &[
            "schemaVersion",
            "syncId",
            "personalConfig",
            "accountSettings",
            "credentials",
        ],
        "Provisioning envelope",
    )?;
    let schema_version = match require_field(object, "schemaVersion", "Provisioning envelope")? {
        Value::Number(number) => match number.as_u64() {
            Some(1) => 1u8,
            Some(2) => 2u8,
            Some(3) => 3u8,
            _ => return Err("schemaVersion 必须是 1、2 或 3".to_string()),
        },
        _ => return Err("schemaVersion 必须是 1、2 或 3".to_string()),
    };
    let sync_id = non_empty_trimmed(
        require_field(object, "syncId", "Provisioning envelope")?,
        "syncId",
    )?;
    let personal_config = parse_personal_config_envelope(require_field(
        object,
        "personalConfig",
        "Provisioning envelope",
    )?)?;
    let account_settings = parse_account_settings(require_field(
        object,
        "accountSettings",
        "Provisioning envelope",
    )?)?;
    let credentials = parse_credentials(require_field(
        object,
        "credentials",
        "Provisioning envelope",
    )?)?;
    if schema_version != 1
        && credentials
            .iter()
            .any(|credential| credential.scope != "oauth-session")
    {
        return Err("Provisioning v2/v3 only accepts OAuth credentials".to_string());
    }
    Ok(ParsedEnvelope {
        schema_version,
        sync_id,
        personal_config,
        account_settings,
        credentials,
    })
}

// ============================================================================
// State file + result schema
// ============================================================================

#[derive(Debug, Clone)]
struct StateRecord {
    sync_id: String,
    result: Value,
}

#[derive(Debug, Clone)]
struct StateFile {
    records: Vec<StateRecord>,
}

fn json_nonneg_int(value: &Value) -> Option<u64> {
    match value {
        Value::Number(number) => {
            if let Some(integer) = number.as_u64() {
                Some(integer)
            } else if let Some(integer) = number.as_i64() {
                if integer >= 0 {
                    Some(integer as u64)
                } else {
                    None
                }
            } else {
                let float = number.as_f64()?;
                if float.is_finite()
                    && float >= 0.0
                    && float.fract() == 0.0
                    && float <= u64::MAX as f64
                {
                    Some(float as u64)
                } else {
                    None
                }
            }
        }
        _ => None,
    }
}

fn validate_state_result(value: &Value) -> Option<Value> {
    let object = value.as_object()?;
    reject_unknown_keys(
        object,
        &[
            "syncId",
            "status",
            "personalProviderCount",
            "credentialCount",
            "configRevision",
            "errorMessage",
            "errorCode",
            "rolledBack",
        ],
        "result",
    )
    .ok()?;
    let sync_id = match object.get("syncId")? {
        Value::String(text) => {
            let trimmed = text.trim();
            if trimmed.is_empty() {
                return None;
            }
            trimmed.to_string()
        }
        _ => return None,
    };
    let status = object.get("status")?.as_str()?;
    if !PROVISIONING_RESULT_STATUSES.contains(&status) {
        return None;
    }
    let personal_provider_count = json_nonneg_int(object.get("personalProviderCount")?)?;
    let credential_count = json_nonneg_int(object.get("credentialCount")?)?;
    let rolled_back = object.get("rolledBack")?.as_bool()?;
    let mut out = Map::new();
    out.insert("syncId".into(), Value::String(sync_id));
    out.insert("status".into(), Value::String(status.to_string()));
    out.insert(
        "personalProviderCount".into(),
        Value::Number(serde_json::Number::from(personal_provider_count)),
    );
    out.insert(
        "credentialCount".into(),
        Value::Number(serde_json::Number::from(credential_count)),
    );
    if let Some(config_revision) = object.get("configRevision") {
        let text = config_revision.as_str()?;
        let trimmed = text.trim();
        if trimmed.is_empty() {
            return None;
        }
        out.insert("configRevision".into(), Value::String(trimmed.to_string()));
    }
    if let Some(error_message) = object.get("errorMessage") {
        out.insert(
            "errorMessage".into(),
            Value::String(error_message.as_str()?.to_string()),
        );
    }
    if let Some(error_code) = object.get("errorCode") {
        let code = error_code.as_str()?;
        if !PROVISIONING_ERROR_CODES.contains(&code) {
            return None;
        }
        out.insert("errorCode".into(), Value::String(code.to_string()));
    }
    out.insert("rolledBack".into(), Value::Bool(rolled_back));
    Some(Value::Object(out))
}

fn parse_state_record(value: &Value) -> Option<StateRecord> {
    let object = value.as_object()?;
    let sync_id = object.get("syncId")?.as_str()?;
    if sync_id.trim().is_empty() {
        return None;
    }
    let result = validate_state_result(object.get("result")?)?;
    Some(StateRecord {
        sync_id: sync_id.to_string(),
        result,
    })
}

fn is_js_truthy(value: &Value) -> bool {
    match value {
        Value::Null => false,
        Value::Bool(inner) => *inner,
        Value::Number(number) => number
            .as_f64()
            .map(|float| float != 0.0 && !float.is_nan())
            .unwrap_or(false),
        Value::String(text) => !text.is_empty(),
        Value::Array(_) | Value::Object(_) => true,
    }
}

fn read_state_file(path: &Path) -> Option<StateFile> {
    let text = std::fs::read_to_string(path).ok()?;
    let parsed: Value = serde_json::from_str(&text).ok()?;
    let object = parsed.as_object()?;
    if json_nonneg_int(object.get("schemaVersion")?)? != PROVISIONING_SCHEMA_VERSION {
        return None;
    }
    let records = if let Some(Value::Array(items)) = object.get("records") {
        items.iter().filter_map(parse_state_record).collect()
    } else {
        let legacy_record = match (object.get("syncId"), object.get("result")) {
            (Some(sync_id), Some(result)) if is_js_truthy(sync_id) && is_js_truthy(result) => {
                Some(json!({ "syncId": sync_id, "result": result }))
            }
            _ => None,
        };
        legacy_record
            .as_ref()
            .and_then(parse_state_record)
            .into_iter()
            .collect()
    };
    Some(StateFile { records })
}

fn append_state_record(previous: Option<&StateFile>, result: &Value) -> Result<Value, String> {
    let sync_id = result
        .get("syncId")
        .and_then(Value::as_str)
        .ok_or_else(|| "Provisioning result 缺少 syncId".to_string())?
        .to_string();
    let mut records: Vec<StateRecord> = previous
        .map(|state| {
            state
                .records
                .iter()
                .filter(|record| record.sync_id != sync_id)
                .cloned()
                .collect()
        })
        .unwrap_or_default();
    records.push(StateRecord {
        sync_id,
        result: result.clone(),
    });
    let records_json: Vec<Value> = records
        .into_iter()
        .map(|record| json!({ "syncId": record.sync_id, "result": record.result }))
        .collect();
    Ok(json!({
        "schemaVersion": STATE_RECORD_SCHEMA_VERSION,
        "records": records_json,
    }))
}

// ============================================================================
// Credential allowlist
// ============================================================================

fn is_account_credential_key(key: &str) -> bool {
    if key.trim() != key {
        return false;
    }
    let Some(rest) = key.strip_prefix("account-provider:") else {
        return false;
    };
    let Some(middle) = rest.strip_suffix(":api-key") else {
        return false;
    };
    !middle.is_empty() && !middle.contains('\n')
}

fn validate_credential_entries(envelope: &ParsedEnvelope) -> Result<(), String> {
    let mut seen: HashSet<&str> = HashSet::new();
    let oauth_keys: &[&str] = if envelope.schema_version == 3 {
        &PROVIDER_PROVISIONING_OAUTH_CREDENTIAL_KEYS
    } else {
        &LEGACY_OAUTH_CREDENTIAL_KEYS
    };
    for entry in &envelope.credentials {
        if !seen.insert(entry.key.as_str()) {
            return Err(format!("重复 Provisioning Credential key: {}", entry.key));
        }
        let allowed = (entry.scope == "oauth-session" && oauth_keys.contains(&entry.key.as_str()))
            || (entry.scope == "account-provider" && is_account_credential_key(&entry.key));
        if !allowed {
            return Err(format!("不允许同步的 Credential key: {}", entry.key));
        }
    }
    Ok(())
}

// ============================================================================
// Before-state helpers
// ============================================================================

fn now_millis() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as i64
}

fn settings_domain(settings: &Map<String, Value>) -> Option<String> {
    settings
        .get("providerFamilyDomain")
        .and_then(Value::as_str)
        .map(str::to_string)
}

fn settings_selections(settings: &Map<String, Value>) -> Map<String, Value> {
    settings
        .get("providerFamilyConnectionSelections")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default()
}

fn settings_updated_at(settings: &Map<String, Value>) -> i64 {
    settings
        .get("providerFamilyDomainUpdatedAt")
        .and_then(|value| {
            value
                .as_i64()
                .or_else(|| value.as_u64().and_then(|inner| i64::try_from(inner).ok()))
        })
        .unwrap_or(0)
}

fn provisioning_account_settings_value(settings: &Map<String, Value>) -> Value {
    json!({
        "providerFamilyDomain": settings_domain(settings).map(Value::String).unwrap_or(Value::Null),
        "providerFamilyConnectionSelections": Value::Object(settings_selections(settings)),
    })
}

fn parsed_account_settings_value(settings: &ParsedAccountSettings) -> Value {
    json!({
        "providerFamilyDomain": settings.provider_family_domain.clone().map(Value::String).unwrap_or(Value::Null),
        "providerFamilyConnectionSelections": Value::Object(settings.provider_family_connection_selections.clone()),
    })
}

fn same_account_settings(current: &Map<String, Value>, expected: &ParsedAccountSettings) -> bool {
    provisioning_account_settings_value(current) == parsed_account_settings_value(expected)
}

fn expected_account_settings_for_update(settings: &Map<String, Value>) -> Value {
    let mut expected = Map::new();
    if let Some(domain) = settings_domain(settings) {
        if !domain.is_empty() {
            expected.insert("providerFamilyDomain".into(), Value::String(domain));
        }
    }
    expected.insert(
        "providerFamilyConnectionSelections".into(),
        Value::Object(settings_selections(settings)),
    );
    expected.insert(
        "providerFamilyDomainUpdatedAt".into(),
        Value::Number(serde_json::Number::from(settings_updated_at(settings))),
    );
    Value::Object(expected)
}

fn expected_account_settings_for_rollback(current: &Map<String, Value>, version: i64) -> Value {
    let mut expected = Map::new();
    if let Some(domain) = settings_domain(current) {
        if !domain.is_empty() {
            expected.insert("providerFamilyDomain".into(), Value::String(domain));
        }
    }
    expected.insert(
        "providerFamilyConnectionSelections".into(),
        Value::Object(settings_selections(current)),
    );
    expected.insert(
        "providerFamilyDomainUpdatedAt".into(),
        Value::Number(serde_json::Number::from(version)),
    );
    Value::Object(expected)
}

fn settings_patch_for_account_settings(
    account_settings: &ParsedAccountSettings,
    version: i64,
) -> Value {
    json!({
        "providerFamilyDomainUpdatedAt": version,
        // Empty string is the shared settings sentinel that removes `providerFamilyDomain`.
        "providerFamilyDomain": account_settings
            .provider_family_domain
            .clone()
            .unwrap_or_default(),
        "providerFamilyConnectionSelections": Value::Object(
            account_settings.provider_family_connection_selections.clone(),
        ),
    })
}

fn read_provisionable_personal_config(
    runtime: &ProviderRuntime,
) -> Result<PersonalSnapshot, String> {
    let path = runtime.personal_config_file_path();
    let sync_error = || format!("本地 Personal Provider Config 无法同步: {}", path.display());
    let outcome = runtime
        .read_personal_snapshot_now()
        .map_err(|_| sync_error())?;
    let personal = outcome.snapshot;
    match std::fs::read_to_string(path) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            if personal.is_provisionably_empty() {
                Ok(personal)
            } else {
                Err(sync_error())
            }
        }
        Err(_) => Err(sync_error()),
        Ok(raw) => {
            let parsed: Value = serde_json::from_str(&raw).map_err(|_| sync_error())?;
            let decoded = decode_provider_config_file(&parsed).map_err(|_| sync_error())?;
            let encoded = encode_provider_config_file(&decoded);
            let text = serde_json::to_string(&encoded).map_err(|_| sync_error())?;
            let digest = Sha256::digest(text.as_bytes());
            let actual_revision = hex_encode(digest.as_slice());
            if actual_revision != personal.revision {
                return Err(sync_error());
            }
            Ok(personal)
        }
    }
}

// ============================================================================
// Service
// ============================================================================

struct AppliedState {
    settings: bool,
    settings_expected: ParsedAccountSettings,
    settings_version: i64,
    credentials: Option<BTreeMap<String, Option<String>>>,
    personal_config: bool,
    personal_config_expected: Option<PersonalUpdate>,
}

struct BeforeState {
    personal: PersonalUpdate,
    settings: Map<String, Value>,
    credentials: BTreeMap<String, Option<String>>,
}

/// `provider-provisioning-target` service.
pub struct ProviderProvisioningTargetService {
    runtime: Arc<ProviderRuntime>,
    setting_service: Arc<SettingService>,
    credential_store: CredentialStore,
    state_file_path: PathBuf,
    account_refresh: Option<AccountRefreshFn>,
}

impl std::fmt::Debug for ProviderProvisioningTargetService {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("ProviderProvisioningTargetService")
            .field("state_file_path", &self.state_file_path)
            .finish()
    }
}

impl ProviderProvisioningTargetService {
    /// Creates a target service sharing the given runtime's paths.
    pub fn new(
        runtime: Arc<ProviderRuntime>,
        setting_service: Arc<SettingService>,
        credential_store: CredentialStore,
    ) -> Self {
        let state_file_path = runtime
            .paths()
            .runtime_provider_dir()
            .join("provisioning.json");
        Self {
            runtime,
            setting_service,
            credential_store,
            state_file_path,
            account_refresh: None,
        }
    }

    /// Convenience constructor creating a dedicated runtime from `paths`.
    pub fn from_paths(
        paths: WitcodePaths,
        setting_service: Arc<SettingService>,
        credential_store: CredentialStore,
    ) -> Result<Self, String> {
        let runtime = ProviderRuntime::new(paths)?;
        Ok(Self::new(runtime, setting_service, credential_store))
    }

    pub fn with_state_file_path(mut self, path: impl Into<PathBuf>) -> Self {
        self.state_file_path = path.into();
        self
    }

    pub fn with_account_refresh(mut self, refresh: AccountRefreshFn) -> Self {
        self.account_refresh = Some(refresh);
        self
    }

    pub fn runtime(&self) -> &Arc<ProviderRuntime> {
        &self.runtime
    }

    pub fn state_file_path(&self) -> &Path {
        &self.state_file_path
    }

    async fn refresh_domain(&self, reason: &str) -> Result<(), String> {
        if let Some(refresh) = &self.account_refresh {
            refresh(reason).await?;
        }
        self.runtime.refresh_after_external_write(reason).await?;
        Ok(())
    }

    async fn rollback(&self, before: &BeforeState, applied: &AppliedState) -> Result<(), String> {
        let mut errors: Vec<String> = Vec::new();
        if applied.personal_config {
            let before_personal = before.personal.clone();
            let applied_personal = applied.personal_config_expected.clone();
            let result = self
                .runtime
                .personal_update(move |current| {
                    let current_update = current.to_update();
                    if same_personal_config(&current_update, &before_personal) {
                        return Ok((None, ()));
                    }
                    let Some(applied_personal) = applied_personal.as_ref() else {
                        return Err(
                            "Personal Provider Config 在同步期间被其它操作修改，跳过回滚"
                                .to_string(),
                        );
                    };
                    if !same_personal_config(&current_update, applied_personal) {
                        return Err(
                            "Personal Provider Config 在同步期间被其它操作修改，跳过回滚"
                                .to_string(),
                        );
                    }
                    Ok((Some(before_personal.clone()), ()))
                })
                .await;
            if let Err(error) = result {
                errors.push(error);
            }
        }
        if let Some(applied_credentials) = &applied.credentials {
            let keys: Vec<&str> = before.credentials.keys().map(String::as_str).collect();
            match self.credential_store.load_many(&keys) {
                Err(error) => errors.push(error.to_string()),
                Ok(current) => {
                    let same = before
                        .credentials
                        .iter()
                        .all(|(key, value)| current.get(key) == Some(value));
                    if !same {
                        let mut changes = before.credentials.clone();
                        changes.insert(
                            OAUTH_SESSION_REVISION_KEY.to_string(),
                            Some(Uuid::new_v4().to_string()),
                        );
                        match self
                            .credential_store
                            .update_many(&changes, Some(applied_credentials))
                        {
                            Err(error) => errors.push(error.to_string()),
                            Ok(false) => errors.push(
                                "OAuth 会话在同步期间被其它操作修改，跳过整组回滚".to_string(),
                            ),
                            Ok(true) => {}
                        }
                    }
                }
            }
        }
        if applied.settings {
            match self.setting_service.get().await {
                Err(error) => errors.push(error.to_string()),
                Ok(current) => {
                    let previous_value = provisioning_account_settings_value(&before.settings);
                    let current_value = provisioning_account_settings_value(&current);
                    if current_value == previous_value {
                        // Nothing to roll back for settings.
                    } else if !same_account_settings(&current, &applied.settings_expected)
                        || settings_updated_at(&current) != applied.settings_version
                    {
                        errors.push(
                            "Account Settings 在同步期间被其它操作修改，跳过回滚".to_string(),
                        );
                    } else {
                        let patch = json!({
                            "providerFamilyDomain": settings_domain(&before.settings).unwrap_or_default(),
                            "providerFamilyConnectionSelections": Value::Object(
                                settings_selections(&before.settings)
                            ),
                        });
                        let expected = expected_account_settings_for_rollback(
                            &current,
                            applied.settings_version,
                        );
                        if let Err(error) =
                            self.setting_service.update(&patch, Some(&expected)).await
                        {
                            errors.push(error.to_string());
                        }
                    }
                }
            }
        }
        if !errors.is_empty() {
            return Err(errors.join("；"));
        }
        self.refresh_domain("provider-provisioning-rollback").await
    }

    /// Applies a provisioning envelope. Returns the `ProviderProvisioningResult`
    /// JSON object (`applied` / `already-applied` / `failed` / `rollback_failed`)
    /// or an RPC error for envelope/validation/capture failures that happen
    /// before any write.
    pub async fn apply(&self, input: &Value) -> Result<Value, String> {
        let envelope = parse_envelope(input)?;
        let _state_lock = acquire_file_lock(&self.state_file_path, &FileLockOptions::default())
            .map_err(|error| error.to_string())?;
        let previous_state = read_state_file(&self.state_file_path);
        if let Some(previous) = previous_state.as_ref().and_then(|state| {
            state
                .records
                .iter()
                .find(|record| record.sync_id == envelope.sync_id)
        }) {
            if let Value::Object(mut result) = previous.result.clone() {
                result.insert("status".into(), Value::String("already-applied".into()));
                return Ok(Value::Object(result));
            }
        }
        validate_credential_entries(&envelope)?;
        let oauth_credentials: Vec<&ParsedCredential> = envelope
            .credentials
            .iter()
            .filter(|entry| entry.scope == "oauth-session")
            .collect();

        self.runtime
            .ensure_started()
            .await
            .map_err(|error| error.to_string())?;
        let before_personal = read_provisionable_personal_config(&self.runtime)?;
        let before_settings = self
            .setting_service
            .get()
            .await
            .map_err(|error| error.to_string())?;
        let credential_keys: Vec<&str> = PROVIDER_PROVISIONING_OAUTH_CREDENTIAL_KEYS.to_vec();
        let before_credentials = self
            .credential_store
            .load_many(&credential_keys)
            .map_err(|error| error.to_string())?;
        let personal_update = decode_provider_config_file(&json!({
            "schemaVersion": PERSONAL_CONFIG_SCHEMA_VERSION,
            "config": Value::Object(envelope.personal_config.clone()),
        }))?;
        let before = BeforeState {
            personal: before_personal.to_update(),
            settings: before_settings,
            credentials: before_credentials,
        };
        let settings_version = std::cmp::max(
            now_millis(),
            settings_updated_at(&before.settings).saturating_add(1),
        );
        let mut applied = AppliedState {
            settings: false,
            settings_expected: envelope.account_settings.clone(),
            settings_version,
            credentials: None,
            personal_config: false,
            personal_config_expected: Some(personal_update.clone()),
        };
        let mut error_code = "target-write-failed".to_string();
        let personal_provider_count = personal_update.providers.len();
        let credential_count = oauth_credentials.len();

        let attempt: Result<Value, String> = async {
            // 1. Settings CAS write.
            applied.settings = true;
            let patch = settings_patch_for_account_settings(
                &envelope.account_settings,
                applied.settings_version,
            );
            let expected = expected_account_settings_for_update(&before.settings);
            self.setting_service
                .update(&patch, Some(&expected))
                .await
                .map_err(|error| error.to_string())?;

            // 2. OAuth credential group CAS write.
            let incoming: HashMap<&str, &str> = oauth_credentials
                .iter()
                .map(|entry| (entry.key.as_str(), entry.value.as_str()))
                .collect();
            let mut changes: BTreeMap<String, Option<String>> = BTreeMap::new();
            for key in before.credentials.keys() {
                changes.insert(
                    key.clone(),
                    incoming.get(key.as_str()).map(|value| (*value).to_string()),
                );
            }
            changes.insert(
                OAUTH_SESSION_REVISION_KEY.to_string(),
                Some(Uuid::new_v4().to_string()),
            );
            applied.credentials = Some(changes.clone());
            let committed = self
                .credential_store
                .update_many(&changes, Some(&before.credentials))
                .map_err(|error| error.to_string())?;
            if !committed {
                return Err("OAuth 会话在同步期间被其它操作修改".to_string());
            }
            // The Rust credential store rotates the session revision internally;
            // record the value actually persisted so rollback CAS matches it.
            let persisted_revision = self
                .credential_store
                .load(OAUTH_SESSION_REVISION_KEY)
                .map_err(|error| error.to_string())?;
            if let (Some(persisted_revision), Some(applied_credentials)) =
                (persisted_revision, applied.credentials.as_mut())
            {
                applied_credentials.insert(
                    OAUTH_SESSION_REVISION_KEY.to_string(),
                    Some(persisted_revision),
                );
            }

            // 3. Personal provider config CAS write.
            applied.personal_config = true;
            let expected_before = before.personal.clone();
            let next_update = personal_update.clone();
            let (_, (), _) = self
                .runtime
                .personal_update(move |current| {
                    if !same_personal_config(&current.to_update(), &expected_before) {
                        return Err("Personal Provider Config 在同步期间被其它操作修改".to_string());
                    }
                    Ok((Some(next_update.clone()), ()))
                })
                .await?;

            // 4. Refresh stage.
            error_code = "target-refresh-failed".to_string();
            if let Some(refresh) = &self.account_refresh {
                refresh("provider-provisioning").await?;
            }
            let snapshot = self
                .runtime
                .refresh_after_external_write("provider-provisioning")
                .await?;
            let result = json!({
                "syncId": envelope.sync_id,
                "status": "applied",
                "personalProviderCount": personal_provider_count,
                "credentialCount": credential_count,
                "configRevision": snapshot.source_config_revision,
                "rolledBack": false,
            });

            // 5. Commit stage: append the idempotency record.
            error_code = "target-commit-failed".to_string();
            let next_state = append_state_record(previous_state.as_ref(), &result)?;
            let pretty = serde_json::to_string_pretty(&next_state)
                .map_err(|error| format!("无法编码 Provisioning 状态: {error}"))?;
            atomic_write_private_text_file(&self.state_file_path, &format!("{pretty}\n"))
                .map_err(|error| error.to_string())?;
            Ok(result)
        }
        .await;

        match attempt {
            Ok(result) => Ok(result),
            Err(error_message) => {
                let rollback_error = self.rollback(&before, &applied).await;
                match rollback_error {
                    Err(rollback_message) => Ok(json!({
                        "syncId": envelope.sync_id,
                        "status": "rollback_failed",
                        "personalProviderCount": before.personal.providers.len(),
                        "credentialCount": credential_count,
                        "errorMessage": format!("{error_message}；回滚失败：{rollback_message}"),
                        "errorCode": error_code,
                        "rolledBack": false,
                    })),
                    Ok(()) => Ok(json!({
                        "syncId": envelope.sync_id,
                        "status": "failed",
                        "personalProviderCount": before.personal.providers.len(),
                        "credentialCount": credential_count,
                        "errorMessage": error_message,
                        "errorCode": error_code,
                        "rolledBack": true,
                    })),
                }
            }
        }
    }
}
