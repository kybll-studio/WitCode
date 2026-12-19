//! Onboarding record data model, strict validation and JSON parsing mirroring
//! `packages/shared/src/onboardingRecord.ts`.

use serde::Serialize;
use serde_json::{Map, Value};

/// One onboarding completion entry. Fields are `Option` because the upstream
/// schema is `.nullable()` (skipped pages persist explicit `null`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct OnboardingRecordEntry {
    pub user_id: Option<String>,
    pub occupation: Option<String>,
    pub interface_mode: Option<String>,
    pub memory_enabled: Option<bool>,
    pub proactive_suggestions_enabled: Option<bool>,
    pub completed_at: String,
    pub upload_state: String,
}

/// Explicit onboarding decision (dismissed / existing local user).
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct OnboardingDecision {
    pub user_id: Option<String>,
    pub status: String,
    pub reason: String,
    pub decided_at: String,
}

/// On-disk onboarding record file (always exposed as version 2).
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct OnboardingRecordFile {
    pub version: u32,
    #[serde(rename = "deviceMid")]
    pub device_mid: String,
    pub entries: Vec<OnboardingRecordEntry>,
    pub decisions: Vec<OnboardingDecision>,
}

impl OnboardingRecordFile {
    pub fn new(device_mid: &str) -> Self {
        Self {
            version: 2,
            device_mid: device_mid.to_string(),
            entries: Vec::new(),
            decisions: Vec::new(),
        }
    }
}

/// Settings patch returned by `syncSettingsFromRecord`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct OnboardingSettingsSyncPatch {
    pub onboarding_occupation: String,
    pub proactive_suggestions_enabled: bool,
    pub memory_enabled: bool,
}

fn expect_object<'a>(value: &'a Value, ctx: &str) -> Result<&'a Map<String, Value>, String> {
    value
        .as_object()
        .ok_or_else(|| format!("{ctx}: expected object"))
}

fn required<'a>(object: &'a Map<String, Value>, key: &str, ctx: &str) -> Result<&'a Value, String> {
    object
        .get(key)
        .ok_or_else(|| format!("{ctx}.{key}: Required"))
}

fn nullable_nonempty_string(value: &Value, ctx: &str) -> Result<Option<String>, String> {
    match value {
        Value::Null => Ok(None),
        Value::String(text) if !text.is_empty() => Ok(Some(text.clone())),
        _ => Err(format!("{ctx}: expected non-empty string or null")),
    }
}

fn nullable_bool(value: &Value, ctx: &str) -> Result<Option<bool>, String> {
    match value {
        Value::Null => Ok(None),
        Value::Bool(inner) => Ok(Some(*inner)),
        _ => Err(format!("{ctx}: expected boolean or null")),
    }
}

fn nonempty_string(value: &Value, ctx: &str) -> Result<String, String> {
    match value {
        Value::String(text) if !text.is_empty() => Ok(text.clone()),
        _ => Err(format!("{ctx}: expected non-empty string")),
    }
}

fn nullable_interface_mode(value: &Value, ctx: &str) -> Result<Option<String>, String> {
    match value {
        Value::Null => Ok(None),
        Value::String(text) if text == "coding" || text == "office" => Ok(Some(text.clone())),
        _ => Err(format!("{ctx}: expected 'coding', 'office' or null")),
    }
}

pub fn parse_record_entry(value: &Value, ctx: &str) -> Result<OnboardingRecordEntry, String> {
    let object = expect_object(value, ctx)?;
    let user_id =
        nullable_nonempty_string(required(object, "userId", ctx)?, &format!("{ctx}.userId"))?;
    let occupation = nullable_nonempty_string(
        required(object, "occupation", ctx)?,
        &format!("{ctx}.occupation"),
    )?;
    let interface_mode = nullable_interface_mode(
        required(object, "interfaceMode", ctx)?,
        &format!("{ctx}.interfaceMode"),
    )?;
    let memory_enabled = nullable_bool(
        required(object, "memoryEnabled", ctx)?,
        &format!("{ctx}.memoryEnabled"),
    )?;
    let proactive_suggestions_enabled = nullable_bool(
        required(object, "proactiveSuggestionsEnabled", ctx)?,
        &format!("{ctx}.proactiveSuggestionsEnabled"),
    )?;
    let completed_at = nonempty_string(
        required(object, "completedAt", ctx)?,
        &format!("{ctx}.completedAt"),
    )?;
    let upload_state = match required(object, "uploadState", ctx)? {
        Value::String(text) if text == "pending" => "pending".to_string(),
        _ => return Err(format!("{ctx}.uploadState: expected 'pending'")),
    };
    Ok(OnboardingRecordEntry {
        user_id,
        occupation,
        interface_mode,
        memory_enabled,
        proactive_suggestions_enabled,
        completed_at,
        upload_state,
    })
}

pub fn parse_decision(value: &Value, ctx: &str) -> Result<OnboardingDecision, String> {
    let object = expect_object(value, ctx)?;
    let user_id =
        nullable_nonempty_string(required(object, "userId", ctx)?, &format!("{ctx}.userId"))?;
    let status = match required(object, "status", ctx)? {
        Value::String(text) if text == "dismissed" || text == "existing_local_user" => text.clone(),
        _ => {
            return Err(format!(
                "{ctx}.status: expected 'dismissed' or 'existing_local_user'"
            ))
        }
    };
    let reason = match required(object, "reason", ctx)? {
        Value::String(text) if text == "user_closed" || text == "existing_local_task" => {
            text.clone()
        }
        _ => {
            return Err(format!(
                "{ctx}.reason: expected 'user_closed' or 'existing_local_task'"
            ))
        }
    };
    let decided_at = nonempty_string(
        required(object, "decidedAt", ctx)?,
        &format!("{ctx}.decidedAt"),
    )?;
    Ok(OnboardingDecision {
        user_id,
        status,
        reason,
        decided_at,
    })
}

/// Parses a record file; version 1 files are normalized to version 2 with
/// empty `decisions` (no disk migration on read).
pub fn parse_record_file(value: &Value) -> Result<OnboardingRecordFile, String> {
    let ctx = "onboardingRecordFile";
    let object = expect_object(value, ctx)?;
    let version = match required(object, "version", ctx)? {
        Value::Number(number) if number.as_u64() == Some(1) => 1,
        Value::Number(number) if number.as_u64() == Some(2) => 2,
        _ => return Err(format!("{ctx}.version: expected 1 or 2")),
    };
    let device_mid = nonempty_string(
        required(object, "deviceMid", ctx)?,
        &format!("{ctx}.deviceMid"),
    )?;
    let entries_value = required(object, "entries", ctx)?;
    let entries_items = entries_value
        .as_array()
        .ok_or_else(|| format!("{ctx}.entries: expected array"))?;
    let mut entries = Vec::with_capacity(entries_items.len());
    for (index, item) in entries_items.iter().enumerate() {
        entries.push(parse_record_entry(
            item,
            &format!("{ctx}.entries[{index}]"),
        )?);
    }
    let mut decisions = Vec::new();
    if version == 2 {
        let decisions_value = required(object, "decisions", ctx)?;
        let decision_items = decisions_value
            .as_array()
            .ok_or_else(|| format!("{ctx}.decisions: expected array"))?;
        for (index, item) in decision_items.iter().enumerate() {
            decisions.push(parse_decision(item, &format!("{ctx}.decisions[{index}]"))?);
        }
    }
    Ok(OnboardingRecordFile {
        version: 2,
        device_mid,
        entries,
        decisions,
    })
}
